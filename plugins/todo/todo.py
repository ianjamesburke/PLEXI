#!/usr/bin/env python3
"""Todo — the reference PGAP app: every need is an SDK primitive, none is local.

Items live in this context's `[state]` JSON as ``{"items": [...]}``, which a
human or agent can edit directly (`plexi plugin state set todo`) while the pane
repaints. Each item is ``{"id": str, "text": str, "done": bool}`` plus an
optional multi-line ``"body": str``. Todo mints each id once (8 lowercase hex
characters, unique in the list) and never changes it; an item written without
an id, or one that repeats an earlier item's id, gets a fresh one at the next
save; keys Todo does not own are kept on every save. Rows are a keyed ``SelectList`` whose keys are
those ids, so every row action (click, Enter, d) names its item by id and
never by position. The host owns selection and arrow movement; Todo only
remembers the selected id. Selection, the add-form's open/closed flag, and its
draft text are process-local UI state and are never written to disk.
"""

from __future__ import annotations

import uuid
from typing import Any

from plexi_sdk import log, state, tools
from plexi_sdk.effects import PersistState, SetState, SetStatus, SetTitle
from plexi_sdk.events import KeyEvent, StateChanged, UiAction, UiValueChange
from plexi_sdk.ui import (
    Action,
    Actions,
    SurfaceHeader,
    Button,
    Column,
    Row,
    FooterKeys,
    FormField,
    ListItem,
    Scrollable,
    SelectList,
    Spacer,
    Text,
)

DEFAULT_UI_STATE: dict[str, Any] = {
    "selected_id": "",
    "adding": False,
    "draft": "",
}

ADD = "todo:add"
CANCEL = "todo:cancel"
DRAFT = "todo:draft"
TOGGLE = "todo:toggle"
DELETE = "todo:delete"
LIST = "todo-items"
SELECTION = "todo:selection"
RETRY = "todo:retry"
DISMISS = "todo:dismiss"


def _item(entry: dict) -> dict:
    """The entry as a Todo item; keys Todo does not own pass through untouched."""
    raw_id = entry.get("id")
    item = {
        **entry,
        "id": "" if raw_id is None else str(raw_id).strip(),
        "text": str(entry.get("text") or ""),
        "done": bool(entry.get("done")),
    }
    if not isinstance(item.get("body"), str):
        item.pop("body", None)
    return item


def _malformed() -> str:
    """What in the stored `items` Todo cannot read; empty when all of it is readable."""
    raw = state.get("items")
    if raw is None or (isinstance(raw, list) and all(isinstance(e, dict) for e in raw)):
        return ""
    if not isinstance(raw, list):
        return f"`items` is a {type(raw).__name__}, not a list"
    skipped = sum(1 for entry in raw if not isinstance(entry, dict))
    return f"{skipped} entries in `items` are not objects"


def _items() -> list[dict]:
    """Readable items. A blank id, or an id an earlier item already holds, shows
    as "" (hidden) with the old id remembered until the next save re-mints it."""
    raw = state.get("items")
    if not isinstance(raw, list):
        return []
    items = [_item(entry) for entry in raw if isinstance(entry, dict)]
    seen: set[str] = set()
    for item in items:
        if item["id"] in seen:
            item["_was"] = item["id"]
            item["id"] = ""
        elif item["id"]:
            seen.add(item["id"])
    return items


def _with_ids(items: list[dict]) -> list[dict]:
    """Give every item without an id a fresh one; kept ids never change."""
    taken = {item["id"] for item in items if item["id"]}
    for item in items:
        was = item.pop("_was", "")
        while not item["id"]:
            candidate = uuid.uuid4().hex[:8]
            if candidate not in taken:
                item["id"] = candidate
                taken.add(candidate)
                if was:
                    log.info(f"todo: re-minted duplicate id {was!r} as {candidate}")
                else:
                    log.info(f"todo: minted id {candidate}")
    return items


def _data() -> dict:
    items = _items()
    return {
        "items": items,
        "selected_id": _selected_id(items, str(state.get("selected_id", "") or "")),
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


def _selected_id(items: list, selected_id: str) -> str:
    """The selected id if it still names an item, else the first item's id."""
    if any(item["id"] == selected_id for item in items):
        return selected_id
    return items[0]["id"] if items else ""


def _index(items: list, item_id: str | None) -> int | None:
    if not item_id:
        return None
    return next((i for i, item in enumerate(items) if item["id"] == item_id), None)


def _status(data: dict) -> str:
    open_count = sum(1 for item in data["items"] if not item["done"])
    return f"{open_count} open · {len(data['items'])} total"


def _ui_effects(data: dict) -> list:
    """Selection/form change only — process-local, no disk write."""
    return [
        SetState({"selected_id": data["selected_id"], "adding": data["adding"], "draft": data["draft"]}),
        SetStatus(_status(data)),
    ]


def _item_effects(data: dict, *, entry_id: int | None = None) -> list:
    """The items changed: persist the whole list to disk."""
    items = _with_ids(data["items"])
    data["selected_id"] = _selected_id(items, data["selected_id"])
    # Every Todo persist goes through here. Count them in effect order to
    # match the SDK's save IDs, which start at 1 for each guest.
    save_id = data["next_save_id"]
    data["submissions"][save_id] = entry_id
    return [
        PersistState({"items": items}),
        SetState({
            "selected_id": data["selected_id"], "adding": data["adding"], "draft": data["draft"],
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
    log.info(f"todo: submitted item ({len(data['items'])} total)")
    return _item_effects(data, entry_id=entry_id)


def _remove(data: dict, index: int) -> dict:
    data["row_positions"] = {
        entry_id: position - (position > index)
        for entry_id, position in data["row_positions"].items()
        if position != index
    }
    removed = data["items"].pop(index)
    if removed["id"] == data["selected_id"] and data["items"]:
        data["selected_id"] = data["items"][min(index, len(data["items"]) - 1)]["id"]
    return removed


def _draft_entry(data: dict) -> tuple[int, dict] | None:
    return next(
        ((entry_id, entry) for entry_id, entry in data["entries"].items()
         if entry["draft_version"] == data["draft_version"]),
        None,
    )


@tools.tool("todo.list", "List every todo item with its done state.", read_only=True)
def _tool_list() -> dict:
    items = [item for item in _data()["items"] if item["id"]]
    return {"items": items, "open": sum(1 for i in items if not i["done"])}


@tools.tool("todo.add", "Add a todo item to this context's list.", {"text": str})
def _tool_add(text: str) -> tools.Reply:
    data = _data()
    effects = _submit_add(data, text.strip()) if text.strip() else []
    return tools.Reply({"count": len(data["items"])}, effects)


def _by_id(data: dict, item_id: str) -> int:
    index = _index(data["items"], item_id) if item_id else None
    if index is None:
        raise KeyError(f"no todo item with id {item_id!r}")
    return index


@tools.tool("todo.set_done", "Mark the todo item with this `id` done or not done.",
            {"id": str, "done": bool})
def _tool_set_done(id: str, done: bool) -> tools.Reply:
    data = _data()
    index = _by_id(data, id)
    data["items"][index]["done"] = done
    log.info(f"todo: item {id} done={done} via assistant")
    return tools.Reply({"text": data["items"][index]["text"], "done": done}, _item_effects(data))


@tools.tool("todo.remove", "Remove the todo item with this `id`.", {"id": str})
def _tool_remove(id: str) -> tools.Reply:
    data = _data()
    removed = _remove(data, _by_id(data, id))
    log.info(f"todo: removed item {id} via assistant")
    return tools.Reply({"removed": removed["text"]}, _item_effects(data))


def _repair(data: dict) -> list:
    """Save minted ids; leave a file Todo cannot fully read alone until the user acts."""
    if problem := _malformed():
        log.warn(f"todo: not saving, state left as written: {problem}")
        return []
    return _item_effects(data) if any(not item["id"] for item in data["items"]) else []


def init(size, args) -> list:
    data = _data()
    log.info("todo: ready")
    mint = _repair(data)
    return [SetTitle("Todo"), SetStatus(_status(data)), tools.expose(), *mint]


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
        effects = [SetState(changes), SetStatus(_status(data))]
        if not event.error:
            effects += _repair(data)
        return effects

    if isinstance(event, UiValueChange) and event.handler_id == SELECTION:
        if _index(data["items"], event.value) is None:
            return []
        data["selected_id"] = event.value
        return _ui_effects(data)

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

    if key == "a":
        data["adding"] = True
        data["draft"] = ""
        return _ui_effects(data)
    if action in (TOGGLE, DELETE):
        # A row action names its item; the `d` shortcut acts on the selection.
        item_id = event.item_key or data["selected_id"]
        index = _index(data["items"], item_id)
        if index is None:
            return []
        if action == TOGGLE:
            data["items"][index]["done"] = not data["items"][index]["done"]
            log.info(f"todo: toggled item {item_id}")
        else:
            _remove(data, index)
            log.info(f"todo: deleted item {item_id}")
        return _item_effects(data)
    return []


def view():
    data = _data()
    saving_positions = set(data["row_positions"].values())
    # An id-less item (written by hand) shows once the save below mints its id.
    shown = [
        (item, "Saving…" if index in saving_positions else "done" if item["done"] else "open")
        for index, item in enumerate(data["items"]) if item["id"]
    ]
    rows = [
        ListItem(
            item["id"],
            f"{'✓' if item['done'] else '○'} {item['text'] or '(untitled)'}",
            detail=status,
            actions=[Action(TOGGLE, "Toggle"), Action(DELETE, "Delete")],
        )
        for item, status in shown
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

    error = [Text(data["save_error"])] if data["save_error"] else []
    if data["adding"]:
        # The form owns the keyboard, so the items are read-only text here: a
        # keyed list would claim the pane's default focus from the field.
        checklist = [
            Row([Text("✓" if item["done"] else "○"), Text(item["text"]), Text(status, size=13.0)])
            for item, status in shown
        ]
        listing = [Scrollable(Column([*pending_rows, *checklist]))] if pending_rows else checklist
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

    checklist = [SelectList(
        rows, key=LIST, initial_selection=data["selected_id"] or None,
        on_selection_change=SELECTION, shortcuts={"d": DELETE},
    )] if rows else []
    listing = [Scrollable(Column([*pending_rows, *checklist]))] if pending_rows else checklist
    return Column([
        SurfaceHeader("Todo", _status(data)),
        *error,
        *(listing or [Text("Nothing yet — press a to add an item.", size=13.0)]),
        Spacer(grow=True),
        FooterKeys([("↑/↓", "select"), ("↩", "toggle"), ("a", "add"), ("d", "delete")]),
    ], grow=True)
