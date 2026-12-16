import json
from pathlib import Path
from plexi_sdk.testing import PluginHarness

APP = Path(__file__).resolve().parents[1]
PLUGIN = str(APP / "main.py")
ROWS = json.loads((APP / "fixtures/state.json").read_text())["rows"]


def test_cross_lead_group_shows_both_verdicts_and_live_owner():
    with PluginHarness(PLUGIN, agent_tree=ROWS) as h:
        h.run(2)
        h.select_list_item("work", "work:PR 3606")
        view = str(h.run(2))
        assert "Requested changes" in view and "Suggested a follow-up" in view
        assert "Fixer" in view and "Day lead" in view
        assert "1 decision" in view


def test_watch_shows_grandchild_ask_then_clears_data_on_revoke():
    with PluginHarness(PLUGIN, agent_tree=ROWS[:3]) as h:
        h.run(2)
        h.set_agent_tree(ROWS[:2]+[dict(ROWS[2], state="needs_you", live=True, attention="permission")])
        assert "1 decision" in str(h.run(2))
        h.revoke_agent_tree()
        view = str(h.run(2))
        assert "withdrawn" in view and "Keyboard focus" not in view


def test_closed_artifact_survives_but_cannot_focus():
    with PluginHarness(PLUGIN, agent_tree=ROWS[-1:]) as h:
        assert "brainstorm-mockup.html" in str(h.run(2))
        h.key("enter")
        h.run(1)
        assert not h.focused_agent_panes


def test_ordinary_question_for_parent_is_not_a_human_decision():
    with PluginHarness(PLUGIN, agent_tree=[ROWS[0], dict(ROWS[1], state="blocked", attention="parent")]) as h:
        view = str(h.run(2))
        assert "Waiting for parent" in view and "0 decisions" in view


def test_plain_agent_can_be_focused_and_stale_action_fails_closed():
    with PluginHarness(PLUGIN, agent_tree=ROWS[:1]) as h:
        h.run(2)
        h.key("enter")
        h.run(1)
        assert h.focused_agent_panes == [1]
        h.set_agent_tree([])
        h.run(2)
        h.key("enter")
        h.run(1)
        assert h.focused_agent_panes == [1]
