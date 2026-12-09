//! Rows are self-describing nodes (stint 1636). The trees are the golden
//! fixtures the Python SDK's `tests/test_row_nodes.py` pins its encoding to,
//! so a press here exercises exactly what an app emits.

use super::*;

#[test]
fn selected_list_action_binding_requires_a_unique_reachable_list() {
    let tree = |body: &[u32], binding: &str| {
        serde_json::json!({
            "root": 0,
            "nodes": [
                {"id": 0, "key": "main", "data": {
                    "type": "view_root", "title": "Grants", "body": body,
                    "actions": [{"id": "open", "label": "Open", "selected_list": binding}]
                }},
                {"id": 1, "key": "grants", "data": {"type": "select_list", "items": []}}
            ]
        })
    };
    let decode = |body, binding| {
        crate::host::wasm_python::decode_ui_tree(&tree(body, binding).to_string())
    };
    decode(&[1], "grants").expect("reachable list binding");
    for (body, binding) in [(&[1][..], "missing"), (&[][..], "grants"), (&[1, 1][..], "grants")] {
        assert!(decode(body, binding).is_err(), "refuse binding {binding} in {body:?}");
    }
}

const TABLE_HEADERLESS: &str =
    include_str!("../../../sdk/python/tests/golden/rows/table_headerless.json");
const TABLE_HEADERED: &str =
    include_str!("../../../sdk/python/tests/golden/rows/table_headered.json");
const LIST_BUTTON_ROW: &str =
    include_str!("../../../sdk/python/tests/golden/rows/list_button_row.json");
const LIST_BUTTON_ROW_NO_HANDLER: &str =
    include_str!("../../../sdk/python/tests/golden/rows/list_button_row_no_handler.json");

fn decode(json: &str) -> UiTree {
    crate::host::wasm_python::decode_ui_tree(json).expect("golden tree decodes")
}

fn screen() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 320.0))
}

struct Frame {
    out: RenderResult,
    shapes: Vec<egui::epaint::ClippedShape>,
}

fn run_frame(ctx: &egui::Context, tree: &UiTree, events: Vec<egui::Event>) -> Frame {
    run_frame_with(ctx, tree, events, &ListSelections::default())
}

fn run_frame_with(
    ctx: &egui::Context,
    tree: &UiTree,
    events: Vec<egui::Event>,
    selections: &ListSelections,
) -> Frame {
    let colors =
        Colors::from_config(&crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"));
    let mut out = RenderResult::default();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen()),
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
                        selections,
                        0,
                        RenderResult {
                            node_paint: Some(Vec::new()),
                            ..RenderResult::default()
                        },
                    );
                });
        },
    );
    Frame {
        out,
        shapes: output.shapes,
    }
}

fn new_ctx() -> egui::Context {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    // Fonts bind on the next frame; lay nothing out until they are live.
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    ctx
}

/// Actions a real pointer press and release at `pos` delivers, after a
/// warm-up frame so egui hit-tests against laid-out widgets.
fn press_at(tree: &UiTree, pos: impl Fn(&Frame) -> egui::Pos2) -> Vec<String> {
    let ctx = new_ctx();
    let warm = run_frame(&ctx, tree, Vec::new());
    let _ = run_frame(&ctx, tree, Vec::new());
    let at = pos(&warm);
    let events = vec![
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        },
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        },
    ];
    run_frame(&ctx, tree, events).out.actions
}

/// Actions `plexi pane click --node <ref>` delivers for node `id`: the
/// activation the host derives from the tree (`node_ref::activation`).
fn node_click(tree: &UiTree, id: u32) -> Vec<String> {
    match crate::host::node_ref::activation(tree.root, &tree.nodes, id) {
        Ok(crate::host::node_ref::Activation::Action(action)) => vec![action],
        _ => Vec::new(),
    }
}

fn painted_text_center(frame: &Frame, label: &str) -> egui::Pos2 {
    fn find(shape: &egui::Shape, label: &str) -> Option<egui::Rect> {
        match shape {
            egui::Shape::Text(text) if text.galley.job.text == label => {
                Some(text.galley.rect.translate(text.pos.to_vec2()))
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, label)),
            _ => None,
        }
    }
    frame
        .shapes
        .iter()
        .find_map(|clipped| find(&clipped.shape, label))
        .unwrap_or_else(|| panic!("no painted text {label:?}"))
        .center()
}

fn node_rect(frame: &Frame, id: u32) -> egui::Rect {
    frame
        .out
        .node_layout
        .as_ref()
        .expect("layout recorded")
        .iter()
        .find(|fact| fact.id == id)
        .and_then(|fact| fact.rect)
        .unwrap_or_else(|| panic!("node {id} painted nothing"))
}

fn node_id_of(tree: &UiTree, pred: impl Fn(&UiNodeData) -> bool) -> u32 {
    tree.nodes
        .iter()
        .find(|node| pred(&node.data))
        .map(|node| node.id)
        .expect("node present")
}

fn table_row_id(tree: &UiTree, cell: &str) -> u32 {
    node_id_of(
        tree,
        |data| matches!(data, UiNodeData::TableRow(row) if row.cells == [cell.to_string()]),
    )
}

#[test]
fn table_press_on_painted_b_and_node_click_on_b_emit_pick_1() {
    for (name, json) in [
        ("headerless", TABLE_HEADERLESS),
        ("headered", TABLE_HEADERED),
    ] {
        let tree = decode(json);
        assert_eq!(
            press_at(&tree, |frame| painted_text_center(frame, "B")),
            vec!["pick:1".to_string()],
            "{name}: press on painted B"
        );
        assert_eq!(
            node_click(&tree, table_row_id(&tree, "B")),
            vec!["pick:1".to_string()],
            "{name}: --node on B's row"
        );
        assert_eq!(
            node_click(&tree, table_row_id(&tree, "A")),
            vec!["pick:0".to_string()],
            "{name}: --node on A's row"
        );
    }
}

#[test]
fn button_inside_list_row_emits_its_own_action_and_background_emits_the_row() {
    let tree = decode(LIST_BUTTON_ROW);
    let button = node_id_of(&tree, |data| matches!(data, UiNodeData::Button(_)));
    let row = node_id_of(&tree, |data| matches!(data, UiNodeData::ListItem(_)));
    assert_eq!(
        press_at(&tree, |frame| node_rect(frame, button).center()),
        vec!["run".to_string()],
        "press on the embedded button"
    );
    assert_eq!(
        press_at(&tree, |frame| {
            let rect = node_rect(frame, row);
            egui::pos2(rect.right() - 4.0, rect.center().y)
        }),
        vec!["pick:0".to_string()],
        "press on the row background"
    );
    assert_eq!(node_click(&tree, row), vec!["pick:0".to_string()]);
}

#[test]
fn list_row_without_handler_leaves_its_button_working_and_background_inert() {
    let tree = decode(LIST_BUTTON_ROW_NO_HANDLER);
    let button = node_id_of(&tree, |data| matches!(data, UiNodeData::Button(_)));
    let row = node_id_of(&tree, |data| matches!(data, UiNodeData::ListItem(_)));
    assert_eq!(
        press_at(&tree, |frame| node_rect(frame, button).center()),
        vec!["run".to_string()]
    );
    assert!(press_at(&tree, |frame| {
        let rect = node_rect(frame, row);
        egui::pos2(rect.right() - 4.0, rect.center().y)
    })
    .is_empty());
}

#[test]
fn a_row_outside_its_container_still_delivers_its_own_action() {
    let tree = crate::host::wasm_python::decode_ui_tree(
        r#"{"root":0,"nodes":[
            {"id":0,"key":"0","data":{"type":"column","children":[1,3]}},
            {"id":1,"key":"0/0","data":{"type":"list_item","child":2,"selected":false,"on_select":"item"}},
            {"id":2,"key":"0/0/0","data":{"type":"text","text":"orphan item"}},
            {"id":3,"key":"0/1","data":{"type":"table_row","cells":["orphan row"],"selected":false,"on_select":"row"}}
        ]}"#,
    )
    .expect("decode");
    assert_eq!(node_click(&tree, 1), vec!["item".to_string()]);
    assert_eq!(node_click(&tree, 3), vec!["row".to_string()]);
}

fn keyed_list(keys: &[&str], initial: &str) -> UiTree {
    let items: Vec<_> = keys
        .iter()
        .map(|key| serde_json::json!({"key": key, "label": key, "actions": []}))
        .collect();
    let mut data = serde_json::json!({
        "type": "select_list", "items": items, "on_selection_change": "sel"});
    if !initial.is_empty() {
        data["initial_selection"] = initial.into();
    }
    crate::host::wasm_python::decode_ui_tree(
        &serde_json::json!({"root": 0, "nodes": [{"id": 0, "key": "list", "data": data}]})
            .to_string(),
    )
    .expect("select list decodes")
}

/// Deleting the selected row moves the selection onto the row that took its
/// place, or the previous row when the last one went; the host never leaves the
/// list unselected while rows remain.
#[test]
fn removing_the_selected_row_selects_its_neighbour() {
    for (before, selected, after, expected) in [
        (&["a", "b", "c"][..], "b", &["a", "c"][..], "c"),
        (&["a", "b", "c"][..], "c", &["a", "b"][..], "b"),
        (&["a", "b"][..], "a", &["b"][..], "b"),
    ] {
        let ctx = new_ctx();
        let selections = ListSelections::default();
        run_frame_with(&ctx, &keyed_list(before, selected), Vec::new(), &selections);
        let frame = run_frame_with(&ctx, &keyed_list(after, selected), Vec::new(), &selections);
        let values: Vec<_> = frame
            .out
            .selection_changes
            .iter()
            .map(|event| event.value.as_str())
            .collect();
        assert_eq!(values, [expected], "{before:?} minus {selected}");
        let settled = run_frame_with(&ctx, &keyed_list(after, expected), Vec::new(), &selections);
        assert!(settled.out.selection_changes.is_empty());
    }
}

/// The headless render (`plexi view render`, `plugin check`) settles in a few
/// passes when a pane is too short to show the selected row, or when the
/// declared selection is no longer in the list: the selection one pass
/// stores is the one the next pass reads, as in the live host.
#[test]
fn headless_render_settles_with_the_selection_out_of_view_or_gone() {
    let keys: Vec<String> = (0..40).map(|n| format!("row{n}")).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    for (initial, size) in [
        ("row35", (320.0, 240.0)),
        ("gone", (320.0, 240.0)),
        ("row35", (800.0, 600.0)),
    ] {
        let tree = keyed_list(&keys, initial);
        let layout = render_ui_tree_layout(&tree, size.0, size.1);
        assert!(!layout.is_empty(), "{initial} at {size:?} painted nothing");
    }
}

#[test]
fn an_emptied_list_reports_no_selection() {
    let ctx = new_ctx();
    let selections = ListSelections::default();
    run_frame_with(&ctx, &keyed_list(&["a"], "a"), Vec::new(), &selections);
    let frame = run_frame_with(&ctx, &keyed_list(&[], ""), Vec::new(), &selections);
    let values: Vec<_> = frame
        .out
        .selection_changes
        .iter()
        .map(|e| e.value.as_str())
        .collect();
    assert_eq!(values, [""]);
}

/// Stint 2029, the AUTHORING rule: applying `initial_selection` delivers no
/// change. Only a declared key the host cannot show reports once: a missing
/// key as an empty value, a key inside a fold as its nearest visible ancestor.
#[test]
fn initial_selection_reports_a_change_only_when_the_host_cannot_show_it() {
    let folded = [
        ("a", None, true),
        ("a1", Some("a"), false),
        ("b", None, false),
    ];
    for (tree, expected) in [
        (keyed_list(&["a", "b"], "b"), &[][..]),
        (outline_tree(OUTLINE, Some("a1")), &[][..]),
        (keyed_list(&["a", "b"], "gone"), &[""][..]),
        (outline_tree(&folded, Some("a1")), &["a"][..]),
    ] {
        let ctx = new_ctx();
        let lists = ListSelections::default();
        let changes: Vec<_> = (0..3)
            .flat_map(|_| run_keyed_frame(&ctx, &tree, &lists, Vec::new()).out.selection_changes)
            .map(|change| change.value)
            .collect();
        assert_eq!(changes, expected);
    }
}

// Stint 1994: keyed outlines. A row is named by its key, never by where it
// was drawn, so a refresh or a fold between drawing and activation can only
// activate the row that was shown, or nothing.

/// One outline row as the Python SDK flattens it: key, parent, declared fold.
type OutlineRow<'a> = (&'a str, Option<&'a str>, bool);

/// A keyed list of outline rows, each labelled `Task <key>` with one `Open`
/// action, decoded from the wire exactly as a Python plugin's view arrives.
fn outline_tree(rows: &[OutlineRow<'_>], selected: Option<&str>) -> UiTree {
    let items: Vec<_> = rows
        .iter()
        .map(|(key, parent, folded)| {
            serde_json::json!({
                "key": key, "label": format!("Task {key}"), "detail": null,
                "actions": [{"id": "open", "label": "Open"}],
                "parent": parent, "group": null, "folded": folded,
            })
        })
        .collect();
    decode(
        &serde_json::json!({"root": 0, "nodes": [
            {"id": 0, "key": "root", "data": {"type": "column", "children": [1]}},
            {"id": 1, "key": "tasks", "data": {
                "type": "select_list", "items": items, "groups": [],
                "initial_selection": selected, "on_selection_change": "selection",
            }},
        ]})
        .to_string(),
    )
}

/// A frame of a keyed tree whose host list state lives across frames, the
/// way a pane keeps it between paints.
fn run_keyed_frame(
    ctx: &egui::Context,
    tree: &UiTree,
    lists: &ListSelections,
    events: Vec<egui::Event>,
) -> Frame {
    let colors =
        Colors::from_config(&crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"));
    let mut out = RenderResult::default();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen()),
            events,
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show_inside(ui, |ui| {
                    out = render_ui_tree_into(
                        ui, tree, &colors, None, None, None, None, None, 0, lists, 0,
                        RenderResult::default(),
                    );
                });
        },
    );
    Frame {
        out,
        shapes: output.shapes,
    }
}

/// Every painted text run whose text is exactly `text`, as screen rects.
fn painted_rects(frame: &Frame, text: &str) -> Vec<egui::Rect> {
    fn walk(shape: &egui::Shape, text: &str, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Text(run) if run.galley.job.text == text => {
                out.push(run.galley.rect.translate(run.pos.to_vec2()));
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, text, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &frame.shapes {
        walk(&clipped.shape, text, &mut out);
    }
    out
}

/// The center of a text run `text` painted on the same line as `label`.
fn beside(frame: &Frame, label: &str, text: &str) -> egui::Pos2 {
    let row = painted_rects(frame, label)
        .first()
        .copied()
        .unwrap_or_else(|| panic!("no painted row {label:?}"));
    painted_rects(frame, text)
        .into_iter()
        .find(|rect| (rect.center().y - row.center().y).abs() < row.height())
        .unwrap_or_else(|| panic!("no {text:?} painted beside {label:?}"))
        .center()
}

fn press(at: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        },
    ]
}

fn release(at: egui::Pos2) -> Vec<egui::Event> {
    vec![egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::default(),
    }]
}

fn activated_keys(frame: &Frame) -> Vec<String> {
    frame
        .out
        .targeted_actions
        .iter()
        .map(|action| action.item_key().to_owned())
        .collect()
}

const OUTLINE: &[OutlineRow<'static>] = &[
    ("a", None, false),
    ("a1", Some("a"), false),
    ("b", None, false),
    ("c", None, false),
];

/// Press on B's `Open`, swap in `refreshed`, release at the same point.
fn press_open_b_then_refresh(refreshed: &UiTree) -> Vec<String> {
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let tree = outline_tree(OUTLINE, Some("a"));
    let warm = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let _ = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let at = beside(&warm, "Task b", "Open");
    let pressed = run_keyed_frame(&ctx, &tree, &lists, press(at));
    assert!(activated_keys(&pressed).is_empty(), "a press alone activates nothing");
    activated_keys(&run_keyed_frame(&ctx, refreshed, &lists, release(at)))
}

#[test]
fn outline_press_then_unchanged_tree_activates_the_row_drawn_under_it() {
    assert_eq!(press_open_b_then_refresh(&outline_tree(OUTLINE, Some("a"))), ["b"]);
}

#[test]
fn outline_refresh_that_reorders_rows_between_press_and_release_never_activates_another_row() {
    let reordered = outline_tree(
        &[("c", None, false), ("b", None, false), ("a", None, false), ("a1", Some("a"), false)],
        Some("a"),
    );
    let keys = press_open_b_then_refresh(&reordered);
    assert!(keys.iter().all(|key| key == "b"), "activated {keys:?}");
}

#[test]
fn outline_refresh_that_folds_the_pressed_row_away_never_activates_another_row() {
    // B moves under a new parent declared folded at first appearance, so the
    // row under the pointer is now C's, and B is not drawn at all.
    let folded = outline_tree(
        &[
            ("a", None, false),
            ("a1", Some("a"), false),
            ("n", None, true),
            ("b", Some("n"), false),
            ("c", None, false),
        ],
        Some("a"),
    );
    let keys = press_open_b_then_refresh(&folded);
    assert!(keys.is_empty(), "a row folded away cannot be activated: {keys:?}");
}

#[test]
fn outline_fold_mark_click_folds_and_unfolds_without_selecting_or_activating() {
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let tree = outline_tree(OUTLINE, Some("b"));
    let warm = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let _ = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let mark = beside(&warm, "Task a", crate::ui::list::FOLD_OPEN_GLYPH);
    let mut frames = vec![run_keyed_frame(&ctx, &tree, &lists, press(mark))];
    frames.push(run_keyed_frame(&ctx, &tree, &lists, release(mark)));
    frames.push(run_keyed_frame(&ctx, &tree, &lists, Vec::new()));
    let folded = frames.last().expect("frame");
    assert!(painted_rects(folded, "Task a1").is_empty(), "the child folds away");
    assert!(!painted_rects(folded, "Task a").is_empty());
    for frame in &frames {
        assert!(activated_keys(frame).is_empty(), "a fold mark never activates");
        assert!(frame.out.selection_changes.is_empty(), "a fold mark never selects");
    }
    let mark = beside(folded, "Task a", crate::ui::list::FOLD_CLOSED_GLYPH);
    let _ = run_keyed_frame(&ctx, &tree, &lists, press(mark));
    let _ = run_keyed_frame(&ctx, &tree, &lists, release(mark));
    let unfolded = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    assert!(!painted_rects(&unfolded, "Task a1").is_empty(), "the same mark unfolds");
}

#[test]
fn outline_fold_mark_over_the_selected_child_moves_selection_to_the_parent_once() {
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let tree = outline_tree(OUTLINE, Some("a1"));
    let warm = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let _ = run_keyed_frame(&ctx, &tree, &lists, Vec::new());
    let mark = beside(&warm, "Task a", crate::ui::list::FOLD_OPEN_GLYPH);
    let mut changes = Vec::new();
    for events in [press(mark), release(mark), Vec::new(), Vec::new()] {
        let frame = run_keyed_frame(&ctx, &tree, &lists, events);
        assert!(activated_keys(&frame).is_empty());
        changes.extend(frame.out.selection_changes.into_iter().map(|change| change.value));
    }
    assert_eq!(changes, ["a"], "exactly one selection change, to the visible ancestor");
}

// Tester finding on PR 3503: the host lifts a selection a refresh folded away
// whether or not the plugin listens for selection changes. The handler is
// only notification; the lift is host state every later key reads.

/// `outline_tree` with or without a selection handler.
fn outline_tree_with(rows: &[OutlineRow<'_>], selected: Option<&str>, handler: bool) -> UiTree {
    let mut tree = outline_tree(rows, selected);
    for node in &mut tree.nodes {
        if let UiNodeData::SelectList(list) = &mut node.data {
            list.on_selection_change = handler.then(|| "selection".to_owned());
        }
    }
    tree
}

/// B is selected and drawn; a refresh moves B under N, declared folded.
fn b_selected_then_folded_away(handler: bool) -> (UiTree, UiTree) {
    let shown = outline_tree_with(OUTLINE, Some("b"), handler);
    let folded = outline_tree_with(
        &[
            ("a", None, false),
            ("a1", Some("a"), false),
            ("n", None, true),
            ("b", Some("n"), false),
            ("c", None, false),
        ],
        Some("b"),
        handler,
    );
    (shown, folded)
}

/// Enter on the focused row after the refresh, before any repaint: the
/// activated item keys, and whether N is folded afterwards.
fn enter_after_fold_refresh(handler: bool) -> (Vec<String>, Option<bool>) {
    use crate::host::wasm_view::list_input::{route_keys, ListKeyInput};
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let (shown, folded) = b_selected_then_folded_away(handler);
    let _ = run_keyed_frame(&ctx, &shown, &lists, Vec::new());
    let _ = run_keyed_frame(&ctx, &shown, &lists, Vec::new());
    let focused = crate::host::wasm_view::list_input::row_id(0, "tasks", "b");
    let mut input = crate::app::input_router::PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    let keys = route_keys(&folded, &lists, focused, 0, 0, &mut input, &ctx)
        .expect("the list owns focus")
        .into_iter()
        .filter_map(|input| match input {
            ListKeyInput::Action(action) => Some(action.item_key().to_owned()),
            _ => None,
        })
        .collect();
    let UiNodeData::SelectList(list) = &folded.nodes[1].data else {
        panic!("node 1 is the list");
    };
    let n = list.items.iter().position(|item| item.key == "n");
    (keys, n.and_then(|n| lists.outline("tasks", list).folded(n)))
}

#[test]
fn enter_after_a_refresh_folds_the_selection_away_unfolds_the_lifted_parent_without_a_selection_handler() {
    let with_handler = enter_after_fold_refresh(true);
    let without_handler = enter_after_fold_refresh(false);
    // The selection lands on the visible ancestor N, a parent, so Enter
    // unfolds it (stint 2033) and never activates the hidden B.
    assert_eq!(with_handler, (Vec::new(), Some(false)), "Enter unfolds the lifted parent");
    assert_eq!(
        without_handler, with_handler,
        "a list with no selection handler acts on the same lifted row, never the hidden one"
    );
}

#[test]
fn pointer_release_after_a_refresh_folds_the_pressed_row_away_activates_nothing_without_a_selection_handler() {
    let ctx = new_ctx();
    let lists = ListSelections::default();
    let (shown, folded) = b_selected_then_folded_away(false);
    let warm = run_keyed_frame(&ctx, &shown, &lists, Vec::new());
    let _ = run_keyed_frame(&ctx, &shown, &lists, Vec::new());
    let at = beside(&warm, "Task b", "Open");
    assert!(activated_keys(&run_keyed_frame(&ctx, &shown, &lists, press(at))).is_empty());
    let released = run_keyed_frame(&ctx, &folded, &lists, release(at));
    let keys = activated_keys(&released);
    assert!(keys.is_empty(), "a row folded away cannot be activated: {keys:?}");
    let UiNodeData::SelectList(list) = &folded.nodes[1].data else {
        panic!("node 1 is the list");
    };
    assert_eq!(
        lists.selected_key("tasks", list).as_deref(),
        Some("n"),
        "the host lifted the selection with no handler to tell"
    );
}
