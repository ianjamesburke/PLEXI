"""Plexi SDK — Declarative Host-Rendered UI Component Library (`plexi_sdk.ui`).

All components in this module serialize to a declarative ``UiNode`` tree via
``to_node()`` and are rendered natively by the Plexi host.

Usage::

    from plexi_sdk import theme
    from plexi_sdk.ui import (
        SurfaceHeader, Badge, Button, Card, Column, DataTable, Divider,
        FooterKeys, HStack, Heading, Label, Pending, Scrollable,
        Section, SelectList, Skeleton, Spacer, Text, TextInput,
        SPACE_SM, SPACE_MD,
    )
"""

from __future__ import annotations

import math
import re
from dataclasses import asdict, dataclass, field, replace as _replace
from collections.abc import Sequence
from typing import Any, Literal, TypeAlias

from ._keys import normalize_key
from ._theme import dim as _dim, theme as _theme
from ._v3_errors import NonFiniteNumberError as _NonFiniteNumberError
from ._v3_errors import InvalidSelectListError as _InvalidSelectListError

# ── Design Tokens ─────────────────────────────────────────────────────────────

SPACE_XS: int = 4
SPACE_SM: int = 8
SPACE_MD: int = 12
# SDK-only intermediate step; no matching host token.
SPACE_LG: int = 16
SPACE_XL: int = 24

TEXT_HINT: int = 11
TEXT_CAPTION: int = 12
TEXT_BODY: int = 14
# SDK-only intermediate step; no matching host token.
TEXT_HEADING: int = 15
TEXT_TITLE: int = 16
TEXT_TITLE_XL: int = 28

RADIUS_SM: int = 6
RADIUS_MD: int = 10
RADIUS_LG: int = 14
RADIUS_BADGE: int = 6

# Host decoder: `decode_badge_color` in `src/host/wasm_python.rs`.
BadgeColor: TypeAlias = Literal[
    "accent", "success", "warning", "danger", "neutral",
    "red", "green", "yellow",
]
"""Semantic color roles accepted by ``Badge`` and ``Banner``."""
BADGE_COLORS: tuple[str, ...] = (
    "accent", "success", "warning", "danger", "neutral",
    "red", "green", "yellow",
)

TextColor: TypeAlias = Literal[
    "accent", "success", "warning", "danger", "neutral", "muted",
    "red", "green", "yellow",
]
"""Semantic color roles accepted by ``Text``, ``Label`` and ``Heading`` (the
``BadgeColor`` roles plus ``"muted"``), in addition to ``#rrggbb`` /
``#rrggbbaa`` hex strings from ``plexi_sdk.theme``."""
TEXT_COLORS: tuple[str, ...] = BADGE_COLORS + ("muted",)


# Host decoder: `decode_paint` in `src/host/wasm_python.rs`.
PAINT_ROLES: tuple[str, ...] = (
    "bg", "bg_darkest", "surface", "highlight", "border", "fg", "muted",
    "accent", "success", "warning", "danger",
    "neutral", "red", "green", "yellow",
)
"""Theme roles accepted by ``Box`` paints, alone or as ``role/percent``."""
_PAINT_PATTERN = re.compile(
    rf"(?:{'|'.join(PAINT_ROLES)})(?:/(?:100|[0-9]{{1,2}}))?|#(?:[0-9a-fA-F]{{6}}|[0-9a-fA-F]{{8}})"
)


def _validate_paint(paint: str, name: str) -> str:
    if paint and not (isinstance(paint, str) and _PAINT_PATTERN.fullmatch(paint)):
        raise ValueError(
            f"{name} must be a theme role ({', '.join(PAINT_ROLES[:11])}), a role with "
            f"an opacity percent such as 'accent/12', or #rrggbb / #rrggbbaa, got {paint!r}"
        )
    return paint


def _require_finite(name: str, value: float) -> float:
    # Keep integer inputs exact before callers apply their usual coercion.
    if not isinstance(value, int) and not math.isfinite(float(value)):
        raise _NonFiniteNumberError(f"{name} must be finite, got {value!r}")
    return value


def _validate_badge_color(color: str, *, widget: str = "Badge") -> str:
    if color not in BADGE_COLORS:
        valid = ", ".join(repr(c) for c in BADGE_COLORS[:5])
        raise ValueError(
            f"{widget} color must be one of {valid} "
            f"(or theme alias 'red'/'green'/'yellow'), got {color!r}. "
            "Badge colors are semantic theme roles, not literal CSS colors."
        )
    return color


def _validate_text_color(color: str | None, *, widget: str = "Text") -> str:
    if color is None or color == "":
        return ""
    if not isinstance(color, str):
        raise TypeError(f"{widget} color must be a str or None, got {type(color).__name__}")
    if color in TEXT_COLORS or color.startswith("#"):
        return color
    valid = ", ".join(repr(c) for c in ("accent", "success", "warning", "danger", "neutral", "muted"))
    raise ValueError(
        f"{widget} color must be a semantic role ({valid}, or 'red'/'green'/'yellow') "
        f"or a hex token from plexi_sdk.theme (e.g. theme.red, theme.text_muted), got {color!r}."
    )


# ── Scroll & Cursor Helpers ───────────────────────────────────────────────────


def ensure_visible(
    scroll_offset: float,
    viewport_h: float,
    item_top: float,
    item_bottom: float,
    margin: float = 0.0,
) -> float:
    """Return a clamped scroll offset that keeps ``[item_top, item_bottom]`` visible."""
    if viewport_h <= 0:
        return scroll_offset
    lo = item_top - margin
    hi = item_bottom + margin
    if lo < scroll_offset:
        return max(0.0, lo)
    if hi > scroll_offset + viewport_h:
        return max(0.0, hi - viewport_h)
    return scroll_offset


def move_cursor(event_or_key: Any, count: int, selected: int = 0) -> int | None:
    """Compute the next 0-based cursor index for standard list navigation keys.

    Handles ``j`` / ``down``, ``k`` / ``up``, ``g`` / ``home``, and ``G`` / ``end``.
    Returns the new clamped index in ``0..count-1``, or ``None`` if ``event_or_key``
    is not a list navigation key or ``count <= 0``.
    """
    if count <= 0:
        return None
    raw_key = getattr(event_or_key, "key", event_or_key)
    if not isinstance(raw_key, str):
        return None
    cur = max(0, min(int(selected), count - 1))
    if raw_key in ("j", "down", "Down"):
        return min(count - 1, cur + 1)
    if raw_key in ("k", "up", "Up"):
        return max(0, cur - 1)
    if raw_key in ("g", "home", "Home"):
        return 0
    if raw_key in ("G", "end", "End"):
        return count - 1
    return None


# ── Component Base ────────────────────────────────────────────────────────────


class Component:
    """Base class for all declarative UI components.

    Every concrete component implements :meth:`to_node` returning a node
    dictionary. The SDK flattens child components into arena references before
    sending the tree to the host UI decoder.
    """

    def to_node(self) -> dict | None:
        return None


class Keyed(Component):
    """Give a component a stable explicit key for lists and local state."""

    def __init__(self, child: Component, *, key: str) -> None:
        if not isinstance(child, Component):
            raise TypeError(f"Keyed child must subclass Component, got {type(child).__name__}")
        if not isinstance(key, str) or not key:
            raise ValueError("Keyed key must be a non-empty string")
        self.child = child
        self.key = key

    def to_node(self) -> dict | None:
        node = self.child.to_node()
        if node is None:
            return None
        # Containers call `to_node()` before the adapter sees their children,
        # so retain the wrapper's identity as private adapter metadata.
        return {**node, "_plexi_key": self.key}


def _validate_component_list(items: Any, container_name: str) -> None:
    if not isinstance(items, list):
        raise TypeError(
            f"{container_name} children must be a list of Component instances, "
            f"got {type(items).__name__}"
        )
    for i, item in enumerate(items):
        if not isinstance(item, Component):
            raise TypeError(
                f"{container_name} children[{i}] must subclass Component, "
                f"got {type(item).__name__}: {item!r}"
            )


@dataclass(frozen=True)
class Action:
    """A named action. An unavailable action displays its reason and cannot activate.

    A ViewRoot action can set `selected_list` to the key of a SelectList. The
    action receives the item selected when the host accepts the input.
    A ListItem action with `selected_only` is offered only on the selected row.
    """

    id: str
    label: str
    unavailable_reason: str | None = None
    selected_list: str | None = None
    selected_only: bool = False


class ViewRoot(Component):
    """A view with a scrolling body and a fixed region for named actions.

    Pass the stable `key`, optional `title` and `subtitle`, and `actions` by
    keyword. The host preserves the action names as available space changes.

    `detail` is a second region, such as the task a list row opens. The host
    draws it beside the body when the pane is wide and under the body in one
    scrolling column when narrow; beside the body each region scrolls on its
    own. Keyboard focus and list keys stay with the body, and Ctrl+D and
    Ctrl+U scroll the detail by half a page. Authors set no width and read no
    pane width. An empty `detail` leaves the single column.

    `on_find` names the `UiAction` Cmd+F sends while the view is focused, even
    from inside a text field; without it Cmd+F does nothing in the view.
    A `FooterKeys` as the last `body` child is drawn in the fixed bottom region
    beside the actions, not in the scroll, and drops entries from the end when
    the pane is narrow.

    Import both types with `from plexi_sdk.ui import Action, ViewRoot`.
    """

    def __init__(
        self,
        body: list[Component],
        *,
        key: str,
        title: str | None = None,
        subtitle: str | None = None,
        detail: list[Component] | None = None,
        actions: tuple[Action, ...] | list[Action] = (),
        on_find: str | None = None,
    ) -> None:
        _validate_component_list(body, "ViewRoot")
        detail = [] if detail is None else detail
        _validate_component_list(detail, "ViewRoot detail")
        if not isinstance(key, str) or not key.strip():
            raise ValueError("ViewRoot key must be a nonblank string")
        if any(not isinstance(action, Action) for action in actions):
            raise TypeError("ViewRoot actions must contain Action instances")
        self.body = body
        self.key = key
        self.title = title
        self.subtitle = subtitle
        self.detail = detail
        self.actions = actions
        if on_find is not None and (not isinstance(on_find, str) or not on_find.strip()):
            raise ValueError("ViewRoot on_find must be a nonblank handler ID")
        self.on_find = on_find

    def to_node(self) -> dict:
        return {
            "type": "view_root",
            "title": self.title,
            "subtitle": self.subtitle,
            "body": [child for component in self.body if (child := component.to_node()) is not None],
            "detail": [child for component in self.detail if (child := component.to_node()) is not None],
            "actions": [asdict(action) for action in self.actions],
            "on_find": self.on_find,
        }


# ── Layout Containers ─────────────────────────────────────────────────────────

_JUSTIFY_VALUES = ("start", "center", "end", "space-between")


def _validate_justify(justify: Any, container_name: str) -> str:
    if justify not in _JUSTIFY_VALUES:
        raise ValueError(
            f"{container_name} justify must be one of "
            f"{', '.join(repr(v) for v in _JUSTIFY_VALUES)}, got {justify!r}"
        )
    return str(justify)


class Column(Component):
    """Vertical stack of child components.

    ``align`` places children across the column: ``"start"`` (left, the
    default), ``"center"`` or ``"end"``. Leftover height is shared equally by every ``Spacer(grow=True)``
    child, so ``[Spacer(grow=True), child, Spacer(grow=True)]`` centers
    ``child`` vertically and a single grow spacer pins what follows it to the
    bottom. ``justify`` places children down a column without grow spacers:
    ``"start"`` (the default), ``"center"``, ``"end"`` or ``"space-between"``;
    the column then fills the height it is given.
    """

    def __init__(
        self,
        children: Sequence[Component] | None = None,
        gap: float | None = None,
        *,
        align: str = "start",
        justify: str = "start",
        grow: bool = False,
    ) -> None:
        items = list(children) if children is not None else []
        _validate_component_list(items, "Column")
        self.children = items
        self.gap = float(_require_finite("Column.gap", gap)) if gap is not None else None
        self.align = align
        self.justify = _validate_justify(justify, "Column")
        self.grow = bool(grow)

    def to_node(self) -> dict | None:
        children = []
        for c in self.children:
            n = c.to_node()
            if n is None:
                return None
            children.append(n)
        out: dict[str, Any] = {
            "type": "column",
            "children": children,
            "align": self.align,
            "justify": self.justify,
            "grow": self.grow,
        }
        if self.gap is not None:
            out["gap"] = self.gap
        return out


class HStack(Component):
    """Horizontal stack of child components (`Row` alias).

    ``align`` is the cross axis, as on ``Column``: it places children at the
    top (``"start"``), the middle (``"center"``, the default) or the bottom
    (``"end"``) of the row. ``justify`` places them along the row:
    ``"start"`` (the default), ``"center"``, ``"end"`` or ``"space-between"``.
    Leftover width is shared equally by every ``Spacer(grow=True)``,
    ``Column(grow=True)`` and ``Row(grow=True)`` child, which then takes
    precedence over ``justify``; a ``Column`` that does not grow is as wide as
    its content. A ``Text`` child too long for the row wraps in the width its
    later siblings leave.
    """

    def __init__(
        self,
        children: Sequence[Component] | None = None,
        gap: float | None = None,
        *,
        align: str = "center",
        justify: str = "start",
        grow: bool = False,
    ) -> None:
        items = list(children) if children is not None else []
        _validate_component_list(items, "HStack")
        self.children = items
        self.gap = float(_require_finite("HStack.gap", gap)) if gap is not None else None
        self.align = align
        self.justify = _validate_justify(justify, "HStack")
        self.grow = bool(grow)

    def to_node(self) -> dict | None:
        children = []
        for c in self.children:
            n = c.to_node()
            if n is None:
                return None
            children.append(n)
        out: dict[str, Any] = {
            "type": "row",
            "children": children,
            "align": self.align,
            "justify": self.justify,
            "grow": self.grow,
        }
        if self.gap is not None:
            out["gap"] = self.gap
        return out


Row = HStack


class Card(Component):
    """Elevated surface container with rounded border and inner padding."""

    def __init__(
        self,
        children: Sequence[Component] | None = None,
        padding: float = SPACE_MD,
        gap: float | None = SPACE_SM,
    ) -> None:
        items = list(children) if children is not None else []
        _validate_component_list(items, "Card")
        self.children = items
        self.padding = float(_require_finite("Card.padding", padding))
        self.gap = float(_require_finite("Card.gap", gap)) if gap is not None else None

    def to_node(self) -> dict | None:
        children = []
        for c in self.children:
            n = c.to_node()
            if n is None:
                return None
            children.append(n)
        body: dict[str, Any] = {"type": "column", "children": children}
        if self.gap is not None:
            body["gap"] = self.gap
        return {"type": "card", "padding": self.padding, "child": body}



class Box(Component):
    """Styled container: the building block for a custom look.

    ``fill``, ``hover`` and ``stroke`` take a theme role (``"surface"``), a role
    with an opacity percent (``"accent/12"``), or a hex color. Roles follow the
    user's theme. A list of children stacks in a column. ``padding`` is one
    number, or ``(vertical, horizontal)``. A box is as big as its content;
    ``width`` and ``height`` make it at least that big and ``grow`` fills the
    line, sharing a ``Row`` with its other growing children.

    ``on_press`` makes the whole box a button that dispatches
    ``UiAction(on_press)``. Give it a ``label`` naming it for agents and screen
    readers, and ``selected`` when it is one of several choices.
    """

    def __init__(
        self,
        children: Component | Sequence[Component] | None = None,
        *,
        fill: str = "",
        hover: str = "",
        stroke: str = "",
        stroke_width: float = 1.0,
        radius: float = 0.0,
        padding: float | tuple[float, float] = 0.0,
        width: float | None = None,
        height: float | None = None,
        grow: bool = False,
        gap: float = SPACE_SM,
        on_press: str = "",
        label: str = "",
        selected: bool | None = None,
        disabled: bool = False,
    ) -> None:
        if children is None or isinstance(children, Component):
            self.child = children
        else:
            self.child = Column(list(children), gap=_require_finite("Box.gap", gap))
        if on_press and not label:
            raise ValueError("Box with on_press needs a label naming what it does")
        self.fill = _validate_paint(fill, "Box.fill")
        self.hover = _validate_paint(hover, "Box.hover")
        self.stroke = _validate_paint(stroke, "Box.stroke")
        self.stroke_width = float(_require_finite("Box.stroke_width", stroke_width))
        self.radius = float(_require_finite("Box.radius", radius))
        pad_y, pad_x = padding if isinstance(padding, tuple) else (padding, padding)
        self.padding_y = float(_require_finite("Box.padding", pad_y))
        self.padding_x = float(_require_finite("Box.padding", pad_x))
        self.width = None if width is None else float(_require_finite("Box.width", width))
        self.height = None if height is None else float(_require_finite("Box.height", height))
        self.grow = bool(grow)
        self.on_press = on_press
        self.label = label
        self.selected = None if selected is None else bool(selected)
        self.disabled = bool(disabled)

    def to_node(self) -> dict | None:
        child = {"type": "Empty"} if self.child is None else self.child.to_node()
        if child is None:
            return None
        node: dict[str, Any] = {
            "type": "box",
            "child": child,
            "radius": self.radius,
            "padding_x": self.padding_x,
            "padding_y": self.padding_y,
            "grow": self.grow,
            "disabled": self.disabled,
        }
        if self.stroke:
            node["stroke_width"] = self.stroke_width
        for name in ("fill", "hover", "stroke", "on_press", "label"):
            if value := getattr(self, name):
                node[name] = value
        for name in ("width", "height", "selected"):
            if (value := getattr(self, name)) is not None:
                node[name] = value
        return node


class Scrollable(Component):
    """Scrollable viewport wrapping a single child component."""

    def __init__(
        self,
        child: Component,
        *,
        horizontal: bool = False,
    ) -> None:
        if not isinstance(child, Component):
            raise TypeError(
                f"Scrollable child must subclass Component, got {type(child).__name__}: {child!r}"
            )
        self.child = child
        self.horizontal = bool(horizontal)
        self.scroll_offset: float = 0.0

    def to_node(self) -> dict | None:
        child_node = self.child.to_node()
        if child_node is None:
            return None
        return {
            "type": "scroll",
            "child": child_node,
            "horizontal": self.horizontal,
        }


class Grid(Component):
    """Grid of equal-width columns. Boxes in one row share the tallest height."""

    def __init__(
        self,
        columns: int,
        children: Sequence[Component] | None = None,
        gap: float = SPACE_SM,
    ) -> None:
        self.columns = max(1, int(_require_finite("Grid.columns", columns)))
        self.children = list(children) if children is not None else []
        self.gap = float(_require_finite("Grid.gap", gap))

    def to_node(self) -> dict | None:
        cells: list[dict] = []
        for child in self.children:
            node = child.to_node()
            if node is None:
                return None
            if node["type"] == "box":
                cells.append({**node, "grow": True})
            else:
                cells.append({"type": "box", "child": node, "grow": True})
        # Empty cells keep a short last row on the same columns.
        cells += [{"type": "box", "child": {"type": "Empty"}, "grow": True}] * (
            -len(cells) % self.columns
        )
        rows = [
            {
                "type": "row",
                "children": cells[i : i + self.columns],
                "gap": self.gap,
                "align": "stretch",
            }
            for i in range(0, len(cells), self.columns)
        ]
        return {
            "type": "column",
            "children": rows,
            "gap": self.gap,
        }


# ── Chrome & Typography ───────────────────────────────────────────────────────


class SurfaceHeader(Component):
    """Top application header bar with title and optional subtitle."""

    BAND_H: float = 34.0
    DIVIDER_H: float = 1.0
    TITLE_SIZE: float = 16.0

    def __init__(
        self,
        title: str,
        subtitle: str = "",
    ) -> None:
        self.title = title
        self.subtitle = subtitle

    def to_node(self) -> dict:
        return {
            "type": "surface_header",
            "title": self.title,
            "subtitle": self.subtitle,
        }


class Section(Component):
    """Titled section header with a divider, optionally wrapping body children."""

    def __init__(
        self,
        title: str,
        children: Sequence[Component] | Component | None = None,
        *more_children: Component,
        gap: float = SPACE_SM,
    ) -> None:
        self.title = title
        self.gap = float(_require_finite("Section.gap", gap))
        collected: list[Component] = []
        if isinstance(children, Component):
            collected.append(children)
        elif children is not None:
            collected.extend(children)
        if more_children:
            collected.extend(more_children)
        _validate_component_list(collected, "Section")
        self.children = collected

    def to_node(self) -> dict | None:
        nodes: list[dict] = [
            {"type": "text", "text": self.title, "bold": True},
            {"type": "divider"},
        ]
        for child in self.children:
            child_node = child.to_node()
            if child_node is None:
                return None
            nodes.append(child_node)
        return {
            "type": "column",
            "children": nodes,
            "gap": self.gap if self.children else 4.0,
        }


class Heading(Component):
    """Bold section or view heading."""

    def __init__(
        self,
        text: str = "",
        size: float = TEXT_HEADING,
        color: str | None = None,
        *,
        align: str = "left",
        truncate: bool = False,
    ) -> None:
        self.text = text
        self.size = float(_require_finite("Heading.size", size))
        self.color = _validate_text_color(color, widget="Heading") or None
        self.align = align
        self.truncate = bool(truncate)

    def to_node(self) -> dict:
        node: dict[str, Any] = {
            "type": "text",
            "text": self.text,
            "size": self.size,
            "bold": True,
            "truncate": self.truncate,
            "align": self.align,
        }
        if self.color:
            node["color"] = self.color
        return node


class Label(Component):
    """Single-line or body text label with optional semantic ``tone`` or ``color``."""

    def __init__(
        self,
        text: str = "",
        size: float | None = None,
        color: str | None = None,
        bold: bool = False,
        elide: bool = False,
        *,
        tone: str = "body",
        align: str = "left",
        truncate: bool = False,
    ) -> None:
        self.text = text
        self.size = float(_require_finite("Label.size", size)) if size is not None else None
        self.color = _validate_text_color(color, widget="Label") or None
        self.bold = bool(bold)
        self.elide = bool(elide or truncate)
        self.tone = tone
        self.align = align

    def to_node(self) -> dict:
        node: dict[str, Any] = {
            "type": "text",
            "text": self.text,
            "tone": self.tone,
            "size": self.size,
            "bold": self.bold,
            "truncate": self.elide,
            "align": self.align,
        }
        if self.color:
            node["color"] = self.color
        elif self.tone == "hint":
            node["color"] = "muted"
        return node


@dataclass
class Text(Component):
    """Readable text with optional semantic tone.

    Tones are `body`, `muted`, `accent`, `success`, `warning`, and `danger`.
    The host resolves their foreground against the painted background.
    """

    text: str = ""
    size: float = 13.0
    color: str = ""
    bold: bool = False
    truncate: bool = field(default=False, kw_only=True)
    align: str = field(default="left", kw_only=True)
    tone: str = field(default="", kw_only=True)
    monospace: bool = field(default=False, kw_only=True)

    def __post_init__(self) -> None:
        if self.size is not None:
            _require_finite("Text.size", self.size)
        self.color = _validate_text_color(self.color, widget="Text")
        if not self.color and self.tone == "hint":
            self.color = "muted"
        if self.align not in ("left", "start", "center", "right", "end"):
            raise ValueError(
                f"Text align must be 'left', 'start', 'center', 'right', or 'end', got {self.align!r}"
            )

    def to_node(self) -> dict:
        node: dict[str, Any] = {
            "type": "text",
            "text": self.text,
            "size": self.size,
            "bold": self.bold,
            "truncate": self.truncate,
            "align": self.align,
        }
        if self.color:
            node["color"] = self.color
        if self.tone:
            node["tone"] = self.tone
        if self.monospace:
            node["monospace"] = True
        return node


@dataclass
class Markdown(Component):
    """A markdown string the host draws in the kit's typography.

    Headings, paragraphs, bullet and numbered lists, task items, emphasis,
    inline code and fenced code blocks. Inert: images draw their alt text and
    links their text, with nothing loaded or opened; raw HTML draws as text.
    The host refuses a tree whose markdown is over 64 KiB.
    """

    text: str = ""

    def to_node(self) -> dict:
        return {"type": "markdown", "text": self.text}


@dataclass
class Spacer(Component):
    """Fixed or flex gap.

    ``grow=True`` in a ``Column`` takes an equal share of the column's leftover
    height with every other grow spacer in it.
    """

    size: float = SPACE_MD
    grow: bool = False
    flex: bool = False

    def __post_init__(self) -> None:
        _require_finite("Spacer.size", self.size)

    def to_node(self) -> dict:
        return {"type": "spacer", "size": float(self.size), "grow": bool(self.grow or self.flex)}


class Divider(Component):
    """Horizontal rule separating vertical sections."""

    def to_node(self) -> dict:
        return {"type": "divider"}


@dataclass
class Badge(Component):
    """Semantic status pill (`accent`, `success`, `warning`, `danger`, `neutral`)."""

    label: str = ""
    color: BadgeColor = "neutral"
    text: str = ""
    tone: BadgeColor | None = None

    def __post_init__(self) -> None:
        if self.text and not self.label:
            self.label = self.text
        elif self.label and not self.text:
            self.text = self.label
        if self.tone is not None:
            self.color = self.tone
        _validate_badge_color(self.color, widget="Badge")

    def to_node(self) -> dict:
        return {
            "type": "badge",
            "text": self.label,
            "color": self.color,
        }


@dataclass
class FooterKeys(Component):
    """Bottom-pinned keybinding hint bar.

    As the last `body` child of a `ViewRoot` it is drawn in the view's fixed
    bottom region beside the actions, so it never scrolls away.
    """

    shortcuts: list[tuple[Any, str]] = field(default_factory=list)
    divider: bool = True

    def __post_init__(self) -> None:
        for i, item in enumerate(self.shortcuts):
            if not isinstance(item, (tuple, list)) or len(item) != 2:
                raise TypeError(
                    f"FooterKeys shortcuts[{i}] must be a (key_or_keys, description) tuple, "
                    f"got {type(item).__name__}: {item!r}. "
                    f"Example: FooterKeys([(\"j\", \"down\"), ([\"g\", \"G\"], \"ends\")])"
                )

    def to_node(self) -> dict:
        entries = []
        for keys_or_key, desc in self.shortcuts:
            if isinstance(keys_or_key, str):
                keys = [keys_or_key]
            else:
                keys = list(keys_or_key)
            entries.append({"keys": keys, "description": desc})
        inner = {"type": "footer_keys", "entries": entries, "divider": self.divider}
        return {"type": "pinned", "edge": "bottom", "child": inner}


# ── Buttons & Form Controls ───────────────────────────────────────────────────


@dataclass
class Button(Component):
    """Interactive button dispatching ``UiAction(on_click)`` when activated.

    ``selected=True`` draws the button as the active member of a group, for a
    row of filter chips where the on ones read as on. It keeps the button's
    ``style`` and never takes the Primary look. The plugin owns the selection:
    flip the flag in state when ``on_click`` arrives.
    """

    label: str
    on_click: str = ""
    style: str = "secondary"
    disabled: bool = False
    selected: bool = False

    def to_node(self) -> dict:
        return {
            "type": "button",
            "label": self.label,
            "on_click": self.on_click,
            "style": self.style,
            "disabled": self.disabled,
            "selected": self.selected,
        }


class Actions(Component):
    """Horizontal row of ``Button`` components (`ActionBar` alias).

    Wrap buttons in ``Keyed`` to preserve their identity when actions change.
    ``align`` places the buttons at the top, middle (the default) or bottom of
    the row. Buttons that do not fit the pane width wrap onto further lines as
    whole buttons; a label never breaks inside a word.
    """

    def __init__(
        self,
        buttons: Sequence[Button | Keyed] | None = None,
        *,
        actions: Sequence[Button | Keyed] | None = None,
        gap: float = SPACE_SM,
        align: str = "center",
    ) -> None:
        items = list(actions if actions is not None else (buttons if buttons is not None else []))
        for i, item in enumerate(items):
            child = item.child if isinstance(item, Keyed) else item
            if not isinstance(child, Button):
                raise TypeError(
                    f"ActionBar actions[{i}] must be a Button, got {type(item).__name__}"
                )
        self.buttons = items
        self.actions = self.buttons
        self.gap = float(_require_finite("Actions.gap", gap))
        self.align = align

    def to_node(self) -> dict:
        return {
            "type": "row",
            "children": [b.to_node() for b in self.buttons],
            "gap": self.gap,
            "align": self.align,
        }


ActionBar = Actions


class TextInput(Component):
    """Editable text input rendered natively by the host (`TextEdit` alias).

    The host sends ``UiValueChange(on_change, value)`` on every edit and
    ``UiAction(on_submit)`` when Enter is pressed in the field. Both ids default
    to ``id``.

    ``multiline=True`` makes a multi-line editor: Enter still fires
    ``on_submit``, Shift+Enter inserts a newline, and the field fills the space
    left in its column, scrolling its own text. Place it last in its column.
    A multiline input cannot be a password field.

    Escape in the focused field leaves it, so the view's keys work again. An
    ``autofocus`` field does not take focus back until it leaves the tree or
    its ``autofocus`` goes ``False`` then ``True``. ``on_cancel`` also sends
    ``UiAction(on_cancel)`` on that Escape.
    """

    def __init__(
        self,
        id: str = "",
        value: str = "",
        placeholder: str = "",
        on_change: str = "",
        on_submit: str = "",
        password: bool = False,
        *,
        autofocus: bool = False,
        multiline: bool = False,
        on_cancel: str = "",
        node_id: str = "",
    ) -> None:
        if multiline and password:
            raise ValueError("TextInput cannot be both multiline and password")
        resolved_id = id or node_id
        self.id = resolved_id
        self.node_id = resolved_id
        self.value = value
        self.placeholder = placeholder
        self.on_change = on_change or resolved_id
        self.on_submit = on_submit or resolved_id
        self.password = bool(password)
        self.autofocus = bool(autofocus)
        self.multiline = bool(multiline)
        self.on_cancel = on_cancel

    def to_node(self) -> dict:
        return {
            "type": "TextInput",
            "value": self.value,
            "placeholder": self.placeholder,
            "on_change": self.on_change or self.id,
            "on_submit": self.on_submit or self.id,
            "password": self.password,
            "autofocus": self.autofocus,
            "multiline": self.multiline,
            "on_cancel": self.on_cancel or None,
        }


TextEdit = TextInput


class FormField(Component):
    """Labeled ``TextInput`` column with optional required indicator."""

    def __init__(
        self,
        id: str,
        label: str,
        *,
        value: str = "",
        placeholder: str = "",
        required: bool = False,
        password: bool = False,
        autofocus: bool = False,
        on_change: str = "",
        on_submit: str = "",
    ) -> None:
        self.id = id
        self.label = label
        self.value = value
        self.placeholder = placeholder
        self.required = bool(required)
        self.password = bool(password)
        self.autofocus = bool(autofocus)
        self.on_change = on_change or id
        self.on_submit = on_submit or id

    def to_node(self) -> dict:
        label_text = f"{self.label} *" if self.required else self.label
        return {
            "type": "column",
            "children": [
                {"type": "text", "text": label_text, "bold": True},
                TextInput(
                    self.id,
                    value=self.value,
                    placeholder=self.placeholder,
                    on_change=self.on_change,
                    on_submit=self.on_submit,
                    password=self.password,
                    autofocus=self.autofocus,
                ).to_node(),
            ],
            "gap": 4.0,
        }


def _choice(
    node_id: str, mark: Component, text: str, kind: str, selected: bool, disabled: bool,
) -> dict | None:
    """A pressable mark with its text: one checkbox, switch or radio option."""
    return Box(
        Row([mark, Text(text)]) if text else mark,
        on_press=node_id, label=text or kind, selected=selected, disabled=disabled,
        padding=SPACE_XS, radius=RADIUS_SM,
    ).to_node()


class Checkbox(Component):
    """Boolean checkbox control dispatching ``UiAction(node_id)`` on click."""

    def __init__(
        self,
        node_id: str,
        label: str = "",
        checked: bool = False,
        disabled: bool = False,
    ) -> None:
        self.node_id = node_id
        self.label = label
        self.checked = bool(checked)
        self.disabled = bool(disabled)

    def to_node(self) -> dict | None:
        mark = Box(
            Canvas(
                [CanvasPolyline([(4.5, 9.5), (7.5, 12.5), (13.5, 5.5)], _theme.bg, width=2.0)],
                width=18, height=18, grow=False,
            ) if self.checked else None,
            width=18, height=18, radius=5,
            fill="accent" if self.checked else "",
            stroke="" if self.checked else "muted", stroke_width=1.5,
        )
        return _choice(self.node_id, mark, self.label, "Checkbox", self.checked, self.disabled)


class Toggle(Component):
    """Boolean toggle control (`Switch` alias)."""

    def __init__(
        self,
        node_id: str,
        value: bool | None = None,
        label: str = "",
        *,
        on: bool | None = None,
        disabled: bool = False,
    ) -> None:
        self.node_id = node_id
        resolved = on if on is not None else (value if value is not None else False)
        self.value = bool(resolved)
        self.on = self.value
        self.label = label
        self.disabled = bool(disabled)

    def to_node(self) -> dict | None:
        knob = Box(width=14, height=14, radius=7, fill="bg" if self.value else "fg")
        track = Box(
            Row([Spacer(16), knob], gap=0) if self.value else knob,
            width=36, height=20, radius=10, padding=3,
            fill="accent" if self.value else "fg/20",
        )
        return _choice(self.node_id, track, self.label, "Switch", self.value, self.disabled)


Switch = Toggle


class Radio(Component):
    """Single-choice radio group dispatching ``UiAction(f"{node_id}:{idx}")``."""

    def __init__(
        self,
        node_id: str,
        options: list[str] | None = None,
        selected: int = 0,
        disabled: bool = False,
    ) -> None:
        self.node_id = node_id
        self.options = list(options) if options is not None else []
        self.selected = int(_require_finite("Radio.selected", selected))
        self.disabled = bool(disabled)

    def to_node(self) -> dict | None:
        return Column([
            Keyed(_RadioOption(self, i), key=str(i)) for i in range(len(self.options))
        ], gap=0).to_node()


class _RadioOption(Component):
    def __init__(self, group: Radio, index: int) -> None:
        self.group = group
        self.index = index

    def to_node(self) -> dict | None:
        selected = self.index == self.group.selected
        mark = Box(
            Box(width=8, height=8, radius=4, fill="bg" if selected else ""),
            width=18, height=18, radius=9, padding=5,
            fill="accent" if selected else "",
            stroke="" if selected else "muted", stroke_width=1.5,
        )
        return _choice(
            f"{self.group.node_id}:{self.index}", mark, self.group.options[self.index],
            "Option", selected, self.group.disabled,
        )


class Slider(Component):
    """Numeric range slider control with decrement/increment buttons and progress bar."""

    def __init__(
        self,
        node_id: str,
        value: float = 0.0,
        min: float = 0.0,
        max: float = 1.0,
        *,
        disabled: bool = False,
    ) -> None:
        self.node_id = node_id
        self.value = float(_require_finite("Slider.value", value))
        self.min = float(_require_finite("Slider.min", min))
        self.max = float(_require_finite("Slider.max", max))
        self.disabled = bool(disabled)

    def to_node(self) -> dict:
        span = self.max - self.min
        ratio = (self.value - self.min) / span if span > 0 else 0.0
        ratio = max(0.0, min(1.0, ratio))
        return {
            "type": "row",
            "children": [
                {
                    "type": "button",
                    "label": "-",
                    "on_click": f"{self.node_id}:dec",
                    "style": "secondary",
                    "disabled": self.disabled,
                },
                {"type": "progress-bar", "value": ratio, "max": 1.0},
                {
                    "type": "button",
                    "label": "+",
                    "on_click": f"{self.node_id}:inc",
                    "style": "secondary",
                    "disabled": self.disabled,
                },
                {"type": "text", "text": f"{self.value:.2f}"},
            ],
            "gap": 6.0,
        }


class Select(Component):
    """Single-choice option selector."""

    def __init__(
        self,
        node_id: str,
        options: list[str] | None = None,
        selected: int | None = None,
        placeholder: str = "Select…",
        disabled: bool = False,
    ) -> None:
        self.node_id = node_id
        self.options = list(options) if options is not None else []
        if selected is not None:
            _require_finite("Select.selected", selected)
        self.selected = selected
        self.placeholder = placeholder
        self.disabled = bool(disabled)

    def to_node(self) -> dict:
        if not self.options:
            return {
                "type": "button",
                "label": self.placeholder,
                "on_click": self.node_id,
                "style": "secondary",
                "disabled": True,
            }
        children = [
            {
                "type": "button",
                "label": opt,
                "on_click": f"{self.node_id}:{i}",
                "style": "primary" if i == self.selected else "secondary",
                "disabled": self.disabled,
            }
            for i, opt in enumerate(self.options)
        ]
        return {"type": "row", "children": children, "gap": 4.0}


class DateTimePicker(Component):
    """Date/time input field."""

    def __init__(
        self,
        node_id: str,
        value: str = "",
        mode: str = "date",
    ) -> None:
        self.node_id = node_id
        self.value = value
        self.mode = mode

    def to_node(self) -> dict:
        placeholder = {
            "date": "YYYY-MM-DD",
            "time": "HH:MM",
            "datetime": "YYYY-MM-DD HH:MM",
        }.get(self.mode, "YYYY-MM-DD")
        return {
            "type": "TextInput",
            "value": self.value,
            "placeholder": placeholder,
            "on_change": self.node_id,
            "on_submit": self.node_id,
            "password": False,
        }


# ── Lists, Navigation & Tables ────────────────────────────────────────────────


@dataclass(frozen=True)
class ListBadge:
    """A short trailing label on a ``ListItem`` row, drawn as a pill in ``color``."""

    text: str
    color: BadgeColor = "neutral"


@dataclass(frozen=True)
class ListItem:
    """A keyed item with a label, optional detail, and named actions.

    The first action is the default activation. Keys are opaque, nonblank,
    and unique within a list. Keep the key when an item moves or changes label.

    ``status`` is a ``BadgeColor`` drawn as a mark before the label. ``badges``
    are ``ListBadge`` pills drawn after it, in order. The label elides first;
    when the row is still too narrow the host drops badges from the right.

    ``children`` are ``ListItem`` rows drawn indented beneath this one. Keys
    are unique across every depth. ``folded`` folds the item the first time it
    appears; after that the host owns folding (Left/Right, ``h``/``l``, Enter,
    the fold mark) and keeps it by key across refreshes.
    """

    key: str
    label: str
    detail: str | None = None
    actions: tuple[Action, ...] | list[Action] = ()
    status: BadgeColor | None = None
    badges: tuple[ListBadge, ...] | list[ListBadge] = ()
    children: tuple["ListItem", ...] | list["ListItem"] = ()
    folded: bool = False


@dataclass(frozen=True)
class ListGroup:
    """A named, non-selectable header over ``items`` in a keyed ``SelectList``.

    The host draws the label with a count of the group's top-level items (the
    ones with no parent) and folds the group like a parent item; ``folded``
    applies at first appearance only.
    """

    key: str
    label: str
    items: tuple[ListItem, ...] | list[ListItem] = ()
    folded: bool = False


class SelectList(Component):
    """Scrollable, selectable list view with keyboard and click navigation.

    Pass ``ListItem`` values with a stable list ``key`` to let the host own
    selection and keyboard movement. Items nest through ``ListItem.children``;
    pass ``groups=[ListGroup(...)]`` instead of ``items`` to draw them under
    named headers. Left/Right and ``h``/``l`` fold and unfold, and are not
    available as ``shortcuts``. ``initial_selection`` seeds a new list.
    Clicking a row selects it. Enter on a row with children folds or unfolds
    it; Enter on any other row invokes its first action.
    ``on_selection_change`` receives a ``UiValueChange`` with the selected
    item key as its value (empty when cleared). Activating a named item
    action separately delivers ``UiAction`` with ``node_key``, ``item_key``,
    and ``action_id``. The optional ``shortcuts`` map binds unmodified
    keys to action IDs for the selected item, without adding buttons.

    Existing positional lists also accept:
    - ``list[dict]`` with ``name`` (or ``label``) and optional ``description``,
      ``leading``, ``trailing``
    - ``list[str]`` of row labels
    - ``list[Component]`` of custom row components

    When ``on_select`` is set, clicking row ``i`` dispatches
    ``UiAction(f"{on_select}:{i}")``. Use :meth:`SelectList.move_cursor` (or
    top-level :func:`move_cursor`) in ``update()`` to handle ``j``/``k``/arrow
    keys.
    """

    move_cursor = staticmethod(move_cursor)

    def __init__(
        self,
        items: list[Any] | None = None,
        selected_idx: int = 0,
        *,
        selected: int | None = None,
        on_select: str | None = None,
        key: str | None = None,
        initial_selection: str | None = None,
        on_selection_change: str | None = None,
        shortcuts: dict[str, str] | None = None,
        groups: list[ListGroup] | None = None,
    ) -> None:
        if groups is not None:
            if items is not None:
                raise _InvalidSelectListError("SelectList takes items or groups, not both")
            if not isinstance(groups, list) or any(not isinstance(group, ListGroup) for group in groups):
                raise _InvalidSelectListError("SelectList groups must be a list of ListGroup")
            items = [item for group in groups for item in group.items]
        self.groups = groups
        if not isinstance(items, list):
            raise TypeError(
                f"SelectList items must be a list, got {type(items).__name__}."
            )
        if selected_idx is not None:
            _require_finite("SelectList.selected_idx", selected_idx)
        if selected is not None:
            _require_finite("SelectList.selected", selected)
        self.key = key
        self.initial_selection = initial_selection
        self.on_selection_change = on_selection_change
        self.shortcuts = shortcuts if shortcuts is not None else {}
        if key is not None or groups is not None or any(isinstance(item, ListItem) for item in items):
            if not isinstance(key, str) or not key.strip():
                raise _InvalidSelectListError("SelectList requires a nonblank list key")
            if on_select is not None or selected is not None or selected_idx != 0:
                raise _InvalidSelectListError("Keyed SelectList accepts initial_selection and on_selection_change")
            if initial_selection is not None and (not isinstance(initial_selection, str) or not initial_selection.strip()):
                raise _InvalidSelectListError("SelectList initial_selection must be a nonblank item key")
            if on_selection_change is not None and (not isinstance(on_selection_change, str) or not on_selection_change.strip()):
                raise _InvalidSelectListError("SelectList on_selection_change must be a nonblank handler ID")
            if not isinstance(self.shortcuts, dict) or any(
                not isinstance(key, str) or not isinstance(action, str)
                for key, action in self.shortcuts.items()
            ):
                raise _InvalidSelectListError("SelectList shortcuts must map keys to action IDs")
            self.items = list(items)
            self._validate_keyed_items()
            return
        if initial_selection is not None or on_selection_change is not None or shortcuts is not None:
            raise _InvalidSelectListError("Keyed selection options require a list key")
        for i, item in enumerate(items):
            if isinstance(item, (str, Component)):
                continue
            if isinstance(item, dict):
                if "name" not in item and "label" not in item and "type" not in item:
                    raise ValueError(
                        f"SelectList items[{i}] dict is missing required 'name' key. "
                        f"Got keys: {list(item.keys())}."
                    )
                continue
            raise TypeError(
                f"SelectList items[{i}] must be a dict, str, or Component, "
                f"got {type(item).__name__}: {item!r}"
            )
        self.items = items
        resolved_sel = selected if selected is not None else selected_idx
        self.selected_idx = int(resolved_sel) if resolved_sel is not None else 0
        self.on_select = on_select

    def _outline(self) -> list[tuple[ListItem, str | None, str | None]]:
        """Every item, depth first, with its parent key and group key."""
        rows: list[tuple[ListItem, str | None, str | None]] = []

        def walk(items: Any, parent: str | None, group: str | None) -> None:
            if not isinstance(items, (tuple, list)):
                raise _InvalidSelectListError("ListItem children must be a list of ListItem")
            for item in items:
                if not isinstance(item, ListItem):
                    raise _InvalidSelectListError("Keyed SelectList items must be ListItem instances")
                rows.append((item, parent, group))
                walk(item.children, item.key, group)

        if self.groups is None:
            walk(self.items, None, None)
        else:
            group_keys = set()
            for group in self.groups:
                if not isinstance(group.key, str) or not group.key.strip():
                    raise _InvalidSelectListError("ListGroup requires a nonblank key")
                if group.key in group_keys:
                    raise _InvalidSelectListError(f"SelectList has duplicate group key {group.key!r}")
                group_keys.add(group.key)
                if not isinstance(group.label, str) or not group.label.strip():
                    raise _InvalidSelectListError(f"ListGroup {group.key!r} requires a nonblank label")
                if not isinstance(group.folded, bool):
                    raise _InvalidSelectListError("ListGroup folded must be a boolean")
                walk(group.items, None, group.key)
        return rows

    def _validate_keyed_items(self) -> None:
        keys = set()
        for item, _parent, _group in self._outline():
            if not isinstance(item.folded, bool):
                raise _InvalidSelectListError("ListItem folded must be a boolean")
            if not isinstance(item.key, str) or not item.key.strip():
                raise _InvalidSelectListError("ListItem requires a nonblank key")
            if item.key in keys:
                raise _InvalidSelectListError(f"SelectList has duplicate item key {item.key!r}")
            keys.add(item.key)
            if not isinstance(item.label, str) or not item.label.strip():
                raise _InvalidSelectListError("ListItem requires a nonblank label")
            if item.detail is not None and not isinstance(item.detail, str):
                raise _InvalidSelectListError("ListItem detail must be text")
            if not isinstance(item.actions, (tuple, list)) or any(not isinstance(action, Action) for action in item.actions):
                raise _InvalidSelectListError("ListItem actions must contain Action instances")
            if item.status is not None:
                _validate_badge_color(item.status, widget="ListItem status")
            if not isinstance(item.badges, (tuple, list)) or any(not isinstance(badge, ListBadge) for badge in item.badges):
                raise _InvalidSelectListError("ListItem badges must contain ListBadge instances")
            for badge in item.badges:
                if not isinstance(badge.text, str) or not badge.text.strip():
                    raise _InvalidSelectListError("ListBadge requires nonblank text")
                _validate_badge_color(badge.color, widget="ListBadge")

    def handle_key(self, event_or_key: Any, count: int | None = None, selected: int = 0) -> Any:
        """Move selection for ``j``/``k``/``up``/``down``/``g``/``G``/``home``/``end``.

        When called on an instance as ``list_widget.handle_key(key)``, mutates
        ``self.selected_idx`` and returns ``True`` if the cursor moved.
        When called with ``(event_or_key, count, selected)``, acts like
        :func:`move_cursor` and returns the new index or ``None``.
        """
        if count is not None:
            return move_cursor(event_or_key, count, selected)
        if self.key is not None:
            return False
        nxt = move_cursor(event_or_key, len(self.items), self.selected_idx)
        if nxt is None or nxt == self.selected_idx:
            return False
        self.selected_idx = nxt
        return True

    def to_node(self) -> dict:
        if self.key is not None:
            self._validate_keyed_items()
            items = []
            for entry, parent, group in self._outline():
                fields = asdict(_replace(entry, children=()))
                del fields["children"]
                items.append({**fields, "parent": parent, "group": group})
            return {
                "type": "select_list",
                "_declared_list_key": self.key,
                "items": items,
                "groups": [
                    {"key": group.key, "label": group.label, "folded": group.folded}
                    for group in self.groups or []
                ],
                "initial_selection": self.initial_selection,
                "on_selection_change": self.on_selection_change,
                "shortcuts": list(self.shortcuts.items()),
            }
        rows = []
        for idx, item in enumerate(self.items):
            # An explicitly keyed item gives its key to its selectable row.
            row_key = ""
            if isinstance(item, Keyed):
                row_key = item.key
                item = item.child
            if isinstance(item, Component) or (isinstance(item, dict) and "type" in item):
                # The arena encoder reads the component key before conversion.
                item_node: Any = item
            else:
                text = (
                    str(item.get("name", item.get("label", "")))
                    if isinstance(item, dict)
                    else str(item)
                )
                description = ""
                leading = ""
                trailing = ""
                if isinstance(item, dict):
                    description = str(item.get("description", "") or "")
                    leading = str(item.get("leading", "") or "")
                    trailing = str(item.get("trailing", "") or "")
                if description:
                    main: Any = {
                        "type": "column",
                        "children": [
                            {"type": "text", "text": text, "bold": True},
                            {
                                "type": "text",
                                "text": description,
                                "size": 12.0,
                                "color": "muted",
                            },
                        ],
                        "gap": 2.0,
                    }
                else:
                    main = {"type": "text", "text": text}
                if leading or trailing:
                    row_children: list[dict[str, Any]] = []
                    if leading:
                        row_children.append({"type": "text", "text": leading})
                    row_children.append(main)
                    if trailing:
                        row_children.append(
                            {
                                "type": "text",
                                "text": trailing,
                                "size": 12.0,
                                "color": "muted",
                            }
                        )
                    item_node = {"type": "row", "children": row_children, "gap": 8.0}
                else:
                    item_node = main
            row = {
                "type": "list_item",
                "child": item_node,
                "selected": idx == self.selected_idx,
                "on_select": f"{self.on_select}:{idx}" if self.on_select else None,
            }
            if row_key:
                row["_plexi_key"] = row_key
            rows.append(row)
        return {"type": "list_view", "items": rows}



class Breadcrumb(Component):
    """Horizontal trail of path segments separated by ``/``."""

    def __init__(self, items: list[str] | None = None) -> None:
        self.items = list(items) if items is not None else []

    def to_node(self) -> dict:
        children: list[dict] = []
        for i, seg in enumerate(self.items):
            if i > 0:
                children.append({"type": "text", "text": "/"})
            children.append({
                "type": "text",
                "text": str(seg),
                "bold": i == len(self.items) - 1,
            })
        return {"type": "row", "children": children, "gap": 6.0}


class Tabs(Component):
    """Tabbed container or standalone tab bar (`TabBar` alias).

    Can be constructed either with ``(label, panel_component)`` pairs::

        Tabs([("Overview", overview_panel), ("Logs", logs_panel)], active=0, node_id="tabs")

    or as a standalone tab bar::

        TabBar("gallery-tabs", tabs=["Overview", "Details", "Logs"], active=0)
    """

    def __init__(
        self,
        *args: Any,
        tabs: list[Any] | None = None,
        active: int = 0,
        node_id: str = "tabs",
    ) -> None:
        raw_tabs: list[Any] = []
        resolved_active = _require_finite("Tabs.active", active)
        resolved_node_id = node_id

        if args:
            first = args[0]
            if isinstance(first, str):
                resolved_node_id = first
                if len(args) >= 2 and isinstance(args[1], list):
                    raw_tabs = list(args[1])
                    if len(args) >= 3:
                        resolved_active = _require_finite("Tabs.active", args[2])
                elif tabs is not None:
                    raw_tabs = list(tabs)
                    if len(args) >= 2:
                        resolved_active = _require_finite("Tabs.active", args[1])
            else:
                raw_tabs = list(first)
                if len(args) >= 2:
                    resolved_active = _require_finite("Tabs.active", args[1])
                if len(args) >= 3:
                    resolved_node_id = str(args[2])
        elif tabs is not None:
            raw_tabs = list(tabs)

        self.node_id = resolved_node_id
        self.active = int(resolved_active)
        self.tabs: list[tuple[str, Component | None]] = [
            (str(t[0]), t[1]) if isinstance(t, tuple) else (str(t), None)
            for t in raw_tabs
        ]
        self._bar_only = bool(self.tabs) and all(panel is None for _, panel in self.tabs)

    def to_node(self) -> dict:
        tab_buttons = [
            {
                "type": "button",
                "label": label,
                "on_click": f"{self.node_id}:{i}",
                "style": "primary" if i == self.active else "secondary",
                "disabled": False,
            }
            for i, (label, _) in enumerate(self.tabs)
        ]
        tab_bar = {
            "type": "row",
            "children": tab_buttons,
            "gap": 4.0,
        }
        if self._bar_only:
            return tab_bar
        children: list[Any] = [tab_bar]
        if self.tabs:
            idx = max(0, min(self.active, len(self.tabs) - 1))
            active_panel = self.tabs[idx][1]
            if active_panel is not None:
                panel_node = active_panel.to_node() if hasattr(active_panel, "to_node") else active_panel
                if panel_node is not None:
                    children.append(panel_node)
        return {
            "type": "column",
            "children": children,
            "gap": 8.0,
        }


TabBar = Tabs


class Pagination(Component):
    """Prev / page-indicator / Next pagination bar."""

    def __init__(self, node_id: str, page: int = 0, total: int = 1) -> None:
        self.node_id = node_id
        self.page = int(_require_finite("Pagination.page", page))
        self.total = max(1, int(_require_finite("Pagination.total", total)))

    def to_node(self) -> dict:
        return {
            "type": "row",
            "children": [
                {
                    "type": "button",
                    "label": "‹ Prev",
                    "on_click": f"{self.node_id}:prev",
                    "style": "secondary",
                    "disabled": self.page <= 0,
                },
                {
                    "type": "text",
                    "text": f"{self.page + 1} / {self.total}",
                },
                {
                    "type": "button",
                    "label": "Next ›",
                    "on_click": f"{self.node_id}:next",
                    "style": "secondary",
                    "disabled": self.page + 1 >= self.total,
                },
            ],
            "gap": 8.0,
        }


class DataTable(Component):
    """Structured multi-column table with header row, selection, and row-click action (`Table` alias).

    When ``on_select`` is set, clicking row ``i`` dispatches
    ``UiAction(f"{on_select}:{i}")``.
    """

    def __init__(
        self,
        columns: list[str] | None = None,
        rows: list[list[Any]] | None = None,
        *,
        selected: int | None = None,
        selected_idx: int | None = None,
        on_select: str | None = None,
    ) -> None:
        self.columns = [str(c) for c in (columns or [])]
        self.rows = [[str(cell) for cell in r] for r in (rows or [])]
        if selected is not None:
            _require_finite("DataTable.selected", selected)
        if selected_idx is not None:
            _require_finite("DataTable.selected_idx", selected_idx)
        resolved_sel = selected if selected is not None else selected_idx
        self.selected = int(resolved_sel) if resolved_sel is not None else None
        self.on_select = on_select

    def to_node(self) -> dict:
        # Each row carries its own selection and complete action; the header
        # is ``columns`` on the table, never a child row.
        return {
            "type": "table",
            "columns": list(self.columns),
            "rows": [
                {
                    "type": "table_row",
                    "cells": list(r),
                    "selected": i == self.selected,
                    "on_select": f"{self.on_select}:{i}" if self.on_select else None,
                }
                for i, r in enumerate(self.rows)
            ],
        }


Table = DataTable


# ── Feedback & Status ─────────────────────────────────────────────────────────


class Banner(Component):
    """Tinted status banner with a semantic ``tone``."""

    def __init__(
        self,
        text: str,
        tone: BadgeColor = "neutral",
        title: str = "",
        dismissible: bool = False,
        node_id: str = "",
    ) -> None:
        self.text = text
        self.tone: BadgeColor = _validate_badge_color(tone, widget="Banner")  # type: ignore[assignment]
        self.title = title
        self.dismissible = bool(dismissible)
        self.node_id = node_id

    def to_node(self) -> dict | None:
        # The tone is always named, so it never rests on color alone.
        title = self.title or ("" if self.tone == "neutral" else self.tone.capitalize())
        lines: list[Component] = [Text(self.text)]
        if title:
            lines.insert(0, Text(title, bold=True, color="" if self.tone == "neutral" else self.tone))
        body: Component = Column(lines, gap=2, grow=True)
        if self.dismissible and self.node_id:
            body = Row([body, Button("×", self.node_id, style="ghost")])
        return Box(
            body, fill=f"{self.tone}/12", stroke=f"{self.tone}/35",
            radius=RADIUS_MD, padding=(10, 14), grow=True,
        ).to_node()


class ProgressBar(Component):
    """Horizontal progress indicator (`Progress` alias)."""

    def __init__(
        self,
        value: float = 0.0,
        max_value: float = 1.0,
        *,
        label: str = "",
        indeterminate: bool = False,
    ) -> None:
        self.value = float(_require_finite("ProgressBar.value", value))
        _require_finite("ProgressBar.max_value", max_value)
        self.max_value = float(max_value) if max_value > 0 else 1.0
        self.label = label
        self.indeterminate = bool(indeterminate)

    def to_node(self) -> dict:
        if self.indeterminate:
            return {"type": "spinner", "label": self.label}
        bar = {
            "type": "progress-bar",
            "value": self.value,
            "max": self.max_value,
        }
        if self.label:
            return {
                "type": "column",
                "children": [
                    {"type": "text", "text": self.label},
                    bar,
                ],
                "gap": 4.0,
            }
        return bar


Progress = ProgressBar


@dataclass
class Spinner(Component):
    """Animated indeterminate loading spinner."""

    label: str = ""

    def to_node(self) -> dict:
        return {"type": "spinner", "label": self.label}


class Skeleton(Component):
    """Placeholder loading lines."""

    def __init__(self, rows: int = 1) -> None:
        self.rows = max(1, int(_require_finite("Skeleton.rows", rows)))

    def to_node(self) -> dict | None:
        # A short last line reads as the end of a paragraph.
        return Column([
            Box(fill="fg/10", height=10, radius=5, grow=last is False, width=120 if last else None)
            for last in (self.rows > 1 and i == self.rows - 1 for i in range(self.rows))
        ], gap=SPACE_SM).to_node()


class Pending(Component):
    """Renders ``placeholder`` while ``active`` is true, otherwise ``child``."""

    def __init__(
        self,
        active: bool,
        child: Component,
        placeholder: Component | None = None,
    ) -> None:
        if not isinstance(child, Component):
            raise TypeError(
                f"Pending child must subclass Component, got {type(child).__name__}"
            )
        if placeholder is not None and not isinstance(placeholder, Component):
            raise TypeError(
                f"Pending placeholder must subclass Component, got {type(placeholder).__name__}"
            )
        self.active = bool(active)
        self.child = child
        self.placeholder = placeholder if placeholder is not None else Skeleton(rows=3)

    def to_node(self) -> dict | None:
        target = self.placeholder if self.active else self.child
        return target.to_node()


# ── Data Display & Overlays ───────────────────────────────────────────────────


class KeyValue(Component):
    """Two-column key/value metadata list."""

    def __init__(self, rows: list[tuple[str, str]] | None = None) -> None:
        self.rows = list(rows) if rows is not None else []

    def to_node(self) -> dict:
        children = [
            {
                "type": "row",
                "children": [
                    {"type": "text", "text": f"{k}:", "bold": True},
                    {"type": "text", "text": str(v)},
                ],
                "gap": 8.0,
            }
            for k, v in self.rows
        ]
        return {"type": "column", "children": children, "gap": 4.0}


class CodeBlock(Component):
    """Monospace code block with an optional language caption."""

    def __init__(self, code: str = "", language: str = "") -> None:
        self.code = code
        self.language = language

    def to_node(self) -> dict | None:
        lines: list[Component] = [Text(self.code, monospace=True)]
        if self.language:
            lines.insert(0, Text(self.language, size=TEXT_HINT, tone="muted"))
        return Box(
            lines, fill="bg_darkest", stroke="border", radius=RADIUS_MD, padding=SPACE_MD, grow=True,
        ).to_node()


class Avatar(Component):
    """Round initials mark derived from a display name."""

    def __init__(self, label: str = "") -> None:
        self.label = label

    def to_node(self) -> dict | None:
        parts = [p for p in self.label.strip().split() if p]
        initials = "".join(p[0].upper() for p in parts[:2]) or "?"
        return Box(
            Column([Text(initials, size=TEXT_HINT, bold=True, color="accent")],
                   align="center", justify="center", grow=True),
            fill="accent/18", width=30, height=30, radius=15,
        ).to_node()


class Icon(Component):
    """Named icon glyph."""

    def __init__(self, name: str = "", size: float = 16.0, tone: str = "body") -> None:
        self.name = name
        self.size = float(_require_finite("Icon.size", size))
        self.tone = tone

    def to_node(self) -> dict:
        return {"type": "text", "text": f"[{self.name}]", "size": self.size, "tone": self.tone}


class Tooltip(Component):
    """Inline tooltip hint displayed alongside a child component."""

    def __init__(self, text: str, child: Component) -> None:
        self.text = text
        self.child = child

    def to_node(self) -> dict:
        child_node = self.child.to_node() if hasattr(self.child, "to_node") else self.child
        return {
            "type": "row",
            "children": [
                child_node,
                {"type": "text", "text": f"({self.text})", "size": float(TEXT_CAPTION)},
            ],
            "gap": 6.0,
        }


class Accordion(Component):
    """Collapsible section header + body."""

    def __init__(
        self,
        node_id: str,
        title: str,
        child: Component,
        open: bool = False,
    ) -> None:
        self.node_id = node_id
        self.title = title
        self.child = child
        self.open = bool(open)

    def to_node(self) -> dict:
        glyph = "▾" if self.open else "▸"
        header = {
            "type": "button",
            "label": f"{glyph} {self.title}",
            "on_click": self.node_id,
            "style": "ghost",
            "disabled": False,
        }
        children: list[Any] = [header]
        if self.open:
            child_node = self.child.to_node() if hasattr(self.child, "to_node") else self.child
            if child_node is not None:
                children.append(child_node)
        return {"type": "column", "children": children, "gap": 4.0}


class EmptyState(Component):
    """Centered empty-state message with optional icon and description."""

    def __init__(
        self,
        title: str,
        description: str = "",
        icon: str = "",
    ) -> None:
        self.title = title
        self.description = description
        self.icon = icon

    def to_node(self) -> dict:
        children: list[dict] = []
        if self.icon:
            children.append({
                "type": "text",
                "text": self.icon,
                "size": float(TEXT_TITLE),
                "color": "accent",
                "align": "center",
            })
        else:
            children.append({
                "type": "badge",
                "text": "empty",
                "color": "neutral",
            })
        children.append({
            "type": "text",
            "text": self.title,
            "bold": True,
            "size": float(TEXT_HEADING),
            "align": "center",
        })
        if self.description:
            children.append({
                "type": "text",
                "text": self.description,
                "color": "muted",
                "align": "center",
            })
        return {
            "type": "card",
            "padding": float(SPACE_XL),
            "child": {
                "type": "column",
                "children": children,
                "gap": 6.0,
                "align": "center",
            },
        }

    to_dict = to_node


class Modal(Component):
    """Framed modal dialog block."""

    def __init__(
        self,
        node_id: str,
        title: str,
        child: Component,
        open: bool = True,
    ) -> None:
        self.node_id = node_id
        self.title = title
        self.child = child
        self.open = bool(open)

    def to_node(self) -> dict | None:
        if not self.open:
            return {"type": "column", "children": [], "gap": 0.0}
        return Box([
            Row([
                Heading(self.title),
                Spacer(grow=True),
                Button("×", self.node_id, style="ghost"),
            ]),
            self.child,
        ], fill="surface", stroke="border", radius=RADIUS_LG, padding=SPACE_LG, grow=True).to_node()


# ── 2D Canvas Primitives ──────────────────────────────────────────────────────

CANVAS_WIRE_DECIMALS: int = 2


def _wire_float(v: float) -> float:
    return round(float(v), CANVAS_WIRE_DECIMALS)


@dataclass
class CanvasRect:
    x: float
    y: float
    width: float
    height: float
    fill: str
    radius: float = 0.0

    def __post_init__(self) -> None:
        _require_finite("CanvasRect.x", self.x)
        _require_finite("CanvasRect.y", self.y)
        _require_finite("CanvasRect.width", self.width)
        _require_finite("CanvasRect.height", self.height)
        _require_finite("CanvasRect.radius", self.radius)

    def to_command(self) -> dict:
        return {
            "type": "rect",
            "x": _wire_float(self.x),
            "y": _wire_float(self.y),
            "w": _wire_float(self.width),
            "h": _wire_float(self.height),
            "fill": self.fill,
            "radius": _wire_float(self.radius),
        }


@dataclass
class CanvasCircle:
    x: float
    y: float
    radius: float
    fill: str

    def __post_init__(self) -> None:
        _require_finite("CanvasCircle.x", self.x)
        _require_finite("CanvasCircle.y", self.y)
        _require_finite("CanvasCircle.radius", self.radius)

    def to_command(self) -> dict:
        return {
            "type": "circle",
            "cx": _wire_float(self.x),
            "cy": _wire_float(self.y),
            "r": _wire_float(self.radius),
            "fill": self.fill,
        }


@dataclass
class CanvasLine:
    x1: float
    y1: float
    x2: float
    y2: float
    color: str = "#cdd6f4"
    width: float = 1.0

    def __post_init__(self) -> None:
        _require_finite("CanvasLine.x1", self.x1)
        _require_finite("CanvasLine.y1", self.y1)
        _require_finite("CanvasLine.x2", self.x2)
        _require_finite("CanvasLine.y2", self.y2)
        _require_finite("CanvasLine.width", self.width)

    def to_command(self) -> dict:
        return {
            "type": "line",
            "x1": _wire_float(self.x1),
            "y1": _wire_float(self.y1),
            "x2": _wire_float(self.x2),
            "y2": _wire_float(self.y2),
            "color": self.color,
            "width": _wire_float(self.width),
        }


@dataclass
class CanvasText:
    x: float
    y: float
    text: str
    size: float = 14.0
    color: str = "#ffffff"
    bold: bool = False
    align: str = "left_top"
    monospace: bool = False

    def __post_init__(self) -> None:
        _require_finite("CanvasText.x", self.x)
        _require_finite("CanvasText.y", self.y)
        _require_finite("CanvasText.size", self.size)

    def to_command(self) -> dict:
        return {
            "type": "text",
            "x": _wire_float(self.x),
            "y": _wire_float(self.y),
            "text": self.text,
            "size": _wire_float(self.size),
            "color": self.color,
            "bold": self.bold,
            "align": self.align,
            "monospace": self.monospace,
            "max_width": None,
            "elide": True,
            "selectable": False,
        }


CanvasPoint: TypeAlias = tuple[float, float]
"""One ``(x, y)`` position on a ``Canvas``."""


def _wire_points(name: str, points: Sequence[CanvasPoint]) -> list[list[float]]:
    return [[_wire_float(_require_finite(name, x)), _wire_float(_require_finite(name, y))] for x, y in points]


@dataclass
class CanvasPolyline:
    """One connected line through ``points``."""

    points: Sequence[CanvasPoint]
    color: str
    width: float = 1.0

    def __post_init__(self) -> None:
        _require_finite("CanvasPolyline.width", self.width)

    def to_command(self) -> dict:
        return {
            "type": "polyline",
            "points": _wire_points("CanvasPolyline.points", self.points),
            "color": self.color,
            "width": _wire_float(self.width),
        }


@dataclass
class CanvasArea:
    """The region between ``points`` and ``baseline``, shaded ``top`` to ``bottom``."""

    points: Sequence[CanvasPoint]
    baseline: float
    top: str
    bottom: str

    def __post_init__(self) -> None:
        _require_finite("CanvasArea.baseline", self.baseline)

    def to_command(self) -> dict:
        return {
            "type": "area",
            "points": _wire_points("CanvasArea.points", self.points),
            "baseline": _wire_float(self.baseline),
            "top": self.top,
            "bottom": self.bottom,
        }


CanvasCommand: TypeAlias = (
    CanvasRect | CanvasCircle | CanvasLine | CanvasText | CanvasPolyline | CanvasArea
)
"""Any one drawing command accepted by ``Canvas``."""


class Canvas(Component):
    """2D vector drawing surface rendered natively by the host."""

    def __init__(
        self,
        commands: Sequence[CanvasCommand] | None = None,
        width: float = 640.0,
        height: float = 360.0,
        grow: bool = True,
        fit: str = "fill",
        key: str = "",
    ) -> None:
        if callable(commands):
            raise TypeError("Canvas expects typed canvas commands, not a draw callback")
        if fit not in ("fill", "contain"):
            raise ValueError("Canvas fit must be 'fill' or 'contain'")
        self.commands = list(commands or [])
        self.width = float(_require_finite("Canvas.width", width))
        self.height = float(_require_finite("Canvas.height", height))
        self.grow = bool(grow)
        self.fit = fit
        self.key = key

    def to_node(self) -> dict:
        serialized = [
            cmd.to_command() if hasattr(cmd, "to_command") else cmd
            for cmd in self.commands
        ]
        node: dict[str, Any] = {
            "type": "canvas",
            "width": self.width,
            "height": self.height,
            "grow": self.grow,
            "fit": self.fit,
            "commands": serialized,
        }
        return node


# ── Small Charts ──────────────────────────────────────────────────────────────


class Sparkline(Component):
    """Trend line with a soft fill, as wide as the space it is given."""

    def __init__(
        self,
        values: Sequence[float],
        *,
        color: BadgeColor = "accent",
        height: float = 36.0,
        label: str = "Trend",
    ) -> None:
        self.values = [float(_require_finite("Sparkline.values", v)) for v in values]
        self.color = _validate_badge_color(color, widget="Sparkline")
        self.height = float(_require_finite("Sparkline.height", height))
        self.label = label

    def to_node(self) -> dict | None:
        commands: list[CanvasCommand] = []
        if len(self.values) > 1:
            low, high = min(self.values), max(self.values)
            # Two units of room above and below keep the stroke inside the canvas.
            span, room = (high - low) or 1.0, max(self.height - 4.0, 0.0)
            points = [
                (200.0 * i / (len(self.values) - 1), 2.0 + room * (high - v) / span)
                for i, v in enumerate(self.values)
            ]
            ink = _ink(self.color)
            commands = [
                CanvasArea(points, self.height, _dim(ink, 80), _dim(ink, 0)),
                CanvasPolyline(points, ink, width=1.75),
            ]
        return Box(
            Canvas(commands, width=200, height=self.height),
            height=self.height, grow=True, label=self.label,
        ).to_node()


class Ring(Component):
    """Circular meter with an optional ``label`` in its middle."""

    def __init__(
        self,
        value: float,
        max_value: float = 1.0,
        *,
        size: float = 72.0,
        thickness: float = 7.0,
        color: BadgeColor = "accent",
        label: str = "",
    ) -> None:
        self.value = float(_require_finite("Ring.value", value))
        self.max_value = float(_require_finite("Ring.max_value", max_value))
        self.size = float(_require_finite("Ring.size", size))
        self.thickness = float(_require_finite("Ring.thickness", thickness))
        self.color = _validate_badge_color(color, widget="Ring")
        self.label = label

    def to_node(self) -> dict | None:
        share = min(1.0, max(0.0, self.value / self.max_value)) if self.max_value > 0 else 0.0
        middle, radius = self.size / 2, (self.size - self.thickness) / 2

        def arc(portion: float) -> list[CanvasPoint]:
            steps = max(2, math.ceil(72 * portion))
            turns = (math.tau * portion * i / steps for i in range(steps + 1))
            return [(middle + radius * math.sin(t), middle - radius * math.cos(t)) for t in turns]

        ink = _ink(self.color)
        commands: list[CanvasCommand] = [
            CanvasPolyline(arc(1.0), _dim(_theme.fg, 30), width=self.thickness)
        ]
        if share:
            filled = arc(share)
            commands.append(CanvasPolyline(filled, ink, width=self.thickness))
            # Round the two ends.
            commands += [
                CanvasCircle(*point, self.thickness / 2, ink) for point in (filled[0], filled[-1])
            ]
        if self.label:
            commands.append(CanvasText(
                middle, middle, self.label, size=self.size * 0.22, color=_theme.fg,
                bold=True, align="center",
            ))
        return Box(
            Canvas(commands, width=self.size, height=self.size, grow=False),
            label=self.label or f"{share:.0%}",
        ).to_node()


def _ink(color: str) -> str:
    """The live theme's hex color for a badge role, for ``Canvas`` commands."""
    return getattr(_theme, "muted" if color == "neutral" else color)


__all__ = [
    "Action", "ViewRoot",
    # Design tokens
    "SPACE_XS", "SPACE_SM", "SPACE_MD", "SPACE_LG", "SPACE_XL",
    "TEXT_HINT", "TEXT_CAPTION", "TEXT_BODY", "TEXT_HEADING",
    "TEXT_TITLE", "TEXT_TITLE_XL",
    "RADIUS_SM", "RADIUS_MD", "RADIUS_LG", "RADIUS_BADGE",
    "BadgeColor", "BADGE_COLORS",
    "TextColor", "TEXT_COLORS",
    "CANVAS_WIRE_DECIMALS",
    # Base & helpers
    "Component", "Keyed",
    "ensure_visible",
    "move_cursor",
    # Layout containers
    "Column", "HStack", "Row", "Card", "Box", "PAINT_ROLES", "Scrollable", "Grid",
    # Chrome & typography
    "SurfaceHeader", "Section", "Heading", "Label", "Text", "Markdown", "Spacer", "Divider",
    "Badge", "FooterKeys",
    # Buttons & form controls
    "Button", "Actions", "ActionBar", "TextInput", "TextEdit", "FormField",
    "Checkbox", "Toggle", "Switch", "Radio", "Slider", "Select", "DateTimePicker",
    # Lists, navigation & tables
    "SelectList", "ListItem", "ListBadge", "ListGroup", "Breadcrumb", "Tabs", "TabBar", "Pagination",
    "DataTable", "Table",
    # Feedback & status
    "Banner", "ProgressBar", "Progress", "Spinner", "Skeleton", "Pending",
    # Data display & overlays
    "KeyValue", "CodeBlock", "Avatar", "Icon", "Tooltip",
    "Accordion", "EmptyState", "Modal",
    # 2D Canvas
    "Canvas", "CanvasCommand", "CanvasRect", "CanvasCircle", "CanvasLine", "CanvasText",
    "CanvasPoint", "CanvasPolyline", "CanvasArea",
    # Small charts
    "Sparkline", "Ring",
]
