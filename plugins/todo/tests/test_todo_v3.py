from __future__ import annotations

import json

import plexi_sdk as sdk
from plexi_sdk import _v3_state
from plexi_sdk.effects import ExposeTools, PersistState, SetState, ToolResult
from plexi_sdk.events import KeyEvent, StateChanged, ToolCall, UiAction, UiValueChange

import todo


def _set_state(values: dict) -> None:
    raw = {key: b"" for key in values}
    _v3_state._state = sdk.StateSnapshot(values, raw)
    _v3_state._in_view = False


def _seeded(items: list | None = None, **ui) -> dict:
    return {"items": items or [], **todo.DEFAULT_UI_STATE, **ui}


def _item(text: str, done: bool = False, id: str = "") -> dict:
    return {"id": id or f"{abs(hash(text)) % 16**8:08x}", "text": text, "done": done}


def _document(effects: list) -> list[dict]:
    """The persisted item list: the whole state file's `items`."""
    effect = next(effect for effect in effects if isinstance(effect, PersistState))
    assert set(effect.data) == {"items"}, effect.data
    return effect.data["items"]


def _persisted_items(effects: list) -> list[dict]:
    return [{"text": i["text"], "done": i["done"]} for i in _document(effects)]


def _transient(effects: list) -> dict:
    effect = next(effect for effect in effects if isinstance(effect, SetState))
    return effect.data


def _tool(name: str, **arguments) -> ToolCall:
    return ToolCall("call-1", name, json.dumps(arguments), "assistant")


def _result(effects: list) -> dict:
    effect = next(effect for effect in effects if isinstance(effect, ToolResult))
    assert effect.error is None, effect.error
    assert effect.output_json is not None
    return json.loads(effect.output_json)


def _flatten(component) -> list[dict]:
    """Every node in the component's tree, parents before children."""
    out: list[dict] = []

    def walk(node) -> None:
        if not isinstance(node, dict):
            return
        out.append(node)
        for child in node.get("children") or []:
            walk(child)
        walk(node.get("child"))

    walk(component.to_node())
    return out


def test_add_toggle_and_delete_through_ui_actions() -> None:
    _set_state(_seeded())

    started = _transient(todo.update(KeyEvent("a")))
    assert started["adding"] is True
    assert not any(
        isinstance(e, PersistState) for e in todo.update(KeyEvent("a"))
    )

    _set_state(_seeded(adding=True))
    draft_effects = todo.update(UiValueChange(todo.DRAFT, "Write tests"))
    assert not any(isinstance(effect, PersistState) for effect in draft_effects)
    draft = _transient(draft_effects)
    assert draft["draft"] == "Write tests"

    _set_state(_seeded(adding=True, draft="Write tests"))
    added = todo.update(UiAction(todo.ADD))
    assert _persisted_items(added) == [{"text": "Write tests", "done": False}]
    ui = _transient(added)
    assert ui["adding"] is True and ui["draft"] == "Write tests"

    document = _document(added)
    _set_state(_seeded(document))
    toggled = todo.update(UiAction(todo.TOGGLE, item_key=document[0]["id"]))
    assert _persisted_items(toggled)[0]["done"] is True

    _set_state(_seeded(_document(toggled)))
    assert _persisted_items(todo.update(UiAction(todo.DELETE, item_key=document[0]["id"]))) == []


def test_form_submit_is_the_only_enter_path_and_escape_cancels() -> None:
    _set_state(_seeded(adding=True, draft="milk"))
    assert todo.update(KeyEvent("enter")) == []
    assert _persisted_items(todo.update(UiAction(todo.ADD))) == [
        {"text": "milk", "done": False}
    ]

    _set_state(_seeded(adding=True, draft="milk"))
    cancelled = todo.update(KeyEvent("escape"))
    assert not any(isinstance(e, PersistState) for e in cancelled)
    ui = _transient(cancelled)
    assert ui["adding"] is False


def test_selection_stays_in_range_after_delete() -> None:
    a, b = _item("a", id="aaaaaaaa"), _item("b", id="bbbbbbbb")
    _set_state(_seeded([a, b], selected_id=a["id"]))
    clicked = todo.update(UiValueChange(todo.SELECTION, b["id"]))
    assert _transient(clicked)["selected_id"] == b["id"]
    _set_state(_seeded([a, b], selected_id=b["id"]))
    deleted = todo.update(UiAction(todo.DELETE))
    assert _transient(deleted)["selected_id"] == a["id"]


def test_add_form_field_autofocuses_so_typing_starts_immediately() -> None:
    _set_state(_seeded(adding=True))
    inputs = [n for n in _flatten(todo.view()) if n.get("type") == "TextInput"]
    assert [n["autofocus"] for n in inputs] == [True]


def test_top_chrome_is_present_in_list_and_add_views() -> None:
    for adding in (False, True):
        _set_state(_seeded(adding=adding))
        root = todo.view().to_node()
        assert root["children"][0]["type"] == "surface_header"
        assert root["children"][0]["title"] == "Todo"


def test_add_and_cancel_render_as_one_action_row_not_stacked() -> None:
    _set_state(_seeded(adding=True, draft="x"))
    labels = [
        child["label"]
        for node in _flatten(todo.view())
        if node.get("type") == "row"
        for child in node["children"]
        if child.get("type") == "button"
    ]
    assert labels == ["Add", "Cancel"]


def test_assistant_tools_are_exposed_at_init() -> None:
    _set_state(_seeded())
    declared = next(e for e in todo.init((800, 600), []) if isinstance(e, ExposeTools))
    assert {tool.name for tool in declared.tools} == {
        "todo.list",
        "todo.add",
        "todo.set_done",
        "todo.remove",
    }
    assert {tool.name for tool in declared.tools if tool.read_only} == {"todo.list"}


def test_assistant_can_read_and_write_the_list() -> None:
    _set_state(_seeded())
    effects = todo.update(_tool("todo.add", text="from the assistant"))
    assert _result(effects) == {"count": 1}
    assert _persisted_items(effects) == [{"text": "from the assistant", "done": False}]

    _set_state(_seeded(_document(effects)))
    effects = todo.update(_tool("todo.set_done", id=_document(effects)[0]["id"], done=True))
    assert _result(effects)["done"] is True

    _set_state(_seeded(_document(effects)))
    listed = _result(todo.update(_tool("todo.list")))
    assert [(i["text"], i["done"]) for i in listed["items"]] == [("from the assistant", True)]
    assert listed["open"] == 0

    effects = todo.update(_tool("todo.remove", id=_document(effects)[0]["id"]))
    assert _result(effects) == {"removed": "from the assistant"}
    assert _persisted_items(effects) == []


def test_unknown_tool_id_is_an_error_naming_the_id_not_a_crash() -> None:
    _set_state(_seeded([_item("a", id="aaaaaaaa")]))
    for name, args in (("todo.remove", {}), ("todo.set_done", {"done": True})):
        effect = next(
            e for e in todo.update(_tool(name, id="nope", **args)) if isinstance(e, ToolResult)
        )
        assert effect.output_json is None
        assert "'nope'" in (effect.error or "")


def test_tools_address_items_by_id_and_have_no_index() -> None:
    a, b = _item("a", id="aaaaaaaa"), _item("b", id="bbbbbbbb")
    _set_state(_seeded([a, b]))
    declared = next(e for e in todo.init((80, 24), []) if isinstance(e, ExposeTools))
    for tool in declared.tools:
        assert "index" not in json.dumps(tool.__dict__, default=str)
    effects = todo.update(_tool("todo.set_done", id="bbbbbbbb", done=True))
    assert [(i["text"], i["done"]) for i in _document(effects)] == [("a", False), ("b", True)]
    effects = todo.update(_tool("todo.remove", id="bbbbbbbb"))
    assert [i["text"] for i in _document(effects)] == ["a"]


def test_external_state_change_repaints_without_repersisting() -> None:
    document = [_item("edited elsewhere", id="0000beef")]
    _set_state(_seeded())
    effects = todo.update(StateChanged(scope="context", values={"items": document}))
    assert not any(isinstance(e, PersistState) for e in effects)

    _set_state(_seeded(document))
    assert todo._items() == [{"id": "0000beef", "text": "edited elsewhere", "done": False}]


def test_state_file_error_surfaces_without_crashing() -> None:
    _set_state(_seeded())
    effects = todo.update(
        StateChanged(scope="context", values={}, error="not valid UTF-8")
    )
    assert not any(isinstance(e, PersistState) for e in effects)


def test_seeded_todos_list_renders_with_trailing_status() -> None:
    _seeded_items = [_item("Ship V1"), _item("Audit UX", True)]
    _set_state(_seeded(_seeded_items))
    root = todo.view().to_node()
    select_list = next(n for n in _flatten(todo.view()) if n.get("type") == "keyed_select_list")
    assert [(r["label"], r["detail"]) for r in select_list["items"]] == [
        ("○ Ship V1", "open"),
        ("✓ Audit UX", "done"),
    ]
    assert [r["key"] for r in select_list["items"]] == [r["id"] for r in _seeded_items]
    assert root["children"][0]["subtitle"] == "1 open · 2 total"



def test_add_keeps_an_unsaved_entry_until_its_retry_is_confirmed():
    _set_state(_seeded(adding=True, draft="keep this"))
    effects = todo.update(UiAction(todo.ADD))
    pending = _transient(effects)
    assert pending["adding"] and pending["draft"] == "keep this"

    _set_state(_seeded(**pending))
    failed = _transient(todo.update(StateChanged(
        scope="context", values={}, source="write_error",
        save_id=1, error="The disk is full.",
    )))
    _set_state(_seeded(**{**pending, **failed}))
    form = _flatten(todo.view())
    assert any(n.get("value") == "keep this" for n in form)
    assert any("The disk is full." in n.get("text", "") for n in form)
    failed_entry = next(n for n in form if n.get("label") == "Retry")
    retry = todo.update(UiAction(failed_entry["on_click"]))
    assert _persisted_items(retry) == [{"text": "keep this", "done": False}]

    _set_state(_seeded(_document(retry), **_transient(retry)))
    confirmed = _transient(todo.update(StateChanged(
        scope="context", values={"items": _document(retry)}, source="saved", save_id=2,
    )))
    assert confirmed["draft"] == "" and not confirmed["adding"]


def test_saved_add_leaves_newer_typing_in_the_form():
    _set_state(_seeded(adding=True, draft="first", draft_version=1))
    added = todo.update(UiAction(todo.ADD))
    _set_state(_seeded(**{**_transient(added), "draft": "second", "draft_version": 2}))
    result = todo.update(StateChanged(
        scope="context", values={"items": _document(added)}, source="saved", save_id=1,
    ))
    changes = _transient(result)
    assert changes["submissions"] == {}
    assert changes["entries"] == {}
    assert "draft" not in changes and "adding" not in changes


def test_busy_add_can_retry_after_earlier_saves_finish():
    document = []
    ui = {}
    snapshots = []
    for i in range(1, 18):
        _set_state(_seeded(document, **ui))
        effects = todo.update(_tool("todo.add", text=f"Item {i}"))
        document = _document(effects)
        snapshots.append(document)
        ui.update(_transient(effects))

    # The host refuses the seventeenth save while the preceding ones wait.
    document = snapshots[15]
    _set_state(_seeded(document, **ui))
    ui.update(_transient(todo.update(StateChanged(
        scope="context", values={}, source="write_error", save_id=17,
        error="The state save window is full. Retry the save.", code="busy",
    ))))
    _set_state(_seeded(document, **ui))
    nodes = _flatten(todo.view())
    assert any(n.get("text") == "Item 17 (unsaved)" for n in nodes)
    assert not any(n.get("text") == "Item 1 (unsaved)" for n in nodes)
    retry = next(n["on_click"] for n in nodes if n.get("label") == "Retry")

    for save_id, document in enumerate(snapshots[:16], 1):
        _set_state(_seeded(document, **ui))
        ui.update(_transient(todo.update(StateChanged(
            scope="context", values={"items": document}, source="saved", save_id=save_id,
        ))))
    _set_state(_seeded(document, **ui))
    effects = todo.update(UiAction(retry))
    document = _document(effects)
    assert _persisted_items(effects) == [
        {"text": i["text"], "done": i["done"]} for i in snapshots[16]
    ]
    ui.update(_transient(effects))
    _set_state(_seeded(document, **ui))
    confirmed = _transient(todo.update(StateChanged(
        scope="context", values={"items": document}, source="saved", save_id=18,
    )))
    assert confirmed["submissions"] == confirmed["entries"] == {}


def test_identical_pending_adds_settle_and_dismiss_by_entry():
    _set_state(_seeded(adding=True, draft="same", draft_version=1))
    first = todo.update(UiAction(todo.ADD))
    ui = {**_transient(first), "draft": "same", "draft_version": 2}
    _set_state(_seeded(_document(first), **ui))
    second = todo.update(UiAction(todo.ADD))
    assert len(_persisted_items(second)) == 2
    ui.update(_transient(second))
    _set_state(_seeded(_document(second), **ui))
    assert [n.get("text") for n in _flatten(todo.view())].count("Saving…") == 2

    ui.update(_transient(todo.update(StateChanged(
        scope="context", values={"items": _document(first)}, source="saved", save_id=1,
    ))))
    _set_state(_seeded(_document(first), **ui))
    ui.update(_transient(todo.update(StateChanged(
        scope="context", values={"items": _document(first)}, source="write_error",
        save_id=2, error="The disk is full.",
    ))))
    _set_state(_seeded(_document(first), **ui))
    nodes = _flatten(todo.view())
    assert [n.get("text") for n in nodes].count("same (unsaved)") == 1
    dismiss = next(n["on_click"] for n in nodes if n.get("label") == "Dismiss")
    ui.update(_transient(todo.update(UiAction(dismiss))))
    _set_state(_seeded(_document(first), **ui))
    texts = [n.get("text") for n in _flatten(todo.view())]
    assert "open" in texts and "Saving…" not in texts and "same (unsaved)" not in texts
    assert any(n.get("value") == "same" for n in _flatten(todo.view()))


def test_ids_are_minted_once_and_kept_with_bodies_across_edits():
    _set_state(_seeded(adding=True, draft="first"))
    added = _document(todo.update(UiAction(todo.ADD)))
    minted = added[0]["id"]
    assert len(minted) == 8 and int(minted, 16) >= 0
    assert "body" not in added[0]

    with_body = [{**added[0], "body": "line one\nline two"}, {"text": "no id yet", "done": False}]
    _set_state(_seeded(with_body))
    toggled = _document(todo.update(UiAction(todo.TOGGLE, item_key=minted)))
    assert toggled[0] == {"id": minted, "text": "first", "done": True, "body": "line one\nline two"}
    assert toggled[1]["id"] and toggled[1]["id"] != minted

    _set_state(_seeded(toggled, selected_id=minted))
    assert _document(todo.update(UiAction(todo.DELETE)))[0]["id"] == toggled[1]["id"]


def test_row_action_kept_across_a_reorder_toggles_the_row_it_was_rendered_for():
    a, b = _item("A", id="aaaaaaaa"), _item("B", id="bbbbbbbb")
    _set_state(_seeded([a, b]))
    select = next(n for n in _flatten(todo.view()) if n.get("type") == "keyed_select_list")
    kept = select["items"][1]  # B's row, kept from the first render
    assert kept["key"] == b["id"]
    _set_state(_seeded([b, a]))
    ui = _transient(todo.update(UiValueChange(todo.SELECTION, kept["key"])))
    _set_state(_seeded([b, a], **ui))
    toggled = _document(todo.update(UiAction(todo.TOGGLE, item_key=kept["key"])))
    assert {i["text"]: i["done"] for i in toggled} == {"A": False, "B": True}


def test_no_positional_select_callbacks_remain():
    _set_state(_seeded([_item("A"), _item("B")]))
    assert "todo:select:" not in json.dumps(todo.view().to_node())
    assert not hasattr(todo, "SELECT")


def test_item_written_without_an_id_is_minted_at_init_and_hidden_until_then():
    _set_state(_seeded([{"text": "by hand", "done": False}]))
    assert not any(n.get("type") == "keyed_select_list" and n["items"]
                   for n in _flatten(todo.view()))
    minted = _document(todo.init((80, 24), {}))
    assert len(minted[0]["id"]) == 8


def test_list_view_has_no_toolbar_buttons_and_keeps_the_footer_keys() -> None:
    _set_state(_seeded([_item("a", id="aaaaaaaa")]))
    types = [n.get("type") for n in _flatten(todo.view())]
    assert "Button" not in types and "Actions" not in types
    assert "footer_keys" in types


def test_delete_selects_the_row_that_took_its_place_then_the_previous_one() -> None:
    a, b, c = (_item(t, id=t * 8) for t in "abc")
    _set_state(_seeded([a, b, c], selected_id=a["id"]))
    assert _transient(todo.update(UiAction(todo.DELETE, item_key=a["id"])))["selected_id"] == b["id"]
    _set_state(_seeded([a, b, c], selected_id=c["id"]))
    assert _transient(todo.update(UiAction(todo.DELETE, item_key=c["id"])))["selected_id"] == b["id"]
    _set_state(_seeded([a], selected_id=a["id"]))
    assert _transient(todo.update(UiAction(todo.DELETE, item_key=a["id"])))["selected_id"] == ""


def _ids(items: list[dict]) -> list[str]:
    return [i["id"] for i in items]


def test_duplicate_whitespace_and_int_str_ids_are_repaired_not_refused():
    entries = [
        {"id": 1, "text": "int", "done": False},
        {"id": "1", "text": "str", "done": False},
        {"id": "  ", "text": "blank", "done": False},
        {"id": "x", "text": "x1", "done": False},
        {"id": "x", "text": "x2", "done": False},
    ]
    _set_state(_seeded(entries))
    shown = [n["key"] for n in _flatten(todo.view()) if n.get("type") == "keyed_select_list"
             for n in n["items"]]
    assert shown == ["1", "x"]  # holders to be re-minted wait for the save

    repaired = _document(todo.init((80, 24), []))
    assert [i["text"] for i in repaired] == ["int", "str", "blank", "x1", "x2"]
    assert repaired[0]["id"] == "1" and repaired[3]["id"] == "x"
    assert len(set(_ids(repaired))) == 5 and all(_ids(repaired))

    _set_state(_seeded(repaired))
    keys = [n["key"] for n in _flatten(todo.view()) if n.get("type") == "keyed_select_list"
            for n in n["items"]]
    assert keys == _ids(repaired)


def test_remint_logs_old_and_new_id(monkeypatch):
    lines: list[str] = []
    monkeypatch.setattr(todo.log, "info", lines.append)
    _set_state(_seeded([_item("a", id="dup"), _item("b", id="dup"), {"text": "c"}]))
    repaired = _document(todo.init((80, 24), []))
    assert any("'dup'" in l and repaired[1]["id"] in l for l in lines), lines
    assert any(l.startswith("todo: minted id") and repaired[2]["id"] in l for l in lines), lines


def test_unknown_item_keys_survive_a_toggle():
    item = {**_item("ship", id="aaaaaaaa"), "due": "2026-12-05", "tags": ["x"]}
    _set_state(_seeded([item]))
    toggled = _document(todo.update(UiAction(todo.TOGGLE, item_key="aaaaaaaa")))
    assert toggled == [{**item, "done": True}]
    _set_state(_seeded([item]))
    done = _document(todo.update(_tool("todo.set_done", id="aaaaaaaa", done=True)))
    assert done[0]["due"] == "2026-12-05"


def test_non_list_items_is_left_alone_and_warns(monkeypatch):
    warnings: list[str] = []
    monkeypatch.setattr(todo.log, "warn", warnings.append)
    _set_state(_seeded({"oops": 1}))
    effects = todo.init((80, 24), [])
    assert not any(isinstance(e, PersistState) for e in effects)
    assert any("not a list" in w for w in warnings), warnings
    changed = todo.update(StateChanged(scope="context", values={"items": {"oops": 1}}))
    assert not any(isinstance(e, PersistState) for e in changed)


def test_non_dict_entries_are_left_alone_and_warn(monkeypatch):
    warnings: list[str] = []
    monkeypatch.setattr(todo.log, "warn", warnings.append)
    _set_state(_seeded(["junk", {"text": "no id", "done": False}]))
    effects = todo.init((80, 24), [])
    assert not any(isinstance(e, PersistState) for e in effects)
    assert any("not objects" in w for w in warnings), warnings
