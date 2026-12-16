"""Follow a handoff across workers without treating a role as an authority."""
from dataclasses import asdict
from typing import Any

from plexi_sdk import log, state
from plexi_sdk.effects import CloseSelf, FocusAgentPane, ReadAgentTree, SetState, SetTitle
from plexi_sdk.events import AgentTreeChanged, KeyEvent, UiAction, UiValueChange
from plexi_sdk.ui import (
    Action, BadgeColor, Component, FooterKeys, ListItem, SelectList, Spacer, Text, ViewRoot,
)

Row = dict[str, Any]
TITLE = "Follow the work"
ASKS = ("person", "permission", "pane")


def init(size, args) -> list:
    log.info("Follow the work opened, requesting a context watch")
    return [SetTitle(TITLE), ReadAgentTree(watch=True)]


def _name(row: Row) -> str:
    return row.get("title") or row.get("role") or f"Pane {row['pane_id']}"


def _path(row: Row, index: dict[int, Row]) -> str:
    names, seen = [], set()
    while row and row["pane_id"] not in seen:
        seen.add(row["pane_id"])
        names.append(_name(row))
        row = index.get(row.get("parent_pane_id") or -1, {})
    return "  ›  ".join(reversed(names))


def _key(row: Row) -> str:
    return f"pane:{row['pane_id']}"


def _group(row: Row) -> str:
    return f"work:{row['work_ref']}" if row.get("work_ref") else _key(row)


def _status(rows: list[Row]) -> tuple[str, BadgeColor]:
    if any(r.get("attention") == "permission" for r in rows):
        return "Permission in Needs you", "warning"
    if any(r.get("attention") == "person" for r in rows):
        return "Your decision", "warning"
    if any(r.get("attention") == "pane" for r in rows):
        return "Check agent pane", "warning"
    if any(r.get("attention") == "parent" for r in rows):
        return "Waiting for parent", "accent"
    if any(r["state"] in ("failed", "exited_unreported", "interrupted") for r in rows):
        return "Check interruption", "danger"
    if any(r["state"] == "blocked" for r in rows):
        return "Blocked", "danger"
    owners = {r["owner"] for r in rows if r.get("owner")}
    if len(owners) > 1:
        return "Owners disagree", "warning"
    working = [r for r in rows if r["state"] == "working" and r.get("live")]
    if working:
        return ("Working" if len(rows) == 1 else f"{_name(working[0])} working"), "accent"
    if owners:
        return "Next · " + next(iter(owners)), "accent"
    if any(r.get("artifact") for r in rows):
        return "Artifact ready", "success"
    if all(r["state"] == "completed" for r in rows):
        return "Reported", "neutral"
    if any(r.get("rollup") for r in rows):
        return "Active branch", "accent"
    return "Idle" if any(r.get("live") for r in rows) else "Offline", "neutral"


def _groups(rows: list[Row]) -> dict[str, list[Row]]:
    grouped: dict[str, list[Row]] = {}
    for row in rows:
        grouped.setdefault(_group(row), []).append(row)
    return grouped


def _members(groups: dict[str, list[Row]], key: str) -> list[Row]:
    if key in groups:
        return groups[key]
    return [r for group in groups.values() for r in group if _key(r) == key]


def _focus(key: str) -> list:
    members = _members(_groups(state.get("rows", [])), key)
    if len(members) != 1 or not members[0].get("live"):
        return []
    target = members[0]["pane_id"]
    log.info(f"Follow the work selected pane {target}")
    return [FocusAgentPane(pane_id=target)]


def update(event) -> list:
    if isinstance(event, AgentTreeChanged):
        rows = [] if event.error else [asdict(r) for r in event.rows]
        groups = _groups(rows)
        selected = state.get("selected", "")
        if not _members(groups, selected):
            selected = next((_group(r) for r in rows if r.get("attention") in ASKS), next(iter(groups), ""))
        return [SetState({"rows": rows, "error": event.error or "", "selected": selected})]
    if isinstance(event, UiValueChange) and event.handler_id == "select":
        return [SetState({"selected": event.value})]
    if isinstance(event, KeyEvent) and event.pressed:
        if event.key == "escape":
            return [CloseSelf()]
        if event.key == "enter":
            return _focus(state.get("selected", ""))
    if isinstance(event, UiAction):
        action = event.action_id or event.handler_id
        if action == "open" and event.item_key:
            return _focus(event.item_key)
        if action == "retry":
            return [ReadAgentTree(watch=True)]
        if action == "back":
            return [CloseSelf()]
    return []


def _item(key: str, members: list[Row], index: dict[int, Row]) -> ListItem:
    first = members[0]
    status, color = _status(members)
    name = _name(first)
    if key.startswith("work:"):
        name = f"{first['work_ref']}  ·  {name}"
    elif first.get("parent_pane_id"):
        name = _path(first, index)
    if len(members) > 1:
        return ListItem(key, name, detail=f"{status}  ·  {len(members)} reports and runs",
                        status=color, folded=True,
                        children=[_item(_key(r), [r], index) for r in members])
    action = [Action("open", "Focus", selected_only=True)] if first.get("live") else []
    return ListItem(key, name, detail=status, status=color, actions=action)


def _detail(members: list[Row], index: dict[int, Row]) -> list[Component]:
    if not members:
        return [Text("Select work to inspect a handoff.", color="muted")]
    status, color = _status(members)
    detail: list[Component] = [
        Text(members[0].get("work_ref") or _name(members[0]), bold=True, size=18),
        Text(status, color=color if color != "neutral" else "muted"),
    ]
    if any(r.get("attention") in ("person", "permission") for r in members):
        detail.append(Text("Open Needs you with ⌘I to review.", bold=True))
    if any(r.get("attention") == "pane" for r in members):
        detail.append(Text("Open the agent pane to see what it needs.", bold=True))
    for r in members:
        detail.append(Spacer(size=10))
        detail.append(Text(_path(r, index), bold=True))
        life = "" if r.get("live") else "  ·  closed"
        detail.append(Text(f"Pane {r['pane_id']}  ·  Turn {r['turn']}  ·  {r['state'].replace('_',' ')}{life}", color="muted"))
        if r.get("question"):
            detail.append(Text(r["question"]))
        if r.get("summary"):
            detail.append(Text(r["summary"]))
        if r.get("owner"):
            detail.append(Text("Reported owner  ·  " + r["owner"]))
        if r.get("artifact"):
            detail.append(Text("Artifact  ·  " + r["artifact"], color="accent"))
    return detail


def view() -> Component:
    rows = state.get("rows", None)
    error = state.get("error", "")
    if not rows:
        notice = "Waiting for the host…" if rows is None else "No agent work in this context yet."
        actions = [Action("retry", "Retry")] if error else []
        return ViewRoot([Text(error or notice)], title=TITLE, key="empty",
                        actions=actions+[Action("back", "Back")])
    index = {r["pane_id"]: r for r in rows}
    groups = _groups(rows)
    selected = state.get("selected", next(iter(groups)))
    decisions = sum(r.get("attention") in ASKS for r in rows)
    subtitle = f"{len(rows)} agents   ·   {decisions} decision{'s' if decisions != 1 else ''} for you"
    items = [_item(key, members, index) for key, members in groups.items()]
    return ViewRoot(
        [SelectList(items, key="work", initial_selection=selected or None, on_selection_change="select"),
         FooterKeys([("↑ ↓", "select"), ("← →", "fold"), ("Enter", "open"), ("Esc", "back")])],
        title=TITLE, subtitle=subtitle, key="follow-work",
        detail=_detail(_members(groups, selected), index),
        actions=[Action("back", "Back")],
    )
