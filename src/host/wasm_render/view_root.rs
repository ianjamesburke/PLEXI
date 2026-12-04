use egui::{pos2, vec2, Align, Rect, Vec2};

use crate::ui::bounded::{self, Slot};
use crate::ui::button::{ButtonKind, ButtonSize, KitButton};
use crate::ui::foreground::{Role, Surface};
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::style;
use crate::ui::{focus, layout_report};

use super::super::wasm_view::bindings::plexi::platform::types::{
    Action, FooterKeysNode, UiActionEvent, ViewRoot,
};
use super::super::wasm_view::list_input::{ActionOrigin, TargetedAction};
use super::{column_bottom_pin, render_node, RenderResult, TreeRenderEnv};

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
    // A trailing FooterKeys is the view's key footer: drawn in the fixed
    // bottom band with the actions, never in the scroll.
    let (body, footer) = match root.body.split_last() {
        Some((&last, rest)) => match column_bottom_pin(env.nodes, last) {
            Some((_, footer)) => (rest, Some(footer)),
            None => (root.body.as_slice(), None),
        },
        None => (root.body.as_slice(), None),
    };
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
    let body_min = if body.is_empty() {
        0.0
    } else {
        text_height(ui, style::TEXT_BODY)
    };
    let action_gap = if body_min > 0.0 { style::SPACE_MD } else { 0.0 };
    let overflow = button(OVERFLOW_LABEL).natural_width(ui);
    // The keys footer shares the bottom band with the actions; it is
    // optional text, so it adds the band's height and no width.
    let action_minimum = match actions.as_slice() {
        [] if footer.is_none() => Vec2::ZERO,
        [] => vec2(0.0, action_gap + button_height),
        [only] => vec2(only.width.min(overflow), action_gap + button_height),
        _ => vec2(overflow, action_gap + button_height),
    };
    let minimum = 2.0 * padding
        + vec2(
            action_minimum.x,
            header_height + body_min + action_minimum.y,
        );
    out.minimum_size = Some(minimum);

    if root.on_find.is_some() {
        find_key(ui, env, key, root, out);
    }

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
    // The part of the bottom band left of the actions, for the keys footer.
    let lane_left_of = |right: f32| {
        Rect::from_min_max(
            row_rect.min,
            pos2(right.max(row_rect.left()), row_rect.bottom()),
        )
    };
    let mut keys_lane = row_rect;
    let action_height = if actions.is_empty() {
        if footer.is_none() {
            0.0
        } else {
            button_height
        }
    } else if let Ok(row) = inline {
        keys_lane = row.text;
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
            keys_lane = lane_left_of(rect.left() - style::SPACE_SM);
            y += button_height + style::SPACE_SM;
        }
        stack_height
    } else {
        let rect = Rect::from_min_size(
            pos2(inner.right() - overflow, row_rect.top()),
            vec2(overflow, button_height),
        );
        keys_lane = lane_left_of(rect.left() - style::SPACE_SM);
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
            let content_width = crate::ui::list::scroll_content_width(ui);
            egui::ScrollArea::vertical()
                .max_height(inner.height())
                .show(ui, |ui| {
                    ui.set_width(content_width);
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
    if let Some(footer) = footer {
        keys_footer(ui, env, key, footer, keys_lane);
    }
    capture.finish(ui.painter(), outer, backdrop, action_reports, Vec::new());

    if body.is_empty() && root.detail.is_empty() {
        return;
    }
    let bottom =
        inner.bottom() - action_height - if action_height > 0.0 { action_gap } else { 0.0 };
    let region = Rect::from_min_max(pos2(inner.left(), y), pos2(inner.right(), bottom));
    let keys = !(env.in_row_measure || ui.is_sizing_pass())
        && match env.surface_key {
            // A focused TextInput keeps the Ctrl keys for itself.
            Some(focus::SurfaceKey::Pane(pane)) => {
                crate::app::input_owner::published_frame_owner_is_pane(ui.ctx(), pane)
                    .unwrap_or(true)
                    && !crate::app::input_owner::focused_pane_text_surface(ui.ctx(), pane)
            }
            _ => true,
        };
    let split = detail_split(body, &root.detail, region.width());
    if !(env.in_row_measure || ui.is_sizing_pass()) {
        trace_layout(ui, key, split, region.width());
    }
    match split {
        Some((body_width, detail_width)) => {
            let body_rect = Rect::from_min_size(region.min, vec2(body_width, region.height()));
            let detail_rect = Rect::from_min_max(
                pos2(region.right() - detail_width, region.top()),
                region.right_bottom(),
            );
            let divider = Rect::from_min_max(
                pos2(body_rect.right(), region.top()),
                pos2(detail_rect.left(), region.bottom()),
            );
            scroll_region(ui, body_rect, ("body", key), false, |ui| {
                nodes(ui, env, body, out);
            });
            in_divider(ui, divider, ("divider", key));
            scroll_region(ui, detail_rect, ("detail", key), keys, |ui| {
                nodes(ui, env, &root.detail, out);
            });
        }
        None => {
            // One column. A detail follows the body under a rule, and the
            // half-page keys scroll the column.
            scroll_region(
                ui,
                region,
                ("body", key),
                keys && !root.detail.is_empty(),
                |ui| {
                    nodes(ui, env, body, out);
                    if !body.is_empty() && !root.detail.is_empty() {
                        ui.separator();
                    }
                    nodes(ui, env, &root.detail, out);
                },
            );
        }
    }
}

/// Cmd+F (exactly, no repeat) while this view owns input sends
/// `UiAction(on_find)`, also from inside its focused text field. Taken here,
/// before the body draws, so no field sees it; command chords never reach the
/// guest as key events.
fn find_key(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    key: &str,
    root: &ViewRoot,
    out: &mut RenderResult,
) {
    let Some(on_find) = root.on_find.as_ref() else {
        return;
    };
    if env.in_row_measure || ui.is_sizing_pass() {
        return;
    }
    if let Some(focus::SurfaceKey::Pane(pane)) = env.surface_key {
        if !crate::app::input_owner::published_frame_owner_is_pane(ui.ctx(), pane).unwrap_or(true) {
            return;
        }
    }
    let pressed = ui.input_mut(|input| {
        let before = input.events.len();
        input.events.retain(|event| {
            !matches!(event, egui::Event::Key { key: egui::Key::F, pressed: true, repeat: false, modifiers, .. }
                if modifiers.matches_exact(egui::Modifiers::COMMAND))
        });
        before - input.events.len()
    });
    for _ in 0..pressed {
        log::info!(
            "plugin view find: Cmd+F dispatched view={} on_find={}",
            crate::host::guest_text::shown(key),
            crate::host::guest_text::shown(on_find)
        );
        out.named_actions.push(UiActionEvent {
            handler_id: on_find.clone(),
            node_key: Some(key.to_owned()),
            action_id: None,
            item_key: None,
            args: Vec::new(),
        });
    }
}

/// The view's trailing `FooterKeys` as key chips in `lane`, whole entries
/// from the left, dropping entries from the end that do not fit. Traced when
/// what fits changes, never per repaint.
fn keys_footer(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    key: &str,
    footer: &FooterKeysNode,
    lane: Rect,
) {
    let groups: Vec<HintGroup<'_>> = footer
        .entries
        .iter()
        .map(|entry| HintGroup::from_strings(&entry.keys, &entry.description))
        .collect();
    let bar = HintBar::new(&groups).lane();
    if !(env.in_row_measure || ui.is_sizing_pass()) {
        let layout = (bar.fitting(ui, lane.width()), lane.width().round() as i32);
        let logged = ui.id().with(("view_root_keys", key));
        let changed = ui.ctx().memory_mut(|m| {
            let changed = m.data.get_temp::<(usize, i32)>(logged) != Some(layout);
            m.data.insert_temp(logged, layout);
            changed
        });
        if changed {
            log::info!(
                "plugin view keys footer: shown={}/{} lane_width={}",
                layout.0,
                groups.len(),
                layout.1
            );
        }
    }
    in_band(ui, lane, ("keys", key), |ui| bar.show(ui, env.colors));
}

/// Edge-triggered: one line when the view first lays out and one whenever
/// the mode (beside or stacked) or a width changes, never per repaint.
fn trace_layout(ui: &egui::Ui, key: &str, split: Option<(f32, f32)>, width: f32) {
    let layout = match split {
        Some((body, detail)) => (true, body.round() as i32, detail.round() as i32),
        None => (false, width.round() as i32, 0),
    };
    let logged = ui.id().with(("view_root_layout", key));
    let changed = ui.ctx().memory_mut(|m| {
        let changed = m.data.get_temp::<(bool, i32, i32)>(logged) != Some(layout);
        m.data.insert_temp(logged, layout);
        changed
    });
    if !changed {
        return;
    }
    match layout {
        (true, body, detail) => {
            log::info!("plugin view layout: detail beside body, body={body} detail={detail}")
        }
        (false, width, _) => log::info!("plugin view layout: stacked, width={width}"),
    }
}

/// Body and detail widths when the detail sits beside the body, `None` when
/// the view has no detail, no body, or the region is under the split token.
fn detail_split(body: &[u32], detail: &[u32], width: f32) -> Option<(f32, f32)> {
    if body.is_empty() || detail.is_empty() || width < style::VIEW_SPLIT_MIN_W {
        return None;
    }
    let detail = (width * style::VIEW_DETAIL_SHARE)
        .clamp(style::VIEW_DETAIL_MIN_W, style::VIEW_DETAIL_MAX_W)
        .round();
    Some((width - style::SPACE_XL - detail, detail))
}

fn nodes(ui: &mut egui::Ui, env: TreeRenderEnv<'_>, ids: &[u32], out: &mut RenderResult) {
    ui.spacing_mut().item_spacing.y = style::SPACE_SM;
    for &child in ids {
        render_node(ui, env, child, out, 1);
    }
}

/// One vertical scroll region. With `half_page_keys`, Ctrl+D and Ctrl+U scroll
/// it by half its height, unless a text field is editing or another pane owns
/// the keyboard. The offset is applied the frame the key arrives.
fn scroll_region(
    ui: &mut egui::Ui,
    rect: Rect,
    id: (&str, &str),
    half_page_keys: bool,
    contents: impl FnOnce(&mut egui::Ui),
) {
    in_band(ui, rect, id, |ui| {
        let state_id = ui.id().with("half-page");
        let mut area = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .animated(false);
        if half_page_keys {
            if let Some(direction) = half_page_key(ui) {
                let (offset, height) = ui
                    .data(|data| data.get_temp::<(f32, f32)>(state_id))
                    .unwrap_or_default();
                area = area.vertical_scroll_offset((offset + direction * height / 2.0).max(0.0));
                log::info!("plugin view detail scrolled by half a page: direction={direction}");
            }
        }
        // The gutter is reserved before content is measured, so text wraps
        // at one width whether or not the region overflows.
        let content_width = crate::ui::list::scroll_content_width(ui);
        let shown = area.show(ui, |ui| {
            ui.set_width(content_width);
            contents(ui);
        });
        if half_page_keys {
            ui.data_mut(|data| {
                data.insert_temp(state_id, (shown.state.offset.y, shown.inner_rect.height()));
            });
        }
    });
}

/// Consume Ctrl+D (down, 1.0) or Ctrl+U (up, -1.0).
fn half_page_key(ui: &egui::Ui) -> Option<f32> {
    ui.input_mut(|input| {
        let down = input.consume_key(egui::Modifiers::CTRL, egui::Key::D);
        let up = input.consume_key(egui::Modifiers::CTRL, egui::Key::U);
        match (down, up) {
            (true, false) => Some(1.0),
            (false, true) => Some(-1.0),
            _ => None,
        }
    })
}

fn in_divider(ui: &mut egui::Ui, rect: Rect, id: impl std::hash::Hash) {
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(rect));
            ui.separator();
        },
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn root(body: &[u32], detail: &[u32]) -> ViewRoot {
        ViewRoot {
            title: None,
            subtitle: None,
            body: body.to_vec(),
            detail: detail.to_vec(),
            actions: Vec::new(),
            on_find: None,
        }
    }

    #[test]
    fn detail_goes_beside_the_body_only_at_the_split_token() {
        let both = root(&[1], &[2]);
        assert_eq!(
            detail_split(&both.body, &both.detail, style::VIEW_SPLIT_MIN_W - 1.0),
            None
        );
        assert!(detail_split(&both.body, &both.detail, style::VIEW_SPLIT_MIN_W).is_some());
        assert_eq!(
            detail_split(&[1], &[], 2000.0),
            None,
            "no detail, one column"
        );
        assert_eq!(detail_split(&[], &[2], 2000.0), None, "no body, one column");
    }

    #[test]
    fn the_split_keeps_the_detail_in_its_clamp_and_the_body_above_a_usable_width() {
        let both = root(&[1], &[2]);
        for width in [style::VIEW_SPLIT_MIN_W, 800.0, 1200.0, 3000.0] {
            let (body, detail) = detail_split(&both.body, &both.detail, width).expect("wide");
            assert!((style::VIEW_DETAIL_MIN_W..=style::VIEW_DETAIL_MAX_W).contains(&detail));
            assert_eq!(
                body + style::SPACE_XL + detail,
                width,
                "the regions fill the width"
            );
            assert!(
                body >= detail,
                "the body is never the narrower region at {width}"
            );
        }
    }
}
