//! Stint 1994: a keyed list nests items under parents and groups them under
//! headers, and the host owns folding. Admission, row density, group headers,
//! the folded count and the cost of a large, mostly folded outline live here;
//! activation identity across a refresh is `row_tests.rs`' business.

use super::*;

/// A keyed list decoded from the wire as a Python plugin's view arrives.
/// `items` are `(key, parent, group, folded, detail)`.
fn outline(
    items: &[(&str, Option<&str>, Option<&str>, bool, Option<&str>)],
    groups: &[(&str, &str, bool)],
    shortcuts: &[(&str, &str)],
) -> Result<UiTree, String> {
    let items: Vec<_> = items
        .iter()
        .map(|(key, parent, group, folded, detail)| {
            serde_json::json!({
                "key": key, "label": format!("Task {key}"), "detail": detail, "actions": [],
                "parent": parent, "group": group, "folded": folded,
            })
        })
        .collect();
    let groups: Vec<_> = groups
        .iter()
        .map(|(key, label, folded)| serde_json::json!({"key": key, "label": label, "folded": folded}))
        .collect();
    crate::host::wasm_python::decode_ui_tree(
        &serde_json::json!({"root": 0, "nodes": [
            {"id": 0, "key": "root", "data": {"type": "column", "children": [1]}},
            {"id": 1, "key": "tasks", "data": {
                "type": "select_list", "items": items, "groups": groups,
                "initial_selection": null, "on_selection_change": "selection",
                "shortcuts": shortcuts,
            }},
        ]})
        .to_string(),
    )
    .map_err(|error| error.to_string())
}

fn refused(
    items: &[(&str, Option<&str>, Option<&str>, bool, Option<&str>)],
    groups: &[(&str, &str, bool)],
) -> String {
    outline(items, groups, &[]).expect_err("the outline is refused at admission")
}

#[test]
fn admission_refuses_a_malformed_outline_naming_the_key() {
    let g = Some("g");
    for (error, key) in [
        (
            refused(
                &[
                    ("a", None, None, false, None),
                    ("b", Some("zz"), None, false, None),
                ],
                &[],
            ),
            "zz",
        ),
        (
            refused(
                &[
                    ("x", Some("y"), None, false, None),
                    ("y", Some("x"), None, false, None),
                ],
                &[],
            ),
            "x",
        ),
        (
            refused(
                &[
                    ("a", None, None, false, None),
                    ("a1", Some("a"), None, false, None),
                    ("b", None, None, false, None),
                    ("a1", Some("b"), None, false, None),
                ],
                &[],
            ),
            "a1",
        ),
        (
            refused(
                &[
                    ("a", None, g, false, None),
                    ("a1", Some("a"), Some("h"), false, None),
                ],
                &[("g", "Running", false), ("h", "Up next", false)],
            ),
            "a1",
        ),
        (
            refused(
                &[("a", None, Some("nope"), false, None)],
                &[("g", "Running", false)],
            ),
            "nope",
        ),
        (
            refused(
                &[("a", None, None, false, None)],
                &[("g", "Running", false)],
            ),
            "a",
        ),
        (refused(&[("a", None, g, false, None)], &[]), "g"),
        (
            refused(
                &[("a", None, g, false, None)],
                &[("g", "Running", false), ("g", "Again", false)],
            ),
            "g",
        ),
        (
            refused(&[("a", None, g, false, None)], &[("g", " ", false)]),
            "g",
        ),
    ] {
        assert!(
            error.contains(&format!("{key:?}")),
            "{error:?} names {key:?}"
        );
    }
    outline(
        &[
            ("a", None, g, false, None),
            ("a1", Some("a"), g, false, None),
            ("a1x", Some("a1"), g, true, None),
        ],
        &[("g", "Running", false)],
        &[],
    )
    .expect("a three-level outline in one group is admitted");
}

#[test]
fn fold_keys_belong_to_the_host_so_a_list_cannot_bind_them_as_shortcuts() {
    let items = [("a", None, None, false, None)];
    outline(&items, &[], &[("x", "remove")]).expect("an ordinary shortcut");
    for key in ["h", "l", "left", "right"] {
        let error = outline(&items, &[], &[(key, "remove")]).expect_err("a fold key is refused");
        assert!(error.contains("shortcuts"), "{error}");
    }
}

fn new_ctx() -> egui::Context {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    ctx
}

/// Painted text runs of a frame `height` tall, keyed by their text.
fn paint(
    ctx: &egui::Context,
    tree: &UiTree,
    lists: &ListSelections,
    height: f32,
    events: Vec<egui::Event>,
) -> (RenderResult, Vec<(String, egui::Rect)>) {
    let colors =
        Colors::from_config(&crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"));
    let mut out = RenderResult::default();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(480.0, height),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show_inside(ui, |ui| {
                    out = render_ui_tree_into(
                        ui,
                        tree,
                        &colors,
                        None,
                        None,
                        None,
                        None,
                        None,
                        0,
                        lists,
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
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    (out, texts)
}

fn center_y(texts: &[(String, egui::Rect)], text: &str) -> f32 {
    texts
        .iter()
        .find(|(painted, _)| painted == text)
        .unwrap_or_else(|| panic!("{text:?} is not painted"))
        .1
        .center()
        .y
}

#[test]
fn a_list_without_detail_lines_draws_dense_rows_and_one_with_detail_keeps_two_lines() {
    let pitch = |detail: Option<&str>| {
        let tree = outline(
            &[
                ("a", None, None, false, detail),
                ("b", None, None, false, None),
                ("c", None, None, false, None),
            ],
            &[],
            &[],
        )
        .expect("flat list");
        let ctx = new_ctx();
        let lists = ListSelections::default();
        let _ = paint(&ctx, &tree, &lists, 320.0, Vec::new());
        let (_, texts) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
        center_y(&texts, "Task c") - center_y(&texts, "Task b")
    };
    // Dense rows sit one spacing step apart. A list with a detail line keeps
    // the gap it always had, so its pitch is pinned too.
    let (dense, detailed) = (pitch(None), pitch(Some("Workspace permission")));
    assert!(
        (dense - (crate::ui::style::LIST_ROW_DENSE_H + crate::ui::style::SPACE_XS)).abs() < 0.5,
        "dense rows are {dense} apart"
    );
    assert!(
        (detailed - (crate::ui::style::LIST_ROW_H + crate::ui::style::SPACE_MD)).abs() < 0.5,
        "two-line rows are {detailed} apart"
    );
}

#[test]
fn groups_draw_a_header_with_a_count_and_a_folded_parent_says_how_many_rows_it_hides() {
    let g = Some("run");
    let tree = outline(
        &[
            ("a", None, g, false, None),
            ("b", None, g, true, None),
            ("b1", Some("b"), g, false, None),
            ("b1x", Some("b1"), g, false, None),
            ("e", None, Some("backlog"), false, None),
        ],
        &[("run", "Running", false), ("backlog", "Backlog", true)],
        &[],
    )
    .expect("grouped outline");
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let _ = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    let (_, texts) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    let painted = |text: &str| texts.iter().any(|(t, _)| t == text);
    assert!(
        painted("Running") && painted("Backlog"),
        "both headers draw"
    );
    assert!(
        painted("2") && !painted("4"),
        "Running counts the two items that belong to it directly, not the nested ones"
    );
    assert!(painted("Task a") && painted("Task b"));
    assert!(!painted("Task b1") && !painted("Task b1x") && !painted("Task e"));
    assert!(
        painted("2 folded"),
        "a folded parent shows how many rows it hides"
    );
    assert!(
        center_y(&texts, "Running") < center_y(&texts, "Task a")
            && center_y(&texts, "Task b") < center_y(&texts, "Backlog"),
        "headers sit above their rows"
    );

    // A click anywhere on a group header folds or unfolds it; it never selects.
    let header = texts
        .iter()
        .find(|(t, _)| t == "Backlog")
        .expect("header")
        .1
        .center();
    let mut changes = 0;
    for events in [
        vec![
            egui::Event::PointerMoved(header),
            egui::Event::PointerButton {
                pos: header,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
        vec![egui::Event::PointerButton {
            pos: header,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }],
        Vec::new(),
    ] {
        let (out, _) = paint(&ctx, &tree, &lists, 320.0, events);
        changes += out.selection_changes.len() + out.targeted_actions.len();
    }
    let (_, texts) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    assert!(
        texts.iter().any(|(t, _)| t == "Task e"),
        "the group unfolds"
    );
    assert_eq!(changes, 0);
}

/// The Stint board's outline: about 500 rows in five groups, most folded.
/// The pass is tall enough that every row it lays out is also painted (a
/// `ListRow` skips painting only outside the viewport), so a hidden row that
/// was laid out would show up as a painted label.
#[test]
fn a_large_mostly_folded_outline_lays_out_and_paints_only_its_visible_rows() {
    let mut items = Vec::new();
    let keys: Vec<String> = (0..500).map(|index| format!("{index:03}")).collect();
    for (index, key) in keys.iter().enumerate() {
        let (group, parent) = match index {
            0..=19 => ("running", None),
            // Ten folded parents in Up next, each with two children.
            20..=49 if (index - 20) % 3 == 0 => ("next", None),
            20..=49 => ("next", Some(keys[20 + (index - 20) / 3 * 3].as_str())),
            50..=199 => ("waiting", None),
            200..=349 => ("proposed", None),
            _ => ("backlog", None),
        };
        let folded = (20..=49).contains(&index);
        items.push((key.as_str(), parent, Some(group), folded, None));
    }
    let tree = outline(
        &items,
        &[
            ("running", "Running", false),
            ("next", "Up next", false),
            ("waiting", "Waiting", true),
            ("proposed", "Proposed", true),
            ("backlog", "Backlog", true),
        ],
        &[],
    )
    .expect("large outline");
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let _ = paint(&ctx, &tree, &lists, 4000.0, Vec::new());
    let (_, texts) = paint(&ctx, &tree, &lists, 4000.0, Vec::new());
    let rows: Vec<_> = texts
        .iter()
        .filter_map(|(text, _)| text.strip_prefix("Task "))
        .collect();
    let visible: Vec<String> = (0..20)
        .chain((20..50).step_by(3))
        .map(|index| format!("{index:03}"))
        .collect();
    assert_eq!(
        rows, visible,
        "only the 30 visible rows are laid out and painted"
    );
    for header in ["Running", "Up next", "Waiting", "Proposed", "Backlog"] {
        assert!(
            texts.iter().any(|(text, _)| text == header),
            "{header} header"
        );
    }
}

/// Tester finding on PR 3503: a declared group always draws its header with
/// its count, including zero, whether or not any group has items.
#[test]
fn declared_groups_draw_their_headers_with_a_zero_count_when_the_list_is_empty() {
    let tree = outline(&[], &[("run", "Running", false), ("backlog", "Backlog", true)], &[])
        .expect("an empty grouped list");
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let (_, first) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    let (_, second) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    for texts in [&first, &second] {
        let painted: Vec<&str> = texts.iter().map(|(t, _)| t.as_str()).collect();
        assert!(
            painted.contains(&"Running") && painted.contains(&"Backlog"),
            "both headers draw on every paint: {painted:?}"
        );
        assert_eq!(
            painted.iter().filter(|t| **t == "0").count(),
            2,
            "each header counts zero: {painted:?}"
        );
    }
    let state = crate::host::pane::SemanticPaneState::from_wasm_tree(&tree, 7, &lists);
    let groups: Vec<_> = state
        .nodes
        .iter()
        .filter(|node| node.role == "list_group")
        .map(|node| (node.label.as_deref(), node.value.as_deref()))
        .collect();
    assert_eq!(groups, [(Some("Running"), Some("0")), (Some("Backlog"), Some("0"))]);
}

#[test]
fn an_empty_list_without_groups_still_draws_nothing() {
    let tree = outline(&[], &[], &[]).expect("an empty flat list");
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let _ = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    let (_, texts) = paint(&ctx, &tree, &lists, 320.0, Vec::new());
    assert!(texts.is_empty(), "nothing paints: {texts:?}");
}
