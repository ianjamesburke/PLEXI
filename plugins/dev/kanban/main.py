"""Kanban: a board of pressable cards. Pick a card, then move it."""

from plexi_sdk import log, state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import KeyEvent, Resize, UiAction
from plexi_sdk.ui import (
    SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, TEXT_HINT,
    Avatar, Box, Button, Column, Component, FooterKeys, Keyed, Row, Scrollable, Spacer,
    SurfaceHeader, Text,
)

LANES = [("To do", "muted"), ("In progress", "accent"), ("Done", "success")]
CARDS = [
    {"id": "a", "lane": 0, "title": "Sketch the settings page", "tag": "Design", "tone": "accent", "who": "Sam Lee"},
    {"id": "b", "lane": 0, "title": "Retry failed uploads", "tag": "Bug", "tone": "danger", "who": "Ana Ruiz"},
    {"id": "c", "lane": 0, "title": "Write the import guide", "tag": "Docs", "tone": "warning", "who": "Jo Park"},
    {"id": "d", "lane": 1, "title": "Search across every pane", "tag": "Feature", "tone": "success", "who": "Ana Ruiz"},
    {"id": "e", "lane": 1, "title": "Keyboard focus on tiles", "tag": "Design", "tone": "accent", "who": "Jo Park"},
    {"id": "f", "lane": 2, "title": "Ship the styled box", "tag": "Feature", "tone": "success", "who": "Sam Lee"},
]
NARROW = 620

_SCROLL = Scrollable(Column([]))


def init(size, args) -> list:
    log.info(f"Kanban: init {size[0]:.0f}x{size[1]:.0f}")
    return [SetTitle("Kanban"), SetState({"width": size[0], "cards": CARDS})]


def _move(step: int) -> list:
    cards = [dict(card) for card in state.get("cards", CARDS)]
    for card in cards:
        if card["id"] == state.get("picked", ""):
            card["lane"] = min(len(LANES) - 1, max(0, card["lane"] + step))
            log.info(f"Kanban: {card['id']} is now in {LANES[card['lane']][0]}")
            return [SetState({"cards": cards, "lane": card["lane"]})]
    return []


def update(event) -> list:
    if isinstance(event, Resize):
        return [SetState({"width": event.width})]
    if isinstance(event, UiAction):
        kind, _, value = event.handler_id.partition(":")
        if kind == "card":
            return [SetState({"picked": "" if state.get("picked", "") == value else value})]
        if kind == "lane":
            return [SetState({"lane": int(value)})]
        if kind == "move":
            return _move(int(value))
    if isinstance(event, KeyEvent) and event.pressed:
        if event.key in ("h", "left"):
            return _move(-1)
        if event.key in ("l", "right"):
            return _move(1)
    return []


def _card(card: dict) -> Component:
    picked = card["id"] == state.get("picked", "")
    parts: list[Component] = [
        Box(Text(card["tag"], size=TEXT_HINT, bold=True, color=card["tone"]),
            fill=f"{card['tone']}/15", radius=6, padding=(2, 8)),
        Text(card["title"], bold=True),
        Row([Avatar(card["who"]), Text(card["who"], size=TEXT_HINT, tone="muted")]),
    ]
    if picked:
        parts.append(Row([
            Button("Back", "move:-1", style="secondary", disabled=card["lane"] == 0),
            Button("Forward", "move:1", style="primary", disabled=card["lane"] == len(LANES) - 1),
        ]))
    return Box(
        parts, fill="bg", hover="highlight/60", stroke="accent" if picked else "border",
        stroke_width=2 if picked else 1, radius=10, padding=SPACE_MD, grow=True,
        on_press=f"card:{card['id']}", label=card["title"], selected=picked,
    )


def _lane(index: int, cards: list[dict]) -> Component:
    name, tone = LANES[index]
    mine: list[Component] = [
        Keyed(_card(card), key=card["id"]) for card in cards if card["lane"] == index
    ]
    return Box([
        Row([
            Box(width=8, height=8, radius=4, fill=tone),
            Text(name, bold=True),
            Spacer(grow=True),
            Text(str(len(mine)), tone="muted"),
        ]),
        *(mine or [
            Box(Text("Nothing here", tone="muted"), stroke="border", radius=10, padding=SPACE_LG, grow=True),
        ]),
    ], fill="surface/50", radius=14, padding=SPACE_MD, gap=SPACE_MD, grow=True)


def _tab(index: int, active: int) -> Component:
    selected = index == active
    return Box(
        Text(LANES[index][0], bold=selected, color="accent" if selected else "muted"),
        fill="accent/15" if selected else "", radius=14, padding=(6, 12),
        on_press=f"lane:{index}", label=LANES[index][0], selected=selected,
    )


def view() -> Component:
    cards = state.get("cards", CARDS)
    lanes = range(len(LANES))
    if state.get("width", 800) < NARROW:
        active = state.get("lane", 0)
        board: Component = Column([
            Row([Keyed(_tab(i, active), key=str(i)) for i in lanes], gap=SPACE_XS), _lane(active, cards),
        ], gap=SPACE_MD)
    else:
        board = Row([Keyed(_lane(i, cards), key=str(i)) for i in lanes], gap=SPACE_MD, align="stretch")
    _SCROLL.child = Box(board, padding=SPACE_LG, grow=True)
    return Column([
        SurfaceHeader("Kanban", f"{sum(card['lane'] < 2 for card in cards)} open"),
        _SCROLL,
        FooterKeys([(["h", "l"], "move the picked card")]),
    ], gap=SPACE_SM, grow=True)
