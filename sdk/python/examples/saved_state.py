"""State that survives a restart, kept separately in each Plexi context.

Manifest:
    [state]
    scopes = ["context"]

fixtures/state.json:
    {"count": 3}

With no [state] table the scope is "global": one value everywhere. Use
PersistState for a value you keep and SetState for a value that can be lost,
never both for one key. Each save ends in one StateChanged.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import PersistState, SetState, SetTitle
from plexi_sdk.events import StateChanged, UiAction
from plexi_sdk.ui import Banner, Button, Column, Component, SurfaceHeader, Text


def init(size, args) -> list:
    # A saved count is already in state here. Writing a default would replace it.
    return [SetTitle("Count")]


def update(event) -> list:
    if isinstance(event, UiAction) and event.handler_id == "add":
        return [PersistState({"count": state.get("count", 0) + 1})]
    if isinstance(event, StateChanged) and event.source in ("conflict", "write_error"):
        log.error(f"count: save failed: {event.error}")
        return [SetState({"problem": event.error})]
    if isinstance(event, StateChanged) and event.source == "saved":
        log.info("count: saved")
        return [SetState({"problem": ""})]
    return []


def view() -> Component:
    body: list[Component] = [
        Text(f"Count: {state.get('count', 0)}"),
        Button("Add one", on_click="add"),
    ]
    if state.get("problem"):
        body.append(Banner(state.get("problem"), tone="danger", title="Not saved"))
    return Column([SurfaceHeader("Count"), *body], grow=True)
