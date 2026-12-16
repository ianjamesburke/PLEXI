"""Agent Tree Probe: POC for the `agents.follow` bridge (stint 2200).

Watches the agent tree of this pane's own context. Up/Down move the
selection, Enter focuses the selected live agent, Esc closes the probe.
Nothing is ever sent to an agent.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import CloseSelf, FocusAgentPane, ReadAgentTree, SetState, SetTitle
from plexi_sdk.events import AgentTreeChanged, KeyEvent
from plexi_sdk.ui import Column, Component, FooterKeys, SurfaceHeader, Text


def init(size, args) -> list:
    log.info("Agent Tree Probe: init, watching the agent tree")
    return [
        SetTitle("Agent Tree Probe"),
        SetState({"rows": [], "selected": 0, "error": ""}),
        ReadAgentTree(watch=True),
    ]


def update(event) -> list:
    if isinstance(event, AgentTreeChanged):
        if event.error:
            log.info(f"Agent Tree Probe: tree unavailable: {event.error}")
            return [SetState({"rows": [], "error": event.error})]
        rows = [
            {"pane_id": r.pane_id, "title": r.title, "state": r.state, "live": r.live,
             "depth": 1 if r.parent_pane_id is not None else 0}
            for r in event.rows
        ]
        selected = min(state.get("selected", 0), max(len(rows) - 1, 0))
        return [SetState({"rows": rows, "selected": selected, "error": ""})]
    if isinstance(event, KeyEvent) and event.pressed:
        rows = state.get("rows", [])
        selected = state.get("selected", 0)
        if event.key == "escape":
            return [CloseSelf()]
        if event.key in ("down", "up") and rows:
            step = 1 if event.key == "down" else -1
            return [SetState({"selected": (selected + step) % len(rows)})]
        if event.key == "enter" and rows and rows[selected]["live"]:
            log.info(f"Agent Tree Probe: focus pane {rows[selected]['pane_id']}")
            return [FocusAgentPane(pane_id=rows[selected]["pane_id"])]
    return []


def view() -> Component:
    error = state.get("error", "")
    rows = state.get("rows", [])
    selected = state.get("selected", 0)
    body: list[Component] = []
    if error:
        body.append(Text(error, color="muted"))
    elif not rows:
        body.append(Text("No agents in this context.", color="muted"))
    for index, row in enumerate(rows):
        marker = ">" if index == selected else " "
        indent = "  " * row["depth"]
        body.append(Text(f"{marker} {indent}{row['title']}  [{row['state']}]",
                         bold=index == selected, color=None if row["live"] else "muted"))
    return Column(
        [
            SurfaceHeader("Agent Tree Probe"),
            *body,
            FooterKeys([("↑↓", "select"), ("enter", "focus"), ("esc", "close")]),
        ],
        grow=True,
    )
