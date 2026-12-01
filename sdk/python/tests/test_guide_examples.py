"""The plugins `plexi plugin guide <topic>` prints (stint 1816).

Each example is run as a real plugin under PluginHarness, so an SDK symbol or
behavior it uses that no longer exists fails here. The CLI embeds the same files
(`src/cli/plugin_guide.rs`), and a Rust test there checks the manifest lines.
"""
import json
from pathlib import Path

import pytest

from plexi_sdk.testing import PluginHarness

EXAMPLES = Path(__file__).resolve().parents[1] / "examples"


def _harness(name: str, width: int = 800) -> PluginHarness:
    return PluginHarness(str(EXAMPLES / f"{name}.py"), width=width)


def _frame(h: PluginHarness) -> str:
    return json.dumps(h.run(1), ensure_ascii=False)


def _sent(h: PluginHarness, kind: str) -> list[dict]:
    return [event for event in h._events_seen if event.get("type") == kind]


def test_every_example_has_a_test():
    source = Path(__file__).read_text()
    for example in EXAMPLES.glob("*.py"):
        assert f'"{example.stem}"' in source, f"no test runs {example.name}"


@pytest.mark.parametrize("name", sorted(path.stem for path in EXAMPLES.glob("*.py")))
@pytest.mark.parametrize("width", [320, 800])
def test_every_example_renders_narrow_and_wide(name, width):
    with _harness(name, width) as h:
        assert "nodes" in _frame(h)


# ── http: pending, granted, denied, failed ──────────────────────────────────


def _fetch(h: PluginHarness) -> str:
    h.run(1)
    h.ui_action("fetch")
    h.run(1)
    return _sent(h, "http_request")[-1]["request_id"]


def test_http_waits_then_shows_the_reply():
    with _harness("http") as h:
        request_id = _fetch(h)
        assert "Waiting for the reply." in _frame(h)
        h._send({"type": "http_response", "request_id": request_id, "status": 200, "body": "Keep it simple."})
        frame = _frame(h)
        assert "Keep it simple." in frame and "Waiting" not in frame


@pytest.mark.parametrize("reply, shown", [
    ({"error": "net.http was denied for this request.", "refused": "net.http"},
     "Not allowed: net.http was denied for this request."),
    ({"error": "connection refused"}, "Request failed: connection refused"),
    ({"status": 503, "body": "busy"}, "Request failed: 503"),
])
def test_http_says_which_way_it_failed_and_can_ask_again(reply, shown):
    with _harness("http") as h:
        request_id = _fetch(h)
        h._send({"type": "http_response", "request_id": request_id, **reply})
        frame = _frame(h)
        assert shown in frame and "Waiting" not in frame
        assert _fetch(h) != request_id


def test_http_ignores_a_reply_it_did_not_ask_for():
    with _harness("http") as h:
        _fetch(h)
        h._send({"type": "http_response", "request_id": "other", "status": 200, "body": "stale"})
        assert "stale" not in _frame(h)


# ── list ────────────────────────────────────────────────────────────────────


def _row_action(h: PluginHarness, action: str, row: str) -> None:
    h._send({
        "type": "ui_action", "handler_id": action, "node_key": "tasks",
        "item_key": row, "action_id": action, "args": {},
    })


def test_list_acts_on_the_row_the_action_names():
    with _harness("list") as h:
        h.run(1)
        _row_action(h, "open", "Make it pass")
        assert "Opened: Make it pass" in _frame(h)
        _row_action(h, "remove", "Write the test")
        assert "Write the test" not in _frame(h)
        _row_action(h, "open", "Write the test")
        assert "Opened: Make it pass" in _frame(h)


def test_list_starts_from_restored_tasks():
    with _harness("list") as h:
        h._send({"type": "state_changed", "scope": "global", "source": "external", "payload": {"tasks": ["Buy milk"]}})
        frame = _frame(h)
        assert "Buy milk" in frame and "Write the test" not in frame


# ── form ────────────────────────────────────────────────────────────────────


def test_form_saves_on_enter_and_refuses_an_empty_name():
    with _harness("form") as h:
        h.run(1)
        h.text_submit("save")
        assert "Enter a name." in _frame(h)
        h.text_change("name", "Ada")
        h.text_submit("save")
        frame = _frame(h)
        assert "Name: Ada" in frame and "Enter a name." not in frame


def test_form_cancels_on_escape():
    with _harness("form") as h:
        h.run(1)
        h.text_change("name", "draft text")
        assert "draft text" in _frame(h)
        h.key("escape")
        frame = _frame(h)
        assert "draft text" not in frame and "Name: not set" in frame


# ── saved_state ─────────────────────────────────────────────────────────────


def _save(h: PluginHarness) -> dict:
    h.ui_action("add")
    h.run(1)
    return _sent(h, "save_plugin_state")[-1]


def _answer(h: PluginHarness, save: dict, source: str, payload: dict, error: "str | None" = None) -> None:
    h._send({
        "type": "state_changed", "scope": save["scope"], "source": source, "error": error,
        "save_id": save["save_id"], "payload": payload,
    })


def test_saved_state_starts_from_what_the_host_restored_and_saves_the_next_value():
    with _harness("saved_state") as h:
        h._send({"type": "state_changed", "scope": "global", "source": "external", "payload": {"count": 4}})
        assert "Count: 4" in _frame(h)
        save = _save(h)
        assert save["payload"] == {"count": 5}
        assert "Count: 5" in _frame(h)
        _answer(h, save, "saved", {"count": 5})
        assert "Count: 5" in _frame(h)


def test_saved_state_reports_a_failed_save_and_clears_it_on_the_next():
    with _harness("saved_state") as h:
        h.run(1)
        _answer(h, _save(h), "write_error", {}, error="disk full")
        frame = _frame(h)
        assert "disk full" in frame and "Count: 0" in frame
        save = _save(h)
        _answer(h, save, "saved", {"count": 1})
        frame = _frame(h)
        assert "disk full" not in frame and "Count: 1" in frame


# ── layout ──────────────────────────────────────────────────────────────────


def _side_by_side(h: PluginHarness) -> bool:
    return '"type": "Row"' in _frame(h)


def test_layout_stacks_when_narrow_and_goes_back_when_widened():
    with _harness("layout", 320) as narrow, _harness("layout", 800) as wide:
        assert _side_by_side(wide) and not _side_by_side(narrow)
        narrow._send({"type": "resize", "width": 800.0, "height": 600.0})
        assert _side_by_side(narrow)
