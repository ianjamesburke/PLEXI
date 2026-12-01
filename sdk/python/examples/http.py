"""Fetch over HTTP through Plexi, and show every way it can end.

Manifest:
    [plugin.capabilities]
    capabilities = ["net.http"]
    allowed_hosts = ["api.github.com"]

fixtures/state.json:
    {"text": "Keep it simple."}

Plexi asks the person in the pane at the first request, so a reply can wait for
their answer. Draw a waiting state, and show a refusal as a refusal.
"""

from plexi_sdk import log, state
from plexi_sdk.effects import HttpFetch, SetState, SetTitle
from plexi_sdk.events import HttpResponse, UiAction
from plexi_sdk.ui import Banner, Button, Column, Component, Pending, Skeleton, SurfaceHeader, Text

URL = "https://api.github.com/zen"


def init(size, args) -> list:
    return [SetTitle("Zen")]


def update(event) -> list:
    if isinstance(event, UiAction) and event.handler_id == "fetch":
        if state.get("pending"):
            return []
        # A new id per request, so a late reply to an old one is ignored.
        request_id = f"zen-{state.get('asked', 0) + 1}"
        log.info(f"zen: fetch {request_id}")
        return [
            SetState({"asked": state.get("asked", 0) + 1, "pending": request_id, "problem": None}),
            HttpFetch(URL, request_id=request_id),
        ]
    if isinstance(event, HttpResponse) and event.request_id == state.get("pending"):
        return [SetState({"pending": None, **_outcome(event)})]
    return []


def _outcome(reply: HttpResponse) -> dict:
    if reply.refused:
        log.warn(f"zen: {reply.refused} refused")
        return {"problem": f"Not allowed: {reply.error}"}
    if reply.error or reply.status != 200:
        log.warn(f"zen: status={reply.status} error={reply.error!r}")
        return {"problem": f"Request failed: {reply.error or reply.status}"}
    return {"text": reply.text(), "problem": None}


def view() -> Component:
    body: list[Component] = [
        Pending(
            active=bool(state.get("pending")),
            child=Text(state.get("text", "Nothing fetched yet.")),
            placeholder=Skeleton(rows=1),
        ),
        Button("Fetch", on_click="fetch", style="primary", disabled=bool(state.get("pending"))),
    ]
    if state.get("pending"):
        body.append(Text("Waiting for the reply.", color="muted"))
    if state.get("problem"):
        body.append(Banner(state.get("problem"), tone="danger", title="No result"))
    return Column([SurfaceHeader("Zen"), *body], grow=True)
