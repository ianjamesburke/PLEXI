"""Populated widgets shared by pytest and the host UI wire contract."""

from plexi_sdk import ui

WIDGET_SAMPLES = {
    "ViewRoot": lambda: ui.ViewRoot(
        [ui.SelectList([ui.ListItem("one", "One")], key="outline")],
        key="root", title="Title", subtitle="Subtitle",
        detail=[ui.Text("Detail")], on_find="find",
        actions=[ui.Action("restore", "Restore", "Unavailable", "outline")],
    ),
    "Column": lambda: ui.Column([ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Keyed": lambda: ui.Keyed(ui.Label("content"), key="content"),
    "Card": lambda: ui.Card([ui.Text("Card body")], padding=16, gap=4),
    "HStack": lambda: ui.HStack([ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Row": lambda: ui.Row([ui.Text("Child")], gap=3, align="end", justify="center", grow=True),
    "Actions": lambda: ui.Actions([ui.Button("Send", "send")], gap=8, align="start"),
    "ActionBar": lambda: ui.ActionBar([ui.Button("Send", "send")], gap=8, align="start"),
    "SurfaceHeader": lambda: ui.SurfaceHeader("Title", "Subtitle"),
    "Section": lambda: ui.Section("Title"),
    "Heading": lambda: ui.Heading("Title", size=17, color="#c0ffee", align="center", truncate=True),
    "Label": lambda: ui.Label("Body", size=15, bold=True, tone="success", align="end", truncate=True),
    "Text": lambda: ui.Text("Body", size=15, color="#c0ffee", bold=True, truncate=True, align="end", tone="muted"),
    "Markdown": lambda: ui.Markdown("## Body\n- item"),
    "Spacer": lambda: ui.Spacer(5, grow=True),
    "Divider": lambda: ui.Divider(),
    "Badge": lambda: ui.Badge("tag", color="accent"),
    "Banner": lambda: ui.Banner("Saved", tone="success", title="Done", dismissible=True, node_id="dismiss"),
    "Button": lambda: ui.Button("Click", "btn-id", style="primary", disabled=True, selected=True),
    "Checkbox": lambda: ui.Checkbox("chk-id", label="Agree"),
    "Toggle": lambda: ui.Toggle("toggle-id", value=True, label="Enabled"),
    "Switch": lambda: ui.Switch("switch-id", on=False, label="Enabled"),
    "Radio": lambda: ui.Radio("radio-id", options=["A", "B"]),
    "Slider": lambda: ui.Slider("slider-id", value=0.5),
    "Select": lambda: ui.Select("select-id", options=["A", "B"], selected=0),
    "DateTimePicker": lambda: ui.DateTimePicker("dt-id", value="2026-01-01"),
    "FormField": lambda: ui.FormField("field-id", "Label", value="text", placeholder="Enter", required=True, autofocus=True),
    "TextInput": lambda: ui.TextInput(
        "field-id", value="draft", placeholder="Enter text", on_change="edit",
        on_submit="submit", on_cancel="cancel", autofocus=True, multiline=True,
    ),
    "TextEdit": lambda: ui.TextEdit("secret", value="draft", password=True),
    "SelectList": lambda: ui.SelectList(
        [{"name": "one", "description": "detail", "leading": "*", "trailing": ">"}], on_select="pick"
    ),
    "Breadcrumb": lambda: ui.Breadcrumb(["Home", "Sub"]),
    "Tabs": lambda: ui.Tabs([("Tab", ui.Label("content"))]),
    "TabBar": lambda: ui.TabBar("tb", tabs=["One", "Two"], active=0),
    "Pagination": lambda: ui.Pagination("page-id", page=0, total=3),
    "DataTable": lambda: ui.DataTable(columns=["Col"], rows=[["Val"]], selected=0, on_select="pick"),
    "Table": lambda: ui.Table(columns=["Col"], rows=[["Val"]], selected=0, on_select="pick"),
    "Grid": lambda: ui.Grid(2, [ui.Label("a"), ui.Label("b")]),
    "ProgressBar": lambda: ui.ProgressBar(1.5, max_value=3, label="Loading"),
    "Progress": lambda: ui.Progress(value=0.5, label="Loading"),
    "Spinner": lambda: ui.Spinner("Loading"),
    "Skeleton": lambda: ui.Skeleton(rows=2),
    "Pending": lambda: ui.Pending(
        active=True, child=ui.Label("content"), placeholder=ui.Skeleton(rows=3)
    ),
    "KeyValue": lambda: ui.KeyValue([("Key", "Val")]),
    "CodeBlock": lambda: ui.CodeBlock("x = 1", language="python"),
    "Avatar": lambda: ui.Avatar("Ian Burke"),
    "Icon": lambda: ui.Icon("gear"),
    "Tooltip": lambda: ui.Tooltip("hint", ui.Label("target")),
    "Accordion": lambda: ui.Accordion("acc-id", "More", ui.Label("body"), open=True),
    "EmptyState": lambda: ui.EmptyState("Empty", description="Nothing here"),
    "Modal": lambda: ui.Modal("modal-id", "Confirm", ui.Label("Sure?")),
    "Scrollable": lambda: ui.Scrollable(ui.Label("content"), horizontal=True),
    "FooterKeys": lambda: ui.FooterKeys([(["g", "G"], "ends")], divider=False),
    "Canvas": lambda: ui.Canvas(
        [
            ui.CanvasRect(1, 1, 5, 5, "#ffffff", radius=2),
            ui.CanvasCircle(8, 8, 2, "#000000"),
            ui.CanvasLine(1, 2, 3, 4, color="#abcdef", width=2),
            ui.CanvasText(6, 6, "Canvas", size=12, color="#ffffff", bold=True, align="center"),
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


def widget_samples() -> dict[str, ui.Component]:
    exports = exported_widgets()
    assert WIDGET_SAMPLES.keys() == exports, (
        f"missing widget samples: {exports - WIDGET_SAMPLES.keys()}, "
        f"stale widget samples: {WIDGET_SAMPLES.keys() - exports}"
    )
    return {
        **{name: factory() for name, factory in WIDGET_SAMPLES.items()},
        "SelectList (keyed outline)": ui.SelectList(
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
        "ProgressBar (indeterminate)": ui.ProgressBar(indeterminate=True, label="Loading"),
        "Select (empty)": ui.Select("select"),
        "Modal (closed)": ui.Modal("modal-id", "Confirm", ui.Label("Sure?"), open=False),
        "Pending (ready)": ui.Pending(
            active=False, child=ui.Label("content"), placeholder=ui.Skeleton(),
        ),
    }
