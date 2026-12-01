"""One view that fits a narrow pane and a wide one.

fixtures/state.json:
    {"rows": ["Buy milk", "Walk the dog"]}

Keep the size from init and Resize in state and branch on it in view(). Put long
content in a Scrollable below the header.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import Resize
from plexi_sdk.ui import Column, Component, HStack, Scrollable, SurfaceHeader, Text

# Below this pane width the two columns stack.
NARROW = 480
FIRST_ROWS = [f"Row {number}" for number in range(1, 41)]


def init(size, args) -> list:
    width, _height = size
    log.info(f"layout: init width={width:.0f}")
    return [SetTitle("Layout"), SetState({"width": width})]


def update(event) -> list:
    if isinstance(event, Resize):
        return [SetState({"width": event.width})]
    return []


def view() -> Component:
    summary = Column([Text("Summary", bold=True), Text("12 open, 3 due today")])
    rows: list[Component] = [Text(row) for row in state.get("rows", FIRST_ROWS)]
    detail = Column(rows)
    narrow = state.get("width", 0) < NARROW
    body: Component = Column([summary, detail]) if narrow else HStack([summary, detail], align="start")
    return Column([SurfaceHeader("Layout"), Scrollable(body)], grow=True)
