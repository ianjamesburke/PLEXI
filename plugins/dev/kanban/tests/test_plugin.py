from pathlib import Path

from plexi_sdk.testing import PluginHarness

PLUGIN = Path(__file__).resolve().parent.parent / "main.py"


def test_a_picked_card_moves_one_lane_and_stops_at_the_end():
    with PluginHarness(str(PLUGIN)) as h:
        assert "5 open" in str(h.run(1))
        h.ui_action("card:d")
        assert "Forward" in str(h.run(1))
        for _ in range(3):
            h.key("l")
        assert "4 open" in str(h.run(1))


def test_moving_without_a_picked_card_changes_nothing():
    with PluginHarness(str(PLUGIN)) as h:
        h.run(1)
        h.key("l")
        assert "5 open" in str(h.run(1))
