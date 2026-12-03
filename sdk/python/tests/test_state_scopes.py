"""State scope tests for the v3 runtime (stint 0652).

An app declares its state scopes in the manifest; the host passes them to the
runtime in the init message (``state_scopes`` + per-scope ``states``). The
runtime addresses state by scope name, emits ``save_plugin_state`` with an
explicit ``scope``, and refuses a scope the app did not declare — never a
silent fallback to another scope's data.
"""

import json
import textwrap
from pathlib import Path

from test_v3_runtime_regression import (
    _collect_until,
    _find_events,
    _render,
    _spawn_v3_app,
)


def _init_scoped(proc, *, scopes=None, states=None, state=None):
    msg = {
        "type": "init",
        "plugin_id": "scope-test",
        "workspace_root": "/tmp",
        "capabilities": [],
        "feature_flags": [],
        "protocol": "pgap/5",
        "width": 640.0,
        "height": 360.0,
    }
    if scopes is not None:
        msg["state_scopes"] = scopes
    if states is not None:
        msg["states"] = states
    if state is not None:
        msg["state"] = state
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()
    return _collect_until(proc, "ready")


def _write_app(tmp_path: Path, init_effects: str, body: str = "") -> Path:
    app = tmp_path / "app.py"
    app.write_text(textwrap.dedent(f"""
        from plexi_sdk import state
        from plexi_sdk.effects import *
        from plexi_sdk.events import *
        from plexi_sdk.ui import Text

        {body}

        def init(size, args):
            return [{init_effects}]

        def update(event):
            return []

        def view():
            return Text("scopes")
    """))
    return app


def test_persist_default_scope_emits_first_declared_scope(tmp_path):
    app = _write_app(tmp_path, 'PersistState({"n": 1})')
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(proc, scopes=["context", "global"])
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["scope"] == "context", "default scope is the first declared"
        assert saves[0]["payload"] == {"n": 1}
    finally:
        proc.kill()


def test_persist_explicit_scope_targets_only_that_scope(tmp_path):
    app = _write_app(tmp_path, 'PersistState({"here": True}, scope="context")')
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(
            proc,
            scopes=["global", "context"],
            states={"global": {"g": 1}, "context": {"c": 1}},
        )
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["scope"] == "context"
        # The persisted snapshot is the context scope's merged map — the
        # global scope's keys must not bleed in.
        assert saves[0]["payload"] == {"c": 1, "here": True}
    finally:
        proc.kill()


def test_persist_does_not_include_pane_only_values(tmp_path):
    app = _write_app(
        tmp_path,
        'SetState({"draft": "typing", "saved": "local override"}), '
        'PersistState({"committed": True})',
    )
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(proc, states={"global": {"saved": "on disk"}})
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["payload"] == {"saved": "on disk", "committed": True}
    finally:
        proc.kill()


def test_todo_write_error_restores_the_durable_checklist(monkeypatch):
    from plexi_sdk import events, state, tools
    from plexi_sdk import _v3_runtime
    from plexi_sdk.effects import SetState

    monkeypatch.setattr(tools, "_REGISTRY", {})

    messages = []
    monkeypatch.setattr(_v3_runtime, "_emit", messages.append)

    todo = Path(__file__).resolve().parents[3] / "plugins/todo/todo.py"
    runtime = _v3_runtime.PluginRuntime(todo)
    unchecked = {"items": [{"id": "0000beef", "text": "buy milk", "done": False}]}
    runtime._handle_init({
        "protocol": "pgap/5",
        "state_scopes": ["context"],
        "states": {"context": unchecked},
    })
    runtime._apply_effects([SetState({"draft": "pane only"})])
    runtime._dispatch(events.UiAction(runtime._module.TOGGLE, item_key="0000beef"))
    assert runtime._module._items() == [{"id": "0000beef", "text": "buy milk", "done": True}]

    observed = []
    todo_update = runtime._module.update

    def update(event):
        if isinstance(event, events.StateChanged):
            observed.append((event.values["items"], state.get("items")))
        return todo_update(event)

    runtime._module.update = update
    runtime._handle_state_changed({
        "scope": "context",
        "source": "write_error",
        "error": "state directory is busy",
        "save_id": _find_events(messages, "save_plugin_state")[0]["save_id"],
        "state_generation": 0,
        "payload": unchecked,
    })
    assert observed == [(unchecked["items"], unchecked["items"])]
    assert runtime._module._items() == [{"id": "0000beef", "text": "buy milk", "done": False}]
    assert state.get("draft") == "pane only"


def test_scoped_state_reads_resolve_per_scope(tmp_path):
    app = _write_app(
        tmp_path,
        'PersistState({"echo": [state.get("k", scope="global"), state.get("k", scope="context")]})',
    )
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(
            proc,
            scopes=["global", "context"],
            states={"global": {"k": "g"}, "context": {"k": "c"}},
        )
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["payload"]["echo"] == ["g", "c"]
    finally:
        proc.kill()


def test_flat_state_init_key_is_ignored(tmp_path):
    """Init carries scope-keyed `states` only.

    Both host init payload builders (`python_init_payload` and the live pane
    send in `src/host/wasm_python.rs`) emit `states`; a flat `state` key is
    not part of the init wire shape and must not seed anything.
    """
    app = _write_app(tmp_path, 'PersistState({"bump": state.get("count", 0) + 1})')
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(proc, state={"count": 41})
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["scope"] == "global"
        assert saves[0]["payload"]["bump"] == 1
    finally:
        proc.kill()


def test_scoped_states_init_seeds_the_default_scope(tmp_path):
    app = _write_app(tmp_path, 'PersistState({"bump": state.get("count", 0) + 1})')
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(proc, states={"global": {"count": 41}})
        events += _render(proc)
        saves = _find_events(events, "save_plugin_state")
        assert len(saves) == 1
        assert saves[0]["scope"] == "global"
        assert saves[0]["payload"]["bump"] == 42
    finally:
        proc.kill()


def test_undeclared_scope_never_persists(tmp_path):
    app = _write_app(tmp_path, 'PersistState({"x": 1}, scope="context")')
    proc = _spawn_v3_app(app)
    try:
        events = _init_scoped(proc, scopes=["global"])
        try:
            events += _render(proc)
        except Exception:
            pass  # the raising update loop may kill the frame — that is fine
        saves = _find_events(events, "save_plugin_state")
        assert saves == [], "an undeclared scope must not emit a persist"
    finally:
        proc.kill()


def _todo(a_done: bool, b_done: bool) -> dict:
    return {"items": [
        {"id": "0000000a", "text": "A", "done": a_done},
        {"id": "0000000b", "text": "B", "done": b_done},
    ]}


def test_failed_save_does_not_rebase_a_dependent_todo_toggle(monkeypatch):
    from plexi_sdk import events, state, tools
    from plexi_sdk import _v3_runtime

    messages = []
    monkeypatch.setattr(tools, "_REGISTRY", {})
    monkeypatch.setattr(_v3_runtime, "_emit", messages.append)
    todo = Path(__file__).resolve().parents[3] / "plugins/todo/todo.py"
    runtime = _v3_runtime.PluginRuntime(todo)
    initial = _todo(False, False)
    runtime._handle_init({
        "protocol": "pgap/5",
        "state_scopes": ["context"],
        "states": {"context": initial},
        "state_bindings": {"context": "binding"},
        "state_revisions": {"context": "initial"},
        "state_generations": {"context": 3},
    })
    outcomes = []
    update = runtime._module.update

    def record(event):
        if isinstance(event, events.StateChanged):
            outcomes.append(event)
        return update(event)

    runtime._module.update = record
    runtime._dispatch(events.UiAction(runtime._module.TOGGLE, item_key="0000000a"))
    runtime._dispatch(events.UiAction(runtime._module.TOGGLE, item_key="0000000b"))
    saves = _find_events(messages, "save_plugin_state")
    assert len(saves) == 2
    assert saves[0]["expected_revision"] == saves[1]["expected_revision"] == "initial"
    assert saves[0]["payload"] == _todo(True, False)
    assert saves[1]["predecessor_save_id"] == saves[0]["save_id"]

    def reply(save, source, document, generation, revision, error=None):
        runtime._handle_state_changed({
            "scope": "context", "binding": "binding", "source": source,
            "save_id": save["save_id"], "error": error, "revision": revision,
            "state_generation": generation, "payload": document,
        })

    reply(saves[0], "write_error", initial, 3, "initial", "disk full")
    assert [event.source for event in outcomes] == ["write_error"]
    assert state.get("items") == initial["items"]

    runtime._dispatch(events.UiAction(runtime._module.TOGGLE, item_key="0000000b"))
    retry = _find_events(messages, "save_plugin_state")[-1]
    assert "predecessor_save_id" not in retry
    reply(saves[1], "conflict", initial, 3, "initial", "previous save failed")
    assert [event.source for event in outcomes] == ["write_error", "conflict"]
    assert outcomes[1].attempted == _todo(True, True)
    second_saved = _todo(False, True)
    assert retry["expected_revision"] == "initial"
    assert retry["payload"] == second_saved
    reply(retry, "saved", second_saved, 4, "saved")
    reply(saves[0], "write_error", initial, 3, "initial", "disk full")
    assert len(outcomes) == 3
    assert state.get("items") == second_saved["items"]

    runtime._dispatch(events.UiAction(runtime._module.TOGGLE, item_key="0000000a"))
    next_save = _find_events(messages, "save_plugin_state")[-1]
    assert next_save["expected_revision"] == "saved"
    assert next_save["payload"] == _todo(True, True)


def test_busy_result_resolves_by_id_and_keeps_earlier_optimistic_save(tmp_path, monkeypatch):
    from plexi_sdk import _v3_runtime, events, state
    from plexi_sdk.effects import PersistState

    messages = []
    outcomes = []
    monkeypatch.setattr(_v3_runtime, "_emit", messages.append)
    runtime = _v3_runtime.PluginRuntime(_write_app(tmp_path, ""))
    runtime._handle_init({
        "protocol": "pgap/5",
        "state_bindings": {"global": "binding"},
        "state_revisions": {"global": "missing"},
    })
    runtime._module.update = lambda event: outcomes.append(event)
    runtime._apply_effects([
        PersistState({"earlier": True}),
        PersistState({"refused": True}),
        PersistState({"dependent": True}),
    ])
    earlier, refused, dependent = _find_events(messages, "save_plugin_state")
    assert dependent["predecessor_save_id"] == refused["save_id"]

    busy = {"scope": "global", "source": "write_error", "code": "busy",
            "save_id": refused["save_id"], "error": "State save window is full.", "payload": None}
    runtime._handle_state_changed(busy)
    runtime._handle_state_changed(busy)
    changes = [event for event in outcomes if isinstance(event, events.StateChanged)]
    assert [event.save_id for event in changes] == [refused["save_id"]]
    assert changes[0].code == "busy"
    assert changes[0].attempted == {"refused": True}
    assert changes[0].values == {}
    assert state.get("earlier") is True
    assert state.get("refused") is None and state.get("dependent") is None

    runtime._handle_state_changed({
        "scope": "global", "binding": "binding", "source": "saved",
        "save_id": earlier["save_id"], "revision": "saved", "state_generation": 1,
        "payload": earlier["payload"],
    })
    assert state.get("earlier") is True
    assert state.get("refused") is None and state.get("dependent") is None


def test_save_flushes_preceding_effects_and_keeps_its_observation(tmp_path, monkeypatch):
    from plexi_sdk import _v3_runtime, state
    from plexi_sdk.effects import EmitEvent, PersistState

    messages = []
    monkeypatch.setattr(_v3_runtime, "_emit", messages.append)
    runtime = _v3_runtime.PluginRuntime(_write_app(tmp_path, ""))
    runtime._handle_init({
        "protocol": "pgap/5",
        "state_bindings": {"global": "binding"},
        "state_revisions": {"global": "missing"},
    })
    runtime._apply_effects([
        PersistState({"outbox": ["move"]}),
        EmitEvent("move", "player", "Moved", "game", "1"),
        PersistState({"outbox": []}),
    ])
    assert [m["type"] for m in messages] == [
        "ready", "save_plugin_state", "emit_event", "save_plugin_state",
    ]
    save, _, dependent = messages[1:]
    assert dependent["predecessor_save_id"] == save["save_id"]
    assert dependent["expected_revision"] == "missing"
    assert dependent["payload"] == {"outbox": []}
    runtime._handle_state_changed({
        "scope": "global", "binding": "binding", "source": "saved",
        "save_id": save["save_id"], "revision": "observed", "state_generation": 1,
        "payload": save["payload"],
    })
    assert state.get("outbox") == []
    runtime._apply_effects([PersistState({"extra": True})])
    next_save = messages[-1]
    assert next_save["predecessor_save_id"] == dependent["save_id"]
    assert next_save["expected_revision"] == "missing"
    assert next_save["payload"] == {"outbox": [], "extra": True}
