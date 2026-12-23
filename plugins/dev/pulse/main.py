"""Pulse: a live dashboard made of Box, Sparkline, Ring and Canvas. The numbers are simulated."""

import math

from plexi_sdk import dim, log, state, theme
from plexi_sdk.effects import SetState, SetTimer, SetTitle
from plexi_sdk.events import KeyEvent, Resize, TimerFired, UiAction
from plexi_sdk.ui import (
    SPACE_LG, SPACE_MD, SPACE_XS, TEXT_CAPTION, TEXT_TITLE_XL,
    BadgeColor, Box, Canvas, CanvasRect, Column, Component, FooterKeys, Grid, Heading, Ring, Row,
    Scrollable, Spacer, Sparkline, SurfaceHeader, Text,
)

HISTORY = 32
# name, unit, base, swing, color
METRICS: list[tuple[str, str, float, float, BadgeColor]] = [
    ("Requests", "/s", 1240, 260, "accent"),
    ("Latency", "ms", 84, 22, "warning"),
    ("Errors", "%", 1.8, 1.1, "danger"),
    ("Cache hits", "%", 93, 4, "success"),
]
DAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]

_SCROLL = Scrollable(Column([]))


def _sample(metric: int, tick: int) -> float:
    _, _, base, swing, _ = METRICS[metric]
    wave = math.sin(tick / 5 + metric * 2) + 0.45 * math.sin(tick / 1.7 + metric)
    return base + swing * wave / 1.45


def _series(metric: int) -> list[float]:
    now = state.get("tick", 0)
    return [_sample(metric, t) for t in range(now - HISTORY + 1, now + 1)]


def _show(value: float) -> str:
    return f"{value:,.0f}" if value >= 10 else f"{value:.1f}"


def init(size, args) -> list:
    log.info(f"Pulse: init {size[0]:.0f}x{size[1]:.0f}")
    return [SetTitle("Pulse"), SetState({"width": size[0], "tick": 40}), SetTimer(1, 1000, repeat=True)]


def update(event) -> list:
    if isinstance(event, Resize):
        return [SetState({"width": event.width})]
    if isinstance(event, TimerFired):
        return [SetState({"tick": state.get("tick", 0) + 1})]
    if isinstance(event, UiAction) and event.handler_id.startswith("metric:"):
        return [SetState({"metric": int(event.handler_id.split(":")[1])})]
    if isinstance(event, KeyEvent) and event.pressed and event.key in ("1", "2", "3", "4"):
        return [SetState({"metric": int(event.key) - 1})]
    return []


def _tile(index: int) -> Component:
    name, unit, _, _, color = METRICS[index]
    series = _series(index)
    change = 100 * (series[-1] / series[-6] - 1)
    selected = index == state.get("metric", 0)
    return Box(
        [
            Text(name, size=TEXT_CAPTION, tone="muted"),
            Row([
                Text(_show(series[-1]), size=TEXT_TITLE_XL, bold=True),
                Text(unit, size=TEXT_CAPTION, tone="muted"),
                Spacer(grow=True),
                Box(Text(f"{change:+.0f}%", size=TEXT_CAPTION), fill="fg/8", radius=9, padding=(2, 8)),
            ], gap=SPACE_XS),
            Sparkline(series, color=color, label=f"{name} trend"),
        ],
        fill="surface/60", stroke="accent" if selected else "border",
        stroke_width=1.5 if selected else 1, radius=14, padding=14,
        on_press=f"metric:{index}", label=f"Show {name}", selected=selected,
    )


def _panel(title: str, body: Component) -> Component:
    return Box([Heading(title), body], fill="surface/60", stroke="border", radius=14, padding=SPACE_LG,
               grow=True, gap=SPACE_MD)


def _heatmap() -> Component:
    cells = []
    for day in range(7):
        for hour in range(24):
            load = max(0.0, math.sin((hour - 6) / 24 * math.tau)) * (0.45 if day > 4 else 1)
            load *= 0.7 + 0.3 * math.sin(day * 5 + hour * 3)
            cells.append(CanvasRect(hour * 20, day * 16, 17, 13, dim(theme.accent, 22 + int(230 * load)), radius=3))
    return Row([
        Column([Box(Text(day, size=11, tone="muted"), height=16) for day in DAYS], gap=0),
        Box(Canvas(cells, width=477, height=112), height=112, grow=True, label="Requests by hour and day"),
    ], gap=SPACE_MD)


def view() -> Component:
    width = state.get("width", 800)
    metric = state.get("metric", 0)
    name, unit, _, _, color = METRICS[metric]
    series = _series(metric)
    budget = max(0.0, 1 - _sample(2, state.get("tick", 0)) / 5)
    trend = _panel(f"{name}, last {HISTORY} seconds", Column([
        Sparkline(series, color=color, height=112, label=f"{name} detail"),
        Text(f"Low {_show(min(series))}{unit}   High {_show(max(series))}{unit}", size=TEXT_CAPTION, tone="muted"),
    ]))
    health = _panel("Error budget", Row([
        Ring(budget, size=112, thickness=11, color="success" if budget > 0.5 else "warning", label=f"{budget:.0%}"),
        Column([Text("Left this month", bold=True), Text("Resets on the 1st", size=TEXT_CAPTION, tone="muted")],
               gap=2),
    ], gap=SPACE_LG))
    wide = width >= 640
    _SCROLL.child = Box([
        Grid(4 if width >= 900 else 2 if width >= 420 else 1, [_tile(i) for i in range(4)], gap=SPACE_MD),
        Row([trend, health], gap=SPACE_MD, align="stretch") if wide else Column([trend, health], gap=SPACE_MD),
        _panel("Busiest hours", _heatmap()),
    ], padding=SPACE_LG, gap=SPACE_MD, grow=True)
    return Column([
        SurfaceHeader("Pulse", "Simulated data"),
        _SCROLL,
        FooterKeys([("1-4", "pick a metric")]),
    ], gap=0, grow=True)
