//! The `Box` node: the one styled container a plugin composes its own look from.
use super::super::wasm_view::bindings::plexi::platform::types::{BoxNode, Paint, PaintRole};
use super::*;
use egui::emath::GuiRounding as _;

/// Resolve a guest paint against the live theme. Role names match `theme.<role>`
/// in the SDKs (`Colors::to_theme_map`).
pub(super) fn color(paint: &Paint, colors: &Colors) -> Color32 {
    let role = match paint {
        Paint::Literal(color) => return rgba(color),
        Paint::Role(role) => role,
    };
    let base = match role.role {
        PaintRole::Bg => colors.terminal_bg,
        PaintRole::BgDarkest => colors.bg_darkest,
        PaintRole::Surface => colors.bg_active,
        PaintRole::Highlight => colors.bg_hover,
        PaintRole::Border => colors.border,
        PaintRole::Fg => colors.text_primary,
        PaintRole::Muted => colors.text_dim,
        PaintRole::Accent => colors.accent,
        PaintRole::Success => colors.success,
        PaintRole::Warning => colors.warning,
        PaintRole::Danger => colors.danger,
    };
    base.gamma_multiply(f32::from(role.percent.min(100)) / 100.0)
}

/// Paint a box and collect its press. `stretch` is the height of the row that
/// asked its children to match it. A box is never smaller than its content, so
/// a fixed size cannot clip text.
pub(super) fn render(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    node: &IndexedNode,
    b: &BoxNode,
    stretch: Option<f32>,
    out: &mut RenderResult,
    depth: u32,
) {
    let colors = env.colors;
    // Guest input: `sanitized_gap` clamps every length to a finite range.
    let pad = egui::vec2(sanitized_gap(b.padding_x), sanitized_gap(b.padding_y));
    let available = ui.available_width();
    let width = b
        .width
        .map(sanitized_gap)
        .or_else(|| (b.grow && !env.in_row_measure && available.is_finite()).then_some(available));
    let height = b.height.map(sanitized_gap).or(stretch);
    let pressable = !b.disabled && b.on_press.as_deref().is_some_and(|a| !a.is_empty());

    let inside = TreeRenderEnv {
        in_press: env.in_press || pressable,
        ..env
    };
    // egui seats a child whose size it does not know at the start of the line,
    // so a parent that centers or end-aligns needs this box's size first.
    let layout = *ui.layout();
    let cross = if layout.is_vertical() {
        layout.horizontal_align()
    } else {
        layout.vertical_align()
    };
    let measuring = env.in_row_measure || ui.is_sizing_pass();
    let aligned = (cross != egui::Align::Min && !measuring).then(|| {
        let place = ui.available_rect_before_wrap();
        let size = match (width, height) {
            (Some(width), Some(height)) => egui::vec2(width, height),
            _ => {
                let natural = natural_size(ui, inside, b, width.map(|w| w - pad.x * 2.0), depth);
                (natural + pad * 2.0).max(egui::vec2(width.unwrap_or(0.0), height.unwrap_or(0.0)))
            }
        };
        let rect = if layout.is_vertical() {
            let x = cross.align_size_within_range(size.x.min(place.width()), place.x_range());
            egui::Rect::from_x_y_ranges(x, place.y_range())
        } else {
            // A box taller than its line starts at the line's top.
            let y = cross.align_size_within_range(size.y, place.y_range()).min;
            place.with_min_y(y.max(place.top()))
        };
        rect.round_ui()
    });
    let available = aligned.map_or(available, |place| place.width());
    let background = ui.painter().add(egui::Shape::Noop);
    let mut builder = egui::UiBuilder::new().id_salt(("l1_box", node.key.as_str(), node.id));
    if let Some(place) = aligned {
        builder = builder
            .max_rect(place)
            .layout(egui::Layout::top_down(egui::Align::Min));
    }
    if pressable {
        builder = builder.sense(egui::Sense::click());
    }
    let response = ui
        .scope_builder(builder, |ui| {
            let origin = ui.cursor().min;
            let size = egui::vec2(
                width.unwrap_or(available),
                height.unwrap_or_else(|| ui.available_height()),
            );
            let inner =
                egui::Rect::from_min_size(origin + pad, (size - pad * 2.0).max(egui::Vec2::ZERO));
            let content = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        if inside.in_press {
                            // Selectable text would take the press.
                            ui.style_mut().interaction.selectable_labels = false;
                        }
                        if b.disabled {
                            ui.visuals_mut().override_text_color = Some(colors.text_dim);
                        }
                        render_node(ui, inside, b.child, out, depth + 1);
                    },
                )
                .response
                .rect;
            let outer = egui::Rect::from_min_size(
                origin,
                (content.max - origin + pad)
                    .max(egui::vec2(width.unwrap_or(0.0), height.unwrap_or(0.0))),
            );
            ui.expand_to_include_rect(outer);
        })
        .response;

    let rect = response.rect;
    let mut fill = b
        .fill
        .as_ref()
        .map_or(Color32::TRANSPARENT, |p| color(p, colors));
    if pressable {
        let label = b.label.clone().unwrap_or_default();
        response.widget_info(|| match b.selected {
            Some(on) => egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, &label),
            None => egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label),
        });
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            let tint = |strength: f32| colors.text_primary.gamma_multiply(strength);
            fill = match &b.hover {
                Some(hover) => color(hover, colors),
                None => fill.blend(tint(0.07)),
            };
            if response.is_pointer_button_down_on() {
                fill = fill.blend(tint(0.07));
            }
        }
    }
    let radius = egui::CornerRadius::same(
        sanitized_gap(b.radius)
            .min(rect.width().min(rect.height()) / 2.0)
            .min(255.0) as u8,
    );
    let stroke = b.stroke.as_ref().map_or(egui::Stroke::NONE, |stroke| {
        egui::Stroke::new(sanitized_gap(stroke.width), color(&stroke.paint, colors))
    });
    // Keyboard focus stays visible whatever the plugin chose to draw.
    let stroke = if response.has_focus() {
        egui::Stroke::new(2.0_f32, colors.accent)
    } else {
        stroke
    };
    ui.painter().set(
        background,
        egui::Shape::Rect(egui::epaint::RectShape::new(
            rect,
            radius,
            fill,
            stroke,
            egui::StrokeKind::Inside,
        )),
    );
    if response.clicked() {
        if let Some(action) = push_activation(out, env.root, env.nodes, node.id) {
            log::info!("[wasm_render] box {} activated: {action}", node.id);
        }
    }
}

/// The size of a box's content, without painting it.
fn natural_size(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    b: &BoxNode,
    width: Option<f32>,
    depth: u32,
) -> egui::Vec2 {
    let env = TreeRenderEnv {
        in_row_measure: true,
        ..env
    };
    let mut rect = ui.available_rect_before_wrap();
    if let Some(width) = width {
        rect.set_width(width.max(0.0));
    }
    let mut sizing = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .sizing_pass()
            .invisible()
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    render_node(
        &mut sizing,
        env,
        b.child,
        &mut RenderResult::default(),
        depth + 1,
    );
    sizing.min_rect().size()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PANE: egui::Vec2 = egui::vec2(400.0, 300.0);

    fn tree(nodes: serde_json::Value) -> UiTree {
        let nodes: Vec<_> = nodes
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(id, data)| json!({"id": id, "key": id.to_string(), "data": data}))
            .collect();
        let tree = json!({"root": 0, "nodes": nodes}).to_string();
        crate::host::wasm_python::decode_ui_tree(&tree).expect("box tree decodes")
    }

    /// Paint `tree`, then press and release the primary button at `click`.
    fn drive(
        tree: &UiTree,
        click: Option<egui::Pos2>,
    ) -> (Vec<egui::epaint::RectShape>, RenderResult) {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let press = |pressed| {
            click.map(|pos| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            })
        };
        let hover = click.map(egui::Event::PointerMoved);
        let (mut rects, mut result) = (Vec::new(), RenderResult::default());
        for events in [
            vec![],
            vec![],
            vec![hover],
            vec![press(true)],
            vec![press(false)],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, PANE)),
                events: events.into_iter().flatten().collect(),
                ..egui::RawInput::default()
            };
            let mut frame = RenderResult::default();
            let output = ctx.run_ui(input, |ui| {
                frame = render_ui_tree_with_surface(ui, tree, &colors, None, None, 0);
            });
            rects = output
                .shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::Shape::Rect(rect) => Some(rect),
                    _ => None,
                })
                .collect();
            result.actions.append(&mut frame.actions);
            result.canvas_clicks.append(&mut frame.canvas_clicks);
        }
        (rects, result)
    }

    fn filled(rects: &[egui::epaint::RectShape], fill: Color32) -> Vec<egui::Rect> {
        rects
            .iter()
            .filter(|r| r.fill == fill)
            .map(|r| r.rect)
            .collect()
    }

    /// A pressable box around a canvas and a text, the two children egui could
    /// hand the press to instead.
    fn tile(disabled: bool) -> UiTree {
        tree(json!([
            {"type": "box", "child": 1, "fill": "#102030", "stroke": "danger", "stroke_width": 2.0,
             "radius": 8.0, "padding_x": 10.0, "padding_y": 10.0, "on_press": "open", "label": "Open",
             "disabled": disabled},
            {"type": "column", "children": [2, 3]},
            {"type": "canvas", "width": 80.0, "height": 40.0, "grow": false, "commands": []},
            {"type": "text", "text": "A fairly long caption"},
        ]))
    }

    #[test]
    fn box_paints_its_fill_stroke_and_radius_around_its_content() {
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let (rects, _) = drive(&tile(false), None);
        let shape = rects
            .iter()
            .find(|r| r.fill == Color32::from_rgb(0x10, 0x20, 0x30))
            .expect("the box fill is painted");
        assert_eq!(shape.stroke, egui::Stroke::new(2.0_f32, colors.danger));
        assert_eq!(shape.corner_radius, egui::CornerRadius::same(8));
        assert!(shape.rect.height() >= 60.0, "{:?}", shape.rect);
    }

    #[test]
    fn a_press_on_the_canvas_or_text_inside_reaches_the_box_once() {
        let (rects, _) = drive(&tile(false), None);
        let tile_rect = filled(&rects, Color32::from_rgb(0x10, 0x20, 0x30))[0];
        for offset in [
            egui::vec2(30.0, 25.0),
            egui::vec2(30.0, tile_rect.height() - 16.0),
        ] {
            let (_, result) = drive(&tile(false), Some(tile_rect.min + offset));
            assert_eq!(result.actions, ["open"], "{offset:?}");
            assert!(result.canvas_clicks.is_empty(), "{offset:?}");
        }
        let (_, result) = drive(&tile(true), Some(tile_rect.min + egui::vec2(30.0, 25.0)));
        assert!(result.actions.is_empty(), "a disabled box was pressed");
    }

    #[test]
    fn a_stretch_row_gives_growing_boxes_equal_width_and_height() {
        let (rects, _) = drive(
            &tree(json!([
                {"type": "row", "children": [1, 2], "gap": 8.0, "align": "stretch"},
                {"type": "box", "child": 3, "fill": "#0000ff", "grow": true},
                {"type": "box", "child": 4, "fill": "#0000ff", "grow": true},
                {"type": "text", "text": "short"},
                {"type": "box", "child": 5, "height": 90.0},
                {"type": "Empty"},
            ])),
            None,
        );
        let cells = filled(&rects, Color32::BLUE);
        assert_eq!(cells.len(), 2);
        assert!(
            (cells[0].width() - cells[1].width()).abs() < 1.0,
            "{cells:?}"
        );
        assert!(
            (cells[0].height() - cells[1].height()).abs() < 1.0,
            "{cells:?}"
        );
        assert!(cells[0].height() >= 90.0, "{cells:?}");
    }

    #[test]
    fn a_centered_column_centers_a_box_that_hugs_its_content() {
        let (rects, _) = drive(
            &tree(json!([
                {"type": "column", "children": [1], "align": "center"},
                {"type": "box", "child": 2, "fill": "#0000ff", "padding_x": 12.0},
                {"type": "text", "text": "Start"},
            ])),
            None,
        );
        let pill = filled(&rects, Color32::BLUE)[0];
        assert!(pill.width() < 100.0, "{pill:?}");
        assert!((pill.center().x - PANE.x / 2.0).abs() < 1.0, "{pill:?}");
    }

    #[test]
    fn a_row_centers_a_short_box_beside_taller_content() {
        let (rects, _) = drive(
            &tree(json!([
                {"type": "row", "children": [1, 2]},
                {"type": "box", "child": 3, "fill": "#0000ff", "width": 8.0, "height": 8.0},
                {"type": "box", "child": 3, "fill": "#00ff00", "width": 40.0, "height": 40.0},
                {"type": "Empty"},
            ])),
            None,
        );
        let (dot, tall) = (
            filled(&rects, Color32::BLUE)[0],
            filled(&rects, Color32::GREEN)[0],
        );
        assert_eq!((dot.height(), tall.height()), (8.0, 40.0));
        assert!(
            (dot.center().y - tall.center().y).abs() <= 1.0,
            "{dot:?} {tall:?}"
        );
    }

    #[test]
    fn a_progress_bar_leaves_room_for_the_rest_of_its_row() {
        let (rects, _) = drive(
            &tree(json!([
                {"type": "row", "children": [1, 2]},
                {"type": "progress-bar", "value": 0.5, "max": 1.0},
                {"type": "box", "child": 3, "fill": "#0000ff", "width": 40.0, "height": 20.0},
                {"type": "Empty"},
            ])),
            None,
        );
        let after = filled(&rects, Color32::BLUE)[0];
        assert!(after.right() <= PANE.x && after.left() > PANE.x / 2.0, "{after:?}");
    }

    #[test]
    fn hostile_lengths_stay_finite() {
        let (rects, _) = drive(
            &tree(json!([
                {"type": "box", "child": 1, "fill": "#0000ff", "radius": 1e30, "padding_x": -5.0,
                 "width": 1e30, "height": -1.0},
                {"type": "Empty"},
            ])),
            None,
        );
        assert!(filled(&rects, Color32::BLUE)[0].is_finite());
    }

    #[test]
    fn an_unknown_paint_is_refused_by_name() {
        for paint in ["blue", "accent/101", "accent/x"] {
            let tree = json!({"root": 0, "nodes": [
                {"id": 0, "key": "0", "data": {"type": "box", "child": 1, "fill": paint}},
                {"id": 1, "key": "1", "data": {"type": "Empty"}},
            ]});
            let error = crate::host::wasm_python::decode_ui_tree(&tree.to_string())
                .err()
                .expect("an unknown paint must not decode");
            assert!(error.to_string().contains(paint), "{error}");
        }
    }
}
