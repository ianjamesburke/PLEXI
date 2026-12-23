"""Focus Dial: a countdown whose face is one large Ring."""

import math
import time

from plexi_sdk import log, state
from plexi_sdk.effects import CancelTimer, SetState, SetTimer, SetTitle
from plexi_sdk.events import KeyEvent, Resize, TimerFired, UiAction
from plexi_sdk.ui import (
    SPACE_LG, SPACE_MD, SPACE_SM, Box, Column, Component, FooterKeys, Keyed, Ring, Row,
    Scrollable, SurfaceHeader, Text,
)

PRESETS = [5, 25, 50]
TICK = 1
# Below this height the dial and its controls scroll.
SHORT = 420

_SCROLL = Scrollable(Column([]))


def init(size, args) -> list:
    log.info(f"Focus Dial: init {size[0]:.0f}x{size[1]:.0f}")
    return [SetTitle("Focus Dial"), SetState({"width": size[0], "height": size[1]})]


def _minutes() -> int:
    return state.get("minutes", 25)


def _left() -> float:
    """Seconds left. The end time is stored, so a late timer never loses time."""
    ends_at = state.get("ends_at", 0)
    return max(0.0, ends_at - time.time()) if ends_at else state.get("left", _minutes() * 60)


def _pick(minutes: int) -> list:
    return [CancelTimer(TICK), SetState({"minutes": minutes, "left": minutes * 60, "ends_at": 0})]


def _toggle() -> list:
    left = _left()
    if state.get("ends_at", 0):
        return [CancelTimer(TICK), SetState({"left": left, "ends_at": 0})]
    if left <= 0:
        left = _minutes() * 60
    log.info(f"Focus Dial: started with {left:.0f}s left")
    return [SetState({"ends_at": time.time() + left}), SetTimer(TICK, 250, repeat=True)]


def update(event) -> list:
    if isinstance(event, Resize):
        return [SetState({"width": event.width, "height": event.height})]
    if isinstance(event, TimerFired):
        if state.get("ends_at", 0) and _left() <= 0:
            return [
                CancelTimer(TICK),
                SetState({"ends_at": 0, "left": 0, "done": state.get("done", 0) + 1}),
            ]
        # The clock moved, not the state: a new tick redraws the dial.
        return [SetState({"tick": state.get("tick", 0) + 1})]
    if isinstance(event, UiAction):
        if event.handler_id == "toggle":
            return _toggle()
        if event.handler_id.startswith("preset:"):
            return _pick(int(event.handler_id.split(":")[1]))
    if isinstance(event, KeyEvent) and event.pressed:
        if event.key == "space":
            return _toggle()
        if event.key in ("1", "2", "3"):
            return _pick(PRESETS[int(event.key) - 1])
    return []


def _pill(minutes: int) -> Component:
    selected = minutes == _minutes()
    return Box(
        Text(f"{minutes} min", bold=selected, color="accent" if selected else "muted"),
        fill="accent/16" if selected else "", stroke="accent/50" if selected else "border",
        radius=16, padding=(7, 16),
        on_press=f"preset:{minutes}", label=f"{minutes} minutes", selected=selected,
    )


def view() -> Component:
    left, running = _left(), bool(state.get("ends_at", 0))
    seconds = math.ceil(left)
    done = state.get("done", 0)
    size = min(280.0, max(120.0, min(state.get("width", 600) - 48, state.get("height", 600) - 270)))
    if running:
        status = "Focusing"
    elif left <= 0:
        status = "Done. Take a break."
    else:
        status = "Ready" if left == _minutes() * 60 else "Paused"
    action = "Pause" if running else "Start"
    short = state.get("height", 600) < SHORT
    face = Column([
        Ring(left, _minutes() * 60, size=size, thickness=size / 16,
             color="accent" if left > 60 else "warning", label=f"{seconds // 60:02}:{seconds % 60:02}"),
        Text(status, tone="muted"),
        Box(Text(action, size=15, bold=True, color="accent" if running else ""),
            fill="accent/14" if running else "accent", radius=20, padding=(10, 36),
            on_press="toggle", label=action),
        Row([Keyed(_pill(m), key=str(m)) for m in PRESETS], gap=SPACE_SM, justify="center"),
        Row([
            Keyed(Box(width=8, height=8, radius=4, fill="success" if i < done else "fg/15"), key=str(i))
            for i in range(8)
        ], gap=SPACE_SM, justify="center"),
    ], gap=SPACE_LG, align="center", justify="start" if short else "center", grow=not short)
    _SCROLL.child = face
    return Column([
        SurfaceHeader("Focus Dial", f"{done} finished"),
        _SCROLL if short else face,
        FooterKeys([("space", "start or pause"), ("1-3", "length")]),
    ], gap=SPACE_MD, grow=True)
