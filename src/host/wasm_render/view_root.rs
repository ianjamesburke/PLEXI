use egui::{pos2, vec2, Align, Rect, Vec2};

use crate::ui::bounded::{self, Slot};
use crate::ui::button::{ButtonKind, ButtonSize, KitButton};
use crate::ui::foreground::{Role, Surface};
use crate::ui::style;
use crate::ui::{focus, layout_report};

use super::super::wasm_view::bindings::plexi::platform::types::{Action, UiActionEvent, ViewRoot};
use super::super::wasm_view::list_input::{ActionOrigin, TargetedAction};
use super::{render_node, RenderResult, TreeRenderEnv};

const OVERFLOW_LABEL: &str = "Actions";

pub(super) fn render(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    key: &str,
    root: &ViewRoot,
    out: &mut RenderResult,
) {
    let colors = env.colors;
    let backdrop = colors.terminal_bg;
    let button_height = ButtonSize::Md.height();
    let button = |label| KitButton::new(label, colors).surface(backdrop);
    let actions: Vec<_> = root
        .actions
        .iter()
        .map(|action| Slot {
            id: &action.id,
            width: button(&action.label).natural_width(ui),
            compact: None,
            required: true,
        })
        .collect();
    let size = ui.available_size().max(Vec2::ZERO);
    let (outer, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let visible = outer.intersect(ui.clip_rect());
    let padding = vec2(style::SPACE_XL, style::SPACE_MD);
    let inner = outer.shrink2(padding);
    let title = root
        .title
        .as_deref()
        .filter(|label| !label.trim().is_empty());
    let subtitle = root
        .subtitle
        .as_deref()
        .filter(|label| !label.trim().is_empty());
    let text_height = |ui: &egui::Ui, size| {
        ui.fonts_mut(|fonts| fonts.row_height(&egui::FontId::proportional(size)))
            .ceil()
    };
    let bands = [
        (title, style::TEXT_TITLE, colors.text_primary),
        (subtitle, style::TEXT_HINT, colors.text_dim),
    ];
    let header_height: f32 = bands
        .iter()
        .filter(|(label, _, _)| label.is_some())
        .map(|(_, size, _)| text_height(ui, *size) + style::SPACE_SM)
        .sum();
    let body_min = if root.body.is_empty() {
        0.0
    } else {
        text_height(ui, style::TEXT_BODY)
    };
    let action_gap = if body_min > 0.0 { style::SPACE_MD } else { 0.0 };
    let overflow = button(OVERFLOW_LABEL).natural_width(ui);
    let action_minimum = match actions.as_slice() {
        [] => Vec2::ZERO,
        [only] => vec2(only.width.min(overflow), action_gap + button_height),
        _ => vec2(overflow, action_gap + button_height),
    };
    let minimum = 2.0 * padding
        + vec2(
            action_minimum.x,
            header_height + body_min + action_minimum.y,
        );
    out.minimum_size = Some(minimum);

    let capture = layout_report::Capture::begin(ui.painter(), "view_root");
    if size.x < minimum.x || size.y < minimum.y {
        bounded::insufficient_space_label(ui, visible, "Pane too small", colors, backdrop);
        capture.finish(ui.painter(), outer, backdrop, Vec::new(), Vec::new());
        return;
    }

    // The fixed bands are clipped by the parent. The body gets its own scroll
    // viewport after the complete action rectangles have been reserved.
    let action_row = |rect| bounded::allocate(rect, 0.0, style::SPACE_SM, &actions);
    let row_rect = Rect::from_min_max(
        pos2(inner.left(), inner.bottom() - button_height),
        inner.right_bottom(),
    );
    let inline = action_row(row_rect);
    let stack_height = (button_height + style::SPACE_SM) * actions.len() as f32 - style::SPACE_SM;
    let stacked = inline.is_err()
        && actions.iter().all(|action| action.width <= inner.width())
        && stack_height + action_gap + header_height + body_min <= inner.height();
    let mut action_reports = Vec::new();
    let action_height = if actions.is_empty() {
        0.0
    } else if let Ok(row) = inline {
        for slot in row.slots {
            let action = root
                .actions
                .iter()
                .find(|action| action.id == slot.id)
                .expect("allocator projects declared actions");
            action_reports.push(render_action(ui, slot.rect, env, key, action, out));
        }
        button_height
    } else if stacked {
        let mut y = inner.bottom() - stack_height;
        for (action, slot) in root.actions.iter().zip(&actions) {
            let rect = Rect::from_min_size(
                pos2(inner.right() - slot.width, y),
                vec2(slot.width, button_height),
            );
            action_reports.push(render_action(ui, rect, env, key, action, out));
            y += button_height + style::SPACE_SM;
        }
        stack_height
    } else {
        let rect = Rect::from_min_size(
            pos2(inner.right() - overflow, row_rect.top()),
            vec2(overflow, button_height),
        );
        let trigger = in_band(ui, rect, ("actions", key), |ui| {
            ui.add(
                button(OVERFLOW_LABEL)
                    .kind(ButtonKind::Secondary)
                    .min_size(rect.size()),
            )
        });
        register_action(ui, env, &trigger);
        action_reports.push(report_action(
            "overflow",
            OVERFLOW_LABEL,
            &trigger,
            rect.size(),
        ));
        egui::Popup::menu(&trigger).show(|ui| {
            ui.set_max_width(inner.width());
            egui::ScrollArea::vertical()
                .max_height(inner.height())
                .show(ui, |ui| {
                    for action in &root.actions {
                        let button = KitButton::new(&action.label, colors)
                            .kind(ButtonKind::Ghost)
                            .wrap_mode(egui::TextWrapMode::Wrap)
                            .surface(ui.visuals().window_fill);
                        if action_response(ui, env, ("overflow-action", key), action, button, out)
                            .clicked()
                        {
                            ui.close();
                        }
                    }
                });
        });
        button_height
    };

    let mut y = inner.top();
    for (label, size, preferred) in bands {
        if let Some(label) = label {
            let height = text_height(ui, size);
            let rect = Rect::from_min_size(pos2(inner.left(), y), vec2(inner.width(), height));
            in_band(ui, rect, ("header", key, y == inner.top()), |ui| {
                let foreground = Surface::over(backdrop, egui::Color32::TRANSPARENT)
                    .foreground(preferred, Role::SmallText);
                ui.add(
                    egui::Label::new(egui::RichText::new(label).size(size).color(foreground))
                        .truncate()
                        .selectable(false),
                );
            });
            y += height + style::SPACE_SM;
        }
    }
    capture.finish(ui.painter(), outer, backdrop, action_reports, Vec::new());

    if !root.body.is_empty() {
        let bottom =
            inner.bottom() - action_height - if action_height > 0.0 { action_gap } else { 0.0 };
        let rect = Rect::from_min_max(pos2(inner.left(), y), pos2(inner.right(), bottom));
        in_band(ui, rect, ("body", key), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .animated(false)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = style::SPACE_SM;
                    for &child in &root.body {
                        render_node(ui, env, child, out, 1);
                    }
                });
        });
    }
}

fn in_band<R>(
    ui: &mut egui::Ui,
    rect: Rect,
    id: impl std::hash::Hash,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(rect));
            contents(ui)
        },
    )
    .inner
}

fn render_action(
    ui: &mut egui::Ui,
    rect: Rect,
    env: TreeRenderEnv<'_>,
    key: &str,
    action: &Action,
    out: &mut RenderResult,
) -> layout_report::Action {
    let response = in_band(ui, rect, ("action", key, &action.id), |ui| {
        let button = KitButton::new(&action.label, env.colors)
            .surface(env.colors.terminal_bg)
            .min_size(rect.size());
        action_response(ui, env, ("button", key), action, button, out)
    });
    report_action(&action.id, &action.label, &response, rect.size())
}

fn action_response(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    (region, key): (&str, &str),
    action: &Action,
    button: KitButton<'_>,
    out: &mut RenderResult,
) -> egui::Response {
    let target = action.selected_list.as_ref().map(|_| {
        TargetedAction::root(
            env.epoch,
            key,
            action,
            env.nodes,
            env.list_selections,
            ActionOrigin::Pointer,
        )
    });
    let enabled = action.unavailable_reason.is_none() && target.as_ref().is_none_or(Result::is_ok);
    let response = ui
        .push_id((region, &action.id), |ui| ui.add_enabled(enabled, button))
        .inner;
    if let Some(reason) = &action.unavailable_reason {
        response.clone().on_disabled_hover_text(reason);
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_description(reason.clone()));
    } else if enabled {
        register_action(ui, env, &response);
    }
    if enabled && response.clicked() && !env.in_row_measure && !ui.is_sizing_pass() {
        if let Some(Ok(mut target)) = target {
            let origin = super::select_list::button_origin(&response);
            let owned = match (origin == ActionOrigin::Pointer, env.surface_key) {
                (true, _) => crate::app::input_owner::pointer_admitted(ui.ctx()),
                (_, Some(focus::SurfaceKey::Pane(pane))) => {
                    crate::app::input_owner::published_frame_owner_is_pane(ui.ctx(), pane)
                        .unwrap_or(true)
                }
                _ => true,
            };
            if owned {
                target.set_origin(origin);
                out.targeted_actions.push(target);
            }
        } else if action.selected_list.is_none() {
            out.named_actions.push(UiActionEvent {
                handler_id: action.id.clone(),
                node_key: Some(key.to_owned()),
                action_id: Some(action.id.clone()),
                item_key: None,
                args: Vec::new(),
            });
        }
    }
    response
}

fn register_action(ui: &egui::Ui, env: TreeRenderEnv<'_>, response: &egui::Response) {
    if let Some(key) = env.surface_key {
        focus::register_action_surface(ui.ctx(), key, response.id);
    }
}

fn report_action(
    id: &str,
    label: &str,
    response: &egui::Response,
    minimum: Vec2,
) -> layout_report::Action {
    layout_report::Action {
        id: id.into(),
        name: label.into(),
        painted_label: label.into(),
        hit: response.rect,
        minimum,
        inactive: !response.enabled(),
    }
}
