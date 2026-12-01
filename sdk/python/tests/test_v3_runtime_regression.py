"""Comprehensive regression tests for the v3 app runtime.

Tests the full protocol surface: every event type dispatched to apps, every
effect type emitted back to the host, state management, frame timing, and
all Core 9 apps booting correctly.

These tests serve as the safety net during the runtime refactor
(ProtocolTransport extraction + PluginRuntime rewrite).
"""

import json
import os
import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest
from plexi_sdk import ui

REPO_ROOT = Path(__file__).resolve().parents[3]
SDK_PATH = str(REPO_ROOT / "sdk" / "python")


def test_alpha_event_positional_constructors_and_patterns():
    from plexi_sdk.events import CommandInvoked, UiAction

    command = CommandInvoked("check", "fixture.check", {"sample": 1})
    match command:
        case CommandInvoked(handler, command_id, args):
            assert (handler, command_id, args) == ("check", "fixture.check", {"sample": 1})
        case _:
            pytest.fail("CommandInvoked did not match the alpha pattern")

    for event in (UiAction("check"), command, UiAction("check", action_id="restore")):
        match event:
            case UiAction(handler):
                assert handler == "check"
            case _:
                pytest.fail("UiAction did not match the alpha pattern")


def test_view_root_types_are_only_exported_from_ui():
    import plexi_sdk
    from plexi_sdk.ui import Action, ViewRoot

    for component in (Action, ViewRoot):
        assert not hasattr(plexi_sdk, component.__name__)


@pytest.mark.parametrize("value", [float("nan"), float("inf"), float("-inf")])
@pytest.mark.parametrize(
    ("widget", "field", "kwargs"),
    [
        (ui.Column, "gap", {}),
        (ui.Column, "padding", {}),
        (ui.HStack, "gap", {}),
        (ui.Card, "padding", {}),
        (ui.Card, "gap", {}),
        (ui.Card, "radius", {}),
        (ui.Grid, "columns", {}),
        (ui.Grid, "gap", {"columns": 2}),
        (ui.Section, "gap", {"title": "Section"}),
        (ui.Heading, "size", {}),
        (ui.Label, "size", {}),
        (ui.Text, "size", {"text": "body"}),
        (ui.Spacer, "size", {}),
        (ui.Actions, "gap", {}),
        (ui.Radio, "selected", {"node_id": "radio"}),
        *((ui.Slider, field, {"node_id": "slider"}) for field in ("value", "min", "max", "step")),
        (ui.Select, "selected", {"node_id": "select"}),
        *((ui.SelectList, field, {"items": []}) for field in ("selected_idx", "selected", "scroll_height")),
        (ui.Tabs, "active", {}),
        *((ui.Pagination, field, {"node_id": "pager"}) for field in ("page", "total")),
        (ui.DataTable, "selected", {}),
        (ui.DataTable, "selected_idx", {}),
        (ui.ProgressBar, "value", {}),
        (ui.ProgressBar, "max_value", {}),
        (ui.Skeleton, "rows", {}),
        (ui.Skeleton, "height", {}),
        (ui.Avatar, "size", {}),
        (ui.Icon, "size", {}),
        (ui.Canvas, "width", {}),
        (ui.Canvas, "height", {}),
        *((ui.CanvasRect, field, {"x": 0, "y": 0, "width": 2, "height": 2, "fill": "#000000"})
          for field in ("x", "y", "width", "height", "radius")),
        *((ui.CanvasCircle, field, {"x": 0, "y": 0, "radius": 2, "fill": "#000000"})
          for field in ("x", "y", "radius")),
        *((ui.CanvasLine, field, {"x1": 0, "y1": 0, "x2": 2, "y2": 2})
          for field in ("x1", "y1", "x2", "y2", "width")),
        *((ui.CanvasText, field, {"x": 0, "y": 0, "text": "body"}) for field in ("x", "y", "size")),
    ],
)
def test_view_root_nonfinite_widget_fields_are_refused_at_construction(widget, field, kwargs, value):
    with pytest.raises(ValueError, match=rf"{widget.__name__}\.{field}.*finite"):
        widget(**(kwargs | {field: value}))


def test_view_root_nonfinite_tuple_padding_and_positional_tabs_are_refused_at_construction():
    with pytest.raises(ValueError, match=r"Column\.padding\[1\].*finite"):
        ui.Column(padding=(0, float("inf")))
    with pytest.raises(ValueError, match=r"Tabs\.active.*finite"):
        ui.TabBar("tabs", ["Overview"], float("nan"))


def test_view_root_nonfinite_wire_field_keeps_the_previous_delta_base(tmp_path):
    app = tmp_path / "nonfinite_view.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.events import UiAction
        from plexi_sdk.ui import Spacer, Text, ViewRoot

        mode = 'initial'

        def init(size, args):
            return []

        def update(event):
            global mode
            if isinstance(event, UiAction):
                mode = event.handler_id
            return []

        def view():
            spacer = Spacer(size=12)
            if mode == 'invalid':
                spacer.size = float('inf')
            return ViewRoot([
                Text('initial body' if mode == 'initial' else 'updated body'),
                spacer,
                Text('unchanged content ' * 100),
            ], key='fixture')
    """))
    proc = _spawn_v3_app(app)
    try:
        _init_app(proc)
        assert "initial body" in json.dumps(_find_events(_render(proc), "component_tree"))
        _send_event(proc, {"type": "ui_action", "handler_id": "invalid"})
        rejected = _render(proc, frame_id=2)
        assert not _find_events(rejected, "component_tree")
        assert rejected[-2:] == [
            {"type": "render_refusal", "reason": "Spacer.size must be finite"},
            {"type": "frame_done", "frame_id": 2},
        ]
        _send_event(proc, {"type": "ui_action", "handler_id": "recovered"})
        assert "updated body" in json.dumps(_find_events(_render(proc, frame_id=3), "component_tree"))
    finally:
        proc.kill()
        proc.wait()


def _make_env():
    env = dict(os.environ)
    env["PYTHONPATH"] = SDK_PATH
    return env


def _spawn_v3_app(app_file: Path):
    """Spawn a v3 app and return the process."""
    proc = subprocess.Popen(
        [sys.executable, "-m", "plexi_sdk._v3_process", str(app_file)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=_make_env(),
    )
    return proc


def _init_app(proc, state=None, capabilities=None, protocol="pgap/5"):
    """Send init message and wait for ready."""
    msg = {
        "type": "init",
        "plugin_id": "regression-test",
        "workspace_root": "/tmp",
        "capabilities": capabilities or [],
        "feature_flags": [],
        "width": 640.0,
        "height": 360.0,
    }
    if protocol is not None:
        msg["protocol"] = protocol
    if state is not None:
        msg["states"] = {"global": state}
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()
    return _collect_until(proc, "ready")


def _init_and_render(proc, state=None, frame_id=1):
    """Init + first render. Returns all events from both phases.

    Effects from init() are emitted AFTER ready (on_init runs post-handshake),
    so they appear in the first render's event stream.
    """
    init_events = _init_app(proc, state=state)
    render_events = _render(proc, frame_id=frame_id)
    return init_events + render_events


def _render(proc, frame_id=1, timer_ids=None):
    """Send render and collect until frame_done."""
    event = {
        "type": "render",
        "frame_id": frame_id,
        "rect": {"x": 0.0, "y": 0.0, "w": 640.0, "h": 360.0},
    }
    if timer_ids is not None:
        event["timer_ids"] = timer_ids
    proc.stdin.write(json.dumps(event) + "\n")
    proc.stdin.flush()
    return _collect_until(proc, "frame_done")


def _send_event(proc, event: dict):
    """Send an arbitrary event to the app."""
    proc.stdin.write(json.dumps(event) + "\n")
    proc.stdin.flush()


def _collect_until(proc, target_type: str, timeout: float = 3.0) -> list[dict]:
    """Read events until we see target_type or timeout.

    Reconstructs `tree_delta` frames (stint 0438) into full `component_tree`
    events, per process, so assertions that look for `component_tree` keep
    working after the first frame. State is carried on the process object so it
    spans consecutive renders.
    """
    from plexi_sdk._v3_delta import TreeReconstructor
    reconstructor = getattr(proc, "_plexi_reconstructor", None)
    if reconstructor is None:
        reconstructor = TreeReconstructor()
        proc._plexi_reconstructor = reconstructor
    seen = []
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            break
        ev = reconstructor.ingest(json.loads(line))
        seen.append(ev)
        if ev.get("type") == target_type:
            return seen
    return seen


def _find_events(events: list[dict], event_type: str) -> list[dict]:
    return [e for e in events if e.get("type") == event_type]


def test_theme_event_schedules_render(tmp_path):
    app = tmp_path / "theme_app.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.ui import Text

        def init(size, args):
            return []

        def update(event):
            return []

        def view():
            return Text("theme")
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        _init_app(proc)
        _send_event(proc, {"type": "theme", "colors": {"fg": "#123456"}})
        events = _render(proc)
        assert _find_events(events, "schedule_render"), (
            "a Theme event must schedule a render so the new colors become visible"
        )
    finally:
        proc.kill()


def test_protocol_output_flushes_one_batch_per_input_event(monkeypatch):
    from plexi_sdk import _v3_runtime as runtime

    class Output:
        def __init__(self):
            self.writes: list[str] = []
            self.flushes = 0

        def write(self, value: str) -> None:
            self.writes.append(value)

        def flush(self) -> None:
            self.flushes += 1

    output = Output()
    monkeypatch.setattr(runtime.sys, "stdout", output)

    runtime._begin_emit_batch()
    runtime._emit({"type": "component_tree"})
    runtime._emit({"type": "frame_done", "frame_id": 7})
    runtime._finish_emit_batch()

    assert output.flushes == 1
    assert len(output.writes) == 1
    assert output.writes[0].count("\n") == 2


# =============================================================================
# Effect tests: verify each effect type emits the correct protocol message
# =============================================================================


class TestEffects:
    """Each effect returned from init/update should emit the right protocol message."""

    def _app_with_init_effects(self, tmp_path: Path, effects_code: str) -> Path:
        app = tmp_path / "app.py"
        app.write_text(textwrap.dedent(f"""
            from plexi_sdk import state
            from plexi_sdk.effects import *
            from plexi_sdk.events import *
            from plexi_sdk.ui import Text

            def init(size, args):
                return [{effects_code}]

            def update(event):
                return []

            def view():
                return Text("ok")
        """).lstrip())
        return app

    def test_set_scheduler_mode(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'SetSchedulerMode("continuous", fps=60)')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            modes = _find_events(events, "set_scheduler_mode")
            assert len(modes) == 1
            assert modes[0]["mode"] == "continuous"
            assert modes[0]["fps"] == 60
        finally:
            proc.kill()

    def test_set_status(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'SetStatus("hello world")')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            statuses = _find_events(events, "status_summary")
            assert any(s.get("text") == "hello world" for s in statuses)
        finally:
            proc.kill()

    def test_set_timer(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'SetTimer(id=42, delay_ms=1000, repeat=True)')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            timers = _find_events(events, "set_timer")
            assert any(
                t.get("timer_id") == "42"
                and t.get("after_ms") == 1000
                and t.get("repeat") is True
                for t in timers
            )
        finally:
            proc.kill()

    def test_set_state_no_persist(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'SetState({"count": 5})')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            assert not _find_events(events, "save_plugin_state")
        finally:
            proc.kill()

    def test_persist_state(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'PersistState({"count": 99})')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            saves = _find_events(events, "save_plugin_state")
            assert len(saves) == 1
            assert saves[0]["payload"]["count"] == 99
        finally:
            proc.kill()

    def test_http_fetch(self, tmp_path):
        app = self._app_with_init_effects(
            tmp_path,
            'HttpFetch(url="https://example.com/api", method="GET")'
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            reqs = _find_events(events, "http_request")
            assert any(r.get("url") == "https://example.com/api" for r in reqs)
        finally:
            proc.kill()

    def test_request_capability(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'RequestCapability(name="net.http")')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            reqs = _find_events(events, "capability_request")
            assert any(r.get("capability") == "net.http" for r in reqs)
        finally:
            proc.kill()

    def test_mcp_connect_carries_only_a_server_id(self, tmp_path):
        """The wire shape is the containment property (stint 0382).

        An app names a configured server; it never supplies a command. If a
        command/argv field ever appears here, `mcp.client` has silently become
        arbitrary process execution.
        """
        app = self._app_with_init_effects(
            tmp_path, "McpConnect(request_id='r1', server_id='filesystem')"
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            connects = _find_events(events, "mcp_connect")
            assert connects == [{
                "type": "mcp_connect",
                "request_id": "r1",
                "server_id": "filesystem",
            }]
        finally:
            proc.kill()

    def test_mcp_send_serializes_the_message_to_one_line(self, tmp_path):
        app = self._app_with_init_effects(
            tmp_path,
            "McpSend(server_id='filesystem', message={'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list'})",
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            sends = _find_events(events, "mcp_send")
            assert len(sends) == 1
            assert sends[0]["server_id"] == "filesystem"
            assert "\n" not in sends[0]["message"]
            assert json.loads(sends[0]["message"])["method"] == "tools/list"
        finally:
            proc.kill()

    def test_mcp_send_rejects_a_message_that_would_split_the_frame(self, tmp_path):
        app = self._app_with_init_effects(
            tmp_path, "McpSend(server_id='s', message={'k': 'a\\nb'})"
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            # json.dumps escapes the newline, so this stays one line — the
            # guard exists for values json.dumps cannot escape away.
            sends = _find_events(events, "mcp_send")
            assert len(sends) == 1
            assert "\n" not in sends[0]["message"]
        finally:
            proc.kill()

    def test_mcp_disconnect(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, "McpDisconnect(server_id='filesystem')")
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            assert _find_events(events, "mcp_disconnect") == [
                {"type": "mcp_disconnect", "server_id": "filesystem"}
            ]
        finally:
            proc.kill()

    def test_close_self(self, tmp_path):
        app = self._app_with_init_effects(tmp_path, 'CloseSelf()')
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            assert _find_events(events, "close_self")
        finally:
            proc.kill()

    def test_expose_tools_uses_v37_wire_shape(self, tmp_path):
        app = self._app_with_init_effects(
            tmp_path,
            "ExposeTools([AiTool('csv.describe_table', 'Describe the table', {'type': 'object'}, {'type': 'object'}, timeout_ms=1500, read_only=True)])",
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            exposed = _find_events(events, "expose_tools")
            assert exposed == [{
                "type": "expose_tools",
                "tools": [{
                    "name": "csv.describe_table",
                    "description": "Describe the table",
                    "input_schema": {"type": "object"},
                    "output_schema": {"type": "object"},
                    "timeout_ms": 1500,
                    "read_only": True,
                }],
            }]
        finally:
            proc.kill()

    def test_event_subscription_uses_shared_host_wire_shape(self, tmp_path):
        app = self._app_with_init_effects(
            tmp_path,
            "SubscribeEventStreams('subscribe-1', 'wasm-counter', ['count.changed'])",
        )
        proc = _spawn_v3_app(app)
        try:
            events = _init_and_render(proc)
            subscriptions = _find_events(events, "subscribe_event_streams")
            assert subscriptions == [{
                "type": "subscribe_event_streams",
                "request_id": "subscribe-1",
                "plugin_id": "wasm-counter",
                "event_names": ["count.changed"],
                "payload_mode": "full",
                "trigger_mode": "conversation",
                "resource_id": None,
            }]
        finally:
            proc.kill()

    def test_tool_call_dispatches_and_emits_matching_result(self, tmp_path):
        app = tmp_path / "tool_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.effects import ToolResult
            from plexi_sdk.events import ToolCall
            from plexi_sdk.ui import Text

            def init(size, args): return []
            def update(event):
                if isinstance(event, ToolCall):
                    return [ToolResult(event.call_id, output_json=event.input_json)]
                return []
            def view(): return Text("tools")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {
                "type": "tool_call",
                "call_id": "call-7",
                "name": "csv.describe_table",
                "input_json": '{"rows":3}',
                "caller_id": "assistant",
            })
            events = _collect_until(proc, "schedule_render")
            assert {"type": "tool_result", "call_id": "call-7", "output_json": '{"rows":3}'} in events
        finally:
            proc.kill()


# =============================================================================
# Event dispatch tests: verify each event type reaches update() correctly
# =============================================================================


class TestEventDispatch:
    """Each protocol event should be dispatched as the right typed event."""

    def _app_that_echoes_event_type(self, tmp_path: Path) -> Path:
        app = tmp_path / "echo_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetState
            from plexi_sdk.events import *
            from plexi_sdk.ui import Text

            _seen = []

            def init(size, args):
                return []

            def update(event):
                if not isinstance(event, RenderFrame):
                    _seen.append(type(event).__name__)
                return []

            def view():
                return Text(f"events={','.join(_seen)}")
        """).lstrip())
        return app

    def test_key_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "key", "key": "a", "modifiers": {}})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("events=KeyEvent" in json.dumps(t) for t in trees)
        finally:
            proc.kill()

    def test_cross_app_event_reaches_update(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {
                "type": "plugin_event",
                "subscription_id": "sub-1",
                "plugin_id": "wasm-counter",
                "event": "count.changed",
                "event_id": 7,
                "resource_id": "counter-1",
                "trigger_mode": "conversation",
                "summary": "Count changed",
                "payload": {"count": 2},
                "created_at": "2026-07-13T00:00:00Z",
            })
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("events=PluginEvent" in json.dumps(tree) for tree in trees)
        finally:
            proc.kill()

    def test_key_release_is_preserved(self, tmp_path):
        app = tmp_path / "key_release_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.events import KeyEvent
            from plexi_sdk.ui import Text

            _pressed = None

            def init(size, args): return []
            def update(event):
                global _pressed
                if isinstance(event, KeyEvent): _pressed = event.pressed
                return []
            def view(): return Text(f"pressed={_pressed}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "key", "key": "left", "pressed": False, "modifiers": {}})
            trees = _find_events(_render(proc), "component_tree")
            assert any("pressed=False" in json.dumps(tree) for tree in trees)
        finally:
            proc.kill()

    def test_key_batch_applies_press_and_release_atomically(self, tmp_path):
        app = tmp_path / "key_batch_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.events import KeyEvent
            from plexi_sdk.ui import Text

            _held = {"right"}

            def init(size, args): return []
            def update(event):
                if isinstance(event, KeyEvent):
                    (_held.add if event.pressed else _held.discard)(event.key)
                return []
            def view(): return Text(f"held={sorted(_held)}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {
                "type": "key_events",
                "events": [
                    {"key": "right", "pressed": True, "modifiers": {}},
                    {"key": "right", "pressed": False, "modifiers": {}},
                ],
            })
            trees = _find_events(_render(proc), "component_tree")
            assert any("held=[]" in json.dumps(tree) for tree in trees)
        finally:
            proc.kill()

    def test_timer_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "timer", "timer_id": "1"})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("TimerFired" in json.dumps(t) for t in trees), f"Expected TimerFired in {[json.dumps(t)[:100] for t in trees]}"
        finally:
            proc.kill()

    def test_render_frame_event(self, tmp_path):
        """RenderFrame is dispatched during view() for continuous apps."""
        app = tmp_path / "render_frame_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetSchedulerMode, SetState
            from plexi_sdk.events import RenderFrame
            from plexi_sdk.ui import Text

            _got_render_frame = False

            def init(size, args):
                return [SetSchedulerMode("continuous", fps=60)]

            def update(event):
                global _got_render_frame
                if isinstance(event, RenderFrame):
                    _got_render_frame = True
                return []

            def view():
                return Text(f"got_rf={_got_render_frame}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("got_rf=True" in json.dumps(t) for t in trees)
        finally:
            proc.kill()

    def test_ui_action_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "ui_action", "handler_id": "btn_1"})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("UiAction" in json.dumps(t) for t in trees), f"Expected UiAction in {[json.dumps(t)[:100] for t in trees]}"
        finally:
            proc.kill()

    def test_command_invocation_resolves_only_declared_handlers(self, tmp_path, monkeypatch, capsys):
        from plexi_sdk import events
        from plexi_sdk._protocol import PROTOCOL_VERSION
        from plexi_sdk._v3_runtime import PluginRuntime

        runtime = PluginRuntime(self._app_that_echoes_event_type(tmp_path))
        runtime._handle({
            "type": "init",
            "protocol": PROTOCOL_VERSION,
            "command_handlers": {"fixture.check": "check_document"},
        })
        capsys.readouterr()
        received = []
        monkeypatch.setattr(runtime, "_dispatch", received.append)

        runtime._handle({"type": "action", "action": "check_document"})
        runtime._handle({"type": "command_invoked", "command_id": "fixture.unknown", "args": {}})
        runtime._handle({"type": "command_invoked", "command_id": "fixture.check", "args": {"extra": 1}})
        runtime._handle({"type": "command_invoked", "command_id": "fixture.check", "args": {}})

        assert received == [events.CommandInvoked("check_document", "fixture.check", {})]
        logs = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
        assert len(logs) == 2
        assert all(log["type"] == "log" for log in logs)
        assert "unknown manifest command 'fixture.unknown'" in logs[0]["message"]
        assert "arguments for manifest command 'fixture.check'" in logs[1]["message"]

    def test_ui_value_change_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "text_submitted", "id": "input_1", "value": "hello"})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("UiValueChange" in json.dumps(t) for t in trees), f"Expected UiValueChange in {[json.dumps(t)[:100] for t in trees]}"
        finally:
            proc.kill()

    def test_focus_changed_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {
                "type": "focus_changed",
                "timestamp": "2026-01-01T00:00:00Z",
                "duration_secs": 0,
                "reason": "focus_changed",
            })
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("FocusChanged" in json.dumps(t) for t in trees), f"Expected FocusChanged in {[json.dumps(t)[:100] for t in trees]}"
        finally:
            proc.kill()

    def test_capability_granted_event(self, tmp_path):
        app = self._app_that_echoes_event_type(tmp_path)
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {"type": "capability_granted", "name": "net.http"})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("CapabilityGranted" in json.dumps(t) for t in trees), f"Expected CapabilityGranted in {[json.dumps(t)[:100] for t in trees]}"
        finally:
            proc.kill()


    def test_http_response_refusal_carries_the_refused_capability(self, tmp_path):
        """Stint 1489: a request the host refused (as opposed to one that was
        sent and failed) reaches the app with ``refused`` naming the capability
        and ``error`` saying how to allow it."""
        app = tmp_path / "app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.events import HttpResponse
            from plexi_sdk.ui import Text

            seen = []

            def init(size, args):
                return []

            def update(event):
                if isinstance(event, HttpResponse):
                    seen.append(f"refused={event.refused} status={event.status} error={event.error}")
                return []

            def view():
                return Text(" | ".join(seen) or "none")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _send_event(proc, {
                "type": "http_response", "request_id": "r1",
                "error": "net.http was denied for this request.", "refused": "net.http",
            })
            _send_event(proc, {
                "type": "http_response", "request_id": "r2", "error": "connection refused",
            })
            trees = json.dumps(_find_events(_render(proc), "component_tree"))
            assert "refused=net.http status=0 error=net.http was denied for this request." in trees, trees
            assert "refused=None status=0 error=connection refused" in trees, trees
        finally:
            proc.kill()


# =============================================================================
# State management tests
# =============================================================================


class TestMcpEventDispatch:
    """Host -> app MCP events (stint 0382)."""

    def _echo_app(self, tmp_path: Path) -> Path:
        app = tmp_path / "app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import log
            from plexi_sdk.effects import SetTitle
            from plexi_sdk.events import McpClosed, McpConnected, McpMessage
            from plexi_sdk.ui import Text

            def init(size, args):
                return []

            def update(event):
                if isinstance(event, McpConnected):
                    return [SetTitle(f"connected {event.server_id} err={event.error}")]
                if isinstance(event, McpMessage):
                    return [SetTitle(f"message {event.server_id} {event.message.get('method')}")]
                if isinstance(event, McpClosed):
                    return [SetTitle(f"closed {event.server_id} {event.reason}")]
                return []

            def view():
                return Text("ok")
        """).lstrip())
        return app

    def _titles_after(self, proc, event: dict) -> list:
        _send_event(proc, event)
        events = _collect_until(proc, "schedule_render")
        return [e["title"] for e in _find_events(events, "set_title")]

    def test_mcp_connected_message_and_closed_reach_the_app(self, tmp_path):
        proc = _spawn_v3_app(self._echo_app(tmp_path))
        try:
            _init_app(proc, capabilities=["mcp.client"])
            assert self._titles_after(
                proc,
                {"type": "mcp_connected", "request_id": "r", "server_id": "fs"},
            ) == ["connected fs err=None"]
            assert self._titles_after(
                proc,
                {
                    "type": "mcp_message",
                    "server_id": "fs",
                    "message": json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                },
            ) == ["message fs notifications/initialized"]
            assert self._titles_after(
                proc,
                {"type": "mcp_closed", "server_id": "fs", "reason": "server closed stdout"},
            ) == ["closed fs server closed stdout"]
        finally:
            proc.kill()

    def test_a_non_json_server_line_closes_rather_than_disappearing(self, tmp_path):
        """A dropped line strands whatever request was waiting on it."""
        proc = _spawn_v3_app(self._echo_app(tmp_path))
        try:
            _init_app(proc, capabilities=["mcp.client"])
            titles = self._titles_after(
                proc, {"type": "mcp_message", "server_id": "fs", "message": "not json at all"}
            )
            assert len(titles) == 1
            assert titles[0].startswith("closed fs MCP server sent a line that is not JSON")
        finally:
            proc.kill()


class TestState:
    """State seeding, access, and mutation through the runtime."""

    def test_host_seeded_state(self, tmp_path):
        """State provided in init message is accessible via state.get()."""
        app = tmp_path / "state_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetState
            from plexi_sdk.ui import Text

            def init(size, args):
                return []

            def update(event):
                return []

            def view():
                return Text(f"val={state.get('seed_key', 'MISSING')}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc, state={"seed_key": "hello"})
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("val=hello" in json.dumps(t) for t in trees)
        finally:
            proc.kill()

    def test_init_receives_host_viewport_size(self, tmp_path):
        app = tmp_path / "size_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.effects import SetState
            from plexi_sdk import state
            from plexi_sdk.ui import Text

            def init(size, args):
                return [SetState({"size": list(size)})]

            def update(event):
                return []

            def view():
                return Text(f"size={state.get('size')}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            events = _render(proc)
            assert "size=[640.0, 360.0]" in json.dumps(events)
        finally:
            proc.kill()

    def test_set_state_visible_in_view(self, tmp_path):
        """SetState in init makes data visible in view() via state.get()."""
        app = tmp_path / "state_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetState
            from plexi_sdk.ui import Text

            def init(size, args):
                return [SetState({"counter": 42})]

            def update(event):
                return []

            def view():
                return Text(f"c={state.get('counter', 0)}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            events = _render(proc)
            trees = _find_events(events, "component_tree")
            assert any("c=42" in json.dumps(t) for t in trees)
        finally:
            proc.kill()

    def test_state_mutation_across_renders(self, tmp_path):
        """State mutated in update() persists across render cycles."""
        app = tmp_path / "incr_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetState
            from plexi_sdk.events import KeyEvent
            from plexi_sdk.ui import Text

            def init(size, args):
                return [SetState({"n": 0})]

            def update(event):
                if isinstance(event, KeyEvent):
                    return [SetState({"n": state.get("n", 0) + 1})]
                return []

            def view():
                return Text(f"n={state.get('n', 0)}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _render(proc, frame_id=1)
            _send_event(proc, {"type": "key", "key": "x", "modifiers": {}})
            _send_event(proc, {"type": "key", "key": "x", "modifiers": {}})
            _send_event(proc, {"type": "key", "key": "x", "modifiers": {}})
            events = _render(proc, frame_id=2)
            trees = _find_events(events, "component_tree")
            assert any("n=3" in json.dumps(t) for t in trees)
        finally:
            proc.kill()

    def test_component_setters_merge_seeded_state_within_one_update(self, tmp_path):
        """Several setters preserve existing component values in one update."""
        app = tmp_path / "component_state_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import component
            from plexi_sdk.events import UiAction
            from plexi_sdk.ui import Text

            LEFT = component("left")
            RIGHT = component("right")

            def init(size, args):
                return []

            def update(event):
                if isinstance(event, UiAction) and event.handler_id == "reset-all":
                    return [
                        LEFT.set("count", 6),
                        RIGHT.set("count", 6),
                    ]
                return []

            def view():
                return Text(
                    f"left={LEFT.get('count', 0)} "
                    f"right={RIGHT.get('count', 0)}"
                )
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc, state={
                "__plexi_component_state__": {
                    "left": {"count": 5},
                    "right": {"count": 5},
                },
            })
            _render(proc, frame_id=1)
            _send_event(proc, {"type": "ui_action", "handler_id": "reset-all"})
            events = _render(proc, frame_id=2)
            assert "left=6 right=6" in json.dumps(events)
        finally:
            proc.kill()


class TestWireFormat:
    def _text_app(self, tmp_path: Path) -> Path:
        app = tmp_path / "wire_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk.ui import Text

            def init(size, args):
                return []

            def update(event):
                return []

            def view():
                return Text("wire-format")
        """).lstrip())
        return app

    def test_pgap_protocol_field_is_ignored_emits_indexed_component_tree(self, tmp_path):
        """Stint 0389: the `protocol` init field no longer selects an encoder —
        the runtime always emits the WIT arena shape, matching what the live
        host (wasm_python.rs) parses."""
        proc = _spawn_v3_app(self._text_app(tmp_path))
        try:
            _init_app(proc)
            events = _render(proc)
            tree = _find_events(events, "component_tree")[0]
            assert "tree" in tree and "root" not in tree
            assert tree["frame_id"] == 1
        finally:
            proc.kill()

    @pytest.mark.parametrize("protocol", [None, "pgap/4"])
    def test_init_from_another_protocol_version_is_refused_at_startup(self, tmp_path, protocol):
        """Stint 1681: the host names its PGAP version in init and an SDK
        that speaks another refuses to start, naming both versions, before
        the plugin's init runs."""
        proc = _spawn_v3_app(self._text_app(tmp_path))
        try:
            msg = {"type": "init", "plugin_id": "old-host", "workspace_root": "/tmp",
                   "capabilities": [], "feature_flags": [], "width": 640.0, "height": 360.0}
            if protocol is not None:
                msg["protocol"] = protocol
            proc.stdin.write(json.dumps(msg) + "\n")
            proc.stdin.flush()
            proc.wait(timeout=10)
            messages = [json.loads(line) for line in proc.stdout.read().splitlines()]
            assert not any(m.get("type") == "ready" for m in messages)
            fatal = next(m for m in messages if m.get("type") == "fatal_error")
            assert "pgap/5" in fatal["message"] and repr(protocol) in fatal["message"]
        finally:
            if proc.poll() is None:
                proc.kill()


# =============================================================================
# Frame timing tests (the bug category that prompted this refactor)
# =============================================================================


class TestFrameTiming:
    """Verify frame elapsed time is computed correctly."""

    def test_elapsed_is_nonzero_between_renders(self, tmp_path):
        """Elapsed time between two consecutive renders must be > 0."""
        app = tmp_path / "timing_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetSchedulerMode, SetState
            from plexi_sdk.events import RenderFrame
            from plexi_sdk.ui import Text

            _elapsed_values = []

            def init(size, args):
                return [SetSchedulerMode("continuous", fps=60)]

            def update(event):
                if isinstance(event, RenderFrame):
                    _elapsed_values.append(event.elapsed)
                return []

            def view():
                return Text(f"e={_elapsed_values}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            _init_app(proc)
            _render(proc, frame_id=1)
            time.sleep(0.05)
            events = _render(proc, frame_id=2)
            trees = _find_events(events, "component_tree")
            tree_text = json.dumps(trees)
            # Second render must have elapsed > 0.01 (we slept 50ms)
            # Parse the elapsed list from the component tree text
            import re
            match = re.search(r"e=\[(.*?)\]", tree_text)
            assert match, f"Could not find elapsed values in {tree_text[:200]}"
            values = [float(v.strip()) for v in match.group(1).split(",") if v.strip()]
            assert len(values) >= 2, f"Expected at least 2 elapsed values, got {values}"
            assert values[1] > 0.01, (
                f"Second frame elapsed should be >10ms (slept 50ms), got {values[1]:.6f}s. "
                "This is the exact bug we fixed: base class clobbering _last_render_time."
            )
        finally:
            proc.kill()

    def test_balls_physics_progresses(self, tmp_path):
        """The balls app physics must actually advance between frames."""
        from plexi_sdk.testing import PluginHarness
        balls_path = REPO_ROOT / "plugins" / "dev" / "balls" / "balls.py"
        with PluginHarness(balls_path, timeout=3.0) as h:
            cmds1 = h.run(1)
            time.sleep(0.05)
            cmds2 = h.run(1)

        def extract_ticks(cmds):
            for cmd in cmds:
                if cmd.get("type") == "component_tree":
                    text = json.dumps(cmd)
                    import re
                    m = re.search(r"ticks (\d+)", text)
                    if m:
                        return int(m.group(1))
            return None

        t1 = extract_ticks(cmds1)
        t2 = extract_ticks(cmds2)
        assert t1 is not None and t2 is not None, f"Could not find tick count: {t1}, {t2}"
        assert t2 > t1, (
            f"Balls ticks did not advance between frames: {t1} -> {t2}. "
            "Physics is frozen (elapsed ≈ 0 bug)."
        )


# =============================================================================
# Timer repeat behavior
# =============================================================================


class TestTimers:
    """Timer effects and repeat semantics."""

    def test_repeating_timer_is_owned_by_host_after_initial_registration(self, tmp_path):
        """The guest must not add round-trip drift by re-arming repeating timers."""
        app = tmp_path / "timer_app.py"
        app.write_text(textwrap.dedent("""
            from plexi_sdk import state
            from plexi_sdk.effects import SetState, SetTimer
            from plexi_sdk.events import TimerFired
            from plexi_sdk.ui import Text

            def init(size, args):
                return [SetTimer(id=1, delay_ms=500, repeat=True), SetState({"fires": 0})]

            def update(event):
                if isinstance(event, TimerFired):
                    return [SetState({"fires": state.get("fires", 0) + 1})]
                return []

            def view():
                return Text(f"fires={state.get('fires', 0)}")
        """).lstrip())
        proc = _spawn_v3_app(app)
        try:
            all_events = _init_and_render(proc, frame_id=1)
            timers = _find_events(all_events, "set_timer")
            assert any(t.get("timer_id") == "1" for t in timers)

            # The host drives timer firing via `timer_ids` on the render
            # event (matching the live host, wasm_python.rs) rather than a
            # standalone "timer" message the guest schedules a re-render for.
            events = _render(proc, frame_id=2, timer_ids=["1"])
            rearms = _find_events(events, "set_timer")
            assert not rearms
            assert not _find_events(events, "schedule_render")
            assert "fires=1" in json.dumps(events)
        finally:
            proc.kill()


# =============================================================================
# Core 9 app integration tests
# =============================================================================


@pytest.mark.parametrize("relative_path", [
    "plugins/balls/balls.py",
    "plugins/snake/snake.py",
    "plugins/tetris/tetris.py",
    "plugins/chess/chess.py",
    "plugins/calc/calc.py",
    "plugins/todo/todo.py",
    "plugins/stats/stats.py",
    "plugins/logs/logs.py",
    "plugins/kraken/main.py",
    "plugins/github-issues/main.py",
    "plugins/permissions/main.py",
    "plugins/wikipedia/wikipedia.py",
])
def test_core_app_boots_and_renders(relative_path: str) -> None:
    """Every Core app must satisfy Init -> Ready -> Render -> FrameDone."""
    from plexi_sdk.testing import PluginHarness
    plugin_path = REPO_ROOT / relative_path
    if not plugin_path.exists():
        pytest.skip(f"{relative_path} not found")
    with PluginHarness(plugin_path, timeout=3.0) as h:
        cmds = h.run(1)
    assert cmds, f"{relative_path} should emit draw/control commands"
    trees = [c for c in cmds if c.get("type") == "component_tree"]
    assert trees, f"{relative_path} should render a component tree"


@pytest.mark.parametrize("relative_path,expected_effect", [
    ("plugins/balls/balls.py", "set_scheduler_mode"),
    ("plugins/snake/snake.py", "set_timer"),
    ("plugins/tetris/tetris.py", "set_scheduler_mode"),
    ("plugins/kraken/main.py", "set_timer"),
    ("plugins/logs/logs.py", "set_timer"),
    ("plugins/stats/stats.py", "set_timer"),
])
def test_core_app_emits_expected_effect(relative_path: str, expected_effect: str) -> None:
    """Apps that need timers/schedulers must emit them during boot."""
    from plexi_sdk.testing import PluginHarness
    plugin_path = REPO_ROOT / relative_path
    if not plugin_path.exists():
        pytest.skip(f"{relative_path} not found")
    with PluginHarness(plugin_path, timeout=3.0) as h:
        cmds = h.run(1)
    assert any(c.get("type") == expected_effect for c in cmds), (
        f"{relative_path} should emit {expected_effect}"
    )


@pytest.mark.parametrize("relative_path,key", [
    ("plugins/calc/calc.py", "1"),
    ("plugins/tetris/tetris.py", "left"),
])
def test_core_app_responds_to_key(relative_path: str, key: str) -> None:
    """Interactive apps must change their rendered output on key press."""
    from plexi_sdk.testing import PluginHarness
    plugin_path = REPO_ROOT / relative_path
    if not plugin_path.exists():
        pytest.skip(f"{relative_path} not found")
    with PluginHarness(plugin_path, timeout=3.0) as h:
        cmds_before = h.run(1)
        h.key(key)
        cmds_after = h.run(1)

    tree_before = json.dumps([c for c in cmds_before if c.get("type") == "component_tree"])
    tree_after = json.dumps([c for c in cmds_after if c.get("type") == "component_tree"])
    assert tree_before != tree_after, (
        f"{relative_path} component tree should change after key '{key}'"
    )


def test_pipe_open_directed_and_pipe_send_effects(tmp_path):
    """Stint 1681: an open is a request. Sends by name made before the host
    answers stay off the wire, go out in order on the accepted connection's
    generation, and a refused request's sends go nowhere while a saved handle
    to a live connection still works. A late answer to an older request for
    a name never rebinds the name."""
    app = tmp_path / "pipe_sender.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle
        from plexi_sdk.events import PipeOpened, PipeOpenRefused
        from plexi_sdk.ui import Text

        saved = []

        def init(size, args):
            return [
                PipeOpenDirected("duplex.demo", 7),
                PipeSend("duplex.demo", {"n": 1}),
                PipeSend("duplex.demo", {"n": 2}),
            ]

        def update(event):
            if isinstance(event, PipeOpened):
                saved.append(event.handle)
                if len(saved) == 1:
                    # Reopen the name elsewhere: a new request in flight.
                    return [
                        PipeOpenDirected("duplex.demo", 9),
                        PipeSend("duplex.demo", {"n": 3}),
                    ]
                return [PipeSend("duplex.demo", {"n": 5})]
            if isinstance(event, PipeOpenRefused):
                return [
                    SetTitle(f"refused:{event.reason}"),
                    PipeSend(saved[0], {"n": 4}),
                ]
            return []

        def view():
            return Text("sender")
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        events = _init_and_render(proc)
        opens = _find_events(events, "pipe_open_directed")
        assert opens == [{
            "type": "pipe_open_directed",
            "request_id": "pipe-1",
            "pipe_id": "duplex.demo",
            "target_pane_id": 7,
        }]
        assert _find_events(events, "pipe_send") == [], "no send before the answer"

        _send_event(proc, {"type": "directed_pipe_opened", "request_id": "pipe-1",
                           "pipe_id": "duplex.demo", "generation": 11})
        events = _render(proc, frame_id=2)
        assert [(e["generation"], e["payload"]) for e in _find_events(events, "pipe_send")] == [
            (11, {"n": 1}), (11, {"n": 2}),
        ]
        assert _find_events(events, "pipe_open_directed")[0]["request_id"] == "pipe-2"

        _send_event(proc, {"type": "directed_pipe_open_refused", "request_id": "pipe-2",
                           "pipe_id": "duplex.demo", "reason": "in_use"})
        events = _render(proc, frame_id=3)
        assert "refused:in_use" in json.dumps(events)
        assert [(e["generation"], e["payload"]) for e in _find_events(events, "pipe_send")] == [
            (11, {"n": 4}),
        ], "the refused request's send is dropped; the saved handle still works"
    finally:
        proc.kill()


def test_a_waiting_send_carries_its_payload_as_it_was_when_sent(tmp_path):
    """Stint 1681 (review round 3): a send that waits for its open carries a
    copy of the payload, so an app reusing one dict for two peers sends each
    peer its own value."""
    app = tmp_path / "pipe_reuse.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.effects import PipeOpenDirected, PipeSend
        from plexi_sdk.events import PipeIncoming
        from plexi_sdk.ui import Text

        message = {"recipient": "A"}

        def init(size, args):
            return [PipeOpenDirected("a", 7), PipeSend("a", message)]

        def update(event):
            if isinstance(event, PipeIncoming):
                message["recipient"] = "B"
                return [PipeOpenDirected("b", 8), PipeSend("b", message)]
            return []

        def view():
            return Text("reuse")
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        _init_and_render(proc)
        _send_event(proc, {"type": "directed_pipe_incoming", "pipe_id": "other",
                           "generation": 9, "peer_pane_id": 3})
        _send_event(proc, {"type": "directed_pipe_opened", "request_id": "pipe-1",
                           "pipe_id": "a", "generation": 1})
        _send_event(proc, {"type": "directed_pipe_opened", "request_id": "pipe-2",
                           "pipe_id": "b", "generation": 2})
        events = _render(proc, frame_id=2)
        assert [(e["generation"], e["payload"]) for e in _find_events(events, "pipe_send")] == [
            (1, {"recipient": "A"}), (2, {"recipient": "B"}),
        ]
    finally:
        proc.kill()


def test_a_send_with_no_open_connection_is_dropped_and_the_app_told(tmp_path):
    """Stint 1681 (review round 3): sending on a handle whose connection
    closed, or on a name that is not open, drops that send and tells the app
    with PipeSendDropped. The app keeps running and the update's other
    effects apply."""
    app = tmp_path / "pipe_after_close.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.effects import PipeSend, SetTitle
        from plexi_sdk.events import PipeClosed, PipeSendDropped
        from plexi_sdk.ui import Text

        dropped = []

        def init(size, args):
            return []

        def update(event):
            if isinstance(event, PipeClosed):
                return [
                    PipeSend(event.handle, {"late": True}),
                    PipeSend("never-opened", {}),
                    SetTitle("after-close"),
                ]
            if isinstance(event, PipeSendDropped):
                dropped.append(str(event.pipe))
                return [SetTitle("dropped:" + ",".join(dropped)), PipeSend(event.pipe, {})]
            return []

        def view():
            return Text("closed")
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        _init_and_render(proc)
        _send_event(proc, {"type": "directed_pipe_incoming", "pipe_id": "p",
                           "generation": 5, "peer_pane_id": 2})
        _send_event(proc, {"type": "pipe_closed", "pipe_id": "p", "generation": 5,
                           "reason": "peer_closed"})
        events = _render(proc, frame_id=2)
        assert _find_events(events, "pipe_send") == []
        assert _find_events(events, "fatal_error") == []
        assert "dropped:5,never-opened" in json.dumps(events)
        assert proc.poll() is None, "the app keeps running"
    finally:
        proc.kill()


def test_pipe_send_pipe_id_keyword_is_refused_naming_its_replacement():
    """Stint 1681: `PipeSend(pipe_id=...)` was removed; it fails loudly and
    names the new parameter."""
    from plexi_sdk.effects import PipeSend
    with pytest.raises(TypeError, match="pipe_id=.*was removed.*`pipe`"):
        PipeSend(pipe_id="p", payload={})
    assert PipeSend("p", {"n": 1}).pipe == "p"


def test_a_late_answer_never_rebinds_a_newer_request_for_the_name(tmp_path):
    """Stint 1681: two requests for one name overlap. Each answer carries
    that request's own waiting sends; only the newest request binds the
    name."""
    app = tmp_path / "pipe_overlap.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk.effects import PipeOpenDirected, PipeSend
        from plexi_sdk.events import PipeOpened
        from plexi_sdk.ui import Text

        def init(size, args):
            return [
                PipeOpenDirected("p", 7),
                PipeSend("p", {"for": "first"}),
                PipeOpenDirected("p", 8),
                PipeSend("p", {"for": "second"}),
            ]

        def update(event):
            if isinstance(event, PipeOpened) and event.handle == 21:
                return [PipeSend("p", {"after": "first answer"})]
            return []

        def view():
            return Text("overlap")
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        _init_and_render(proc)
        _send_event(proc, {"type": "directed_pipe_opened", "request_id": "pipe-1",
                           "pipe_id": "p", "generation": 21})
        events = _render(proc, frame_id=2)
        assert [(e["generation"], e["payload"]) for e in _find_events(events, "pipe_send")] == [
            (21, {"for": "first"}),
        ], "the name still waits on the newer request"
        _send_event(proc, {"type": "directed_pipe_opened", "request_id": "pipe-2",
                           "pipe_id": "p", "generation": 22})
        events = _render(proc, frame_id=3)
        assert [(e["generation"], e["payload"]) for e in _find_events(events, "pipe_send")] == [
            (22, {"for": "second"}), (22, {"after": "first answer"}),
        ]
    finally:
        proc.kill()


def test_ai_query_effect_wire_and_ai_response_event(tmp_path):
    """Stint 1450: AiQuery goes out as `ai_query` with the mode the plugin
    chose; the host's `ai_response` comes back as an AiResponse event."""
    app = tmp_path / "ai_asker.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk import state
        from plexi_sdk.effects import AiMessage, AiQuery, SetState
        from plexi_sdk.events import AiResponse
        from plexi_sdk.ui import Text

        def init(size, args):
            return [AiQuery("q1", "slow", "be brief", [
                AiMessage("user", "hi"), {"role": "assistant", "content": "yo"},
            ])]

        def update(event):
            if isinstance(event, AiResponse):
                return [SetState({"reply": f"{event.request_id}:{event.content}:"
                                  f"{event.tokens_in}:{event.tokens_out}:{event.error}"})]
            return []

        def view():
            return Text(state.get("reply", "none"))
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        events = _init_and_render(proc)
        assert _find_events(events, "ai_query") == [{
            "type": "ai_query",
            "request_id": "q1",
            "mode": "slow",
            "system": "be brief",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "yo"},
            ],
        }]
        _send_event(proc, {
            "type": "ai_response", "request_id": "q1", "content": "hello",
            "tokens_in": 5, "tokens_out": 2, "error": None,
        })
        assert "q1:hello:5:2:None" in json.dumps(_render(proc, frame_id=2))
    finally:
        proc.kill()


def test_pipe_message_event_dispatched_and_replies(tmp_path):
    app = tmp_path / "pipe_receiver.py"
    app.write_text(textwrap.dedent("""
        from plexi_sdk import state
        from plexi_sdk.effects import PipeSend, SetState
        from plexi_sdk.events import PipeMessage
        from plexi_sdk.ui import Text

        def init(size, args):
            return []

        def update(event):
            if isinstance(event, PipeMessage):
                return [
                    SetState({
                        "pipe_id": event.pipe_id,
                        "count": event.data["count"],
                        "handle": event.handle,
                    }),
                    PipeSend(event.pipe_id, {"ack": event.data["count"]}),
                ]
            return []

        def view():
            return Text(
                f"{state.get('pipe_id', '')}:{state.get('count', 0)}:{state.get('handle', 0)}"
            )
    """).lstrip())
    proc = _spawn_v3_app(app)
    try:
        _init_and_render(proc, frame_id=1)
        _send_event(proc, {
            "type": "directed_pipe_incoming",
            "pipe_id": "duplex.demo",
            "generation": 5,
            "peer_pane_id": 2,
        })
        _send_event(proc, {
            "type": "pipe_message",
            "pipe_id": "duplex.demo",
            "generation": 5,
            "payload": {"count": 3},
        })
        events = _render(proc, frame_id=2)
        sends = _find_events(events, "pipe_send")
        assert sends == [{
            "type": "pipe_send",
            "generation": 5,
            "payload": {"ack": 3},
        }]
        assert "duplex.demo:3:5" in json.dumps(events)
    finally:
        proc.kill()



class TestUnsupportedEffectsFailLoudly:
    """An effect the live runtime cannot execute must raise, never vanish."""

    def _run(self, tmp_path, effect_expr):
        return self._fatal(tmp_path, effect_expr)["message"]

    def _fatal(self, tmp_path, effect_expr):
        app = tmp_path / "app.py"
        app.write_text(
            "from plexi_sdk.effects import *\n"
            "from plexi_sdk.ui import Text\n"
            f"def init(size, args):\n    return [{effect_expr}]\n"
            "def update(event):\n    return []\n"
            "def view():\n    return Text('x')\n"
        )
        proc = _spawn_v3_app(app)
        try:
            proc.stdin.write(json.dumps({
                "type": "init", "plugin_id": "fail-loud", "workspace_root": "/tmp",
                "capabilities": [], "feature_flags": [], "protocol": "pgap/5",
                "width": 640.0, "height": 360.0,
            }) + "\n")
            proc.stdin.flush()
            proc.wait(timeout=10)
            # The refusal ends the run, so it arrives as the runtime's
            # structured `fatal_error` report rather than a stderr traceback.
            messages = [json.loads(line) for line in proc.stdout.read().splitlines()]
            fatal = next(m for m in messages if m.get("type") == "fatal_error")
            assert fatal["phase"] == "init"
            return fatal
        finally:
            if proc.poll() is None:
                proc.kill()

    def test_ai_query_with_a_malformed_message_is_refused(self, tmp_path):
        err = self._run(tmp_path, "AiQuery('r', 'fast', '', ['hi'])")
        assert "AiQuery messages[0] must be" in err

    def test_malformed_ai_message_keeps_prompt_out_of_the_fatal_report(self, tmp_path):
        # The host logs the fatal message and traceback, so prompt text must
        # not reach either. The marker is split in source so the traceback's
        # echoed plugin line cannot contain it.
        fatal = self._fatal(
            tmp_path,
            "AiQuery('r', 'fast', '', [AiMessage('user', 'ok'), "
            "{'role': 1, 'content': 'PROMPT-' + 'LEAK-MARKER'}])",
        )
        assert "PROMPT-LEAK-MARKER" not in fatal["message"]
        assert "PROMPT-LEAK-MARKER" not in fatal["traceback"]
        assert "AiQuery messages[1] must be" in fatal["message"]
        assert "dict" in fatal["message"]

    def test_unknown_effect_type_is_refused(self, tmp_path):
        err = self._run(tmp_path, "object()")
        assert "fail-loud" in err and "object" in err and "not a supported effect" in err
