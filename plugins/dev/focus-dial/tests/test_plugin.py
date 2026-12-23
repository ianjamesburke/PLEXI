from pathlib import Path

from plexi_sdk.testing import PluginHarness

PLUGIN = Path(__file__).resolve().parent.parent / "main.py"


def _texts(value) -> list[str]:
    """Every "text" value in a rendered frame, in tree order."""
    if isinstance(value, dict):
        own = [value["text"]] if isinstance(value.get("text"), str) else []
        return own + [t for child in value.values() for t in _texts(child)]
    if isinstance(value, list):
        return [t for child in value for t in _texts(child)]
    return []


def test_preset_sets_the_dial_and_start_runs_it():
    with PluginHarness(str(PLUGIN)) as h:
        assert "25:00" in _texts(h.run(1))
        h.ui_action("preset:5")
        assert {"05:00", "Ready", "Start"} <= set(_texts(h.run(1)))
        h.ui_action("toggle")
        assert {"Focusing", "Pause"} <= set(_texts(h.run(1)))
        h.key("space")
        assert "Start" in _texts(h.run(1))
