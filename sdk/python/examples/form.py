"""A form with a focused field, Save on Enter, and Cancel on Escape.

fixtures/state.json:
    {"name": "Ada"}

A field sends its text as UiValueChange on every edit. Enter sends a UiAction
with no text, so keep the latest value in state and read it on submit.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import KeyEvent, UiAction, UiValueChange
from plexi_sdk.ui import Actions, Banner, Button, Column, Component, FooterKeys, FormField, SurfaceHeader, Text


def init(size, args) -> list:
    return [SetTitle("Name")]


def update(event) -> list:
    if isinstance(event, UiValueChange) and event.handler_id == "name":
        return [SetState({"draft": event.value, "problem": ""})]
    if isinstance(event, UiAction) and event.handler_id == "save":
        return _save()
    if isinstance(event, UiAction) and event.handler_id == "cancel":
        return _cancel()
    if isinstance(event, KeyEvent) and event.pressed and event.key == "escape":
        return _cancel()
    return []


def _save() -> list:
    name = state.get("draft", "").strip()
    if not name:
        return [SetState({"problem": "Enter a name."})]
    log.info("name: saved")
    return [SetState({"name": name, "draft": "", "problem": ""})]


def _cancel() -> list:
    return [SetState({"draft": "", "problem": ""})]


def view() -> Component:
    body: list[Component] = [
        Text(f"Name: {state.get('name', 'not set')}"),
        FormField("name", "New name", value=state.get("draft", ""), on_submit="save", autofocus=True),
        Actions([
            Button("Save", on_click="save", style="primary"),
            Button("Cancel", on_click="cancel"),
        ]),
    ]
    if state.get("problem"):
        body.append(Banner(state.get("problem"), tone="danger", title="Not saved"))
    return Column(
        [SurfaceHeader("Name"), *body, FooterKeys([("Enter", "save"), ("Esc", "cancel")])],
        grow=True,
    )
