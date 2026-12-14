"""Voice effects carry only plain text, never origin, target, or options."""

from test_v3_runtime_regression import _find_events, _init_and_render, _spawn_v3_app


def test_voice_speak_and_stop_wire(tmp_path):
    app = tmp_path / "app.py"
    app.write_text("""
from plexi_sdk.effects import Speak, StopSpeaking
from plexi_sdk.ui import Text

def init(size, args):
    return [Speak("First. Second?"), StopSpeaking()]

def update(event):
    return []

def view():
    return Text("Voice test")
""")
    proc = _spawn_v3_app(app)
    try:
        events = _init_and_render(proc)
        assert _find_events(events, "speak") == [
            {"type": "speak", "text": "First. Second?"}
        ]
        assert _find_events(events, "stop_speaking") == [{"type": "stop_speaking"}]
    finally:
        proc.kill()


def test_voice_has_no_target_or_options():
    from plexi_sdk.effects import Speak, StopSpeaking
    import pytest

    with pytest.raises(TypeError):
        Speak("hello", owner="assistant")
    with pytest.raises(TypeError):
        Speak("hello", path="other")
    with pytest.raises(TypeError):
        StopSpeaking(pane_id=2)
