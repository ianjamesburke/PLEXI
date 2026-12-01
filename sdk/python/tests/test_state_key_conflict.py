"""One key belongs to SetState or to PersistState, never both (stint 1885).

A pane value hides the saved value under the same key, so `state.get` would
keep showing it after an outside edit or the plugin's own save. The runtime
reports an error naming the key and the scope instead.
"""

import json
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

from plexi_sdk import _v3_runtime, state
from plexi_sdk.effects import PersistState, SetState
from plexi_sdk.testing import PluginHarness

SDK_PATH = str(Path(__file__).resolve().parents[1])
SCOPES = ["global", "context"]


def _write_plugin(tmp_path, init: str, update: str = "") -> Path:
    path = tmp_path / "main.py"
    path.write_text(textwrap.dedent(f"""
        from plexi_sdk import component, state
        from plexi_sdk.effects import *
        from plexi_sdk.events import *
        from plexi_sdk.ui import Text

        def init(size, args):
            return [{init}]

        def update(event):
            return [{update}] if isinstance(event, KeyEvent) else []

        def view():
            return Text("ok")
    """))
    return path


def _run(plugin: Path, *, scopes=SCOPES, states=None) -> list[dict]:
    """Boot the plugin, press a key, render, and return every message it sent."""
    script = [
        {
            "type": "init", "protocol": "pgap/5", "plugin_id": "conflict-test",
            "workspace_root": "/tmp", "capabilities": [], "feature_flags": [],
            "size": [320.0, 240.0], "state_scopes": scopes, "states": states or {},
        },
        {"type": "key", "key": "a", "pressed": True, "modifiers": {}},
        {"type": "render", "frame_id": 1},
        {"type": "shutdown"},
    ]
    proc = subprocess.run(
        [sys.executable, "-m", "plexi_sdk._v3_process", str(plugin)],
        input="".join(json.dumps(line) + "\n" for line in script),
        capture_output=True, text=True, timeout=30,
        env={**os.environ, "PYTHONPATH": SDK_PATH},
    )
    assert "Traceback" not in proc.stderr, proc.stderr
    return [json.loads(line) for line in proc.stdout.splitlines()]


def _of_type(messages, *kinds):
    return [message for message in messages if message["type"] in kinds]


def _assert_refused(messages, *, key, scope, phase):
    error, = _of_type(messages, "fatal_error", "plugin_error")
    # Only a failed start ends the plugin.
    assert error["type"] == ("fatal_error" if phase == "init" else "plugin_error")
    assert error["exception"] == "StateKeyConflictError"
    assert error["phase"] == phase
    assert error["file"] == "main.py" and error["line"]
    assert key in error["message"] and f"scope '{scope}'" in error["message"]
    refusal, = [m for m in _of_type(messages, "log") if m["level"] == "info"]
    assert key in refusal["message"] and f"scope '{scope}'" in refusal["message"]
    assert bool(_of_type(messages, "frame_done")) == (phase == "update")


@pytest.mark.parametrize("declared", [None, *SCOPES])
@pytest.mark.parametrize("first, second", [
    ("SetState", "PersistState"), ("PersistState", "SetState"),
])
def test_one_key_in_both_layers_fails_in_the_update_that_adds_the_second(
    tmp_path, declared, first, second
):
    messages = _run(_write_plugin(
        tmp_path,
        f'{first}({{"k": 1}}, scope={declared!r})',
        f'{second}({{"k": 2}}, scope={declared!r})',
    ))
    _assert_refused(messages, key="'k'", scope=declared or SCOPES[0], phase="update")


@pytest.mark.parametrize("effects", [
    'SetState({"k": 1}), PersistState({"k": 2})',
    'PersistState({"k": 2}), SetState({"k": 1})',
])
def test_one_key_in_both_layers_fails_within_one_effect_list(tmp_path, effects):
    messages = _run(_write_plugin(tmp_path, effects))
    _assert_refused(messages, key="'k'", scope="global", phase="init")


def test_default_scope_and_its_name_are_one_scope(tmp_path):
    messages = _run(_write_plugin(
        tmp_path, 'SetState({"k": 1}), PersistState({"k": 2}, scope="global")',
    ))
    _assert_refused(messages, key="'k'", scope="global", phase="init")


def test_the_harness_reports_the_conflict_to_the_author(tmp_path):
    plugin = _write_plugin(tmp_path, 'PersistState({"k": 1})', 'SetState({"k": 2})')
    with PluginHarness(plugin) as harness:
        harness.run()
        with pytest.raises(RuntimeError, match="SetState and PersistState.*'k'.*scope 'global'"):
            harness.key("a")
            harness.run()


@pytest.mark.parametrize("effects, saved", [
    # The save that reveals the mistake is still the plugin's data.
    ('SetState({"k": 1}), PersistState({"k": 2})', [{"disk": 0, "k": 2}]),
    # So is a save listed after the mistake.
    (
        'PersistState({"k": 2}), SetState({"k": 1}), PersistState({"other": 3})',
        [{"disk": 0, "k": 2}, {"disk": 0, "k": 2, "other": 3}],
    ),
])
def test_every_save_in_the_list_reaches_the_host_before_the_error(tmp_path, effects, saved):
    messages = _run(_write_plugin(tmp_path, effects), states={"global": {"disk": 0}})
    saves = _of_type(messages, "save_plugin_state")
    assert [save["payload"] for save in saves] == saved
    kinds = [message["type"] for message in messages]
    assert max(i for i, k in enumerate(kinds) if k == "save_plugin_state") < kinds.index("fatal_error")


def test_the_other_effects_in_the_list_keep_their_order(tmp_path):
    messages = _run(_write_plugin(
        tmp_path,
        'PersistState({"k": 1})',
        'SetTitle("before"), SetState({"k": 2}), SetTitle("after"), PersistState({"other": 3})',
    ))
    title, save = "set_title", "save_plugin_state"
    sent = _of_type(messages, title, save, "plugin_error")
    assert [m["type"] for m in sent] == [save, title, title, save, "plugin_error"]
    assert [m["title"] for m in _of_type(sent, title)] == ["before", "after"]
    assert sent[3]["payload"] == {"k": 1, "other": 3}


def test_a_conflict_is_reported_exactly_like_any_exception_in_update(tmp_path):
    conflict = _run(_write_plugin(tmp_path, 'PersistState({"k": 1})', 'SetState({"k": 2})'))
    ordinary = _run(_write_plugin(tmp_path, 'PersistState({"k": 1})', "1 / 0"))

    # The line is left out: 1 / 0 raises inside update, a conflict after it.
    def outline(messages):
        return [
            (m["type"], m.get("phase"), m.get("file"))
            for m in messages if m["type"] != "log"
        ]

    assert outline(conflict) == outline(ordinary)


@pytest.mark.parametrize("effects", [
    'SetState({"k": 1}, scope="global"), PersistState({"k": 2}, scope="context")',
    'SetState({"draft": 1}), PersistState({"k": 2}), SetState({"draft": 3})',
    # Independent component values share one reserved key.
    'component("a").set("x", 1), component("b").set("x", 2, persist=True)',
    'component("a").set("x", 1), component("a").set("y", 2, persist=True)',
])
def test_separate_keys_stay_allowed(tmp_path, effects):
    messages = _run(_write_plugin(tmp_path, effects))
    assert not _of_type(messages, "fatal_error", "plugin_error")
    assert _of_type(messages, "frame_done")


def test_one_component_value_in_both_layers_fails(tmp_path):
    messages = _run(_write_plugin(
        tmp_path, 'component("a").set("x", 1), component("a").set("x", 2, persist=True)',
    ))
    _assert_refused(messages, key="component 'a' value 'x'", scope="global", phase="init")


def test_set_state_over_a_loaded_key_the_plugin_never_persists_is_allowed(tmp_path):
    """Seeds, hand-edited files and files written before stint 1400 carry pane
    keys. The data in a file is not the author's mistake."""
    messages = _run(
        _write_plugin(tmp_path, 'SetState({"k": 1}), PersistState({"other": 2})'),
        states={"global": {"k": "in the file"}},
    )
    assert not _of_type(messages, "fatal_error", "plugin_error")
    save, = _of_type(messages, "save_plugin_state")
    assert save["payload"] == {"k": "in the file", "other": 2}


def _runtime(tmp_path, monkeypatch, scope):
    monkeypatch.setattr(_v3_runtime, "_emit", lambda message: None)
    runtime = _v3_runtime.PluginRuntime(_write_plugin(tmp_path, ""))
    runtime._handle_init({
        "protocol": "pgap/5", "state_scopes": SCOPES,
        "states": {scope: {"k": "on disk"}},
    })
    runtime._apply_effects([PersistState({"k": "mine"}, scope=scope)])
    runtime._handle_state_changed({
        "scope": scope, "source": "saved", "save_id": 1,
        "state_generation": 0, "payload": {"k": "mine"},
    })
    refused, = runtime._apply_effects([SetState({"k": "temporary"}, scope=scope)])
    assert "'k'" in str(refused) and f"scope '{scope}'" in str(refused)
    return runtime


@pytest.mark.parametrize("scope", SCOPES)
def test_a_refused_value_never_hides_an_outside_edit(tmp_path, monkeypatch, scope):
    runtime = _runtime(tmp_path, monkeypatch, scope)
    runtime._handle_state_changed({
        "scope": scope, "source": "external",
        "state_generation": 1, "payload": {"k": "outside edit"},
    })
    runtime._set_state(in_view=False)
    assert state.get("k", scope=scope) == "outside edit"


@pytest.mark.parametrize("scope", SCOPES)
def test_a_refused_value_never_hides_the_plugins_own_save(tmp_path, monkeypatch, scope):
    runtime = _runtime(tmp_path, monkeypatch, scope)
    runtime._apply_effects([PersistState({"k": "mine again"}, scope=scope)])
    assert state.get("k", scope=scope) == "mine again"
