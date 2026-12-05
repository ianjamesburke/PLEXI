use plexi_wasm_sdk::{
    effects, ui, Alignment, Effect, InputEvent, Justify, SubscribeEventStreamsEffect, ToolDecl,
    UiNodeData, View,
};

#[test]
fn ui_builder_covers_every_node_variant() {
    let mut tree = ui::Tree::new();
    let empty = tree.empty("empty");
    let text = tree.text("text", "Hello");
    let button = tree.button("button", "Run", "run");
    let input = tree.text_input("input", "", "Name", "change", "submit");
    let row = tree.row("row", [text, button]);
    let column = tree.column("column", [input, row]);
    let progress = tree.progress_bar("progress", 2.0, 10.0);
    let badge = tree.badge("badge", "Ready");
    let item_text = tree.text("item-text", "Item");
    let item = tree.list_item("item", item_text, true, Some("select:0"));
    let list = tree.list_view("list", [item]);
    let table_row = tree.table_row("table-row", ["a", "b"], false, Some("pick:0"));
    let table = tree.table("table", ["A", "B"], [table_row]);
    let scroll = tree.scroll("scroll", list, false);
    let padding = tree.padding("padding", scroll, 4.0);
    let canvas = tree.canvas("canvas", 320.0, 200.0, []);
    let divider = tree.divider("divider");
    let space = tree.space("space", 8.0);
    let surface = tree.surface("surface", 640, 480, None);
    let root = tree.column(
        "root",
        [
            empty, column, progress, badge, padding, canvas, divider, space, surface, table,
        ],
    );
    let tree = tree.finish(root);

    assert_eq!(tree.nodes.len(), 20);
    assert!(tree
        .nodes
        .iter()
        .any(|node| matches!(node.data, UiNodeData::Surface(_))));
}

/// `align` is the cross axis on both containers. The builders pick the
/// defaults the Python SDK and the host bridge use: a row centers its children
/// vertically, a column starts them at the left.
#[test]
fn row_builder_centers_and_column_builder_starts() {
    let mut tree = ui::Tree::new();
    let text = tree.text("text", "Hello");
    let row = tree.row("row", [text]);
    let column = tree.column("column", [row]);
    let tree = tree.finish(column);
    let align_of = |id: u32| {
        tree.nodes
            .iter()
            .find(|node| node.id == id)
            .and_then(|node| match &node.data {
                UiNodeData::Row(r) => Some(r.align),
                UiNodeData::Column(c) => Some(c.align),
                _ => None,
            })
    };
    assert!(matches!(align_of(row), Some(Alignment::Center)));
    assert!(matches!(align_of(column), Some(Alignment::Start)));
    // `justify` is the main axis; both builders place children from the start.
    for id in [row, column] {
        let justify = tree
            .nodes
            .iter()
            .find(|node| node.id == id)
            .and_then(|node| match &node.data {
                UiNodeData::Row(r) => Some(r.justify),
                UiNodeData::Column(c) => Some(c.justify),
                _ => None,
            });
        assert!(matches!(justify, Some(Justify::Start)), "node {id}");
    }
}

#[test]
fn effect_helpers_cover_host_effects() {
    let values = vec![
        effects::file_read("notes.txt"),
        effects::file_write("notes.txt", b"hello"),
        effects::http_fetch("https://example.com"),
        effects::set_timer(1, 100, true),
        effects::cancel_timer(1),
        effects::get_system_stats(),
        effects::set_title("Counter"),
        effects::set_status("Ready"),
        effects::close_self(),
        effects::request_capability("clipboard.write"),
        effects::clipboard_read(),
        effects::clipboard_write("hello"),
        effects::notify("Done", "Counter updated"),
        effects::spawn("files"),
        effects::subscribe_event_streams(SubscribeEventStreamsEffect {
            request_id: "subscribe-1".into(),
            plugin_id: "notes".into(),
            event_names: vec!["note.saved".into()],
            payload_mode: "full".into(),
            trigger_mode: "conversation".into(),
            resource_id: None,
        }),
        effects::unsubscribe_event_streams("unsubscribe-1", "sub-1"),
        effects::declare_tools(vec![ToolDecl {
            name: "notes.search".into(),
            description: "Search notes".into(),
            input_schema_json: r#"{"type":"object"}"#.into(),
            output_schema_json: r#"{"type":"object"}"#.into(),
            timeout_ms: Some(2_000),
            read_only: true,
        }]),
        effects::tool_result("call-1", Some(r#"{"count":1}"#.into()), None),
    ];

    assert_eq!(values.len(), 18);
    assert!(matches!(values[6], Effect::SetTitle(_)));
    assert!(matches!(values[14], Effect::SubscribeEventStreams(_)));
    assert!(matches!(values[16], Effect::DeclareTools(_)));
}

#[derive(Default)]
struct Example;

impl View for Example {
    fn update(&mut self, _event: InputEvent) -> Vec<Effect> {
        Vec::new()
    }

    fn view(&self) -> plexi_wasm_sdk::UiTree {
        let mut tree = ui::Tree::new();
        let root = tree.text("root", "example");
        tree.finish(root)
    }
}

#[test]
fn ergonomic_app_trait_has_default_init() {
    let mut app = Example;
    let context = plexi_wasm_sdk::InitContext::new(
        plexi_wasm_sdk::StateSnapshot { entries: vec![] },
        (80.0, 24.0),
        vec![],
    );
    assert!(app.init(context).is_empty());
    assert_eq!(Alignment::Start, Alignment::Start);
}

/// Stint 1358: a guest sets a row's or column's main-axis `justify`; any
/// other node is refused by id.
#[test]
fn set_justify_places_rows_and_columns_and_refuses_other_nodes() {
    let mut tree = ui::Tree::new();
    let text = tree.text("text", "Hello");
    let row = tree.row("row", [text]);
    let column = tree.column("column", [row]);
    tree.set_justify(row, Justify::SpaceBetween)
        .expect("a row takes justify");
    tree.set_justify(column, Justify::Center)
        .expect("a column takes justify");
    let err = tree
        .set_justify(text, Justify::End)
        .expect_err("a text has no justify");
    assert_eq!(err, ui::NotAContainer { id: text });
    assert!(err.to_string().contains("not a row or column"));
    let tree = tree.finish(column);
    let justify_of = |id: u32| {
        tree.nodes
            .iter()
            .find(|node| node.id == id)
            .and_then(|node| match &node.data {
                UiNodeData::Row(r) => Some(r.justify),
                UiNodeData::Column(c) => Some(c.justify),
                _ => None,
            })
    };
    assert!(matches!(justify_of(row), Some(Justify::SpaceBetween)));
    assert!(matches!(justify_of(column), Some(Justify::Center)));
}

/// A chip is a secondary button that carries the host's selected state.
#[test]
fn button_chip_carries_selected_and_stays_secondary() {
    let mut tree = ui::Tree::new();
    let on = tree.button_chip("on", "Running", "chip:running", true);
    let off = tree.button_chip("off", "Ready", "chip:ready", false);
    let row = tree.row("row", [on, off]);
    let tree = tree.finish(row);
    let chip = |id: u32| match &tree.nodes.iter().find(|n| n.id == id).unwrap().data {
        UiNodeData::Button(b) => (b.selected, b.style),
        other => panic!("expected a button, got {other:?}"),
    };
    assert_eq!(chip(on), (true, plexi_wasm_sdk::ButtonStyle::Secondary));
    assert_eq!(chip(off), (false, plexi_wasm_sdk::ButtonStyle::Secondary));
}

/// A keyed row carries its status tone and ordered badges to the host.
#[test]
fn list_item_carries_status_and_ordered_badges() {
    use plexi_wasm_sdk::{BadgeColor, ListBadge, ListItem, SelectList};
    let mut tree = ui::Tree::new();
    let list = tree
        .select_list("tasks", SelectList {
            items: vec![ListItem {
                key: "1994".into(),
                label: "Keyed lists nest".into(),
                detail: None,
                actions: Vec::new(),
                status: Some(BadgeColor::Accent),
                badges: vec![
                    ListBadge { text: "2h 10m".into(), color: BadgeColor::Neutral },
                    ListBadge { text: "p2".into(), color: BadgeColor::Warning },
                ],
                parent: None,
                group: None,
                folded: false,
            }],
            groups: Vec::new(),
            initial_selection: None,
            on_selection_change: None,
            shortcuts: Vec::new(),
        })
        .unwrap();
    let tree = tree.finish(list);
    match &tree.nodes[0].data {
        UiNodeData::SelectList(list) => {
            assert_eq!(list.items[0].status, Some(BadgeColor::Accent));
            let texts: Vec<_> = list.items[0].badges.iter().map(|b| b.text.as_str()).collect();
            assert_eq!(texts, ["2h 10m", "p2"]);
        }
        other => panic!("expected select list, got {other:?}"),
    }
}

/// A markdown node carries its source text unchanged for the host to draw.
#[test]
fn markdown_carries_its_source_text() {
    let mut tree = ui::Tree::new();
    let body = tree.markdown("body", "## Scope\n- `ui.py` gains `Markdown`");
    let tree = tree.finish(body);
    match &tree.nodes[0].data {
        UiNodeData::Markdown(md) => assert_eq!(md.text, "## Scope\n- `ui.py` gains `Markdown`"),
        other => panic!("expected markdown, got {other:?}"),
    }
}
