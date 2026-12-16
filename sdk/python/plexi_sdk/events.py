from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional


@dataclass
class Modifiers:
    ctrl: bool = False
    shift: bool = False
    alt: bool = False
    meta: bool = False


@dataclass
class KeyEvent:
    key: str
    modifiers: Modifiers = field(default_factory=Modifiers)
    pressed: bool = True


@dataclass
class MouseEvent:
    x: float
    y: float
    button: Optional[str] = None
    pressed: bool = False
    scroll_x: float = 0.0
    scroll_y: float = 0.0


@dataclass
class UiAction:
    """A widget callback or activation of a named view action.

    A named action provides `node_key` and `action_id`. An item action also
    provides `item_key`. The Python runtime refuses nonempty `args`.
    Native WIT encodes named arguments as unique name/value pairs with each
    value encoded as one RFC 8259 JSON value. Entry order has no meaning.
    """

    handler_id: str
    node_key: str | None = field(default=None, kw_only=True)
    action_id: str | None = field(default=None, kw_only=True)
    item_key: str | None = field(default=None, kw_only=True)
    args: dict[str, Any] = field(default_factory=dict, kw_only=True)


@dataclass(init=False, match_args=False)
class CommandInvoked(UiAction):
    """A palette command delivered to the handler declared in the plugin manifest."""

    command_id: str
    __match_args__ = ("handler_id", "command_id", "args")

    def __init__(self, handler_id: str, command_id: str, args: dict[str, Any]) -> None:
        super().__init__(handler_id, args=args)
        self.command_id = command_id


@dataclass
class UiValueChange:
    """An edited value or the selected item key from a keyed SelectList."""

    handler_id: str
    value: str


@dataclass
class Resize:
    width: float
    height: float


@dataclass
class FocusGained:
    """This pane is now the focused pane of the active context and the host
    window is visible and OS-focused. Delivered after :class:`PaneShown`."""


@dataclass
class FocusLost:
    """This pane stopped being the focused pane (another pane or context took
    focus, or the host window lost OS focus or was hidden). Delivered before
    :class:`PaneHidden`."""


@dataclass
class PaneShown:
    """This pane became visible: its context is active, the host window is not
    minimized or occluded, and no other pane is zoomed over it."""


@dataclass
class PaneHidden:
    """This pane stopped being visible. A pane that was focused always receives
    :class:`FocusLost` first."""


@dataclass
class FocusChanged:
    timestamp: str
    duration_secs: int = 0
    reason: str = "focus_changed"
    pane_id: Optional[int] = None
    context_name: Optional[str] = None
    context_root: Optional[str] = None
    cwd: Optional[str] = None


@dataclass
class TimerFired:
    id: int


@dataclass
class RenderFrame:
    frame_id: int
    elapsed: float


@dataclass
class FileReadResult:
    content: Optional[bytes]
    error: Optional[str]


@dataclass
class FileWriteResult:
    error: Optional[str]


@dataclass
class PermissionInventory:
    """Host reply to :class:`effects.ReadPermissionDecisions` or
    :class:`effects.PermissionDecision`.

    ``entries`` is the permission monitor's live list. ``notice`` is empty
    on a plain read.
    """

    entries: list
    notice: str = ""
    status: str = ""


@dataclass
class HostLogResult:
    """Host reply to an `effects.ReadHostLog` request.

    `content` is the raw tail text (whole log records, newline-separated) on
    success; `error` names why the log could not be reached otherwise. `path` is
    the host-resolved channel-log path, echoed back for the app to display in its
    empty/error state. Exactly one of `content` / `error` is set. `refused` names
    the capability (`logs.read`) when the host refused the read; reading again
    asks the person again, so do not retry it on a timer.
    """
    content: Optional[bytes]
    path: Optional[str]
    error: Optional[str]
    refused: Optional[str] = None


@dataclass(frozen=True)
class AgentTreeRow:
    """One agent in :class:`AgentTreeChanged`. Display data only: no row field
    grants authority, and ``pane_id`` is only something to pass to
    :class:`effects.FocusAgentPane`.

    ``state`` is one of ``working``, ``idle``, ``blocked``, ``needs_you``,
    ``failed``, ``completed``, ``interrupted``, ``exited_unreported``.
    ``rollup`` is ``{"state": str, "children": int}`` or ``None``.
    ``attention`` is ``None``, ``"person"``, ``"pane"``, ``"parent"`` or ``"permission"``.
    """
    pane_id: int
    parent_pane_id: Optional[int] = None
    role: str = ""
    title: str = ""
    state: str = ""
    rollup: Optional[dict] = None
    live: bool = False
    turn: int = 0
    work_ref: Optional[str] = None
    owner: Optional[str] = None
    summary: Optional[str] = None
    artifact: Optional[str] = None
    question: Optional[str] = None
    attention: Optional[str] = None


@dataclass
class AgentTreeChanged:
    """Host reply to :class:`effects.ReadAgentTree`, and each change while it
    watches. ``rows`` is the caller's context's tree. ``error`` names why the
    tree could not be read (refused, grant withdrawn, experiment off); a
    refused or withdrawn watch ends, and reading again asks again.
    """
    rows: tuple = ()
    context_id: Optional[int] = None
    error: Optional[str] = None
    refused: Optional[str] = None


@dataclass
class FilePicked:
    """Host reply to :class:`effects.OpenFilePicker`: the user picked paths.

    ``paths`` are absolute, canonicalized, and already registered as scoped
    fs grants for this pane — pass them verbatim to ``FileRead`` /
    ``FileWrite``.
    """
    request_id: str
    paths: list[str]


@dataclass
class FilePickCancelled:
    """Host reply to :class:`effects.OpenFilePicker`: the user dismissed the
    dialog, or the app lacks the ``fs.pick`` capability. No grant was
    created."""
    request_id: str


@dataclass
class HttpResponse:
    """The answer to an ``HttpFetch``. ``refused`` names the capability
    (``net.http``) when the host refused to send the request at all, as
    opposed to a request that was sent and failed; ``error`` then says how
    the user can allow it. Show it as a refusal, not as an empty result."""
    status: int
    headers: list = field(default_factory=list)
    body: bytes = b""
    error: Optional[str] = None
    request_id: Optional[str] = None
    tag: Optional[str] = None
    truncated: bool = False
    refused: Optional[str] = None

    def text(self, encoding: str = "utf-8", errors: str = "replace") -> str:
        """Decode ``body`` as text (default UTF-8 with replacement)."""
        if isinstance(self.body, (bytes, bytearray)):
            return bytes(self.body).decode(encoding, errors=errors)
        if isinstance(self.body, list):
            return bytes(self.body).decode(encoding, errors=errors)
        return str(self.body or "")

    def json(self):
        """Parse ``body`` as JSON."""
        import json as _json

        return _json.loads(self.text())


@dataclass
class McpConnected:
    """Host reply to :class:`effects.McpConnect`. ``error`` is ``None`` on
    success; otherwise it names why — an unknown server id, a spawn failure,
    or a missing ``mcp.client`` capability."""
    request_id: str
    server_id: str
    error: Optional[str]


@dataclass
class McpMessage:
    """One JSON-RPC message from a connected MCP server. ``message`` is the
    parsed object; ``raw`` keeps the exact line for diagnostics."""
    server_id: str
    message: dict
    raw: str


@dataclass
class McpClosed:
    """A connection ended — the server exited, a send failed, or the app
    disconnected. Every in-flight request against that server will never be
    answered; the app must fail them rather than wait."""
    server_id: str
    reason: str


@dataclass
class CliOperationResult:
    """Host reply to :class:`effects.CliOperation`, correlated by
    ``request_id``. On success ``ok`` is true and ``data`` holds the program's
    output, bounded by the operation's declared limit: parsed JSON for a
    ``json`` operation, a string for ``text``. On failure ``ok`` is false and
    ``error_code`` is one of ``invalid_request``, ``disabled``,
    ``capability_missing``, ``busy``, ``unknown_operation``,
    ``package_invalid``, ``invalid_argument``, ``flag_like_argument``,
    ``executable_missing``, ``executable_mismatch``,
    ``executable_not_self_contained``, ``denied``,
    ``audit_failed``, ``launch_failed``, ``timeout``,
    ``output_too_large``, ``cancelled``, ``nonzero_exit`` or ``bad_output``;
    ``error`` is a human-readable message. For ``nonzero_exit``, ``exit_code`` is
    set, ``stderr`` holds a bounded tail, and ``data`` holds the program's stdout
    when it passes the same bound and format check as a success (parsed JSON for
    a ``json`` operation, a string for ``text``); ``data_available`` says whether
    it did, and unparseable output is never put in ``data``. A failure other than a nonzero exit, timeout or
    cancellation means the program did not run."""
    request_id: str
    operation_id: str
    ok: bool
    data: Any = None
    error_code: Optional[str] = None
    error: Optional[str] = None
    exit_code: Optional[int] = None
    stderr: Optional[str] = None
    data_available: Optional[bool] = None


@dataclass
class AiResponse:
    request_id: str
    content: Optional[str]
    tokens_in: int
    tokens_out: int
    error: Optional[str]


@dataclass
class ToolCall:
    call_id: str
    name: str
    input_json: str
    caller_id: str
    authorization: Optional[str] = None


@dataclass
class EventSubscriptionResult:
    request_id: str
    subscription_id: Optional[str]
    error: Optional[str]


@dataclass
class EventUnsubscriptionResult:
    request_id: str
    removed: bool
    error: Optional[str]


@dataclass
class PluginEvent:
    subscription_id: str
    plugin_id: str
    event: str
    event_id: int
    resource_id: str
    trigger_mode: str
    summary: Optional[str]
    payload_json: Optional[str]
    state_ref: Optional[str]
    created_at: str


@dataclass
class DeclareEventStreamsResult:
    streams: Optional[list]
    error: Optional[str]


@dataclass
class EmitEventResult:
    sequence: Optional[int]
    error: Optional[str]


@dataclass
class SurfaceReady:
    texture_handle: int
    width: int
    height: int


@dataclass
class SurfaceResized:
    texture_handle: int
    width: int
    height: int


@dataclass
class PipePayload:
    binary: Optional[bytes] = None
    json: Optional[str] = None


@dataclass
class PipeMessage:
    handle: int = 0
    payload: PipePayload = field(default_factory=PipePayload)
    pipe_id: str = ""
    data: Optional[object] = None


@dataclass
class PipeOpened:
    """This app's :class:`effects.PipeOpenDirected` for ``pipe_id`` was
    accepted. ``handle`` names the connection; sends by name that waited for
    the answer have gone out on it."""
    pipe_id: str
    handle: int


@dataclass
class PipeOpenRefused:
    """This app's :class:`effects.PipeOpenDirected` for ``pipe_id`` was
    refused and the sends that waited for it were dropped. ``reason`` is one
    of ``denied``, ``no_target``, ``not_a_plugin``, ``out_of_reach``,
    ``in_use``, ``name_conflict``, ``opener_unplaced``,
    ``target_unavailable``, ``opener_full`` (this app holds as many
    connections as its input has room to close, or its input is full) or
    ``name_too_long`` (over ``effects.MAX_PIPE_ID_BYTES``)."""
    pipe_id: str
    reason: str


@dataclass
class PipeSendDropped:
    """A :class:`effects.PipeSend` on ``pipe`` (a name or handle) was
    dropped because no connection was open for it: it closed (after
    :class:`PipeClosed`), its open was refused, or it was never opened.
    ``reason`` says which."""
    pipe: str | int
    reason: str


@dataclass
class PipeIncoming:
    """Pane ``peer_pane_id`` opened directed pipe ``pipe_id`` to this app.
    Reply by name or on ``handle``."""
    pipe_id: str
    handle: int
    peer_pane_id: int


@dataclass
class PipeClosed:
    """Directed pipe connection ``handle`` (named ``pipe_id``) ended: the
    other end's view closed (``reason == "peer_closed"``), its app reloaded
    (``"peer_reloaded"``), or either end moved to another context
    (``"moved"``). A reopen is a new connection with a new handle."""
    pipe_id: str
    handle: int
    reason: str


@dataclass
class StateChanged:
    """A confirmed state snapshot or the outcome of a persist.

    ``values`` contains the latest confirmed values for the scope. Pane-only
    values and pending edits are available through ``state.get``. Admitted
    saves resolve in submission order across scopes. A full pane save window
    returns an immediate ``write_error`` with ``code="busy"`` and the refused
    ``save_id``. A ``saved`` result means the temporary file synced and the
    rename succeeded.
    ``conflict`` and ``write_error`` include a reason and the attempted edit
    so the plugin can review it and retry. ``external`` and ``retarget``
    report changes to the confirmed file or binding and have no save ID.
    """
    scope: str
    values: dict
    source: str = "external"
    error: Optional[str] = None
    save_id: Optional[int] = None
    attempted: Optional[dict] = None
    code: Optional[str] = None


@dataclass
class CapabilityGranted:
    name: str


@dataclass
class CapabilityDenied:
    name: str
