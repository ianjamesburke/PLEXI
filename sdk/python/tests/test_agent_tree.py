"""Wire shape of the `agents.follow` bridge: ReadAgentTree / FocusAgentPane out,
`agent_tree_result` in."""
import dataclasses

import pytest

from plexi_sdk import _v3_runtime, effects, events


def test_decode_keeps_declared_fields_only():
    ev = _v3_runtime._agent_tree_event({
        "type": "agent_tree_result", "context_id": 2,
        "rows": [
            {"pane_id": 4, "title": "lead", "state": "working", "live": True,
             "rollup": {"state": "working", "children": 2}, "screen": "raw terminal text"},
            {"title": "no pane id"},
            "not a row",
            {"pane_id": 5, "rollup": "bogus"},
        ],
    })
    assert ev.context_id == 2 and ev.error is None
    assert [r.pane_id for r in ev.rows] == [4, 5]
    assert ev.rows[0].rollup == {"state": "working", "children": 2}
    assert ev.rows[1].rollup is None
    assert not hasattr(ev.rows[0], "screen")


def test_decode_refusal():
    ev = _v3_runtime._agent_tree_event(
        {"type": "agent_tree_result", "error": "denied", "refused": "agents.follow"})
    assert ev.rows == () and ev.error == "denied" and ev.refused == "agents.follow"


def test_rows_are_immutable_display_data():
    row = events.AgentTreeRow(pane_id=1)
    with pytest.raises(dataclasses.FrozenInstanceError):
        row.pane_id = 2  # type: ignore[misc]


def test_effects_carry_no_target_but_a_pane_id():
    assert [f.name for f in dataclasses.fields(effects.ReadAgentTree)] == ["watch"]
    assert [f.name for f in dataclasses.fields(effects.FocusAgentPane)] == ["pane_id"]
