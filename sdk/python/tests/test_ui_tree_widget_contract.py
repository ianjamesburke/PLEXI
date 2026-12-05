"""Validate the SDK arena for the same widgets exercised by the host wire contract."""
from __future__ import annotations

import pytest

from plexi_sdk import ui
from plexi_sdk._adapter import _encode_uitree
from plexi_sdk._v3_delta import validate_tree

from _ui_widget_samples import widget_samples


def test_select_list_refuses_duplicate_item_keys_at_construction():
    from plexi_sdk.ui import ListItem, SelectList

    with pytest.raises(ValueError, match="duplicate item key 'grant:1'"):
        SelectList([ListItem("grant:1", "Allow"), ListItem("grant:1", "Deny")], key="grants")


def test_widget_constructor_arguments_affect_the_wire() -> None:
    widget_samples(check_parameters=True)


_SAMPLES = widget_samples()


@pytest.mark.parametrize("name", _SAMPLES)
def test_widget_produces_valid_arena(name: str) -> None:
    try:
        validate_tree(_encode_uitree(_SAMPLES[name]))
    except Exception as exc:
        pytest.fail(f"{name} could not produce a valid UI arena: {exc}")


def test_select_list_leading_trailing_reach_the_wire() -> None:
    """Regression for the leading/trailing drop: _adapter.py's select_list
    branch must actually emit the leading/trailing text, not just accept it
    without erroring."""
    tree = _encode_uitree(
        ui.SelectList([{"name": "Item", "leading": "*", "trailing": "chevron"}])
    )
    texts = {
        node["data"].get("text")
        for node in tree["nodes"]
        if node["data"].get("type") == "text"
    }
    assert "*" in texts
    assert "chevron" in texts


def test_divider_wire_shape() -> None:
    assert ui.Divider().to_node() == {"type": "divider"}


@pytest.mark.parametrize(
    ("widget", "args", "field", "value"),
    [
        (ui.Text, ("Text",), "italic", True),
        (ui.Text, ("Text",), "monospace", True),
        (ui.Canvas, (), "on_click", "pick"),
        (ui.Divider, (), "color", "#ff0000"),
        (ui.Column, (), "padding", 8),
        (ui.Card, (), "bg_color", "#ffffff"),
        (ui.Card, (), "border_color", "#ffffff"),
        (ui.Card, (), "radius", 8),
        (ui.SurfaceHeader, ("Title",), "accent", "success"),
        (ui.DateTimePicker, ("date-id",), "disabled", True),
        (ui.Avatar, ("Name",), "size", 16),
        (ui.Skeleton, (), "height", 16),
        (ui.SelectList, (["Item"],), "scroll_height", 20),
        (ui.Slider, ("slider-id",), "step", 0.25),
    ],
)
def test_unsupported_widget_options_raise(widget, args, field, value) -> None:
    with pytest.raises(TypeError):
        widget(*args, **{field: value})


@pytest.mark.parametrize(
    ("widget", "args"),
    [
        (ui.Text, ("Text", 13, "", False, True)),
        (ui.Slider, ("slider-id", 0.5, 0.0, 1.0, 0.25)),
    ],
)
def test_removed_positional_options_do_not_rebind(widget, args) -> None:
    with pytest.raises(TypeError):
        widget(*args)


def test_select_list_preserves_component_key() -> None:
    tree = _encode_uitree(ui.SelectList([ui.Canvas(key="plot")]))
    canvas, = (node for node in tree["nodes"] if node["data"]["type"] == "canvas")
    assert canvas["key"] == "0/0/@plot"


def test_pending_renders_placeholder_or_child_by_active() -> None:
    child = ui.Label("content")
    placeholder = ui.Skeleton(rows=3)
    assert ui.Pending(active=True, child=child, placeholder=placeholder).to_node() == (
        placeholder.to_node()
    )
    assert ui.Pending(active=False, child=child, placeholder=placeholder).to_node() == (
        child.to_node()
    )
