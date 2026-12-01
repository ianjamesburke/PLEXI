"""A list driven from the keyboard, with actions on the selected row.

fixtures/state.json:
    {"tasks": ["Buy milk", "Walk the dog"]}

The host owns the selection, the arrow keys and scrolling. Enter or a click on
Open runs the row's first action; `x` runs the shortcut on the selected row.
Both arrive as a UiAction naming the list, the row and the action.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import UiAction
from plexi_sdk.ui import Action, Column, Component, FooterKeys, ListItem, SelectList, SurfaceHeader, Text

TASKS = "tasks"
FIRST_TASKS = ["Write the test", "Make it pass", "Look at the render"]


def init(size, args) -> list:
    # Restored or seeded tasks are already in state here. Writing a default
    # would replace them.
    return [SetTitle("Tasks")]


def _tasks() -> list[str]:
    return state.get("tasks", FIRST_TASKS)


def update(event) -> list:
    if not isinstance(event, UiAction) or event.node_key != TASKS:
        return []
    tasks = _tasks()
    # The row may be gone by the time the action arrives.
    if event.item_key not in tasks:
        return []
    log.info(f"tasks: {event.action_id}")
    if event.action_id == "open":
        return [SetState({"opened": event.item_key})]
    if event.action_id == "remove":
        return [SetState({"tasks": [task for task in tasks if task != event.item_key]})]
    return []


def view() -> Component:
    actions = [Action("open", "Open", selected_only=True), Action("remove", "Remove", selected_only=True)]
    body: list[Component] = [
        SelectList(
            [ListItem(task, task, actions=actions) for task in _tasks()],
            key=TASKS,
            shortcuts={"x": "remove"},
        ),
    ]
    if state.get("opened"):
        body.append(Text(f"Opened: {state.get('opened')}"))
    return Column(
        [SurfaceHeader("Tasks"), *body, FooterKeys([("Enter", "open"), ("x", "remove")])],
        grow=True,
    )
