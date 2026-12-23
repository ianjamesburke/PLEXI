"""Populated widgets shared by pytest and the host UI wire contract."""

from collections import defaultdict
from inspect import Parameter, signature

from plexi_sdk import ui
from plexi_sdk._adapter import _encode_uitree


def case(widget, /, *args, _controls=None, **kwargs):
    return widget, args, kwargs, _controls or {}


WIDGET_SAMPLES = {
    "ViewRoot": case(
        ui.ViewRoot,
        [ui.SelectList([ui.ListItem("one", "One")], key="outline")],
        key="root", title="Title", subtitle="Subtitle",
        detail=[ui.Text("Detail")], on_find="find",
        actions=[ui.Action("restore", "Restore", "Unavailable", "outline")],
    ),
    "Column": case(ui.Column, [ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Keyed": case(ui.Keyed, ui.Label("content"), key="content"),
    "Card": case(ui.Card, [ui.Text("Card body")], padding=16, gap=4),
    "Box": case(
        ui.Box, [ui.Text("Tile"), ui.Text("Body")], fill="surface", hover="accent/12",
        stroke="#abcdef", stroke_width=2, radius=8, padding=(4, 6), width=90, height=40,
        grow=True, gap=3, on_press="open", label="Open tile", selected=True, disabled=True,
        _controls={"label": "Close tile"},
    ),
    "Sparkline": case(ui.Sparkline, [1, 3, 2], color="success", height=20, label="Load"),
    "Ring": case(ui.Ring, 1, 4, size=60, thickness=5, color="warning", label="25%"),
    "HStack": case(ui.HStack, [ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Row": case(ui.Row, [ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Actions": case(ui.Actions, [ui.Button("Send", "send")], gap=5, align="start"),
    "ActionBar": case(ui.ActionBar, actions=[ui.Button("Send", "send")], gap=5, align="start"),
    "SurfaceHeader": case(ui.SurfaceHeader, "Title", "Subtitle"),
    "Section": case(ui.Section, "Title", ui.Label("First"), ui.Label("Second"), gap=3),
    "Heading": case(ui.Heading, "Title", size=17, color="#c0ffee", align="center", truncate=True),
    "Label": case(ui.Label, "Body", size=15, bold=True, tone="success", align="end", truncate=True),
    "Text": case(ui.Text, "Body", size=15, color="#c0ffee", bold=True, truncate=True, align="end", tone="muted", monospace=True),
    "Markdown": case(ui.Markdown, "## Body\n- item"),
    "Spacer": case(ui.Spacer, 5, grow=True),
    "Divider": case(ui.Divider),
    "Badge": case(ui.Badge, "tag", color="accent"),
    "Banner": case(ui.Banner, "Saved", tone="success", title="Done", dismissible=True, node_id="dismiss"),
    "Button": case(ui.Button, "Click", "btn-id", style="primary", disabled=True, selected=True),
    "Checkbox": case(ui.Checkbox, "chk-id", label="Agree", checked=True, disabled=True),
    "Toggle": case(ui.Toggle, "toggle-id", value=True, label="Enabled", disabled=True),
    "Switch": case(ui.Switch, "switch-id", on=True, label="Enabled", disabled=True),
    "Radio": case(ui.Radio, "radio-id", options=["A", "B"], selected=1, disabled=True),
    "Slider": case(ui.Slider, "slider-id", value=0.5, min=0.25, max=2, disabled=True),
    "Select": case(ui.Select, "select-id", options=["A", "B"], selected=1, disabled=True),
    "DateTimePicker": case(ui.DateTimePicker, "dt-id", value="2026-01-01", mode="datetime"),
    "FormField": case(
        ui.FormField, "field-id", "Label", value="text", placeholder="Enter",
        required=True, password=True, autofocus=True,
        on_change="edit", on_submit="save",
    ),
    "TextInput": case(
        ui.TextInput,
        "field-id", value="draft", placeholder="Enter text", on_change="edit",
        on_submit="submit", on_cancel="cancel", autofocus=True, multiline=True,
    ),
    "TextEdit": case(ui.TextEdit, node_id="secret", value="draft", password=True),
    "SelectList": case(
        ui.SelectList,
        [{"name": "one", "description": "detail", "leading": "*", "trailing": ">"}, "Two"],
        selected_idx=1, on_select="pick",
    ),
    "Breadcrumb": case(ui.Breadcrumb, ["Home", "Sub"]),
    "Tabs": case(ui.Tabs, [("Tab", ui.Label("content"))]),
    "TabBar": case(ui.TabBar, tabs=["One", "Two"], active=1, node_id="tb"),
    "Pagination": case(ui.Pagination, "page-id", page=1, total=3),
    "DataTable": case(ui.DataTable, columns=["Col"], rows=[["Val"]], selected=0, on_select="pick"),
    "Table": case(ui.Table, columns=["Col"], rows=[["Val"]], selected_idx=0, on_select="pick"),
    "Grid": case(ui.Grid, 1, [ui.Label("a"), ui.Label("b")], gap=3),
    "ProgressBar": case(ui.ProgressBar, 1.5, max_value=3, label="Loading"),
    "Progress": case(ui.Progress, value=0.5, label="Loading"),
    "Spinner": case(ui.Spinner, "Loading"),
    "Skeleton": case(ui.Skeleton, rows=2),
    "Pending": case(
        ui.Pending, active=True, child=ui.Label("content"), placeholder=ui.Skeleton(rows=2),
    ),
    "KeyValue": case(ui.KeyValue, [("Key", "Val")]),
    "CodeBlock": case(ui.CodeBlock, "x = 1", language="python"),
    "Avatar": case(ui.Avatar, "Ian Burke"),
    "Icon": case(ui.Icon, "gear", size=18, tone="muted"),
    "Tooltip": case(ui.Tooltip, "hint", ui.Label("target")),
    "Accordion": case(ui.Accordion, "acc-id", "More", ui.Label("body"), open=True),
    "EmptyState": case(ui.EmptyState, "Empty", description="Nothing here", icon="!"),
    "Modal": case(ui.Modal, "modal-id", "Confirm", ui.Label("Sure?")),
    "Scrollable": case(ui.Scrollable, ui.Label("content"), horizontal=True),
    "FooterKeys": case(ui.FooterKeys, [(["g", "G"], "ends")], divider=False),
    "Canvas": case(
        ui.Canvas,
        [
            ui.CanvasRect(1, 1, 5, 5, "#ffffff", radius=2),
            ui.CanvasCircle(8, 8, 2, "#000000"),
            ui.CanvasLine(1, 2, 3, 4, color="#abcdef", width=2),
            ui.CanvasText(6, 6, "Canvas", size=12, color="#ffffff", bold=True, align="center", monospace=True),
            ui.CanvasPolyline([(1, 2), (3, 4)], "#abcdef", width=2),
            ui.CanvasArea([(1, 2), (3, 4)], 9, "#abcdef80", "#abcdef00"),
        ],
        width=120, height=100, grow=False, fit="contain", key="drawing",
    ),
}


def exported_widgets() -> set[str]:
    return {
        name for name in ui.__all__
        if isinstance(symbol := getattr(ui, name), type)
        and issubclass(symbol, ui.Component)
        and symbol is not ui.Component
    }


# Alternate calls exercise compositional parameters and aliases whose effects
# are mutually exclusive (for example TextInput IDs and explicit handlers).
EXTRA_SAMPLES = {
    "Badge (text and tone)": case(ui.Badge, text="Tag", tone="success"),
    "Label (elide)": case(ui.Label, "Body", elide=True, color="#c0ffee"),
    "Spacer (flex)": case(ui.Spacer, flex=True),
    "TextInput (id fallback)": case(ui.TextInput, id="field"),
    "FormField (id fallback)": case(ui.FormField, "field-id", "Label"),
    "SelectList (selection alias)": case(ui.SelectList, ["One", "Two"], selected=1),
    "SelectList (keyed outline)": case(
        ui.SelectList,
        _controls={"key": "other-outline"},
        key="outline", initial_selection="parent", on_selection_change="changed",
        shortcuts={"o": "open"},
        groups=[ui.ListGroup("group", "Group", items=[
            ui.ListItem(
                "parent", "Parent", detail="Detail", status="success",
                badges=[ui.ListBadge("p2", "accent")], folded=True,
                actions=[ui.Action("open", "Open", selected_only=True)],
                children=[ui.ListItem("child", "Child")],
            ),
        ], folded=True)],
    ),
    "ProgressBar (indeterminate)": case(ui.ProgressBar, indeterminate=True, label="Loading"),
    "Select (empty)": case(ui.Select, "select", placeholder="Pick an item"),
    "Modal (closed)": case(ui.Modal, "modal-id", "Confirm", ui.Label("Sure?"), open=False),
    "Pending (ready)": case(
        ui.Pending, active=False, child=ui.Label("content"), placeholder=ui.Skeleton(),
    ),
}


def _alternate(parameter, value):
    if parameter.default is not Parameter.empty and parameter.default != value:
        if isinstance(value, list) and parameter.default is None:
            return []
        return parameter.default
    # Required parameters have no default. Use a second valid value.
    if isinstance(value, bool):
        return not value
    if isinstance(value, str):
        return value + "-different"
    if isinstance(value, int):
        return value + 1
    if isinstance(value, ui.Component):
        return ui.Label("Different child")
    if isinstance(value, tuple):
        return ()
    if isinstance(value, list):
        return []
    raise AssertionError(f"No alternate for {parameter.name}: {value!r}")


def widget_samples(*, check_parameters=False) -> dict[str, ui.Component]:
    exports = exported_widgets()
    assert WIDGET_SAMPLES.keys() == exports, (
        f"missing widget samples: {exports - WIDGET_SAMPLES.keys()}, "
        f"stale widget samples: {WIDGET_SAMPLES.keys() - exports}"
    )
    samples = {}
    exercised = defaultdict(set)
    for name, (widget, args, kwargs, controls) in (WIDGET_SAMPLES | EXTRA_SAMPLES).items():
        samples[name] = widget(*args, **kwargs)
        if not check_parameters:
            continue
        constructor = signature(widget)
        bound = constructor.bind(*args, **kwargs)
        expected = _encode_uitree(samples[name])
        for parameter, value in bound.arguments.items():
            alternate = constructor.bind(*args, **kwargs)
            alternate.arguments[parameter] = (
                controls[parameter]
                if parameter in controls
                else _alternate(constructor.parameters[parameter], value)
            )
            candidate = _encode_uitree(widget(*alternate.args, **alternate.kwargs))
            # Compare the emitted fields and values of the entire arena. Some
            # parameters affect child nodes, synthesized labels, or arena keys.
            if candidate != expected:
                exercised[widget].add(parameter)

    if check_parameters:
        missing = {
            widget.__name__: sorted(signature(widget).parameters.keys() - exercised[widget])
            for widget, _, _, _ in WIDGET_SAMPLES.values()
            if signature(widget).parameters.keys() - exercised[widget]
        }
        assert not missing, f"Constructor arguments with no observed wire effect: {missing}"
    return samples
