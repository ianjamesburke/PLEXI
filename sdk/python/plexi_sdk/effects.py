from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional


@dataclass
class SetState:
    """Merge ``data`` into pane-local state, which later persists exclude. A
    key the plugin passes to ``PersistState`` in the same scope raises an error
    naming the key and scope, whichever effect comes first. ``scope`` selects
    which declared state scope receives the keys. ``None`` means the app's
    default scope (the first entry of the manifest's ``[state] scopes``). Using
    a scope the app did not declare raises at apply time — never a silent
    fallback."""
    data: dict
    scope: str | None = None


@dataclass
class PersistState:
    """Merge ``data`` into a scope's durable values and submit the save to the host.

    ``scope=None`` targets the default scope. Pending values can appear in
    the pane immediately. Handle ``events.StateChanged`` to confirm success
    or recover an attempted edit. On failure, recompute a retry from the
    confirmed values before submitting it.
    """
    data: dict
    scope: str | None = None


@dataclass
class SetSchedulerMode:
    mode: str
    fps: int | None = None


# Hard ceiling on a single file read or write, mirrored (and enforced) host-side.
# Larger media transfers need a streaming seam, not a bigger cap.
MAX_FILE_IO_BYTES = 64 * 1024 * 1024


@dataclass
class FileRead:
    """Read a workspace file; the reply is an `events.FileReadResult` whose
    `content` is the file's exact bytes (binary-safe). Decode yourself for text.
    Requires the `fs.read` capability."""
    path: str


@dataclass
class FileWrite:
    """Write `content` bytes to a workspace file, binary-exact. Requires the
    `fs.write` capability. Reply is an `events.FileWriteResult`."""
    path: str
    content: bytes


def read_bytes(path: str) -> FileRead:
    """Binary-exact file read. The reply's `FileReadResult.content` holds the
    file's exact bytes — WAV, PNG, any media round-trips unchanged."""
    return FileRead(path)


def write_bytes(path: str, content: bytes | bytearray) -> FileWrite:
    """Binary-exact file write. Rejects non-bytes payloads and payloads over
    `MAX_FILE_IO_BYTES` immediately, before the host round trip."""
    if not isinstance(content, (bytes, bytearray)):  # untyped app code guard
        raise TypeError(
            f"write_bytes content must be bytes, got {type(content).__name__}; "
            "encode text with .encode() first"
        )
    if len(content) > MAX_FILE_IO_BYTES:
        raise ValueError(
            f"write_bytes payload is {len(content)} bytes, over the "
            f"{MAX_FILE_IO_BYTES}-byte per-call file I/O limit"
        )
    return FileWrite(path, bytes(content))


@dataclass
class ReadPermissionDecisions:
    """Ask the host for the live permission-monitor inventory.

    The host replies with :class:`events.PermissionInventory`. Only the
    bundled Permissions plugin receives entries; any other plugin gets an
    empty list with ``status="rejected"``.
    """


@dataclass
class PermissionDecision:
    """Change one live permission row.

    ``action`` is ``revoke``, ``reset``, or ``allow``. Only the bundled
    Permissions plugin may send it, and it is never a human decision:
    ``revoke`` applies, while ``allow`` and ``reset`` file a Needs you item
    that a person confirms in the host (``status="needs_you"``). Other
    plugins get ``status="rejected"``. The host replies with a fresh
    :class:`events.PermissionInventory`.
    """

    id: str
    action: str


@dataclass
class ReadHostLog:
    """Request the tail of the Plexi host channel log (`logs.read` capability).

    The host owns path resolution — it tails its own `~/.plexi-<channel>/plexi.log`
    and replies with an `events.HostLogResult`. The app never names or opens the
    file, so the request carries only how many trailing bytes to read.
    """
    max_bytes: int = 256 * 1024


@dataclass
class ReadAgentTree:
    """Read the agent tree of the context this pane lives in (``agents.follow``).

    The host scopes the tree to the caller's own context; the app never names
    a context. It replies with an :class:`events.AgentTreeChanged`. With
    ``watch=True`` the host keeps sending one whenever the tree changes, for as
    long as the grant stands; an unchanged tree is never sent twice.
    """
    watch: bool = False


@dataclass
class FocusAgentPane:
    """Focus a live agent pane from the agent tree (``agents.follow``).

    The host focuses it only if ``pane_id`` is a live row of the caller's own
    context's tree. It sends nothing to the agent.
    """
    pane_id: int


@dataclass
class OpenFilePicker:
    """Show a host file picker (``fs.pick`` capability).

    ``mode`` is ``"open"`` (existing file, or several when ``multiple`` is
    true), ``"folder"`` (directory; the grant covers the subtree), or
    ``"save"`` (destination that may not exist yet). ``filter`` lists file
    extensions without leading dots; empty accepts all files.

    The host replies with :class:`events.FilePicked` — whose paths are
    already registered as scoped fs grants, so they can be passed verbatim
    to :class:`FileRead` / :class:`FileWrite` — or
    :class:`events.FilePickCancelled` (user dismissed, or capability
    denied).
    """
    request_id: str
    filter: list[str] = field(default_factory=list)
    multiple: bool = False
    mode: str = "open"


@dataclass
class HttpFetch:
    url: str
    method: str = "GET"
    headers: dict = field(default_factory=dict)
    body: Optional[bytes] = None
    params: Optional[dict[str, Any]] = None
    tag: Optional[str] = None
    request_id: Optional[str] = None

    def resolved_url(self) -> str:
        """Return ``url`` with ``params`` encoded into its query string."""
        if not self.params:
            return self.url
        from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

        parts = urlsplit(self.url)
        existing = parse_qsl(parts.query, keep_blank_values=True)
        extra = [
            (str(k), str(v))
            for k, v in self.params.items()
            if v is not None
        ]
        query = urlencode(existing + extra)
        return urlunsplit((parts.scheme, parts.netloc, parts.path, query, parts.fragment))


@dataclass
class McpConnect:
    """Open a connection to an MCP server the *user* configured (stint 0382).

    ``server_id`` names a ``[servers.<id>]`` entry in the user's
    ``mcp_servers.toml``. The host resolves it to a command and owns the
    resulting process; the app never supplies argv. Requires the
    ``mcp.client`` capability. Answered by :class:`events.McpConnected`, once
    the person has allowed it. Their answer covers this connection; a revoke
    closes it with :class:`events.McpClosed`.
    """
    request_id: str
    server_id: str


@dataclass
class McpSend:
    """Send one JSON-RPC message to a connected MCP server.

    ``message`` is a JSON-RPC object; the SDK serializes it. The transport is
    line-delimited, so the serialized form must not contain a newline — the
    host rejects one rather than splitting the message. Replies arrive
    asynchronously as :class:`events.McpMessage`, correlated by the app
    through the JSON-RPC ``id`` it chose.
    """
    server_id: str
    message: dict


@dataclass
class McpDisconnect:
    """Close a connection and kill the server process. Answered by
    :class:`events.McpClosed`."""
    server_id: str


@dataclass
class CliOperation:
    """Request one typed command-line operation the app package declares in
    ``[[cli_operation]]`` (requires the ``cli.operations`` capability and the
    ``cli_operations`` experiment).

    The app names an ``operation_id`` and supplies typed ``values`` for the
    slots that operation declares. It never supplies an executable, argument
    list, environment, working directory or shell text: the host rejects a
    request that carries anything else. The person approves each operation in
    the host's approval surface, which states that the program runs with their
    account's full authority and is not confined.

    Answered by :class:`events.CliOperationResult` carrying the same
    ``request_id``. The request may wait for a decision, so it can be
    outstanding for a while; use :class:`CliOperationCancel` to withdraw it.
    """
    request_id: str
    operation_id: str
    values: dict = field(default_factory=dict)


@dataclass
class CliOperationCancel:
    """Withdraw an outstanding :class:`CliOperation`. A request still waiting
    for approval fails with ``cancelled`` and never runs; a running program is
    killed and answered with ``cancelled``. Unknown ids are ignored."""
    request_id: str


@dataclass
class AiMessage:
    role: str
    content: str


@dataclass
class AiQuery:
    """Ask the Plexi AI broker for one reply. Needs the ``ai.query``
    capability. The host runs it on the user's ``[agents.default]`` entry, so
    plugins never name a model. ``messages`` is a list of :class:`AiMessage`.
    The reply, or the reason it was refused, arrives as an ``AiResponse`` event
    carrying the same ``request_id``."""
    request_id: str
    system: str
    messages: list


@dataclass
class AiTool:
    name: str
    description: str
    input_schema: dict[str, Any]
    output_schema: dict[str, Any]
    timeout_ms: Optional[int] = None
    read_only: bool = False


@dataclass
class ExposeTools:
    tools: list[AiTool]


@dataclass
class ToolResult:
    call_id: str
    output_json: Optional[str] = None
    error: Optional[str] = None
    error_code: Optional[str] = None


@dataclass
class SetTimer:
    id: int
    delay_ms: int
    repeat: bool = False


@dataclass
class CancelTimer:
    id: int


@dataclass
class SetTitle:
    title: str


@dataclass
class SetStatus:
    text: str


@dataclass
class CloseSelf:
    pass


@dataclass
class RequestCapability:
    name: str


@dataclass
class EventStreamDecl:
    name: str
    schema_json: str
    description: Optional[str] = None


@dataclass
class DeclareEventStreams:
    streams: list


@dataclass
class EmitEvent:
    event: str
    actor: str
    summary: str
    resource_id: str
    revision_after: str
    actor_id: Optional[str] = None
    caused_by: Optional[str] = None
    resource_scope: Optional[str] = None
    payload_json: Optional[str] = None
    state_ref: Optional[str] = None
    revision_before: Optional[str] = None
    rollback_token: Optional[str] = None
    changed_resources: list = field(default_factory=list)
    suggested_trigger: Optional[str] = None


@dataclass
class SubscribeEventStreams:
    request_id: str
    plugin_id: str
    event_names: list[str]
    payload_mode: str = "full"
    trigger_mode: str = "conversation"
    resource_id: Optional[str] = None


@dataclass
class UnsubscribeEventStreams:
    request_id: str
    subscription_id: str


# Longest pipe name, in UTF-8 bytes, mirrored (and enforced) host-side: the
# host holds room in the opener's input for the answer, which names the pipe.
MAX_PIPE_ID_BYTES = 256


@dataclass
class PipeOpenDirected:
    """Ask the host for a duplex JSON pipe named ``pipe_id`` to the view in
    ``target_pane_id``. Needs the ``pipe.open`` capability. ``pipe_id`` is
    at most ``MAX_PIPE_ID_BYTES`` (256) UTF-8 bytes; a longer one raises
    ``ValueError`` here.

    The host answers with :class:`events.PipeOpened` or
    :class:`events.PipeOpenRefused`; the target gets
    :class:`events.PipeIncoming`. Sends by ``pipe_id`` returned after this
    effect wait for the answer (at most 64) and go out on the new connection
    or are dropped with the refusal.
    """
    pipe_id: str
    target_pane_id: int

    def __post_init__(self) -> None:
        size = len(str(self.pipe_id).encode("utf-8"))
        if size > MAX_PIPE_ID_BYTES:
            raise ValueError(
                f"PipeOpenDirected: pipe_id {str(self.pipe_id)[:32]!r}... is {size} "
                f"UTF-8 bytes; the limit is MAX_PIPE_ID_BYTES ({MAX_PIPE_ID_BYTES})"
            )


@dataclass(init=False)
class PipeSend:
    """Send a JSON-serializable ``payload`` on a directed pipe: by name
    (``str``), the pipe's current connection, or by handle (``int``, from
    :class:`events.PipeOpened`, :class:`events.PipeIncoming` or
    :class:`events.PipeMessage`), that connection only. Delivered to the
    other end as :class:`events.PipeMessage`. The payload is copied when
    the effect is applied. A send with no open connection (the connection
    closed, or the name is not open) is dropped and the app gets
    :class:`events.PipeSendDropped`; the other effects still apply.
    """
    pipe: str | int
    payload: Any = None

    def __init__(self, pipe: str | int | None = None, payload: Any = None, **removed: Any) -> None:
        if "pipe_id" in removed:
            raise TypeError(
                "PipeSend(pipe_id=...) was removed; pass the pipe name or "
                "handle as `pipe`: PipeSend(pipe, payload)"
            )
        if removed:
            raise TypeError(f"PipeSend got unexpected keyword arguments {sorted(removed)}")
        if pipe is None:
            raise TypeError("PipeSend needs `pipe`: a pipe name or handle")
        self.pipe = pipe
        self.payload = payload

