"""Tests for B2 UiNode component classes: Tabs, Grid, Toggle, ProgressBar."""

import pytest

from plexi_sdk.ui import (
    Accordion,
    ActionBar,
    Avatar,
    Banner,
    Box,
    Breadcrumb,
    Button,
    Card,
    Checkbox,
    CodeBlock,
    Column,
    DateTimePicker,
    EmptyState,
    Grid,
    Icon,
    KeyValue,
    Modal,
    Pagination,
    Progress,
    ProgressBar,
    Radio,
    Section,
    Select,
    Skeleton,
    Slider,
    Switch,
    TabBar,
    Table,
    Tabs,
    Text,
    TextEdit,
    Toggle,
    Tooltip,
)


# ── helpers ────────────────────────────────────────────────────────────────


class _TextNode:
    """Minimal stub component with to_node()."""
    def __init__(self, text: str) -> None:
        self.text = text

    def to_node(self) -> dict:
        return {"type": "text", "text": self.text}


# ── Tabs ───────────────────────────────────────────────────────────────────


def test_tabs_to_node_returns_column() -> None:
    a = _TextNode("Panel A")
    b = _TextNode("Panel B")
    tabs = Tabs([("Tab 1", a), ("Tab 2", b)], active=0)
    node = tabs.to_node()
    assert isinstance(node, dict)
    assert node["type"] == "column"
    # Must have at least the tab bar and the active content
    assert len(node["children"]) == 2
    tab_bar = node["children"][0]
    assert tab_bar["type"] == "row"
    assert len(tab_bar["children"]) == 2


def test_tabs_active_tab_content_is_correct() -> None:
    a = _TextNode("Panel A")
    b = _TextNode("Panel B")
    tabs = Tabs([("Tab 1", a), ("Tab 2", b)], active=1)
    node = tabs.to_node()
    active_content = node["children"][1]
    assert active_content["text"] == "Panel B"


def test_tabs_empty_produces_column() -> None:
    node = Tabs([]).to_node()
    assert node["type"] == "column"
    # Only the tab bar; no content child
    assert node["children"][0]["type"] == "row"


def test_tabs_active_button_is_primary_style() -> None:
    a = _TextNode("A")
    b = _TextNode("B")
    tabs = Tabs([("First", a), ("Second", b)], active=0)
    node = tabs.to_node()
    tab_buttons = node["children"][0]["children"]
    assert tab_buttons[0]["type"] == "button"
    assert tab_buttons[0]["style"] == "primary"
    assert tab_buttons[1]["style"] == "secondary"


# ── Grid ───────────────────────────────────────────────────────────────────


def test_grid_2col_has_correct_rows() -> None:
    items = [_TextNode(str(i)) for i in range(4)]
    node = Grid(2, items).to_node()
    assert node["type"] == "column"
    # 4 items / 2 columns = 2 rows
    assert len(node["children"]) == 2
    # Each row is a row node with 2 children
    for row in node["children"]:
        assert row["type"] == "row"
        assert len(row["children"]) == 2


def test_grid_3col_odd_items() -> None:
    items = [_TextNode(str(i)) for i in range(5)]
    node = Grid(3, items).to_node()
    rows = node["children"]
    # 5 items / 3 columns = 2 rows; an empty cell keeps the columns lined up.
    assert [len(row["children"]) for row in rows] == [3, 3]
    assert rows[1]["children"][2]["child"] == {"type": "Empty"}
    assert all(cell["grow"] for row in rows for cell in row["children"])


def test_grid_gap_propagates() -> None:
    items = [_TextNode("x"), _TextNode("y")]
    node = Grid(2, items, gap=16.0).to_node()
    assert node["gap"] == 16.0
    assert node["children"][0]["gap"] == 16.0


def test_grid_with_a_child_that_renders_nothing_renders_nothing_like_column() -> None:
    from plexi_sdk.ui import Component

    assert Column([Component()]).to_node() is None
    assert Grid(2, [Component()]).to_node() is None


def test_grid_single_column() -> None:
    items = [_TextNode("a"), _TextNode("b"), _TextNode("c")]
    node = Grid(1, items).to_node()
    assert len(node["children"]) == 3


# ── Toggle ─────────────────────────────────────────────────────────────────


@pytest.mark.parametrize("on", [True, False])
@pytest.mark.parametrize(("widget", "fallback"), [(Toggle, "Switch"), (Checkbox, "Checkbox")])
def test_toggle_and_checkbox_are_one_pressable_box_that_states_its_value(widget, fallback, on) -> None:
    node = widget("dark_mode", **{"checked" if widget is Checkbox else "value": on}).to_node()
    assert (node["type"], node["on_press"], node["selected"]) == ("box", "dark_mode", on)
    assert node["label"] == fallback
    labelled = widget("dark_mode", label="Dark mode", disabled=True).to_node()
    assert (labelled["label"], labelled["disabled"]) == ("Dark mode", True)
    assert labelled["child"]["children"][1]["text"] == "Dark mode"


def test_radio_options_press_by_index_and_only_one_is_selected() -> None:
    options = Radio("size", ["S", "M", "L"], selected=1).to_node()["children"]
    assert [o["on_press"] for o in options] == ["size:0", "size:1", "size:2"]
    assert [o["selected"] for o in options] == [False, True, False]


# ── Box ────────────────────────────────────────────────────────────────────


@pytest.mark.parametrize("paint", ["accent", "accent/12", "bg_darkest/100", "#a1b2c3", "#a1b2c380"])
def test_box_accepts_roles_opacity_and_hex(paint: str) -> None:
    assert Box(fill=paint).to_node()["fill"] == paint


@pytest.mark.parametrize("paint", ["blue", "accent/101", "accent/", "#fff", "accent/-1", "accent\n"])
def test_box_refuses_paints_the_host_would_refuse(paint: str) -> None:
    for field in ("fill", "hover", "stroke"):
        with pytest.raises(ValueError, match=f"Box.{field}"):
            Box(**{field: paint})


def test_pressable_box_needs_a_label() -> None:
    with pytest.raises(ValueError, match="label"):
        Box(Text("tile"), on_press="open")


def test_ring_clamps_and_sparkline_survives_flat_or_missing_data() -> None:
    from plexi_sdk.ui import Ring, Sparkline

    full, over = (Ring(v, label="x").to_node() for v in (1.0, 5.0))
    assert full == over
    assert len(Ring(0, label="0").to_node()["child"]["commands"]) == 2  # track and label
    assert Ring(1, 0).to_node()["label"] == "0%"
    for values in ([], [4]):
        assert Sparkline(values).to_node()["child"]["commands"] == []
    assert Sparkline([4, 4]).to_node()["child"]["commands"][1]["type"] == "polyline"


# Clickable was removed entirely (stint: SDK widget-class audit) -- it
# composed onto a WIT "interactive" node type that decode_node_data
# (src/host/wasm_python.rs) has never had a decode arm for, so any live app
# using it crashed on render. See sdk/python/tests/test_ui_tree_widget_contract.py.


# ── ProgressBar ────────────────────────────────────────────────────────────


def test_progress_bar_to_node() -> None:
    node = ProgressBar(0.5, 1.0).to_node()
    assert node == {"type": "progress-bar", "value": 0.5, "max": 1.0}


def test_progress_bar_default_max() -> None:
    node = ProgressBar(0.5).to_node()
    assert node["max"] == 1.0


def test_progress_bar_zero_max_falls_back_to_one() -> None:
    node = ProgressBar(0.5, max_value=0.0).to_node()
    assert node["max"] == 1.0


def test_progress_bar_passes_raw_value_through() -> None:
    # The host clamps for rendering; the SDK just forwards value/max.
    node = ProgressBar(2.0, 1.0).to_node()
    assert node["value"] == 2.0


# ── TextEdit ───────────────────────────────────────────────────────────────


def test_textedit_is_component() -> None:
    from plexi_sdk.ui import Component
    te = TextEdit("x")
    assert isinstance(te, Component)


def test_textedit_to_node_fields() -> None:
    te = TextEdit("notes", placeholder="Write here", value="hello")
    assert te.to_node() == {
        "type": "TextInput",
        "value": "hello",
        "placeholder": "Write here",
        "on_change": "notes",
        "on_submit": "notes",
        "password": False,
        "autofocus": False,
        "multiline": False,
        "on_cancel": None,
    }


def test_textedit_nested_in_column_is_native() -> None:
    te = TextEdit("body", placeholder="Type...")
    col = Column([te])
    node = col.to_node()
    assert node is not None
    child_node = node["children"][0]
    assert child_node["type"] == "TextInput"
    assert child_node["on_change"] == "body"


def test_textedit_accepts_node_id_keyword() -> None:
    te = TextEdit(node_id="x", value="val")
    assert te.id == "x"
    assert te.to_node()["on_change"] == "x"


# ── ActionBar ─────────────────────────────────────────────────────────────


def test_action_bar_preserves_keyed_button_identity():
    from plexi_sdk._adapter import _encode_uitree
    from plexi_sdk.ui import Keyed, Text

    tree = _encode_uitree(ActionBar([Keyed(Button("Back", "back"), key="back")]))
    button = next(node for node in tree["nodes"] if node["data"].get("label") == "Back")
    assert button["key"] == "0/@back"
    assert button["data"]["on_click"] == "back"
    with pytest.raises(TypeError, match="must be a Button"):
        ActionBar([Keyed(Text("not a button"), key="text")])


def test_action_bar_to_node_composes_row_of_buttons() -> None:
    bar = ActionBar(
        [
            Button("Save", "save", style="primary"),
            Button("Cancel", "cancel", style="ghost"),
        ]
    )

    node = bar.to_node()

    assert node["type"] == "row"
    assert node["children"] == [
        {
            "type": "button",
            "label": "Save",
            "on_click": "save",
            "style": "primary",
            "disabled": False,
            "selected": False,
        },
        {
            "type": "button",
            "label": "Cancel",
            "on_click": "cancel",
            "style": "ghost",
            "disabled": False,
            "selected": False,
        },
    ]


def test_button_selected_is_carried_and_keeps_its_style() -> None:
    node = Button("Running", "chip:running", style="secondary", selected=True).to_node()

    assert node["selected"] is True
    assert node["style"] == "secondary"
    assert Button("Ready", "chip:ready").to_node()["selected"] is False


def test_action_bar_rejects_non_button_actions() -> None:
    with pytest.raises(TypeError, match="ActionBar actions\\[0\\] must be a Button"):
        ActionBar([TextEdit("not-a-button")])  # type: ignore[list-item]


def test_text_emits_color_truncate_and_align_and_validates_color() -> None:
    from plexi_sdk import theme
    from plexi_sdk.ui import Heading, Label, TEXT_COLORS

    for role in TEXT_COLORS:
        node = Text("status", color=role, truncate=True, align="center").to_node()
        assert node["color"] == role
        assert node["truncate"] is True
        assert node["align"] == "center"

    hex_node = Text("hex", color=theme.red, align="right").to_node()
    assert hex_node["color"] == theme.red
    assert hex_node["align"] == "right"

    hint_label = Label("subtle", tone="hint").to_node()
    assert hint_label["color"] == "muted"

    with pytest.raises(ValueError, match="Text color"):
        Text("bad", color="blue")
    with pytest.raises(ValueError, match="Label color"):
        Label("bad", color="blue")
    with pytest.raises(ValueError, match="Heading color"):
        Heading("bad", color="blue")


def test_card_and_section_and_datatable_and_select_list_wire_encoding() -> None:
    from plexi_sdk._adapter import _encode_uitree
    from plexi_sdk.events import KeyEvent
    from plexi_sdk.ui import DataTable, Label, SelectList, move_cursor

    card_tree = _encode_uitree(Card([Text("inside card")], padding=16.0))
    root_card = card_tree["nodes"][card_tree["root"]]["data"]
    assert root_card["type"] == "card"
    assert root_card["padding"] == 16.0

    sec_with_children = Section("Group", [Text("one"), Text("two")]).to_node()
    assert sec_with_children is not None
    assert len(sec_with_children["children"]) == 4

    sec_varargs = Section("Group", Text("one"), Text("two")).to_node()
    assert sec_varargs is not None
    assert len(sec_varargs["children"]) == 4

    dt = DataTable(
        columns=["ID", "Name"],
        rows=[["1", "Alpha"], ["2", "Beta"]],
        selected=1,
        on_select="pick_row",
    )
    dt_tree = _encode_uitree(dt)
    dt_root = dt_tree["nodes"][dt_tree["root"]]["data"]
    assert dt_root == {"type": "table", "columns": ["ID", "Name"], "rows": [1, 2]}
    dt_rows = [dt_tree["nodes"][i]["data"] for i in dt_root["rows"]]
    assert [r["cells"] for r in dt_rows] == [["1", "Alpha"], ["2", "Beta"]]
    assert [r["selected"] for r in dt_rows] == [False, True]
    assert [r["on_select"] for r in dt_rows] == ["pick_row:0", "pick_row:1"]

    sl = SelectList(["Alpha", Label("Beta"), {"name": "Gamma"}], selected=2, on_select="pick_item")
    sl_tree = _encode_uitree(sl)
    sl_root = sl_tree["nodes"][sl_tree["root"]]["data"]
    assert sl_root["type"] == "list_view"
    sl_rows = [sl_tree["nodes"][i]["data"] for i in sl_root["items"]]
    assert [r["selected"] for r in sl_rows] == [False, False, True]
    assert [r["on_select"] for r in sl_rows] == ["pick_item:0", "pick_item:1", "pick_item:2"]

    assert move_cursor(KeyEvent("j"), 3, 0) == 1
    assert move_cursor(KeyEvent("down"), 3, 2) == 2
    assert move_cursor(KeyEvent("k"), 3, 2) == 1
    assert move_cursor(KeyEvent("G"), 3, 0) == 2
    assert move_cursor(KeyEvent("g"), 3, 2) == 0
    assert SelectList.move_cursor("up", 3, 1) == 0
    assert SelectList.move_cursor("x", 3, 1) is None


def test_http_fetch_params_and_http_response_helpers_and_state_helpers() -> None:
    import json
    import plexi_sdk as sdk
    from plexi_sdk import _v3_state, state
    from plexi_sdk._adapter import _decode_event, _encode_effect
    from plexi_sdk.effects import HttpFetch, PersistState, SetState
    from plexi_sdk.events import HttpResponse

    fetch = HttpFetch("https://api.example.test/search", params={"q": "plexi", "limit": 5}, tag="search")
    assert fetch.resolved_url() == "https://api.example.test/search?q=plexi&limit=5"
    encoded = _encode_effect(fetch)
    assert encoded["url"] == "https://api.example.test/search?q=plexi&limit=5"
    assert encoded["tag"] == "search"

    resp: HttpResponse = _decode_event({
        "type": "HttpResponse",
        "status": 201,
        "headers": [["content-type", "application/json"]],
        "body": list(b'{"ok": true}'),
        "error": None,
        "request_id": 7,
        "tag": "search",
        "truncated": False,
    })
    assert resp.status == 201
    assert resp.headers == [("content-type", "application/json")]
    assert resp.text() == '{"ok": true}'
    assert resp.json() == {"ok": True}
    assert resp.request_id == 7
    assert resp.tag == "search"

    _v3_state._state = sdk.StateSnapshot({"a": 10}, {"a": json.dumps(10).encode()})
    _v3_state._in_view = False
    loaded = state.load({"a": 1, "b": [1, 2]})
    assert loaded == {"a": 10, "b": [1, 2]}
    assert state.patch(a=20) == SetState({"a": 20})
    assert state.patch({"b": [3]}, persist=True) == PersistState({"b": [3]})


def test_select_list_mutes_secondary_and_trailing_and_empty_state_uses_card_chrome() -> None:
    from plexi_sdk._adapter import _encode_uitree
    from plexi_sdk.ui import EmptyState, SelectList

    tree = _encode_uitree(
        SelectList(
            [
                {
                    "name": "Ship V1",
                    "description": "High priority",
                    "leading": "[ ]",
                    "trailing": "#1",
                }
            ],
            selected=0,
        )
    )
    text_nodes = {
        n["data"]["text"]: n["data"]
        for n in tree["nodes"]
        if n["data"].get("type") == "text"
    }
    assert text_nodes["Ship V1"].get("bold") is True
    assert text_nodes["High priority"]["color"] == "muted"
    assert text_nodes["High priority"]["size"] == 12.0
    assert text_nodes["#1"]["color"] == "muted"
    assert text_nodes["#1"]["size"] == 12.0

    empty = EmptyState("Search Wikipedia", description="Type a query above and press Enter.")
    empty_dict = empty.to_dict()
    assert empty_dict["type"] == "card"
    assert empty_dict["padding"] == 24.0
    encoded_empty = _encode_uitree(empty)
    root_node = encoded_empty["nodes"][encoded_empty["root"]]["data"]
    assert root_node["type"] == "card"
    assert root_node["padding"] == 24.0
    desc_nodes = [
        n["data"]
        for n in encoded_empty["nodes"]
        if n["data"].get("type") == "text"
        and n["data"].get("text") == "Type a query above and press Enter."
    ]
    assert len(desc_nodes) == 1
    assert desc_nodes[0]["color"] == "muted"
    assert desc_nodes[0]["align"] == "center"




def test_list_item_carries_status_and_badges_to_the_wire():
    from plexi_sdk.ui import ListBadge, ListItem, SelectList

    row = ListItem("1994", "Keyed lists nest", status="accent",
                   badges=[ListBadge("2h 10m"), ListBadge("p2", "warning")])
    node = SelectList([row, ListItem("2001", "Plain")], key="tasks").to_node()
    assert node["items"][0]["status"] == "accent"
    assert node["items"][0]["badges"] == [
        {"text": "2h 10m", "color": "neutral"}, {"text": "p2", "color": "warning"},
    ]
    assert node["items"][1]["status"] is None and not node["items"][1]["badges"]


def test_list_item_refuses_unknown_tone_and_blank_badge_text():
    import pytest
    from plexi_sdk.ui import ListBadge, ListItem, SelectList

    for row in (
        ListItem("a", "A", status="purple"),
        ListItem("a", "A", badges=[ListBadge("p2", "purple")]),
        ListItem("a", "A", badges=[ListBadge(" ")]),
        ListItem("a", "A", badges=["p2"]),
    ):
        with pytest.raises(Exception):
            SelectList([row], key="tasks")


def test_nested_items_and_groups_travel_flat_with_parent_and_group_keys():
    from plexi_sdk.ui import ListGroup, ListItem, SelectList

    node = SelectList(groups=[
        ListGroup("run", "Running", items=[
            ListItem("a", "A", children=[ListItem("a1", "A1", children=[ListItem("a1x", "A1x")])]),
            ListItem("b", "B", folded=True, children=[ListItem("b1", "B1")]),
        ]),
        ListGroup("backlog", "Backlog", folded=True, items=[ListItem("e", "E")]),
    ], key="tasks").to_node()
    assert [(i["key"], i["parent"], i["group"], i["folded"]) for i in node["items"]] == [
        ("a", None, "run", False), ("a1", "a", "run", False), ("a1x", "a1", "run", False),
        ("b", None, "run", True), ("b1", "b", "run", False), ("e", None, "backlog", False),
    ]
    assert all("children" not in item for item in node["items"])
    assert node["groups"] == [
        {"key": "run", "label": "Running", "folded": False},
        {"key": "backlog", "label": "Backlog", "folded": True},
    ]
    flat = SelectList([ListItem("a", "A")], key="tasks").to_node()
    assert flat["groups"] == [] and flat["items"][0]["parent"] is None


def test_outline_refuses_a_duplicate_key_at_any_depth_naming_it():
    import pytest
    from plexi_sdk.ui import ListGroup, ListItem, SelectList

    with pytest.raises(Exception, match="'a1x'"):
        SelectList([ListItem("a", "A", children=[ListItem("a1x", "A1x")]),
                    ListItem("c", "C", children=[ListItem("a1x", "Copy")])], key="tasks")
    with pytest.raises(Exception, match="'g'"):
        SelectList(groups=[ListGroup("g", "One"), ListGroup("g", "Two")], key="tasks")
    with pytest.raises(Exception):
        SelectList([ListItem("a", "A")], groups=[ListGroup("g", "One")], key="tasks")


def test_markdown_emits_its_source_text_unchanged():
    from plexi_sdk.ui import Markdown

    body = "## Scope\n- `ui.py` gains `Markdown`\n- [ ] Native fixture"
    assert Markdown(body).to_node() == {"type": "markdown", "text": body}


def test_view_root_detail_travels_beside_body_and_is_optional():
    from plexi_sdk._adapter import _encode_uitree as encode_ui_tree
    from plexi_sdk._v3_delta import child_refs
    from plexi_sdk.ui import Text, ViewRoot

    plain = ViewRoot([Text("body")], key="board").to_node()
    assert plain["detail"] == []
    with pytest.raises(TypeError, match="ViewRoot detail"):
        ViewRoot([Text("body")], detail=[object()], key="board")

    tree = encode_ui_tree(ViewRoot([Text("list")], detail=[Text("task"), Text("more")], key="board"))
    root = next(node for node in tree["nodes"] if node["id"] == tree["root"])["data"]
    texts = {node["id"]: node["data"]["text"] for node in tree["nodes"] if node["data"].get("type") == "text"}
    assert [texts[i] for i in root["body"]] == ["list"]
    assert [texts[i] for i in root["detail"]] == ["task", "more"]
    assert child_refs(root) == [*root["body"], *root["detail"]]


def test_text_input_on_cancel_travels_and_defaults_to_none():
    from plexi_sdk.ui import TextInput

    assert TextInput("q", autofocus=True, on_cancel="leave").to_node()["on_cancel"] == "leave"
    assert TextInput("q").to_node()["on_cancel"] is None


def test_view_root_on_find_travels_and_is_optional():
    from plexi_sdk.ui import Text, ViewRoot

    assert ViewRoot([Text("body")], key="board").to_node()["on_find"] is None
    assert ViewRoot([Text("body")], key="board", on_find="find").to_node()["on_find"] == "find"
    with pytest.raises(ValueError, match="on_find"):
        ViewRoot([Text("body")], key="board", on_find=" ")
