//! Stint 1993: a keyed row shows a status mark before its label and badges
//! after it. The label elides first, badges then drop from the right, and the
//! mark keeps its contrast in every theme. Selection and activation are
//! `row_tests.rs`' business and are not touched here.

use super::*;
use crate::ui::theme::{
    contrast, luminance, preset_colors, preset_names, setup_fonts, setup_style,
};

const LABEL: &str = "Keyed lists nest: child rows, group headers, host-owned folding";
const BADGES: [(&str, &str); 4] = [
    ("frees 3", "neutral"),
    ("2h 10m", "neutral"),
    ("p2", "warning"),
    ("L", "accent"),
];

fn tree(selected: &str) -> UiTree {
    let badges: Vec<_> = BADGES
        .iter()
        .map(|(text, color)| serde_json::json!({"text": text, "color": color}))
        .collect();
    crate::host::wasm_python::decode_ui_tree(
        &serde_json::json!({"root": 0, "nodes": [
            {"id": 0, "key": "root", "data": {"type": "column", "children": [1]}},
            {"id": 1, "key": "tasks", "data": {
                "type": "select_list",
                "items": [
                    {"key": "1994", "label": LABEL, "detail": null, "actions": [],
                     "status": "accent", "badges": badges},
                    {"key": "2001", "label": "Stale SDK test", "detail": null, "actions": [],
                     "status": "neutral", "badges": []},
                ],
                "initial_selection": selected,
            }},
        ]})
        .to_string(),
    )
    .expect("tree decodes")
}

fn paint(tree: &UiTree, colors: &Colors, width: f32) -> Vec<egui::epaint::ClippedShape> {
    let ctx = egui::Context::default();
    setup_fonts(&ctx);
    setup_style(&ctx, colors);
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let lists = ListSelections::default();
    ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 240.0),
            )),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show_inside(ui, |ui| {
                    render_ui_tree_into(
                        ui,
                        tree,
                        colors,
                        None,
                        None,
                        None,
                        None,
                        None,
                        0,
                        &lists,
                        0,
                        RenderResult::default(),
                    );
                });
        },
    )
    .shapes
}

fn texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect)> {
    shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(t) if !t.galley.job.text.is_empty() => Some((
                t.galley.job.text.clone(),
                egui::Rect::from_min_size(t.pos, t.galley.size()),
            )),
            _ => None,
        })
        .collect()
}

fn night() -> Colors {
    Colors::from_config(&preset_colors("plexi-night").unwrap())
}

#[test]
fn badges_drop_from_the_right_and_the_label_keeps_its_minimum() {
    let tree = tree("1994");
    let colors = night();
    let mut previous = usize::MAX;
    for width in (200..=900).rev().step_by(10) {
        let painted = texts(&paint(&tree, &colors, width as f32));
        let shown: Vec<_> = BADGES
            .iter()
            .take_while(|(text, _)| painted.iter().any(|(t, _)| t == text))
            .map(|(text, _)| *text)
            .collect();
        for (text, _) in &BADGES[shown.len()..] {
            assert!(
                painted.iter().all(|(t, _)| t != text),
                "{width}px: badge {text:?} shown after an earlier one dropped"
            );
        }
        assert!(
            shown.len() <= previous,
            "{width}px: badges reappear when narrower"
        );
        previous = shown.len();
        let label = painted
            .iter()
            .find(|(t, _)| LABEL.starts_with(t.trim_end_matches('…')) && t.len() > 6)
            .unwrap_or_else(|| panic!("{width}px: label missing from {painted:?}"));
        assert!(
            label.1.width() >= crate::ui::style::PANE_HEADER_TITLE_MIN - 1.0,
            "{width}px: label {:?} fell under its minimum",
            label.0
        );
        for (index, (a, ra)) in painted.iter().enumerate() {
            for (b, rb) in &painted[index + 1..] {
                assert!(
                    !ra.shrink(0.5).intersects(rb.shrink(0.5)),
                    "{width}px: {a:?} overlaps {b:?}"
                );
            }
        }
    }
    let wide = texts(&paint(&tree, &colors, 800.0));
    assert!(BADGES
        .iter()
        .all(|(text, _)| wide.iter().any(|(t, _)| t == text)));
    assert!(
        wide.iter().any(|(t, _)| t == LABEL),
        "the label fits whole at 800px"
    );
    let narrow = texts(&paint(&tree, &colors, 320.0));
    assert!(
        narrow.iter().any(|(t, _)| t.ends_with('…')),
        "the label elides at 320px"
    );
    let kept = BADGES
        .iter()
        .filter(|(text, _)| narrow.iter().any(|(t, _)| t == text))
        .count();
    assert!(
        kept < BADGES.len(),
        "the narrow row drops badges instead of clipping them"
    );
}

#[test]
fn status_mark_holds_control_mark_contrast_in_every_theme() {
    for selected in ["1994", "2001"] {
        for name in preset_names() {
            let colors = Colors::from_config(&preset_colors(name).unwrap());
            let shapes = paint(&tree(selected), &colors, 800.0);
            let marks: Vec<_> = shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Circle(circle) => Some(circle.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(marks.len(), 2, "{name}: one status mark per row");
            for mark in marks {
                let row_fill = if mark.center.y < 60.0 && selected == "1994"
                    || mark.center.y >= 60.0 && selected == "2001"
                {
                    colors.terminal_bg.blend(colors.accent.gamma_multiply(0.14))
                } else {
                    colors.terminal_bg
                };
                let ratio = contrast(luminance(mark.fill), luminance(row_fill));
                assert!(
                    ratio >= 3.0,
                    "{name} ({selected} selected): mark {:?} on {row_fill:?} is {ratio}",
                    mark.fill
                );
            }
        }
    }
}

#[test]
fn pane_state_reports_each_rows_status_and_badges() {
    let tree = tree("1994");
    let state =
        crate::host::pane::SemanticPaneState::from_wasm_tree(&tree, 1, &ListSelections::default());
    let json = serde_json::to_value(&state).unwrap();
    let rows: Vec<_> = json["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["role"] == "list_item")
        .collect();
    assert_eq!(rows[0]["status"], "accent");
    assert_eq!(
        rows[0]["badges"],
        serde_json::json!([
            {"text": "frees 3", "tone": "neutral"},
            {"text": "2h 10m", "tone": "neutral"},
            {"text": "p2", "tone": "warning"},
            {"text": "L", "tone": "accent"},
        ])
    );
    assert_eq!(rows[1]["status"], "neutral");
    assert!(
        rows[1].get("badges").is_none(),
        "a row with no badges reports none"
    );
}

#[test]
fn a_blank_badge_is_refused_at_admission() {
    let mut tree = tree("1994");
    for node in &mut tree.nodes {
        if let UiNodeData::SelectList(list) = &mut node.data {
            list.items[0].badges[0].text = "  ".into();
        }
    }
    let error = crate::host::wasm_view::admission::admit(&tree).unwrap_err();
    assert!(error.contains("badges require nonblank text"), "{error}");
}
