"""A plugin whose own code raises keeps running (stint 1900).

`update` returns effects and the runtime applies them afterwards, so a call that
raised has changed nothing. The runtime reports it with one `plugin_error` and
handles the next event. These tests drive the raw runtime: `PluginHarness` and
`plexi plugin check` turn the same report into a failed run.
"""

import json
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

from plexi_sdk.testing import PluginHarness

SDK_PATH = str(Path(__file__).resolve().parents[1])
SHUTDOWN = {"type": "shutdown"}
PRELUDE = """
from plexi_sdk import state
from plexi_sdk.effects import *
from plexi_sdk.events import *
from plexi_sdk.ui import Text

seen = []

def init(size, args):
    return []

def view():
    return Text(f"{state.get('n', 0)} {seen}")
"""


def _plugin(tmp_path: Path, body: str) -> Path:
    path = tmp_path / "main.py"
    path.write_text(PRELUDE + textwrap.dedent(body))
    return path


def _key(key="a"):
    return {"type": "key", "key": key, "pressed": True, "modifiers": {}}


def _action(handler_id):
    return {"type": "ui_action", "handler_id": handler_id}


def _render(frame_id=1):
    return {"type": "render", "frame_id": frame_id}


def _run(plugin: Path, *events, returncode=0) -> list[dict]:
    script = [
        {
            "type": "init", "protocol": "pgap/5", "plugin_id": "survive-test",
            "workspace_root": "/tmp", "capabilities": [], "feature_flags": [],
            "size": [320.0, 240.0],
        },
        *events,
        SHUTDOWN,
    ]
    proc = subprocess.run(
        [sys.executable, "-m", "plexi_sdk._v3_process", str(plugin)],
        input="".join(json.dumps(line) + "\n" for line in script),
        capture_output=True, text=True, timeout=30,
        env={**os.environ, "PYTHONPATH": SDK_PATH},
    )
    assert "Traceback" not in proc.stderr, proc.stderr
    assert proc.returncode == returncode, proc.stdout
    return [json.loads(line) for line in proc.stdout.splitlines()]


def _of_type(messages, *kinds):
    return [message for message in messages if message["type"] in kinds]


def _kinds(messages, *kinds):
    return [message["type"] for message in _of_type(messages, *kinds)]


def _one_error(messages, *, phase, exception):
    assert not _of_type(messages, "fatal_error"), messages
    error, = _of_type(messages, "plugin_error")
    assert (error["phase"], error["exception"]) == (phase, exception)
    assert error["file"] == "main.py" and error["line"]
    assert exception in error["traceback"]
    return error


def _tree_text(message):
    return json.dumps(message["tree"])


def test_the_next_event_is_handled_after_update_raises(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if isinstance(event, KeyEvent):
                if event.key == "x":
                    raise ValueError("bad key")
                return [SetState({"n": state.get("n", 0) + 1})]
            return []
    """), _key("a"), _key("x"), _key("a"), _render())
    error = _one_error(messages, phase="update", exception="ValueError")
    assert error["message"] == "bad key"
    tree, = _of_type(messages, "component_tree")
    assert "2 []" in _tree_text(tree)


def test_one_raise_in_a_key_batch_costs_only_its_own_call(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if isinstance(event, KeyEvent):
                if event.key == "x":
                    raise ValueError("bad key")
                seen.append(event.key)
            return []
    """), {"type": "key_events", "events": [_key("a"), _key("x"), _key("b")]}, _render())
    _one_error(messages, phase="update", exception="ValueError")
    tree, = _of_type(messages, "component_tree")
    assert "['a', 'b']" in _tree_text(tree)


def test_a_failed_update_sends_and_changes_nothing(tmp_path):
    # A generator makes the half-run case explicit: it has already produced
    # effects when it raises.
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if not isinstance(event, KeyEvent):
                return
            yield SetState({"n": 7})
            yield PersistState({"saved": 7})
            yield SetTitle("half done")
            raise ValueError("halfway")
    """), _key(), _render())
    _one_error(messages, phase="update", exception="ValueError")
    assert not _of_type(messages, "save_plugin_state", "set_title")
    tree, = _of_type(messages, "component_tree")
    assert "0 []" in _tree_text(tree)


@pytest.mark.parametrize("bad", [
    'FileWrite("x", "not bytes")',
    "object()",
    'SetTitle(float("nan"))',
    'SetTitle(object())',
    'SetState({"k": 1}, scope="undeclared")',
])
def test_a_refused_effect_costs_only_itself(tmp_path, bad):
    messages = _run(_plugin(tmp_path, f"""
        def update(event):
            if isinstance(event, KeyEvent):
                return [SetState({{"n": 3}}), SetTitle("before"), {bad},
                        SetTitle("after"), PersistState({{"saved": 4}})]
            return []
    """), _key(), _render())
    assert _kinds(messages, "set_title", "save_plugin_state", "plugin_error") == [
        "set_title", "set_title", "save_plugin_state", "plugin_error",
    ]
    error, = _of_type(messages, "plugin_error")
    assert error["phase"] == "update" and error["file"] == "main.py"
    save, = _of_type(messages, "save_plugin_state")
    assert save["payload"] == {"saved": 4}
    tree, = _of_type(messages, "component_tree")
    assert "3 []" in _tree_text(tree)


def test_two_refused_effects_are_two_reports(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            return [object(), SetTitle("kept"), 5] if isinstance(event, KeyEvent) else []
    """), _key())
    assert len(_of_type(messages, "plugin_error")) == 2
    assert len(_of_type(messages, "set_title")) == 1


def test_a_refused_save_leaves_no_trace(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if not isinstance(event, KeyEvent):
                return []
            if event.key == "x":
                return [PersistState({"n": float("nan")})]
            if event.key == "p":
                return [PersistState({"other": 1})]
            return [SetState({"n": 5})]
    """), _key("x"), _key("a"), _key("p"), _render())
    error = _one_error(messages, phase="update", exception="NonFiniteNumberError")
    assert "payload.n" in error["message"]
    # The refused save took no id, left no predecessor and did not claim its
    # key, so a pane value under that key is still allowed.
    save, = _of_type(messages, "save_plugin_state")
    assert save["save_id"] == 1 and save["payload"] == {"other": 1}
    assert "predecessor_save_id" not in save
    tree, = _of_type(messages, "component_tree")
    assert "5 []" in _tree_text(tree)


def test_a_refused_pipe_open_leaves_the_name_unbound(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if isinstance(event, PipeSendDropped):
                seen.append(event.pipe)
            if not isinstance(event, KeyEvent):
                return []
            request = PipeOpenDirected("chat", 4)
            request.target_pane_id = "not a pane"
            return [request, PipeSend("chat", "hello")]
    """), _key(), _render())
    assert _of_type(messages, "plugin_error") and not _of_type(messages, "fatal_error")
    assert not _of_type(messages, "pipe_open_directed", "pipe_send")
    tree, = _of_type(messages, "component_tree")
    assert "['chat']" in _tree_text(tree), "the send had no request to wait for"


def test_a_payload_that_cannot_be_sent_never_waits_for_a_pipe(tmp_path):
    """Held until the open is answered, it would raise in the runtime's own
    code and end the plugin there."""
    messages = _run(
        _plugin(tmp_path, """
            def update(event):
                if isinstance(event, KeyEvent):
                    return [PipeOpenDirected("chat", 4), PipeSend("chat", float("nan")),
                            PipeSend("chat", "fine")]
                return []
        """),
        _key(),
        {"type": "directed_pipe_opened", "request_id": "pipe-1", "pipe_id": "chat", "generation": 9},
    )
    _one_error(messages, phase="update", exception="NonFiniteNumberError")
    send, = _of_type(messages, "pipe_send")
    assert send["payload"] == "fine"


def test_a_refused_fetch_does_not_keep_its_tag(tmp_path):
    messages = _run(
        _plugin(tmp_path, """
            def update(event):
                if isinstance(event, HttpResponse):
                    seen.append(event.tag)
                if isinstance(event, KeyEvent):
                    return [HttpFetch(url="https://example.com", request_id="r1", tag="mine",
                                      headers={"a": object()})]
                return []
        """),
        _key(), {"type": "http_response", "request_id": "r1", "status": 200}, _render(),
    )
    _one_error(messages, phase="update", exception="TypeError")
    tree, = _of_type(messages, "component_tree")
    assert "['r1']" in _tree_text(tree)


def test_every_event_failing_never_ends_the_plugin(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            raise ValueError("always")
    """), *[_key() for _ in range(60)], _render())
    # One report for each key and one for the frame's own RenderFrame event.
    assert len(_of_type(messages, "plugin_error")) == 61
    assert not _of_type(messages, "fatal_error")
    assert _of_type(messages, "component_tree")


def test_a_dropped_send_is_told_even_when_an_effect_beside_it_is_refused(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if isinstance(event, PipeSendDropped):
                seen.append("told")
            return [PipeSend("nowhere", 1), object()] if isinstance(event, KeyEvent) else []
    """), _key(), _render())
    assert len(_of_type(messages, "plugin_error")) == 1
    tree, = _of_type(messages, "component_tree")
    assert "['told']" in _tree_text(tree)


def test_a_raising_view_keeps_the_last_tree_and_recovers(tmp_path):
    plugin = _plugin(tmp_path, """
        broken = False

        def update(event):
            global broken
            if isinstance(event, KeyEvent):
                broken = event.key == "x"
            return []

        def view():
            if broken:
                raise KeyError("missing")
            return Text("ok" if not broken else "")
    """)
    messages = _run(plugin, _render(1), _key("x"), _render(2), _key("a"), _render(3))
    _one_error(messages, phase="view", exception="KeyError")
    assert _kinds(messages, "component_tree", "tree_delta", "plugin_error", "frame_done") == [
        "component_tree", "frame_done",
        "plugin_error", "frame_done",
        "tree_delta", "frame_done",
    ]


def test_a_view_that_returns_no_component_is_reported_not_fatal(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            return []

        def view():
            return "hello"
    """), _render())
    _one_error(messages, phase="view", exception="TypeError")
    assert _of_type(messages, "frame_done")


def test_a_raising_view_answers_a_list_action_check_and_later_events_run(tmp_path):
    messages = _run(
        _plugin(tmp_path, """
            def update(event):
                if isinstance(event, KeyEvent):
                    seen.append(event.key)
                    return [SetTitle("handled " + event.key)]
                return []

            def view():
                raise KeyError("missing")
        """),
        {"type": "check_list_action", "serial": 7},
        _key("a"),  # deferred until the check is answered
        {"type": "list_action_resolved", "serial": 7, "action": None},
        _key("b"),
    )
    _one_error(messages, phase="view", exception="KeyError")
    answer, = _of_type(messages, "list_action_tree")
    assert answer["serial"] == 7 and answer["tree"] is None
    assert [m["title"] for m in _of_type(messages, "set_title")] == ["handled a", "handled b"]


def test_a_tool_call_that_raises_is_answered(tmp_path):
    messages = _run(_plugin(tmp_path, """
        def update(event):
            if isinstance(event, ToolCall):
                raise ValueError("no such table")
            return []
    """), {"type": "tool_call", "call_id": "c1", "name": "csv.read", "input_json": "{}"})
    _one_error(messages, phase="update", exception="ValueError")
    result, = _of_type(messages, "tool_result")
    assert result == {"type": "tool_result", "call_id": "c1", "error": "ValueError: no such table"}


@pytest.mark.parametrize("body, events, phase, exception", [
    ("def update(event):\n    raise MemoryError('full')\n", [_key()], "update", "MemoryError"),
    (
        "def update(event):\n    return [Late()] if isinstance(event, KeyEvent) else []\n"
        "class Late(FileRead):\n    def __init__(self): pass\n"
        "    @property\n    def path(self): raise MemoryError('full')\n",
        [_key()], "update", "MemoryError",
    ),
    (
        "def update(event):\n    return []\ndef view():\n    raise MemoryError('full')\n",
        [_render()], "view", "MemoryError",
    ),
    (
        "def update(event):\n    return []\ndef init(size, args):\n    raise ValueError('no')\n",
        [], "init", "ValueError",
    ),
    (
        "def update(event):\n    return []\ndef init(size, args):\n    return [object()]\n",
        [], "init", "TypeError",
    ),
])
def test_a_failed_start_or_exhausted_memory_still_ends_the_plugin(
    tmp_path, body, events, phase, exception
):
    messages = _run(_plugin(tmp_path, body), *events, _key(), returncode=1)
    fatal, = _of_type(messages, "fatal_error")
    assert (fatal["phase"], fatal["exception"]) == (phase, exception)
    assert not _of_type(messages, "plugin_error")


def test_a_fault_in_the_runtimes_own_code_still_ends_the_plugin(tmp_path):
    messages = _run(
        _plugin(tmp_path, "def update(event):\n    return []\n"),
        _key(), {"type": "pipe_message", "pipe_id": "chat"}, returncode=1,
    )
    fatal, = _of_type(messages, "fatal_error")
    assert fatal["phase"] == "runtime"


@pytest.mark.parametrize("body", [
    "def update(event):\n    raise ValueError('broken handler')\n",
    "def update(event):\n    return []\ndef view():\n    raise ValueError('broken handler')\n",
])
def test_the_harness_fails_the_run_on_a_survived_error(tmp_path, body):
    with PluginHarness(_plugin(tmp_path, body)) as harness:
        with pytest.raises(RuntimeError, match="plugin_error: broken handler(.|\n)*Traceback"):
            harness.run()
