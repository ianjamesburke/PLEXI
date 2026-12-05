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


def test_divider_color_is_not_emitted_on_the_wire() -> None:
    """Regression: the WIT `divider` variant is a bare unit with no fields;
    a color in the wire dict would silently be ignored by the host, so
    to_node() must not emit one at all."""
    node = ui.Divider(color="#ff0000").to_node()
    assert node == {"type": "divider"}


def test_pending_renders_placeholder_or_child_by_active() -> None:
    child = ui.Label("content")
    placeholder = ui.Skeleton(rows=3)
    assert ui.Pending(active=True, child=child, placeholder=placeholder).to_node() == (
        placeholder.to_node()
    )
    assert ui.Pending(active=False, child=child, placeholder=placeholder).to_node() == (
        child.to_node()
    )
