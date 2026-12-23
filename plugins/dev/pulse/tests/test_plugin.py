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


def test_pressing_a_tile_selects_that_metric():
    with PluginHarness(str(PLUGIN)) as h:
        assert "Requests, last 32 seconds" in _texts(h.run(1))
        h.ui_action("metric:1")
        assert "Latency, last 32 seconds" in _texts(h.run(1))


def test_number_key_selects_that_metric():
    with PluginHarness(str(PLUGIN)) as h:
        h.run(1)
        h.key("3")
        assert "Errors, last 32 seconds" in _texts(h.run(1))
