"""Node Click Probe - HostHarness node activation fixture (stints 0414, 1600).

Every action arrives through a node activation
(`AppRequest::ClickPaneNode`, `plexi pane click <pane_id> --node <ref>`), so a
test that only activates nodes proves the primitive end to end: read a
button's `ref` from `plexi pane state`, activate it, and observe the guest's
re-rendered `Text`.

The `multiline` arg shows a seeded two-line multiline `TextInput` whose edits
and Enter submits echo back as `Body:` and `Submitted:` text (newlines as `|`).
Submitting a body that contains `FAIL` raises, standing in for a failed save.

The `chips` arg shows three filter-chip buttons (Running, Ready, Blocked); a
click toggles that chip's `selected` flag, and a `Chips:` line lists the on ones.

The `markdown` arg shows a Stint task body as a `Markdown` node, the same
text the native counter fixture shows in its `markdown` mode.

The `task-rows` arg shows a keyed list of Stint-style task rows, each with a
status mark and trailing badges, the same rows the native counter fixture shows
in its `task-rows` mode.

The `keyed-list outline` args show a keyed list nested three levels deep under
three groups (Running, Up next, Backlog). Task B and the Backlog group are
declared folded at first appearance. `s` reorders every level, `d` removes two
rows and `m` repeats a nested key; `Changes:` counts delivered selection changes.
The native counter fixture shows the same outline in its `keyed-list outline` mode.
`keyed-list outline-empty` declares the same three groups with no items.

The `task-outline` arg shows that outline alone, every item open and only the
Backlog group folded, with status marks and badges and no row actions: the rows
the Stint board draws, at the dense single-line height.

The `task-board` arg shows the Stint board layout: filter chips, a text filter and
a long nested keyed list in the body, one task in `detail` (title, badges, text
and a long `Markdown` body). The host draws the detail beside the body when the
pane is wide and under it when narrow; Ctrl+D and Ctrl+U scroll it. The native
counter fixture shows the same view in its `task-board` mode. `task-board-short`
is the same view with one parent and one child per group, so a narrow pane shows
the end of the body and the start of the detail together.

The `keyboard` arg shows a view drivable by keys alone: an `autofocus` filter
field with `on_cancel`, a long keyed list, `on_find` and a trailing `FooterKeys`
the host draws beside two actions. `Cancels:` and `Finds:` count those actions
and `Events:` lists every action and key event the view received.
`keyboard plain` is the same view without `on_cancel`, `on_find` or the footer.
`keyboard search` is the Stint board's shape: the field exists only while
searching, Cmd+F opens it empty and Escape closes it. The native counter
fixture shows the same views in its `keyboard` mode.

The `s` key swaps the "Approve A" button for a "Delete B" button at the same
place in the tree, so a ref read before the swap must be refused after it.
"""

from plexi_sdk import state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import KeyEvent, UiAction, UiValueChange
from plexi_sdk.ui import (
    Action, Badge, Button, Column, FooterKeys, ListBadge, ListGroup, ListItem, Markdown, Row, Scrollable, SelectList, Text, TextInput,
    ViewRoot,
)

INCREMENT = "increment"
APPROVE = "approve"
DELETE = "delete"


def init(_size, args):
    return [
        SetTitle("Node Click Probe"),
        SetState({
            "count": state.get("count", 0),
            "approved": 0,
            "deleted": 0,
            "swapped": False,
            "recovery": args[:1] == ["view-root"],
            "bad_view": args[:2] == ["view-root", "malformed"],
            "restored": 0,
            "keyed_list": args[:1] == ["keyed-list"],
            "list_mode": args[1] if args[:1] == ["keyed-list"] and len(args) > 1 else "normal",
            "selected_key": "a",
            "activation": "",
            "multiline": args[:1] == ["multiline"],
            "body": "first line\nsecond line",
            "submitted": "",
            **({"chips": ["Running", "Blocked"]} if args[:1] == ["chips"] else {}),
            "markdown": args[:1] == ["markdown"],
            "task_rows": args[:1] == ["task-rows"],
            "task_outline": args[:1] == ["task-outline"],
            "task_board": args[:1] in (["task-board"], ["task-board-short"]),
            "board_short": args[:1] == ["task-board-short"],
            "filter": "",
            "keyboard": args[:1] == ["keyboard"],
            "kb_plain": args[1:2] == ["plain"],
            "kb_search": args[1:2] == ["search"],
            "searching": False,
            "cancels": 0,
            "finds": 0,
            "events": [],
        }),
    ]


CHIPS = ["Running", "Ready", "Blocked"]

TASK_ROWS = [
    ("1994", "Keyed lists nest: child rows, group headers, host-owned folding", "accent",
     [("frees 3", "neutral"), ("2h 10m", "neutral"), ("p2", "warning"), ("L", "accent")]),
    ("1993", "Keyed list rows show a status mark and trailing badges", "success",
     [("1h 5m", "neutral"), ("p2", "warning"), ("M", "accent")]),
    ("1996", "ViewRoot detail region", "danger", [("blocked", "danger"), ("p1", "danger")]),
    ("2001", "Stale SDK multiline test", "neutral", [("p3", "neutral")]),
]

OUTLINE = [
    ("running", "Running", False, [
        ("a", "Task A", False, [
            ("a1", "Task A1", False, [("a1x", "Task A1x", False, [])]),
            ("a2", "Task A2", False, []),
        ]),
        ("b", "Task B", True, [("b1", "Task B1", False, [])]),
    ]),
    ("next", "Up next", False, [("c", "Task C", False, []), ("d", "Task D", False, [])]),
    ("backlog", "Backlog", True, [("e", "Task E", False, [])]),
]


def _outline(mode):
    groups = OUTLINE
    if mode == "outline-reorder":
        def flip(nodes):
            return [(key, label, folded, flip(children)) for key, label, folded, children in reversed(nodes)]
        groups = [(key, label, folded, flip(items)) for key, label, folded, items in (groups[1], groups[0], groups[2])]
    elif mode == "outline-remove":
        def drop(nodes):
            return [(key, label, folded, drop(children)) for key, label, folded, children in nodes
                    if key not in {"a2", "d"}]
        groups = [(key, label, folded, drop(items)) for key, label, folded, items in groups]
    elif mode == "outline-duplicate":
        groups = [groups[0], ("next", "Up next", False, [
            ("c", "Task C", False, [("a1x", "Task C copy", False, [])]), ("d", "Task D", False, []),
        ]), groups[2]]
    elif mode == "outline-empty":
        groups = [(key, label, folded, []) for key, label, folded, _ in groups]

    def item(key, label, folded, children):
        return ListItem(key, label, actions=[Action("open", "Open")], folded=folded,
                        status="accent" if key == "a" else None,
                        badges=[ListBadge("p2", "warning")] if key in {"a", "c"} else (),
                        children=[item(*child) for child in children])
    return [ListGroup(key, label, items=[item(*child) for child in items], folded=folded)
            for key, label, folded, items in groups]


TASK_BODY = '''## Scope

- A `Markdown(text)` component in both SDKs and a matching WIT node, drawn through the host's shared markdown style so every plugin that shows a task body gets the same rendering.
- Inert by construction: see [the spec](https://plexiapp.com/docs) and ![diagram](file:///etc/hosts), drawn as text.

## Done When

1. A test written first proves an image and a link open nothing.
2. Oversized input is refused at admission.

- [x] Python fixture
- [ ] Native fixture

```sh
plexi pane state 3
```
'''


def update(event):
    if state.get("keyboard", False):
        if isinstance(event, UiValueChange) and event.handler_id == "filter":
            return [SetState({"filter": event.value})]
        changes = {}
        if isinstance(event, UiAction):
            changes["events"] = [*state.get("events", []), f"a:{event.handler_id}"]
            if event.handler_id in ("cancel", "find"):
                field = {"cancel": "cancels", "find": "finds"}[event.handler_id]
                changes[field] = state.get(field, 0) + 1
                if state.get("kb_search", False):
                    changes["searching"] = event.handler_id == "find"
                    if event.handler_id == "find":
                        changes["filter"] = ""
        elif isinstance(event, KeyEvent) and event.pressed:
            changes["events"] = [*state.get("events", []), f"k:{event.key}"]
        return [SetState(changes)] if changes else []
    if state.get("task_board", False):
        if isinstance(event, UiValueChange) and event.handler_id == "filter":
            return [SetState({"filter": event.value})]
        return []
    if state.get("chips") is not None:
        if isinstance(event, UiAction) and event.handler_id.startswith("chip:"):
            chip = event.handler_id.split(":", 1)[1]
            on = state.get("chips")
            return [SetState({"chips": [c for c in CHIPS if (c in on) != (c == chip)]})]
        return []
    if state.get("multiline", False):
        if isinstance(event, UiValueChange) and event.handler_id == "body":
            return [SetState({"body": event.value})]
        if isinstance(event, UiAction) and event.handler_id == "commit":
            if "FAIL" in state.get("body", ""):
                raise RuntimeError("save failed")
            return [SetState({"submitted": state.get("body", "")})]
        return []
    if state.get("keyed_list", False):
        if isinstance(event, UiValueChange) and event.handler_id == "selection":
            changes = {"selected_key": event.value, "changes": state.get("changes", 0) + 1}
            if state.get("list_mode") == "remove-on-select" and event.value == "b":
                changes["list_mode"] = "remove"
            return [SetState(changes)]
        if isinstance(event, UiAction) and (
            event.node_key in {"grants", "other-grants"}
            and event.action_id in {"open", "shortcut", "bound-open"} and event.action_id == event.handler_id
            and event.item_key and event.args == {}
        ):
            return [SetState({
                "activation": f"{state.get('activation', '')}/{event.item_key}",
                "activated_list": event.node_key,
            })]
        if isinstance(event, KeyEvent) and event.pressed:
            mode = {"s": "reorder", "d": "remove", "m": "duplicate", "p": "reparent"}.get(event.key)
            if mode and state.get("list_mode", "").startswith("outline"):
                mode = None if mode == "reparent" else f"outline-{mode}"
            if mode:
                return [SetState({"list_mode": mode})]
            if event.key in {"enter", "space", "up", "down", "left", "right", "h", "l"}:
                return [SetState({"activation": "unexpected raw key"})]
        return []
    if state.get("recovery", False):
        if isinstance(event, UiAction) and (
            event.node_key == "recovery" and event.action_id == "restore"
            and event.item_key is None and event.args == {}
        ):
            return [SetState({"restored": state.get("restored", 0) + 1})]
        if isinstance(event, KeyEvent) and event.pressed:
            if event.key in ("enter", "space"):
                return [SetState({"restored": state.get("restored", 0) + 100})]
            return [SetState({"bad_view": event.key == "m"})]
        return []
    if isinstance(event, UiAction):
        field = {INCREMENT: "count", APPROVE: "approved", DELETE: "deleted"}.get(event.handler_id)
        if field is not None:
            return [SetState({field: state.get(field, 0) + 1})]
    if isinstance(event, KeyEvent) and event.pressed and event.key == "s":
        return [SetState({"swapped": not state.get("swapped", False)})]
    return []


def _task_outline():
    def item(key, label, _folded, children):
        return ListItem(key, label, status={"a": "accent", "b": "danger", "c": "success"}.get(key),
                        badges=[ListBadge("p2", "warning")] if key in {"a", "c"} else (),
                        children=[item(*child) for child in children])
    return [ListGroup(key, label, items=[item(*child) for child in items], folded=folded)
            for key, label, folded, items in OUTLINE]


BOARD_GROUPS = [("running", "Running"), ("next", "Up next"), ("backlog", "Backlog")]
BOARD_STATUS = ["accent", "success", "danger", "warning", "neutral"]


def _board_groups(short=False):
    """Three groups of fourteen parents with three children each, or with `short`
    one parent and one child each."""
    parents, kids = (1, 1) if short else (14, 3)
    def item(key, label, at, children=()):
        return ListItem(key, label, status=BOARD_STATUS[at % len(BOARD_STATUS)],
                        badges=[ListBadge(f"p{at % 4 + 1}", "warning")], children=list(children))
    return [
        ListGroup(group, label, items=[
            item(f"{group}-{n}", f"Stint {1000 + 14 * g + n}: a parent task", n, [
                item(f"{group}-{n}-{c}", f"Stint {2000 + 100 * g + 3 * n + c}: a child task", n + c)
                for c in range(kids)
            ])
            for n in range(parents)
        ])
        for g, (group, label) in enumerate(BOARD_GROUPS)
    ]


def _task_board():
    return ViewRoot(
        [
            Row([Button(chip, f"chip:{chip}", selected=chip != "Blocked") for chip in CHIPS]),
            TextInput("filter", value=state.get("filter", ""), placeholder="Filter tasks", on_change="filter"),
            SelectList(groups=_board_groups(state.get("board_short", False)), key="tasks", initial_selection="running-0"),
        ],
        detail=[
            Text("Stint 1996: ViewRoot detail region", bold=True),
            Row([Badge("p2", "warning"), Badge("size m", "accent"), Badge("in progress", "success")]),
            Text("Beside the list when the pane is wide, under it when narrow."),
            Markdown("\n\n".join(TASK_BODY for _ in range(6))),
        ],
        key="task-board", title="Stint board",
        actions=[Action("open", "Open", selected_list="tasks"), Action("close", "Close")],
    )


KEYBOARD_KEYS = [("j", "down"), ("k", "up"), ("cmd+f", "find"), ("esc", "leave field")]
ROW_KEYS = ["a", "b", "c", *(f"{n:02}" for n in range(4, 41))]


def _keyboard():
    plain = state.get("kb_plain", False)
    return ViewRoot(
        [
            Text(f"Filter: {state.get('filter', '')}"),
            Text(f"Cancels: {state.get('cancels', 0)}"),
            Text(f"Finds: {state.get('finds', 0)}"),
            Text("Events: " + ",".join(state.get("events", []))),
            *([TextInput("filter", value=state.get("filter", ""), placeholder="Filter rows", on_change="filter",
                         autofocus=True, on_cancel="" if plain else "cancel")]
              if state.get("searching", False) or not state.get("kb_search", False) else []),
            SelectList([ListItem(key, f"Row {key}") for key in ROW_KEYS], key="rows", initial_selection="a"),
            *([] if plain else [FooterKeys(KEYBOARD_KEYS)]),
        ],
        key="keyboard", title="Keyboard",
        actions=[Action("open", "Open", selected_list="rows"), Action("close", "Close")],
        on_find=None if plain else "find",
    )


def view():
    if state.get("keyboard", False):
        return _keyboard()
    if state.get("task_board", False):
        return _task_board()
    if state.get("task_outline", False):
        return Column([SelectList(groups=_task_outline(), key="tasks", initial_selection="a")], grow=True)
    if state.get("markdown", False):
        return Column([Scrollable(Markdown(TASK_BODY))], grow=True)
    if state.get("task_rows", False):
        return Column([SelectList([
            ListItem(key, label, status=status,
                     badges=[ListBadge(text, color) for text, color in badges])
            for key, label, status, badges in TASK_ROWS
        ], key="tasks", initial_selection="1993")], grow=True)
    if state.get("chips") is not None:
        on = state.get("chips")
        return Column([
            Text("Chips: " + ",".join(on)),
            Row([Button(chip, f"chip:{chip}", selected=chip in on) for chip in CHIPS]),
        ], grow=True)
    if state.get("multiline", False):
        return Column([
            Text("Body: " + state.get("body", "").replace("\n", "|")),
            Text("Submitted: " + state.get("submitted", "").replace("\n", "|")),
            TextInput("body", value=state.get("body", ""), placeholder="Write a note",
                      on_submit="commit", multiline=True),
        ], grow=True)
    if state.get("keyed_list", False) and state.get("list_mode", "").startswith("outline"):
        mode = state.get("list_mode")
        return ViewRoot([
            Text(f"Selection: {state.get('selected_key', '')}"),
            Text(f"Changes: {state.get('changes', 0)}"),
            Text(f"Activations: {state.get('activation', '')}"),
            Text(f"Inventory: {mode}"),
            SelectList(groups=_outline(mode), key="grants", initial_selection="a",
                       on_selection_change="selection"),
        ], key="keyed-list", title="Task outline")
    if state.get("keyed_list", False):
        mode = state.get("list_mode", "normal")
        keys = [f"{index:04}" for index in range(4000)] if mode == "large" else {
            "reorder": ["c", "a", "b"], "remove": ["a", "c"],
            "duplicate": ["a", "a"], "empty": [],
        }.get(mode, ["a", "b", "c"])
        rows = [ListItem(key, f"Grant {key}", f"Workspace permission {key}",
                         actions=[Action("open", "Open entry", selected_only=mode == "selected-only")])
                for key in keys]
        grants = SelectList(rows, key="grants", initial_selection="a" if mode != "large" else "0000",
                            on_selection_change="selection", shortcuts={"x": "shortcut"})
        lists = [grants]
        if mode == "reparent":
            other = SelectList([ListItem("a", "Other grant a", actions=[Action("open", "Open entry")])],
                               key="other-grants", on_selection_change="selection")
            lists = [Column([grants]), other]
        return ViewRoot([
            Text(f"Selection: {state.get('selected_key', '')}"),
            Text(f"Activations: {state.get('activation', '')}"),
            Text(f"Inventory: {mode}"),
            *([Text(f"Activated list: {state.get('activated_list')}")]
              if state.get("activated_list") else []),
            *lists,
        ], key="keyed-list", title="Permission inventory",
            actions=[Action("bound-open", "Open selection", selected_list="grants")] if mode == "bound-open" else [])
    if state.get("recovery", False):
        summary = f"Restored: {state.get('restored', 0)}"
        return ViewRoot(
            [Text(summary, tone="body"), *[
                Text(f"Deleted project notes {index:02}", tone="body") for index in range(1, 25)
            ]],
            key="recovery",
            title="Recently deleted",
            subtitle="Review before restoring",
            actions=[Action("restore", " " if state.get("bad_view") else "Restore")],
        )
    count = state.get("count", 0)
    decision = (
        Button("Delete B", DELETE)
        if state.get("swapped", False)
        else Button("Approve A", APPROVE)
    )
    return Column([
        Text(str(count), bold=True),
        Button("Increment", INCREMENT),
        decision,
        Text(f"approved:{state.get('approved', 0)} deleted:{state.get('deleted', 0)}"),
    ], grow=True)
