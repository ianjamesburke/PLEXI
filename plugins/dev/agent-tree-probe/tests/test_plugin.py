"""Tests for Agent Tree Probe: the `agents.follow` bridge end to end.

Run with:  plexi plugin test .   (from the plugin directory)

PluginHarness plays the host side of `read_agent_tree` / `focus_agent_pane`.
"""
from pathlib import Path

from plexi_sdk.testing import PluginHarness

PLUGIN = Path(__file__).resolve().parent.parent / "main.py"

ROWS = [
    {"pane_id": 4, "parent_pane_id": None, "role": "lead", "title": "lead", "state": "working",
     "rollup": {"state": "working", "children": 1}, "live": True, "turn": 3},
    {"pane_id": 7, "parent_pane_id": 4, "role": "worker", "title": "worker", "state": "completed",
     "live": False, "turn": 1, "work_ref": "stint-2200"},
]


def _texts(frame) -> list[str]:
    found: list[str] = []

    def walk(value) -> None:
        if isinstance(value, dict):
            if isinstance(value.get("text"), str):
                found.append(value["text"])
            for child in value.values():
                walk(child)
        elif isinstance(value, list):
            for child in value:
                walk(child)

    walk(frame)
    return found


def _requests(h, kind):
    return [e for e in h._events_seen if e.get("type") == kind]


def test_watches_tree_on_init_and_renders_rows():
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        texts = " ".join(_texts(h.run(2)))
        assert _requests(h, "read_agent_tree") == [{"type": "read_agent_tree", "watch": True}]
        assert "lead  [working]" in texts and "worker  [completed]" in texts


def test_watch_sees_changes_once():
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        h.run(1)
        h.set_agent_tree([dict(ROWS[0], state="needs_you")])
        h.set_agent_tree([dict(ROWS[0], state="needs_you")])  # unchanged: not resent
        assert "lead  [needs_you]" in " ".join(_texts(h.run(2)))


def test_enter_focuses_live_row():
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        h.run(2)
        h.key("enter")
        h.run(1)
        assert h.focused_agent_panes == [4]


def test_enter_on_finished_row_sends_nothing():
    # Negative control: a row that is not live is never asked to focus.
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        h.run(2)
        h.key("down")
        h.key("enter")
        h.run(1)
        assert _requests(h, "focus_agent_pane") == []


def test_refused_grant_shows_why_and_focuses_nothing():
    # Negative control: no grant, no rows, no focus.
    with PluginHarness(str(PLUGIN), agent_tree=None) as h:
        texts = " ".join(_texts(h.run(2)))
        assert "agents.follow was not allowed" in texts
        h.key("enter")
        h.run(1)
        assert _requests(h, "focus_agent_pane") == []


def test_revocation_clears_rows():
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        h.run(2)
        h.revoke_agent_tree()
        texts = " ".join(_texts(h.run(2)))
        assert "agents.follow was withdrawn" in texts and "lead" not in texts


def test_escape_closes():
    with PluginHarness(str(PLUGIN), agent_tree=ROWS) as h:
        h.run(1)
        h.key("escape")
        h.run(1)
        assert _requests(h, "close_self")
