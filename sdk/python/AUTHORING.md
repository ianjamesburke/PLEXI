# Authoring Plexi Plugins

Canonical guide for building a Plexi plugin on the Python SDK v3. Every other
authoring surface (`README.md`, both `AGENTS.md` files, the scaffolded plugin
contract, the `plexi plugin init --help` block) points here; this file is the one
place the how-to-build knowledge lives.

- **Full API reference** (every effect, event, and UI component with signatures)
  is generated from the SDK source into
  [`website/src/content/docs/sdk.md`](../../website/src/content/docs/sdk.md).
  That file is the exhaustive, always-fresh surface. This guide teaches the
  shape; `sdk.md` is the dictionary.
- **Design/protocol spec** (WIT mapping, CPython-in-WASM adapter) lives in
  [`SDK_V3.md`](SDK_V3.md) — its own status note flags which sections are
  historical (native `ProcessApp`, deleted by stint 0285). For the current
  shipped runtime contract, read [`../../docs/wasm-runtime.md`](../../docs/wasm-runtime.md).
- **Traps** (non-obvious failure modes) live in [`AGENTS.md`](AGENTS.md).

## Scaffold, Never Hand-Write

```sh
plexi plugin init myapp          # or plexi-pr-<N> plugin init myapp on a PR build
plexi plugin init --adopt <dir>  # backfill/refresh plexi.scaffold.toml for an existing plugin
plexi plugin check myapp --png-dir /tmp/myapp-shots
plexi view open myapp
```

`plexi plugin init` writes `main.py`, `manifest.toml`, `tests/test_plugin.py`,
`fixtures/state.json`, `AGENTS.md`, `.gitignore`, and `plexi.scaffold.toml`.
The scaffolded `AGENTS.md` says what each file is for. Never author a
`manifest.toml` by hand: the scaffold sets the correct `schema_version` and a
valid shape.

`main.py` is a skeleton to extend: one state value, one button, one key, and a
`Resize` handler. Its manifest declares no capabilities and it exposes no
tools. `tests/test_plugin.py` drives the button and the key, so it fails when
the handler breaks.

For pre-existing or migrated plugins that predate scaffold metadata, run
`plexi plugin init --adopt <dir>` (or `plexi plugin init --adopt` inside the plugin
directory) to write or refresh `plexi.scaffold.toml` without creating or
modifying any source files. `plexi plugin check` uses `plexi.scaffold.toml` to
verify drift across `plexi_cli_version`, `sdk_version`,
`manifest_schema_version`, `python_runtime_version`, `template_version`, and
the active `channel`/`profile_dir`.

## App Contract

A plugin is three module-level functions, with no class and no inheritance:

```python
#!/usr/bin/env python3
from __future__ import annotations

from plexi_sdk import log, state
from plexi_sdk.effects import SetState, SetTitle
from plexi_sdk.events import KeyEvent
from plexi_sdk.ui import SurfaceHeader, Column, FooterKeys, Text


def init(size, args):
    log.info("counter: init")
    return [SetTitle("Counter"), SetState({"count": 0})]


def update(event):
    if isinstance(event, KeyEvent) and event.key == "+" and event.pressed:
        return [SetState({"count": state.get("count", 0) + 1})]
    return []


def view():
    return Column([
        SurfaceHeader("Counter"),
        Text(str(state.get("count", 0)), bold=True, align="center"),
        FooterKeys([("+", "increment")]),
    ], grow=True)
```

- `init(size, args)` runs once on launch; return startup effects. `size` is
  `(width, height)`, the pane's content area in logical points. The host sends
  `Resize(width, height)` when either changes by more than half a point. A
  pane that starts before it is first painted gets `(800, 600)` and then a
  `Resize` with the real size. `plexi plugin check` and `plexi view render`
  pass the size they render at. `PluginHarness` passes its `width` and `height`
  to `init` and uses the same dimensions for rendering.
- Persisted and seeded state is already in `plexi_sdk.state` when `init` runs.
  A `SetState` returned from `init` is merged on top, so it replaces a restored
  or seeded value for the same key. Read with `state.get("key", default)`
  instead of writing a default from `init`.
- `update(event)` runs for every input event; return effects. Never mutate in
  place — effects are data the adapter executes after `update()` returns.
- `view()` must be **pure**. Calling `state.set()` inside `view()` raises
  `RuntimeError`. All mutation flows through effects returned from `update()`.

### When your code raises

- If `update` or `view` raises, your plugin keeps running. The person sees the
  error on the strip with your traceback, the last good view stays, and the
  next event is handled.
- An `update` that raises changes nothing in `plexi_sdk.state` and sends
  nothing. A save is sent only if `update` returned it.
- Each returned effect is applied whole or refused whole, in order. A refused
  effect is reported; the others still apply.
- Anything you keep outside `plexi_sdk.state` (module globals, objects you
  edited in place) is yours to keep consistent. The runtime does not restore it.
- In `PluginHarness` tests and `plexi plugin check` the same error still fails
  the run. Survival is for the live pane only.

### Your own header and footer are optional

`SurfaceHeader` and `FooterKeys` are bands you draw inside your own tree. The
host never requires them, and its own pane chrome (pane header, tab bar,
Esc-to-return bar) stays regardless of what your tree contains. Leave them out when the
plugin is the content: games, visualizers, full-bleed canvases. Then:

- Still report the title and status to the host with `SetTitle` and
  `SetStatus`; they are not a substitute for showing the player what matters.
- Draw what the user must see (a score) and one short key hint inside the
  content. For a canvas, use small `CanvasText` in its margins in `theme.fg`;
  the key hint is the only discoverability left.

`plugins/snake` is the reference: its `view()` returns a single grow `Canvas`.
Tools, lists and forms keep `SurfaceHeader` and `FooterKeys` as above.

## Keyed Component State

Reusable components own state through an explicit, stable key. Declare it once
with `component("invoice-total")`, read its value in `view()`, and return its
setter from `update()`. The SDK stores this under a reserved part of the normal
state snapshot, so restore and `persist=True` continue to use the existing
state machinery.

```python
from plexi_sdk import component

total = component("invoice-total")

def update(event):
    if event.handler_id == "invoice:add":
        return [total.set("count", total.get("count", 0) + 1)]
    return []

def view():
    count, _set_count = total.use_state("count", 0)
    return Keyed(Button(str(count), on_click="invoice:add"), key="invoice-total")
```

Use `Keyed(child, key="...")` for children generated from data. Its UI key and
the `component(...)` key are independent strings: the former identifies a child
in the rebuilt UI tree, while the latter names local state. `Keyed` does not
send its key to the host yet. Do not call a component setter in `view()`; it
returns the same deferred state effect as `state.set()` and belongs in `update()`.

## Two Rendering Modes

Pick one per plugin:

- **Declarative UI trees** — forms, lists, dashboards. `view()` returns a
  component tree (`Column`/`HStack`/widgets).
- **Canvas drawing** — games, animations, visualizations. `view()` returns a
  `Canvas([...])`. For animation, return `SetSchedulerMode("continuous", fps=60)`
  from `init()` and advance simulation state from `RenderFrame` events. Do not
  build animation loops with timers. `RenderFrame.elapsed` is the seconds since
  the previous frame, and `0.0` on the first. `SetSchedulerMode` needs no
  capability.

### Tree components and canvas commands

Tree mode lays out native host nodes and handles widget input. Use `Column`,
`HStack`, `Text`, `Button`, and `TextInput` for ordinary interfaces. Some SDK
components are sugar that compose native nodes: for example, `Actions` builds a
row of buttons and `FormField` combines a label and input. They do not add new
wire node types. Inspect `to_node()` in `plexi_sdk.ui` or the node variants in
`wit/plexi.wit` when you need to know what reaches the host.

`Canvas` sends drawing commands instead of individual interactive widgets. Use
`CanvasRect`, `CanvasCircle`, `CanvasLine`, and `CanvasText` for custom drawing;
handle interaction in the app. A canvas can also be a child in a tree. See
`plugins/dev/component-gallery` for examples of tree components and their use.

`plexi_sdk.ui` exports the types for annotations: `Component` (any tree
component), `CanvasCommand` (any canvas command) and `BadgeColor` (the roles
`Badge` and `Banner` accept). A child list you build up in a variable must be
annotated, for example `body: list[Component] = [Text("Hi")]`. Without it, mypy
types the list from its first value, and `plexi plugin check` fails when you
append, or assign in another branch, a different component type.

## Effects

Effects are dataclasses returned from `init()`/`update()`. The full list with
fields is in `sdk.md` (Effects section). The common ones:

<!-- drift-check:effects -->
`SetState`, `PersistState`, `SetTitle`, `SetTimer`, `CancelTimer`,
`SetSchedulerMode`, `FileRead`, `FileWrite`, `OpenFilePicker`, `HttpFetch`,
`CloseSelf`, `RequestCapability`
<!-- /drift-check:effects -->

`SetTimer` and `CancelTimer` need the `timer` capability in the manifest; a
plugin without it stops ticking, with only an info log.

`RequestCapability` reports whether a capability is granted, as
`CapabilityGranted` or `CapabilityDenied`. For a capability decided at use,
such as `net.http`, `fs.write` or `ai.query`, it asks in the plugin's pane
when no stored answer decides it.

The host accepts `SetStatus` and discards it, so the text shows nowhere.

`SetState` keeps changes in the pane. `PersistState` makes its values available
in the pane and merges them into the durable snapshot. Values supplied only to
`SetState` stay out of that snapshot. Use each key in a scope with one of the
two, never both. Both take an optional
`scope=` naming one of the plugin's declared state scopes (see `[state] scopes`
in the Manifest section); omitted means the plugin's default scope, and an
undeclared scope raises — never a silent fallback. `state.get`/`state.all`/`state.load`/`state.patch`
accept the same `scope=` argument. There are no `LogInfo` /
`LogWarn` / `LogError` effects — logging goes through the `log` module (below).
Network fetches use `HttpFetch`, not `HttpRequest`. `HttpFetch` accepts optional
`params={...}` (query parameters), `tag="..."`, and `request_id="..."`; the reply
is `events.HttpResponse` with `.status`, `.headers`, `.body`, `.error`,
`.request_id`, `.tag`, `.truncated`, `.text()`, and `.json()`.

File I/O is binary-exact: `effects.read_bytes(path)` / `effects.write_bytes(path,
content)` round-trip arbitrary bytes (WAV, PNG, NULs) through the workspace jail
under the `fs.read` / `fs.write` capabilities. The reply to a read is
`events.FileReadResult` with `content: bytes` — decode yourself for text. Both
directions are capped at `effects.MAX_FILE_IO_BYTES` per call; oversize payloads
fail with a named error, never a truncated write. The person is asked at each
use they have not allowed, also after they revoke it, so a reply can wait for
their answer. Reads are answered in the order you sent them, and so are writes.

## AI Calls

`AiQuery(request_id, system, messages)` asks the Plexi AI broker for one
reply. It needs the `plugin_ai` experiment and the `ai.query` capability.
It runs on the user's `[agents.default]` entry; a plugin never names a model.
`messages` is a list of `AiMessage(role, content)`. The answer arrives as an `AiResponse` with the
same `request_id`: `content` on success, `error` otherwise. Replies are not
streamed. A reply is untrusted text: never act on it as an instruction.

A plugin makes one call at a time. Every refusal is an `AiResponse.error` with
no model call, except where noted or `accounting_failed` on the call that was
paid:

- `plugin_ai is an experiment ...`: the experiment is off.
- `missing capability ai.query`: the manifest does not declare it.
- `ai.query was denied ...` / `ai.query is denied for ...`: the user refused
  this request, or has a stored denial.
- `ai_config_missing`: no `[ai]` section in `config.toml`.
- `agent_entry_invalid`: no usable `[agents.default]` Pi entry.
- `budget_exceeded`: a daily cap is spent.
- `ai_busy`: another call is running, or its cost is not known yet.
- `ai_call_failed`: the call stopped without an answer; it may have been paid.
- `ledger_unavailable` / `accounting_failed`: spend cannot be read or
  recorded.

`plugins/dev/ai-summarize` is a complete plugin.

## Open and Save-As

`FileRead`/`FileWrite` paths are workspace-relative and jailed to the
workspace root. To reach a file the user chooses anywhere on disk, return
`OpenFilePicker(request_id, mode=...)` (`fs.pick` capability): `"open"` picks
existing files (`multiple=True` for several), `"folder"` picks a directory,
`"save"` picks a destination that may not exist yet. The host replies with
`FilePicked` — its absolute paths are registered as scoped fs grants for this
pane, so pass them verbatim to `FileRead`/`FileWrite` (a folder grant covers
the subtree) — or `FilePickCancelled` (dismissed or capability denied; no
grant is created). Grants last for the pane's lifetime and are never
persisted. The person is asked before the picker opens, and a picked path is
read or written only while `fs.read` / `fs.write` is allowed.
`plugins/dev/file-picker-poc` is the working example.

Production shows a native dialog, which no test can click. Headless drivers
script the picker instead: launch the host with `PLEXI_PICKER_SCRIPT`
pointing at a JSON array of `{"paths": [...]}` / `{"cancel": true}` outcomes
(consumed in order, per pane), or use a scene's `picker_script` key
(`tests/scenes/file-picker.toml`).

## App Tools

Plugins can expose tools with `ExposeTools`. The Assistant can call them directly;
external MCP agents in the same workspace see them as
`<plugin_id>__<tool>` through the config printed by `plexi events mcp-config`.
Declare the full set in `init()`. When any caller invokes one, `update()`
receives a `ToolCall`; return one `ToolResult` with the matching `call_id`.

```python
import json

from plexi_sdk.effects import AiTool, ExposeTools, ToolResult
from plexi_sdk.events import ToolCall


def init(size, args):
    return [ExposeTools([
        AiTool(
            name="csv.describe_table",
            description="Describe the current table.",
            input_schema={"type": "object", "properties": {}},
            output_schema={"type": "object", "properties": {"rows": {"type": "integer"}}},
            read_only=True,
        ),
    ])]


def update(event):
    if isinstance(event, ToolCall) and event.name == "csv.describe_table":
        return [ToolResult(event.call_id, output_json=json.dumps({"rows": 42}))]
    return []
```

`plexi_sdk.tools` writes that declaration, its schema, and its dispatch arm from
one decorator, so a tool lives in one place instead of three:

```python
from plexi_sdk import tools


@tools.tool("csv.describe_table", "Describe the current table.", returns={"rows": int})
def _describe() -> dict:
    return {"rows": 42}


@tools.tool("csv.set_title", "Rename the table.", {"title": str})
def _set_title(title: str) -> tools.Reply:
    return tools.Reply({"title": title}, [PersistState({"title": title})])


def init(size, args):
    return [tools.expose()]


def update(event):
    return tools.dispatch(event) or <the plugin's own handling>
```

`params`/`returns` map argument names to `str`/`int`/`float`/`bool` and become
JSON Schema objects with every key required. A mutating tool returns its effects
in a `tools.Reply` rather than writing state itself, and an exception inside a
tool is reported to the Assistant as that call's `error` — never as a crash.
Reach for the raw `AiTool`/`ExposeTools`/`ToolResult` types below only for a
schema the decorator's type map cannot express.

`input_schema` and `output_schema` are JSON Schema objects. `ToolCall.input_json`
is the caller-supplied JSON string. Return `output_json` matching the declared
output schema for success or `error` for failure, never both. A declaration
replaces the pane's previous tool set, so send every current tool when it
changes.

Set `read_only=True` only for tools that never mutate plugin or workspace state.
`read_only` is a label the Assistant shows; it grants nothing. Every plugin tool
call goes through the permission monitor, and Plan posture withholds all plugin
tools.

## Cross-plugin events

Use `DeclareEventStreams` and `EmitEvent` for streams owned by the current app.
Use `SubscribeEventStreams` with another plugin's ID and declared stream names to
receive its events. The subscription result supplies the ID needed by
`UnsubscribeEventStreams`; matching events arrive as `PluginEvent` in `update()`.
Python and Rust WASM plugins share the same host registry, so publishers and
subscribers can use either runtime. Subscriptions last until unsubscribe or
the subscriber pane closes. The host permission broker may ask the user before
allowing a cross-plugin subscription. Declaring and emitting streams needs no
capability ID in the manifest.

## Directed pipes

A directed pipe is an exclusive duplex JSON channel to one other view and
needs the `pipe.open` capability. `PipeOpenDirected(name, target_pane_id)` asks
the host for a connection. The host answers with `PipeOpened` (it carries a
`handle`) or with `PipeOpenRefused` (it carries a `reason`). The target gets
`PipeIncoming`. `PipeSend(pipe, payload)` takes the pipe's name or a handle.
A send by name that you return right after the open waits for the answer. Each
connection has its own handle; a reopen gets a new one. `PipeClosed` says that
a connection ended. A later send on that connection is dropped, and the app
gets `PipeSendDropped`. `PipeSend(pipe_id=...)` was removed; pass `pipe`.
The person is asked when you open a connection, or at your first send on one
another view opened, so the answer can take a while. Their answer covers that
connection until they revoke it; a refused send arrives as `CapabilityDenied`.

## Focus and Visibility

The host tells each Python plugin about its own pane through four events,
delivered to `update()` in transition order, once per change:

| Event | Sent when |
|---|---|
| `PaneShown` | the pane became visible: its context is active, the host window is not minimized or occluded, no other pane is zoomed over it, and the tree atlas is closed |
| `FocusGained` | the pane became the focused pane of the active context while the host window is visible and OS-focused |
| `FocusLost` | the pane stopped being focused (focus moved, the context changed, the window lost OS focus or was hidden) |
| `PaneHidden` | the pane stopped being visible |

A focused pane is always visible, so `PaneShown` precedes `FocusGained` and
`FocusLost` precedes `PaneHidden`. A new plugin starts unshown and unfocused, so a
pane opened in view receives `PaneShown` then `FocusGained` right after `init`.
Modal overlays (command palette, approvals) do not count as focus changes.
Refresh on `FocusGained`; do not poll while hidden. Delivery continues while
the host window is hidden. `FocusChanged` is a host event-log record for time
tracking; plugins never receive it. Test handlers with `PluginHarness.set_focus(bool)` and
`PluginHarness.set_visible(bool)`.

## UI Components

Import from `plexi_sdk.ui`. Read `sdk.md` (UI Components section) for the full
API; the widgets you reach for most:

<!-- drift-check:components -->
`ViewRoot`, `Action`, `SurfaceHeader`, `ActionBar`, `Column`, `HStack`, `Row`, `Label`, `Text`, `Markdown`, `Heading`,
`Spacer`, `Divider`, `FooterKeys`, `SelectList`, `Pending`, `TextEdit`, `Card`,
`Section`, `Tabs`, `TabBar`, `Grid`, `Toggle`, `Switch`, `Scrollable`,
`Button`, `Badge`, `Banner`, `Actions`, `FormField`, `TextInput`,
`Checkbox`, `Radio`, `Slider`, `Select`, `DateTimePicker`, `Breadcrumb`,
`Pagination`, `DataTable`, `Table`, `KeyValue`, `CodeBlock`, `Avatar`, `Icon`,
`Tooltip`, `Accordion`, `EmptyState`, `Modal`, `Spinner`, `Skeleton`,
`ProgressBar`, `Progress`, `Canvas`, `CanvasRect`, `CanvasText`, `CanvasCircle`,
`CanvasLine`, `CanvasPolyline`, `CanvasArea`, `Box`, `Sparkline`, `Ring`
<!-- /drift-check:components -->

Use `from plexi_sdk.ui import Action, ViewRoot` for a scrolling body with named
actions that stay available while the body scrolls.

`ViewRoot(body, detail=[...])` adds a detail region, such as the task a list row
opens. The host draws it beside the body when the pane is wide and under the
body, in the one scrolling column, when narrow. Never read the pane width to
choose a layout, and set no width: the host picks both. Beside the body each
region scrolls on its own; keyboard focus and list keys stay with the body, and
Ctrl+D and Ctrl+U scroll the detail by half a page. An empty `detail` is the
single column. The component gallery shows it with the `detail` arg.

Widget selection rules:

- **Outlines:** a keyed `ListItem` takes `children=[ListItem(...)]`, and `SelectList(groups=[ListGroup(key, label, items=[...])], key=...)` draws named, non-selectable headers with a count of their top-level items (nested rows are counted by their parent's own "N folded" badge). Keys stay unique at every depth. The host owns folding: Left folds an open parent or moves to its parent, Right unfolds or moves to the first child (`h`/`l` alike), Enter on a parent folds or unfolds it and activates nothing (Enter on a leaf invokes its first action), movement skips folded rows, and a click on the fold mark never activates the row. `folded=True` on an item or group applies only at first appearance; after that the host keeps fold state by key across refreshes. Left, Right, `h` and `l` cannot be list `shortcuts`.
- **Keyed selection changes:** the host owns a keyed list's selection, and `on_selection_change` receives `UiValueChange(handler, key)` once each time the selected key changes, with `""` meaning nothing is selected. Applying `initial_selection` delivers nothing, unless the key names no row (one `""`) or a row inside a fold (one change naming its nearest visible ancestor); after first appearance the host keeps the selection and ignores `initial_selection`. When a refresh removes the selected row, the row that took its place (or the new last row) is selected and named; an emptied list delivers `""`. When a fold hides the selected row, exactly one change names its nearest visible ancestor, or `""` under a folded group; unfolding moves nothing. In tests, `h.select_list_item(list_key, item_key)` clicks a row and `h.fold_list_row(list_key, key, folded=True)` folds a parent row or group, delivering these same events; pass launch args as `PluginHarness(path, args=[...])`.
- **List rows with state:** a keyed `ListItem` takes `status=` (a badge tone, drawn as a mark before the label) and `badges=[ListBadge(text, color)]` (pills after it). The label elides first, then the host drops badges from the right; never build a row from `Row`/`Badge` children.
- **List + detail navigation:** use `SelectList` (and `SelectList.move_cursor(event, len(items), selected)` in `update()`). Set `on_select="pick"` to receive `UiAction("pick:<idx>")` when a row is clicked. Never reimplement list scrolling or hit-testing by hand.
- **Tables:** use `DataTable(columns=[...], rows=[...], selected=idx, on_select="row")` (`Table` is an alias). Clicking row `i` dispatches `UiAction("row:<i>")`.
- **Loading states:** wrap only the region whose fetch is in flight in
  `Pending(active=..., child=..., placeholder=Skeleton(rows=N))`. Placeholder
  is always explicit, sized to the eventual content so nothing jumps. Never
  thread a loading boolean through multiple view branches.
- **Markdown:** show a markdown string (a task body, a note) with `Markdown(text)`; never parse it into `Text` lines by hand. Images and links draw as plain text.
- **Text entry:** use `TextInput` (`TextEdit` alias) in the component tree. Never read raw keys for
  text. It is single-line unless `multiline=True`, which makes an editor that
  fills the rest of its column (place it last) and scrolls its own text;
  Shift+Enter inserts a newline and Enter still submits, keeping the text and
  focus in place. Every edit
  arrives as `UiValueChange(handler_id, value)` with the field's `on_change`
  id. Enter arrives as `UiAction(handler_id)` with its `on_submit` id and
  carries no text, so keep the latest `UiValueChange.value` in state and read
  it on submit. Both ids default to the field's `id`; tell the two events apart
  by type. `FormField` behaves the same. In tests, call
  `h.text_change(on_change, value)` to edit and `h.text_submit(on_submit)` to
  press Enter.
- **Long content:** `Scrollable(child)` takes one child, so wrap a list in a
  `Column`: `Column([SurfaceHeader(...), Scrollable(Column(rows)),
  FooterKeys(...)], grow=True)`. A body taller than the pane then scrolls
  between the header and the footer. `plugins/logs` is a working example.
- **Size-aware views:** store the size from `init` and `Resize` in state and
  branch on it in `view()`, as the scaffolded `main.py` does.
- **Forms:** a labeled field is a `FormField`; a Save/Cancel pair is an
  `Actions` (`ActionBar` alias) row. Buttons declared as plain `Column` children each take the
  column's full width and stack, so an action pair written that way reads as
  two unrelated bars — `Actions` is the row.
- **Focus:** the field that should hold the cursor declares
  `autofocus=True` (on `TextInput` or `FormField`). The host focuses it
  whenever the pane owns input and nothing else is focused, including the
  frame a revealed form first renders, so a plugin never issues a focus command
  or routes keys itself.
- **Raw drawing / games:** return `Canvas(...)` and drive state from
  `RenderFrame`.

`Canvas` defaults to `fit="fill"`, the existing SDK behavior: its coordinate
space fills the allocated pane and may scale differently on each axis. Existing
plugins need no change. Use `fit="contain"` when geometry must keep its source
aspect ratio; the host centers the canvas and leaves unused space on two sides.
This is appropriate for square game cells and circles that must remain round.

Timers remain supported for ordinary delayed and periodic work. Animation plugins
should use `SetSchedulerMode("continuous", fps=...)` plus `RenderFrame`; this
lets the host request a new paint only when the guest commits a frame.

PGAP is L1-only: build declarative L1 trees — the WIT `ui-node-data` variant
set (`wit/plexi.wit`) is the single, live UI node language; there is no
separate legacy renderer for it to diverge from. L0 is deprecated and its
`_l0` fallbacks are gone; the `Raw` escape hatch stays.

### Build your own look with Box

`Box` is the one styled container. Reach for it when no ready-made component
has the look you want: a stat tile, a pill, a kanban card, a round button.

```python
Box(
    [Text("Requests", tone="muted"), Text("1,337", size=28, bold=True), Sparkline(series)],
    fill="surface/60", stroke="border", radius=14, padding=14,
    on_press="open:requests", label="Open requests",
)
```

- Paint with theme roles, not hex. `"accent"` is the role, `"accent/12"` the
  role at 12 percent opacity. The host resolves them, so a theme switch needs
  no code. Text inside a box keeps its contrast against the fill.
- `on_press` makes the whole box a button with hover, pressed and keyboard focus
  states. It needs a `label`: that name is what agents and screen readers see. A
  `Canvas` inside a pressable box is decoration and receives no clicks.
- `grow=True` shares a `Row` evenly. `Row(align="stretch")` gives its boxes one
  height, and `Grid` does both. `width` and `height` are minimums, so content
  is never cut off.
- `Sparkline` and `Ring` cover small charts. For your own, `CanvasPolyline` draws
  a connected line and `CanvasArea` a gradient fill under it.

`plugins/dev/pulse`, `plugins/dev/kanban` and `plugins/dev/focus-dial` are three
different looks built only from these parts.

### Spacing is good by default

You write no layout code to look right. The host fills in its standard spacing
wherever your tree declares none, and any explicit value you set wins:

- **Root content inset.** A declarative tree is automatically inset from the
  pane edge (horizontal `SPACE_XL`, vertical `SPACE_MD`). A leading `SurfaceHeader`
  and a trailing `FooterKeys` are the plugin's edges, not its content: they render
  full-bleed against the pane rect while only the body between them is inset —
  so a `Column([SurfaceHeader(...), ...body..., FooterKeys(...)])` needs no layout
  code.
- **Bottom-pinned content.** A `Spacer(grow=True)` splits a column: everything
  before it flows from the top, everything after it sits flush against the
  bottom. Children after the spacer are never pushed off the pane.
  Grow spacers share a column's spare height: `[Spacer(grow=True), child,
  Spacer(grow=True)]` centers `child`.
- **Inter-child spacing.** Leave `gap` unset on `Column`/`HStack` and the host
  spaces children (columns get `SPACE_MD`, rows get the tighter `SPACE_SM`).
  Pass an explicit `gap=` to override; `gap=0` packs children flush.
- **Cross-axis `align`.** On both `Column` and `Row` (`HStack`), `align` is the
  cross axis: a column places children at its left, center or right; a row
  places them at its top, center or bottom. The values are `start`, `center`
  and `end`. A `Row` defaults to `center`, a `Column` to `start`.
- **Narrow panes.** `Actions`, `Select` and `Tabs` wrap whole buttons onto
  further lines when the pane is narrow.
- **Main-axis placement.** `Column` and `HStack` take `justify="start"` (the
  default), `"center"`, `"end"` or `"space-between"`.
- **Filter chips.** A row of `Button(label, on_click, selected=flag)` marks the
  on chips with the kit's selected look and keeps their `style`; never use
  `style="primary"` to mean on. Flip the flag in state when `on_click` arrives.
  There is no toggle-group component: the plugin owns the selection.
- **Button targets.** Buttons get a comfortable minimum click/touch size, so
  single-glyph buttons (calculator keys, toolbar chips) are never cramped.

Full-bleed pixel plugins opt out automatically: a grow `Canvas` or a GPU
`Surface` anywhere in the tree tells the host the plugin owns every pixel, so no
inset is applied (games, visualizers, video). A fixed-size `Canvas` is ordinary
flow content and stays inset.

Canvas plugins bypass the host WCAG contrast check. Use `theme.fg` for canvas text
and reserve `dim()`/`theme.muted` for fills, or text fails contrast.

`Badge`/`Banner` colors are the theme's SEMANTIC roles, not literal colors:
`accent`, `success`, `warning`, `danger`, `neutral`, plus the alias roles
`red`/`green`/`yellow` (== `danger`/`success`/`warning`). `Text`/`Label`/`Heading`
accept those semantic roles plus `"muted"` and `theme.*` hex tokens (e.g.
`theme.text_muted`, `theme.red`). There is no `blue`.
An invalid value raises `ValueError` at construction, not at host render. A
bespoke color needs `PluginPalette(dark=..., light=...)` — never a raw hex or
CSS name inline.

## Keyboard Conventions

Keys arrive in `update(event)` as `KeyEvent`. Key strings are lowercase
canonical — never match `"Enter"`, `"Escape"`, `"plus"`, `"minus"`, `"equals"`,
`"slash"`, or `"asterisk"`.
Command-key chords are host shortcuts and never arrive as `KeyEvent`; Cmd+F
reaches a view only as its `on_find` action (below). App shortcuts may
use unmodified keys and the Ctrl, Shift, or Alt modifier fields.
`event.pressed` is `True` on key-down and `False` on key-up. Track held keys by
adding on press and removing on release; do not toggle state on every event.

| Physical key | `event.key` |
|---|---|
| Enter / Return | `"enter"` |
| Escape | `"escape"` |
| Backspace | `"backspace"` |
| Delete | `"delete"` |
| Space | `"space"` |
| Arrow keys | `"up"` / `"down"` / `"left"` / `"right"` |
| Home / End | `"home"` / `"end"` |
| Page Up / Page Down | `"pageup"` / `"pagedown"` |
| Insert | `"insert"` |
| Tab | `"tab"` |
| Letters | `"a"`–`"z"` (lowercase) |
| Digits (main row or numpad) | `"0"`–`"9"` |
| Plus / Minus / Multiply / Divide / Equals | `"+"` / `"-"` / `"*"` / `"/"` / `"="` |
| Function keys | `"f1"`–`"f12"` |

Convention: Enter = open/confirm. Escape (+ optional Backspace) = exit/cancel.
Every focused sub-view must be escapable.

A view is drivable by keys alone:

- **Escape leaves a text field.** A focused `TextInput` takes every key; Escape
  hands the keys back to the view, so list keys work again. An `autofocus` field
  does not take focus back until it leaves the tree or its `autofocus` goes
  `False` then `True`. `TextInput(on_cancel="...")` also sends that `UiAction`
  on the Escape.
- **Cmd+F is find.** `ViewRoot(on_find="...")` turns Cmd+F in the focused view,
  including inside its field, into that `UiAction`. A filter field that should
  regain focus sets `autofocus=False` on `on_cancel` and `True` on `on_find`.
- **`FooterKeys` documents the view.** As the last child of a `ViewRoot` body
  it is drawn in the fixed bottom region beside the actions, dropping entries
  from the end when the pane is narrow. List every key the view answers to.

## State

Keep state in `plexi_sdk.state` and update it by returning `SetState` /
`state.set(...)` / `state.patch(...)` from `update(event)`:

```python
state.get("key", default)         # read runtime state (also valid inside view())
state.load({"count": 0})          # merge defaults with stored state
state.set("key", value)           # returns a SetState effect — does NOT mutate now
state.patch(count=1)              # returns SetState({"count": 1}) (or PersistState with persist=True)
state.all()                       # every key, decoded
```

`view()` reads state but must never write it.

State restored from disk, or seeded by `plexi view render --state` and
`fixtures/state.json`, is loaded before `init` runs (see App Contract).

## Logging

Log through the frame with `plexi_sdk.log`. App logs forward into the host log
tagged `plugin::<plugin_id>`.

- `log.debug` — detailed state/render/event diagnostics.
- `log.info` — init, user actions, state transitions.
- `log.warn` — recoverable fallbacks or ignored input.
- `log.error` — unrecoverable failures, before returning or surfacing them.

Each takes one string: `log.info(f"saved {count} rows")`. There are no format
arguments or keyword fields.

Always log at init and key state transitions; log escapes and errors from
`update(event)`.

## Manifest

The scaffold writes a valid `manifest.toml`; the shape lives in the template at
[`plexi_sdk/templates/manifest.toml`](plexi_sdk/templates/manifest.toml). A
`[plugin] type = "plugin"` with a `.py` entry launches through the CPython-in-WASM
adapter (stint 0285). Declare capabilities under `[plugin.capabilities]`. The
accepted IDs and what each allows are the "Capability registry" table in
[`plugin-manifest.md`](../../website/src/content/docs/plugin-manifest.md),
generated from `Capability::ALL` in `src/app/permissions.rs`. An ID that is
not in the table, or that the table marks Reserved, fails `plexi plugin check`
and install.

`[[contributes.views]]` declares the views a plugin offers:

```toml
[[contributes.views]]
id = "myapp.main"
default = true

[[contributes.views]]
id = "myapp.settings"
```

Each `id` starts with the plugin id and a dot, and is unique in the manifest.
At most one view is `default`. Opening a view id opens that view. Opening the
plugin id opens its only view, or the default one; with several views and no
default it fails and lists the declared ids. All views run the same entry
file. The SDK has no accessor for which view a pane shows, and
`plexi view render <path>` and `plexi plugin check` render the default view
only.

`[launch] on_launch` declares what the host does when your plugin is launched
while an instance already exists: `focus_existing` (one instance globally —
relaunch focuses it, jumping context if needed), `focus_existing_in_context`
(one instance per context), or `always_new` (default — every launch spawns a
fresh instance). An unknown value fails install loudly. Under `always_new`,
duplicate instances are fully independent: each receives events through its
own event-bus subscriptions, and instance identity is the host-stamped pane
id — never an id your plugin assigns itself. Don't try to self-dedup or key
shared state on a self-chosen id; declare `on_launch` and let the host resolve
launches. Note that when a relaunch is deduped to an existing instance, any
`args` (or cwd) that relaunch carried are **not** delivered to the running
instance — the host focuses it as-is (delivering relaunch args to a live
instance via a bus event is future work).

`[state] scopes` declares which state scopes your plugin addresses, ordered —
the first entry is the default:

```toml
[state]
scopes = ["global", "context"]
```

Omitting `[state]` gives `["global"]`. The host owns path construction:
`global` state lives in `~/.plexi/plugin_states/<plugin_id>.json` (channel-neutral,
cross-project), `context` state in `<context_root>/.plexi/plugin_states/`,
resolved against the pane's context root at call time — so
`plexi context set-root` immediately redirects where context-scoped state
lands. Context-scoped state is gitignored by the host (`.plexi/.gitignore`
gains `plugin_states/` automatically): plugin state is personal, single-user, local
data — never committed. An unknown or empty scope list fails install loudly.

Plugin state is always one JSON object per scope. Keep text, such as a
Markdown document, as a string value inside it. A manifest that still declares
`[state] format` is refused at install with the fix.

The host and CLI share a directory lock and check the base revision before
atomically replacing a state file. Older Plexi builds and ordinary editors
can write without taking that lock, including between the revision check
and rename.

The SDK sends each `PersistState` immediately. The host orders dependent saves
against the revision committed by their predecessor and delivers one terminal
`events.StateChanged` per save in submission order across scopes. Effects
listed before a persist are sent before that save. To publish an event after
the file is durable, emit it from the matching `StateChanged` handler. Use
`source="saved"` to clear the matching draft after the temporary file sync
and rename. On `conflict` or `write_error`, keep the draft, show
`event.error`, and recompute a retry from `event.values`. The event also
carries `event.attempted` so the plugin can recover the rejected edit.
A dependent edit whose predecessor failed also receives a conflict.
Pending values may appear in `state.get` before saving.

External edits and context-root changes also arrive as `StateChanged`,
with `source="external"` or `source="retarget"` and no save ID. Each event
carries the full confirmed snapshot for the scope. A file read or decode
error surfaces through `event.error`; the last valid values for that
binding remain available until the file can be read again.

A pane value would hide an outside edit to the same key, so `SetState` of a key
the plugin also passes to `PersistState` in that scope raises an error naming
the key and scope, whichever comes first. Keyed component values are separate
keys. The other effects in that list still apply, and the error is shown on the
strip. The check covers only keys this run has passed to `PersistState`: a `SetState`
of a key that is merely in the loaded file still hides the saved value.

## Approved CLI Operations

A plugin can run a known command-line program on the person's computer, but only
through operations its package declares and the person approves. This is the
`cli_operations` experiment (`plexi experiments enable cli_operations`) and
needs the `cli.operations` capability. It is not a shell: the plugin names an
operation and supplies typed values, nothing else.

Declare each operation in `manifest.toml`:

```toml
[[cli_operation]]
id = "task.set_priority"
executable = "stint"                     # bare name or absolute path, never plugin-chosen
argv = ["set", "--priority={priority}", "--", "{task}"]
timeout_ms = 5000
[cli_operation.output]
format = "json"                          # or "text"
max_bytes = 65536
[cli_operation.authority]                # what the program is meant to reach
mode = "mutate"                          # "read" or "mutate"; separate approvals
fs_write = ["workspace"]
[cli_operation.slots.priority]
type = "enum"
values = ["p0", "p1", "p2", "p3", "p4"]
[cli_operation.slots.task]
type = "string"
max_len = 64
```

Each `argv` element is a literal, a whole-element `{slot}`, or an option-joined
`--name={slot}`. A slot in a bare position (before any `--`) can never render a
leading `-`; put free text after a `--` element or join it to its option.
`plexi plugin check` and install reject a definition whose mapping the host cannot
guarantee. Slot types are `string` (`max_len`), `int` (`min`, `max`), `enum`
(`values`) and `bool`.

Request one with `CliOperation(request_id, operation_id, values)` and read the
answer in `events.CliOperationResult`, matched on `request_id`. A request can wait
for the person's decision, so keep it outstanding; `CliOperationCancel` withdraws
it. Failures are typed (`events.CliOperationResult.error_code`): only
`nonzero_exit`, `timeout`, `output_too_large` and `cancelled` mean the program
may have run.

The host picks the program, working directory (the workspace) and a minimal
fixed environment. Every call is checked against an approval bound to your
package's exact content, the workspace, the operation definition, and the
program's path and bytes: change any of them and the person is asked again. The
approval says the program runs with their full account authority and is not
confined; `authority` is a declaration for review, not a sandbox. The program
must be a self-contained native executable. Scripts are refused because their
interpreter would be unbound.

Each declared operation is approved on its own: a plugin declaring four read
operations costs four clicks on first use when each is answered "Always allow"
(`four_declared_read_operations_ask_once_each`). While a request waits, the
host shows "Waiting on you" on your pane and `plexi pane state` reports it as
`waiting_on_you`; the person decides in Needs you (Cmd+I).

## Dev / Test Loop

Test-first. Define done by the test, not the code.

- Add or update `tests/test_plugin.py` (PluginHarness) for every behavior change
  before touching plugin code, then run `plexi plugin test .`.
- Exercise behavior through actions and keys, not only by reading code:
  `plexi pane action <pane-id> <handler-id>` and `plexi pane key <pane-id> <key>`.
- Hot reload is part of the loop and always on; the manifest `watch` key is
  rejected, and a plugin that sets it will not load. After `plexi view open .`, edit source and confirm the same pane id updates without
  reopening (check `plexi pane state <pane-id>` and the host log's `hot_reload`
  lines).
- `plexi view open .` refuses a checkout whose id a bundled or installed
  plugin already owns. To run the checkout as its own plugin, change
  `[plugin] id` and the prefix of every `contributes.views` and
  `contributes.commands` id to a new id such as `chess-dev`. Tool names in
  code (`@tools.tool("chess.state")`) can stay: they are called as
  `chess-dev`'s tools. The copy starts with no grants and its own state.
- Final gate: `plexi plugin check .` renders the size matrix and validates the SDK
  v3 shape. There is no `plexi plugin build`.
- `plexi plugin check` also reads `fixtures/state.json` when it exists. The file
  must be one JSON object. The check seeds it, renders once, and fails unless
  at least one string or number from the fixture shows up in the frame, then
  clicks the handlers it finds. Keep the fixture's keys the ones `view()`
  reads, and do not overwrite them from `init`. With no fixture the seeded
  probe is skipped.
- `--state` on `plexi view render` is read relative to the current directory,
  not the plugin directory. The examples below run from inside the plugin
  directory.

Make the channel explicit when validating — `PLEXI_CHANNEL` leaks into plugin
tooling:

```sh
PLEXI_CHANNEL=alpha plexi plugin check . --png-dir render-output/check
PLEXI_CHANNEL=pr-123 plexi plugin check . --png-dir render-output/check   # or: plexi-pr-123 plugin check .
PLEXI_CHANNEL=alpha plexi view render . --state fixtures/state.json      # JSON frame tree
PLEXI_CHANNEL=alpha plexi view render . --png --output render-output/shot.png
```

When probing a running host from outside its Plexi pane, set the matching
socket explicitly:
`PLEXI_SOCKET=$HOME/.plexi-alpha/notify.sock PLEXI_CHANNEL=alpha plexi ...`.
Inspect `~/.plexi-alpha/plexi.log` (or `~/.plexi-pr-<N>/plexi.log`) for plugin logs.

## Traps

`plexi_sdk` is only importable inside Plexi's plugin runtime — the CPython-in-WASM
bridge adds it to `PYTHONPATH`. A bare `python3 -c "import plexi_sdk"` in a
terminal pane will fail or import a stale copy.
Test by opening the plugin in a pane. More traps: [`AGENTS.md`](AGENTS.md).

## Design Philosophy

- Obvious over clever — fight for the solution an agent would naturally assume.
- Simulate affordances, never lie about contracts — isolation, durability,
  persistence, and security boundaries stay explicit.
- Build primitives, not features — omit anything a developer's agent can
  trivially build atop the platform.
- Design for agents, not humans browsing docs — if it needs a README to be
  usable, the API is wrong.
