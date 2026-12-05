//! Stint 1996: a ViewRoot detail region sits beside the body when the pane is
//! wide and under it when narrow. The decision itself is `view_root::tests`;
//! here the painted result. That a view with no detail paints as it did
//! before is the untouched ViewRoot scenes and UI tests.

use super::*;

fn board(detail: &str) -> UiTree {
    crate::host::wasm_python::decode_ui_tree(
        &serde_json::json!({"root": 0, "nodes": [
            {"id": 0, "key": "board", "data": {
                "type": "view_root", "title": "Board", "body": [1, 2], "detail": detail_ids(detail),
                "actions": [{"id": "open", "label": "Open"}],
            }},
            {"id": 1, "key": "intro", "data": {"type": "text", "text": "Body intro"}},
            {"id": 2, "key": "tasks", "data": {
                "type": "select_list",
                "items": [
                    {"key": "a", "label": "Task a", "detail": null, "actions": [], "parent": null, "group": null, "folded": false},
                    {"key": "b", "label": "Task b", "detail": null, "actions": [], "parent": null, "group": null, "folded": false},
                ],
                "groups": [], "initial_selection": "a", "on_selection_change": null, "shortcuts": [],
            }},
            {"id": 3, "key": "title", "data": {"type": "text", "text": "Detail title"}},
        ]})
        .to_string(),
    )
    .expect("board decodes")
}

fn detail_ids(detail: &str) -> Vec<u32> {
    if detail == "none" {
        Vec::new()
    } else {
        vec![3]
    }
}

/// Painted text rects of one frame at `size`.
fn paint(tree: &UiTree, size: egui::Vec2) -> Vec<(String, egui::Rect)> {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let colors =
        Colors::from_config(&crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"));
    let lists = ListSelections::default();
    let mut texts = Vec::new();
    for _ in 0..3 {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show_inside(ui, |ui| {
                        let _ = render_ui_tree_into(
                            ui,
                            tree,
                            &colors,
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
        );
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(run) => out.push((
                    run.galley.job.text.clone(),
                    run.galley.rect.translate(run.pos.to_vec2()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        texts.clear();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
    }
    texts
}

fn rect(texts: &[(String, egui::Rect)], text: &str) -> egui::Rect {
    texts
        .iter()
        .find(|(painted, _)| painted == text)
        .unwrap_or_else(|| panic!("{text:?} is not painted"))
        .1
}

#[test]
fn the_detail_is_beside_the_body_when_wide_and_under_it_when_narrow() {
    let tree = board("some");
    let wide = paint(&tree, egui::vec2(900.0, 600.0));
    assert!(
        rect(&wide, "Detail title").min.x > rect(&wide, "Task a").max.x,
        "wide: beside"
    );
    assert!(
        rect(&wide, "Detail title").min.y < rect(&wide, "Task a").min.y,
        "wide: level with the body's top"
    );

    let narrow = paint(&tree, egui::vec2(480.0, 600.0));
    let (title, last) = (rect(&narrow, "Detail title"), rect(&narrow, "Task b"));
    assert!(
        title.min.y > last.max.y,
        "narrow: under the body, {title:?} vs {last:?}"
    );
    assert_eq!(
        title.min.x,
        last.min.x.min(title.min.x),
        "narrow: one column"
    );
    assert!(
        title.min.x < rect(&narrow, "Task a").max.x,
        "narrow: not pushed to the side"
    );
    for painted in [&wide, &narrow] {
        rect(painted, "Open");
    }
}

#[test]
fn a_view_with_an_absent_or_empty_detail_is_one_column_at_every_width() {
    // `detail` absent from the wire (an older SDK) and empty are the same view,
    // and neither shows a divider or a second column at any width.
    let without = serde_json::json!({"root": 0, "nodes": [
        {"id": 0, "key": "board", "data": {
            "type": "view_root", "title": "Board", "body": [1], "actions": [],
        }},
        {"id": 1, "key": "intro", "data": {"type": "text", "text": "Body intro"}},
    ]});
    let absent = crate::host::wasm_python::decode_ui_tree(&without.to_string()).expect("decodes");
    let mut empty = absent.clone();
    if let UiNodeData::ViewRoot(root) = &mut empty.nodes[0].data {
        root.detail.clear();
    }
    for width in [320.0, 900.0] {
        let size = egui::vec2(width, 300.0);
        assert_eq!(paint(&absent, size), paint(&empty, size), "width {width}");
        let intro = rect(&paint(&absent, size), "Body intro");
        assert!(
            intro.min.x < 60.0,
            "the body keeps the left edge at {width}: {intro:?}"
        );
    }
}

/// Tester finding on PR 3503: the layout trace is edge-triggered. One line
/// when the view first lays out, one each time the mode or widths change,
/// none for repaints of the same layout.
#[test]
fn the_layout_trace_logs_once_per_layout_not_once_per_frame() {
    let capture = crate::testing::test_log::capture();
    let tree = board("some");
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let colors =
        Colors::from_config(&crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"));
    let lists = ListSelections::default();
    let frame = |width: f32| {
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 600.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show_inside(ui, |ui| {
                        let _ = render_ui_tree_into(
                            ui, &tree, &colors, None, None, None, None, None, 0, &lists, 0,
                            RenderResult::default(),
                        );
                    });
            },
        );
    };
    let traces = || {
        capture
            .lines()
            .into_iter()
            .filter(|line| line.contains("plugin view") && (line.contains("body=") || line.contains("stacked")))
            .collect::<Vec<_>>()
    };
    for _ in 0..5 {
        frame(900.0);
    }
    assert_eq!(traces().len(), 1, "five wide frames: {:?}", traces());
    for _ in 0..3 {
        frame(480.0);
    }
    assert_eq!(traces().len(), 2, "narrowing switches to stacked once: {:?}", traces());
    for _ in 0..3 {
        frame(1000.0);
    }
    assert_eq!(traces().len(), 3, "widening goes beside again once: {:?}", traces());
}

/// A ViewRoot whose body (`region == "body"`), detail, or a `Scroll` node in
/// the body starts with a wrapping paragraph followed by `lines` short lines.
fn wrapping_view(region: &str, lines: u32) -> UiTree {
    let paragraph = "The paragraph wraps at the scroll area's content width, which must not change when the list grows past the pane and the scrollbar appears. ".repeat(3);
    let mut nodes = vec![serde_json::json!({"id": 1, "key": "para", "data": {"type": "text", "text": paragraph}})];
    let mut ids = vec![1];
    for n in 0..lines {
        nodes.push(serde_json::json!({"id": 10 + n, "key": format!("line{n}"), "data": {"type": "text", "text": format!("Line {n}")}}));
        ids.push(10 + n);
    }
    let (body, detail) = match region {
        "body" => (ids, vec![]),
        "detail" => (vec![2], ids),
        "scroll" => {
            nodes.push(serde_json::json!({"id": 3, "key": "column", "data": {"type": "column", "children": ids, "gap": 0.0}}));
            nodes.push(serde_json::json!({"id": 4, "key": "scroll", "data": {"type": "scroll", "child": 3, "horizontal": false}}));
            (vec![4], vec![])
        }
        other => panic!("unknown region {other}"),
    };
    nodes.push(serde_json::json!({"id": 2, "key": "intro", "data": {"type": "text", "text": "Body intro"}}));
    nodes.push(serde_json::json!({"id": 0, "key": "view", "data": {
        "type": "view_root", "title": "Wrap", "body": body, "detail": detail, "actions": [],
    }}));
    crate::host::wasm_python::decode_ui_tree(&serde_json::json!({"root": 0, "nodes": nodes}).to_string())
        .expect("wrapping view decodes")
}

/// The scrollbar gutter is reserved before content is measured (as
/// `list::scroll_content_width` does for lists): a paragraph in a plugin
/// scroll area wraps at the same width whether the area fits its content or
/// overflows, so text never rewraps the frame the bar appears.
#[test]
fn plugin_scroll_areas_wrap_at_one_width_whether_or_not_they_overflow() {
    for region in ["body", "detail", "scroll"] {
        let para = |lines| {
            render_ui_tree_layout(&wrapping_view(region, lines), 800.0, 600.0)
                .into_iter()
                .find(|node| node.id == 1)
                .and_then(|node| node.rect)
                .expect("the paragraph painted")
        };
        let (fits, overflows) = (para(1), para(80));
        assert_eq!(
            (fits.width(), fits.height()),
            (overflows.width(), overflows.height()),
            "{region}: the paragraph wraps at another width once the area overflows: fits {fits:?}, overflows {overflows:?}"
        );
    }
}
