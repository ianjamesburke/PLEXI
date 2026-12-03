#!/usr/bin/env python3
"""Todo — the reference PGAP app: every need is an SDK primitive, none is local.

Items live in this context's `[state]` JSON as ``{"items": [...]}``, which a
human or agent can edit directly (`plexi plugin state set todo`) while the pane
repaints. Each item is ``{"id": str, "text": str, "done": bool}`` plus an
optional multi-line ``"body": str``. Todo mints each id once (8 lowercase hex
characters, unique in the list) and never changes it; an item written without
an id gets one at the next save. Selection, the add-form's open/closed flag,
and its draft text are process-local UI state and are never written to disk.
"""

from __future__ import annotations

import uuid
from typing import Any

from plexi_sdk import log, state, tools
from plexi_sdk.effects import PersistState, SetState, SetStatus, SetTitle
from plexi_sdk.events import KeyEvent, StateChanged, UiAction, UiValueChange
from plexi_sdk.ui import (
    Actions,
    SurfaceHeader,
    Button,
    Column,
    FooterKeys,
    FormField,
    Scrollable,
    SelectList,
    Spacer,
    Text,
)

DEFAULT_UI_STATE: dict[str, Any] = {
    "selected": 0,
    "adding": False,
    "draft": "",
}

ADD = "todo:add"
CANCEL = "todo:cancel"
DRAFT = "todo:draft"
START = "todo:start"
TOGGLE = "todo:toggle"
DELETE = "todo:delete"
SELECT = "todo:select"
RETRY = "todo:retry"
DISMISS = "todo:dismiss"


def _item(entry: dict) -> dict:
    item = {
        "id": str(entry.get("id") or ""),
        "text": str(entry.get("text") or ""),
        "done": bool(entry.get("done")),
    }
    if isinstance(entry.get("body"), str):
        item["body"] = entry["body"]
    return item


def _items() -> list[dict]:
    raw = state.get("items")
    if not isinstance(raw, list):
        return []
    return [_item(entry) for entry in raw if isinstance(entry, dict)]


def _with_ids(items: list[dict]) -> list[dict]:
    """Give every item without an id a fresh one; existing ids never change."""
    taken = {item["id"] for item in items if item["id"]}
    for item in items:
        while not item["id"]:
            candidate = uuid.uuid4().hex[:8]
            if candidate not in taken:
                item["id"] = candidate
                taken.add(candidate)
    return items


def _data() -> dict:
    items = _items()
    return {
        "items": items,
        "selected": _clamp(items, int(state.get("selected", 0) or 0)),
        "adding": bool(state.get("adding", False)),
        "draft": str(state.get("draft", "") or ""),
        "draft_version": state.get("draft_version", 0),
        "submissions": dict(state.get("submissions", {})),
        "next_save_id": state.get("next_save_id", 1),
        "entries": dict(state.get("entries", {})),
        "next_entry": state.get("next_entry", 1),
        "row_positions": (
            dict(state.get("row_positions", {}))
            if state.get("projected_items") == state.get("items") else {}
        ),
        "save_error": state.get("save_error", ""),
    }


def _clamp(items: list, selected: int) -> int:
    return max(0, min(selected, len(items) - 1)) if items else 0


def _status(data: dict) -> str:
    open_count = sum(1 for item in data["items"] if not item["done"])
    return f"{open_count} open · {len(data['items'])} total"


def _ui_effects(data: dict) -> list:
    """Selection/form change only — process-local, no disk write."""
    data["selected"] = _clamp(data["items"], data["selected"])
    return [
        SetState({"selected": data["selected"], "adding": data["adding"], "draft": data["draft"]}),
        SetStatus(_status(data)),
    ]


def _item_effects(data: dict, *, entry_id: int | None = None) -> list:
    """The items changed: persist the whole list to disk."""
    data["selected"] = _clamp(data["items"], data["selected"])
    items = _with_ids(data["items"])
    # Every Todo persist goes through here. Count them in effect order to
    # match the SDK's save IDs, which start at 1 for each guest.
    save_id = data["next_save_id"]
    data["submissions"][save_id] = entry_id
    return [
        PersistState({"items": items}),
        SetState({
            "selected": data["selected"], "adding": data["adding"], "draft": data["draft"],
            "submissions": data["submissions"], "next_save_id": save_id + 1, "save_error": "",
            "entries": data["entries"], "next_entry": data["next_entry"],
            "row_positions": data["row_positions"], "projected_items": items,
        }),
        SetStatus(_status(data)),
    ]


def _submit_add(
    data: dict, text: str, *, draft_version: int | None = None, entry_id: int | None = None,
) -> list:
    if entry_id is None:
        entry_id = data["next_entry"]
        data["next_entry"] += 1
    data["entries"][entry_id] = {"text": text, "draft_version": draft_version, "error": None}
    data["row_positions"][entry_id] = len(data["items"])
    data["items"].append({"id": "", "text": text, "done": False})
    data["selected"] = len(data["items"]) - 1
    log.info(f"todo: submitted item ({len(data['items'])} total)")
    return _item_effects(data, entry_id=entry_id)


def _remove(data: dict, index: int) -> dict:
    data["row_positions"] = {
        entry_id: position - (position > index)
        for entry_id, position in data["row_positions"].items()
        if position != index
    }
    return data["items"].pop(index)


def _draft_entry(data: dict) -> tuple[int, dict] | None:
    return next(
        ((entry_id, entry) for entry_id, entry in data["entries"].items()
         if entry["draft_version"] == data["draft_version"]),
        None,
    )


@tools.tool("todo.list", "List every todo item with its done state.", read_only=True)
def _tool_list() -> dict:
    data = _data()
    return {"items": data["items"], "open": sum(1 for i in data["items"] if not i["done"])}


@tools.tool("todo.add", "Add a todo item to this context's list.", {"text": str})
def _tool_add(text: str) -> tools.Reply:
    data = _data()
    effects = _submit_add(data, text.strip()) if text.strip() else []
    return tools.Reply({"count": len(data["items"])}, effects)


@tools.tool("todo.set_done", "Mark the todo item at `index` done or not done.",
            {"index": int, "done": bool})
def _tool_set_done(index: int, done: bool) -> tools.Reply:
    data = _data()
    if not 0 <= index < len(data["items"]):
        raise IndexError(f"no todo item at index {index} ({len(data['items'])} items)")
    data["items"][index]["done"] = done
    log.info(f"todo: item {index} done={done} via assistant")
    return tools.Reply({"text": data["items"][index]["text"], "done": done}, _item_effects(data))


@tools.tool("todo.remove", "Remove the todo item at `index`.", {"index": int})
def _tool_remove(index: int) -> tools.Reply:
    data = _data()
    if not 0 <= index < len(data["items"]):
        raise IndexError(f"no todo item at index {index} ({len(data['items'])} items)")
    removed = _remove(data, index)
    log.info(f"todo: removed item {index} via assistant")
    return tools.Reply({"removed": removed["text"]}, _item_effects(data))


def init(size, args) -> list:
    data = _data()
    log.info("todo: ready")
    return [SetTitle("Todo"), SetStatus(_status(data)), tools.expose()]


def update(event) -> list:
    handled = tools.dispatch(event)
    if handled is not None:
        return handled

    data = _data()
    if isinstance(event, StateChanged):
        changes = {}
        entry = None
        if event.save_id in data["submissions"]:
            entry_id = data["submissions"].pop(event.save_id)
            changes["submissions"] = data["submissions"]
            entry = data["entries"].get(entry_id)
            if entry is not None:
                if event.source == "saved":
                    del data["entries"][entry_id]
                    if entry["draft_version"] == data["draft_version"]:
                        changes.update(adding=False, draft="")
                else:
                    data["entries"][entry_id] = {**entry, "error": event.error or "Could not save."}
                data["row_positions"].pop(entry_id, None)
                changes.update(entries=data["entries"], row_positions=data["row_positions"])
        if event.source == "retarget":
            changes["row_positions"] = {}
        if event.error:
            log.warn(f"todo: state save or refresh failed: {event.error}")
            if entry is None:
                changes["save_error"] = event.error
        return [SetState(changes), SetStatus(_status(data))]

    if isinstance(event, UiValueChange) and event.handler_id == DRAFT:
        return [SetState({"draft": event.value, "draft_version": data["draft_version"] + 1})]

    action = event.handler_id if isinstance(event, UiAction) else None
    key = event.key if isinstance(event, KeyEvent) and event.pressed else None

    if action and action.startswith((f"{RETRY}:", f"{DISMISS}:")):
        verb, _, suffix = action.rpartition(":")
        entry_id = int(suffix) if suffix.isdecimal() else 0
        entry = data["entries"].get(entry_id)
        if not entry or not entry["error"]:
            return []
        if verb == RETRY:
            return _submit_add(
                data, entry["text"], draft_version=entry["draft_version"], entry_id=entry_id,
            )
        del data["entries"][entry_id]
        return [SetState({"entries": data["entries"]})]

    if action == ADD:
        if not data["adding"] or not data["draft"].strip():
            return []
        matched = _draft_entry(data)
        if matched is not None:
            entry_id, entry = matched
            if not entry["error"]:
                return []
            return _submit_add(
                data, entry["text"], draft_version=entry["draft_version"], entry_id=entry_id,
            )
        return _submit_add(data, data["draft"].strip(), draft_version=data["draft_version"])
    if action == CANCEL or (data["adding"] and key == "escape"):
        data["adding"] = False
        data["draft"] = ""
        return _ui_effects(data)
    if data["adding"]:
        return []

    if action and action.startswith(f"{SELECT}:"):
        try:
            idx = int(action.removeprefix(f"{SELECT}:"))
        except ValueError:
            return []
        data["selected"] = _clamp(data["items"], idx)
        log.info(f"todo: selected item {data['selected']} via click")
        return _ui_effects(data)

    if action == START or key == "a":
        data["adding"] = True
        data["draft"] = ""
        return _ui_effects(data)
    if action == TOGGLE or key == "space":
        if not data["items"]:
            return []
        item = data["items"][data["selected"]]
        item["done"] = not item["done"]
        return _item_effects(data)
    if action == DELETE or key == "d":
        if not data["items"]:
            return []
        _remove(data, data["selected"])
        return _item_effects(data)
    if key in ("up", "k"):
        data["selected"] = _clamp(data["items"], data["selected"] - 1)
        return _ui_effects(data)
    if key in ("down", "j"):
        data["selected"] = _clamp(data["items"], data["selected"] + 1)
        return _ui_effects(data)
    return []


def view():
    data = _data()
    saving_positions = set(data["row_positions"].values())
    rows = [
        {
            "name": item["text"],
            "leading": "✓" if item["done"] else "○",
            "trailing": "Saving…" if index in saving_positions else "done" if item["done"] else "open",
        }
        for index, item in enumerate(data["items"])
    ]
    pending_rows: list = []
    for entry_id, entry in data["entries"].items():
        if entry["error"]:
            pending_rows.append(Column([
                Text(f"{entry['text']} (unsaved)"),
                Text(entry["error"], size=13.0),
                Actions([
                    Button("Retry", f"{RETRY}:{entry_id}", style="primary"),
                    Button("Dismiss", f"{DISMISS}:{entry_id}", style="ghost"),
                ]),
            ]))
        elif entry_id not in data["row_positions"]:
            pending_rows.append(Text(f"{entry['text']} · Saving…"))

    checklist = [SelectList(rows, selected_idx=data["selected"], on_select=SELECT)] if rows else []
    listing = [Scrollable(Column([*pending_rows, *checklist]))] if pending_rows else checklist
    error = [Text(data["save_error"])] if data["save_error"] else []
    if data["adding"]:
        matched = _draft_entry(data)
        saving = matched is not None and matched[1]["error"] is None
        return Column([
            SurfaceHeader("Todo", "New item"),
            FormField("todo-draft", "Item", placeholder="What needs doing?",
                      value=data["draft"], autofocus=True,
                      on_change=DRAFT, on_submit=ADD),
            Actions([Button("Add", ADD, style="primary", disabled=saving or not data["draft"].strip()),
                     Button("Cancel", CANCEL, style="ghost")]),
            *error,
            *listing,
            Spacer(grow=True),
            FooterKeys([("↩", "add"), ("esc", "cancel")]),
        ], grow=True)

    return Column([
        SurfaceHeader("Todo", _status(data)),
        *error,
        *(listing or [Text("Nothing yet — press a to add an item.", size=13.0)]),
        Spacer(grow=True),
        Actions([Button("Add item", START, style="primary"),
                 Button("Toggle", TOGGLE, disabled=not rows),
                 Button("Delete", DELETE, style="danger", disabled=not rows)]),
        FooterKeys([("↑/↓", "select"), ("space", "toggle"), ("a", "add"), ("d", "delete")]),
    ], grow=True)
