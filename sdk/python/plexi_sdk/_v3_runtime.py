"""PluginRuntime: standalone runtime for module-level Plexi apps.

Replaces the V3ProcessApp(App) inheritance adapter with a composition-based
runtime that owns its own protocol transport, frame clock, and state. No
inheritance means no attribute collision bugs (the _last_render_time category).

Protocol: JSON lines on stdin/stdout. Synchronous event loop - the host drives
timing via render events; no asyncio needed since effects are fire-and-forget
and async responses (http_response, capability_decision) arrive as events.
"""
from __future__ import annotations

import base64
from collections import deque
from copy import deepcopy
from dataclasses import dataclass
import importlib.util
import json
import math
import sys
import time
import threading
import uuid
from collections import deque
from pathlib import Path
from typing import NoReturn

import plexi_sdk as sdk
from plexi_sdk import _v3_errors, _v3_state, effects, events
from plexi_sdk._keys import normalize_key as _normalize_key
from plexi_sdk._v3_delta import CONTAINER_FIELDS, child_refs, node_patch as _node_patch
from plexi_sdk._v3_state import _COMPONENT_STATE_NAMESPACE, StateSnapshot
from plexi_sdk._protocol import PROTOCOL_VERSION


_LOCK = threading.Lock()
_EMIT_BATCH: list[str] | None = None

#: Protocol output carries no human reader, so the default `", "` / `": "`
#: separators are pure wire weight on every key of every frame.
_JSON_SEPARATORS = (",", ":")
# Sends by name held for one open request before the host answers it.
_PIPE_WAITING_LIMIT = 64

#: How many delta-eligible frames ride a previously measured full-vs-delta
#: verdict before it is re-measured. Measuring means serialising the frame
#: both ways, which costs more guest CPU than the byte difference it can
#: recover — on a full-motion canvas the double serialisation alone measurably
#: lowered achievable guest_fps. The winner is a property of the app's frame
#: shape, not of any single frame, so it is stable between structural changes;
#: every full frame resets the countdown so the first delta-eligible frame
#: after one always re-measures.
_TREE_SIZE_CHECK_INTERVAL = 30


@dataclass
class _PendingSave:
    save_id: int
    visible_base: tuple[str | None, int, str | None] | None
    observed_revision: str | None
    payload: dict
    attempted: dict


def _dump_line(obj: dict) -> str:
    """Serialise one protocol message to its exact wire line."""
    try:
        return json.dumps(obj, separators=_JSON_SEPARATORS, allow_nan=False) + "\n"
    except ValueError as error:
        # Keep the successful frame path on the built-in encoder. Find the
        # field only when the encoder refuses the message.
        field = _nonfinite_field(obj, str(obj.get("type", "message")), set())
        if field is None:
            raise
        raise _v3_errors.NonFiniteNumberError(f"{field} must be finite") from error


def _nonfinite_field(value: object, path: str, seen: set[int]) -> str | None:
    if isinstance(value, float) and not math.isfinite(value):
        return path
    if not isinstance(value, (dict, list, tuple)) or id(value) in seen:
        return None
    seen.add(id(value))
    entries = value.items() if isinstance(value, dict) else enumerate(value)
    for key, item in entries:
        if isinstance(key, float) and not math.isfinite(key):
            return f"{path} key {key!r}"
        segment = f".{key}" if isinstance(key, str) and key.isidentifier() else f"[{key!r}]"
        field = _nonfinite_field(item, path + segment, seen)
        if field is not None:
            return field
    return None


def _emit(obj: dict) -> None:
    _emit_line(_dump_line(obj))


def _emit_line(line: str) -> None:
    """Write an already-serialised protocol line, or queue it in the batch."""
    with _LOCK:
        if _EMIT_BATCH is not None:
            _EMIT_BATCH.append(line)
            return
        sys.stdout.write(line)
        sys.stdout.flush()


def _begin_emit_batch() -> None:
    global _EMIT_BATCH
    with _LOCK:
        if _EMIT_BATCH is not None:
            raise RuntimeError("nested protocol output batch")
        _EMIT_BATCH = []


def _flush_emit_batch() -> None:
    """Send accumulated effects without ending the current handler batch."""
    with _LOCK:
        if _EMIT_BATCH:
            sys.stdout.write("".join(_EMIT_BATCH))
            sys.stdout.flush()
            _EMIT_BATCH.clear()


def _finish_emit_batch() -> None:
    global _EMIT_BATCH
    with _LOCK:
        batch = _EMIT_BATCH
        _EMIT_BATCH = None
        if not batch:
            return
        sys.stdout.write("".join(batch))
        sys.stdout.flush()


def _ai_message_wire(index: int, message) -> dict:
    """One ``AiQuery`` message on the wire. Accepts an ``AiMessage`` or a
    ``{"role", "content"}`` dict; anything else is a plugin bug, raised here.
    The error names only the index and type: message text is prompt content,
    and the error report carrying this error is logged by the host."""
    if isinstance(message, effects.AiMessage):
        return {"role": message.role, "content": message.content}
    if isinstance(message, dict) and isinstance(message.get("role"), str) \
            and isinstance(message.get("content"), str):
        return {"role": message["role"], "content": message["content"]}
    raise TypeError(
        f"AiQuery messages[{index}] must be an AiMessage or a dict with string "
        f"'role' and 'content', got {type(message).__name__}"
    )


def _load_module(plugin_path: Path):
    parent = str(plugin_path.parent)
    if parent not in sys.path:
        sys.path.insert(0, parent)
    spec = importlib.util.spec_from_file_location("plexi_v3_app", plugin_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"could not load app module from {plugin_path!s}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["plexi_v3_app"] = module
    spec.loader.exec_module(module)
    return module


class PluginRuntime:
    """Purpose-built runtime for SDK v3 module-level apps (init/update/view)."""

    def __init__(self, plugin_path: Path, launch_args: list[str] | None = None) -> None:
        self._plugin_root = plugin_path.parent
        self._module = _load_module(plugin_path)
        # Which entry function the runtime is serving, for an error report.
        # None while it runs its own code between plugin calls.
        self._phase: str | None = None
        self._launch_args = launch_args or []
        # Per-scope state, keyed by declared scope name. The first entry of
        # ``_scopes`` is the app's default scope; ``_values`` always aliases
        # the default scope's dict.
        self._scopes: list[str] = ["global"]
        self._confirmed_values: dict[str, dict] = {"global": {}}
        self._pane_values: dict[str, dict] = {"global": {}}
        # What this run has passed to PersistState. Not the loaded values: a
        # file or seed can carry a pane key without the author's mistake.
        self._persisted_paths: dict[str, set[tuple[str, ...]]] = {"global": set()}
        self._pending_saves: dict[str, deque[_PendingSave]] = {"global": deque()}
        self._state_bindings: dict[str, str | None] = {}
        self._state_revisions: dict[str, str | None] = {}
        self._state_generations: dict[str, int] = {}
        self._next_save_id = 1
        self._last_render_time: float | None = None
        self._last_tree: dict | None = None
        self._force_full_tree = True
        self._prefer_full_tree = False
        self._tree_size_check_in = 0
        self._keyed_tree_delta = False
        self._next_tree_node_id = 0
        self._frame_id = 0
        self._plugin_id = ""
        self._command_handlers: dict[str, str] = {}
        self._workspace_root = ""
        self._capabilities: list[str] = []
        self._http_tags: dict[str, str] = {}
        # Directed pipes (stint 1681). The host issues each connection a
        # generation, which is the handle an app sends on. A name is bound to
        # the open request in flight (str request id) or to a live
        # generation (int); sends by name while a request is in flight wait
        # for its answer.
        self._pipe_names: dict[str, str | int] = {}
        self._pipe_requests: dict[str, tuple[str, list]] = {}
        self._pipe_live: dict[int, str] = {}
        self._next_pipe_request = 0
        # Sends dropped while applying effects, told to the app once the
        # effects that made them are applied.
        self._dropped_sends: list[events.PipeSendDropped] = []
        self._telling_dropped_sends = False
        self._running = True
        self._action_checkpoint: int | None = None

    def run(self) -> None:
        deferred: deque[dict] = deque()
        while self._running:
            if deferred and self._action_checkpoint is None:
                ev = deferred.popleft()
            else:
                raw = sys.stdin.readline()
                if not raw:
                    break
                try:
                    ev = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                if self._action_checkpoint is not None and ev.get("type") not in {
                    "list_action_resolved", "shutdown",
                }:
                    deferred.append(ev)
                    continue
            _begin_emit_batch()
            try:
                self._handle(ev)
            except Exception as exc:
                # What `update` and `view` raise is survived where they are
                # called. Anything that reaches here ends the plugin: a failed
                # `init`, exhausted memory, or a fault in the runtime itself.
                # Queued behind whatever this event already emitted; the
                # `finally` below flushes both before the process exits.
                _exit_with_fatal_error(
                    exc,
                    phase=self._phase or "runtime",
                    plugin_root=self._plugin_root,
                    module=self._module,
                )
            finally:
                _finish_emit_batch()

    def _handle(self, ev: dict) -> None:
        self._phase = None
        t = ev.get("type", "")

        if t == "init":
            self._handle_init(ev)
        elif t == "render":
            self._handle_render(ev)
        elif t == "key":
            self._handle_key(ev)
        elif t == "key_events":
            self._handle_key_events(ev)
        elif t == "mouse":
            self._handle_mouse(ev)
        elif t == "timer":
            self._handle_timer(ev)
        elif t == "component_event":
            self._handle_component_event(ev)
        elif t == "text_submitted":
            self._handle_text_submitted(ev)
        elif t == "http_response":
            self._handle_http_response(ev)
        elif t == "ai_response":
            self._dispatch(events.AiResponse(
                request_id=str(ev.get("request_id", "")),
                content=ev.get("content"),
                tokens_in=int(ev.get("tokens_in") or 0),
                tokens_out=int(ev.get("tokens_out") or 0),
                error=ev.get("error"),
            ))
        elif t == "mcp_connected":
            self._dispatch(events.McpConnected(
                request_id=ev.get("request_id", ""),
                server_id=ev.get("server_id", ""),
                error=ev.get("error"),
            ))
        elif t == "cli_operation_result":
            self._dispatch(events.CliOperationResult(
                request_id=ev.get("request_id", ""),
                operation_id=ev.get("operation_id", ""),
                ok=bool(ev.get("ok", False)),
                data=ev.get("data"),
                error_code=ev.get("error_code"),
                error=ev.get("error"),
                exit_code=ev.get("exit_code"),
                stderr=ev.get("stderr"),
                data_available=ev.get("data_available"),
            ))
        elif t == "mcp_message":
            self._handle_mcp_message(ev)
        elif t == "mcp_closed":
            self._dispatch(events.McpClosed(
                server_id=ev.get("server_id", ""),
                reason=ev.get("reason", ""),
            ))
        elif t == "tool_call":
            self._dispatch(events.ToolCall(
                call_id=ev.get("call_id", ""),
                name=ev.get("name", ""),
                input_json=ev.get("input_json", ""),
                caller_id=ev.get("caller_id", ""),
                authorization=ev.get("authorization"),
            ))
        elif t == "plugin_events_subscribed":
            self._dispatch(events.EventSubscriptionResult(
                request_id=ev.get("request_id", ""),
                subscription_id=ev.get("subscription_id"),
                error=ev.get("error"),
            ))
        elif t == "plugin_events_unsubscribed":
            self._dispatch(events.EventUnsubscriptionResult(
                request_id=ev.get("request_id", ""),
                removed=bool(ev.get("removed", False)),
                error=ev.get("error"),
            ))
        elif t == "plugin_event":
            payload = ev.get("payload")
            self._dispatch(events.PluginEvent(
                subscription_id=ev.get("subscription_id", ""),
                plugin_id=ev.get("plugin_id", ""),
                event=ev.get("event", ""),
                event_id=int(ev.get("event_id", 0)),
                resource_id=ev.get("resource_id", ""),
                trigger_mode=ev.get("trigger_mode", ""),
                summary=ev.get("summary"),
                payload_json=json.dumps(payload) if payload is not None else None,
                state_ref=ev.get("state_ref"),
                created_at=ev.get("created_at", ""),
            ))
        elif t == "declare_event_streams_result":
            self._dispatch(events.DeclareEventStreamsResult(
                streams=ev.get("streams"),
                error=ev.get("error"),
            ))
        elif t == "emit_event_result":
            self._dispatch(events.EmitEventResult(
                sequence=ev.get("sequence"),
                error=ev.get("error"),
            ))
        elif t == "file_read_result":
            # The host sends file bytes base64-encoded (`content_b64`) so the
            # round trip is binary-exact; older text-only hosts sent `content`.
            content_b64 = ev.get("content_b64")
            content = ev.get("content")
            if isinstance(content_b64, str):
                decoded: bytes | None = base64.b64decode(content_b64)
            elif isinstance(content, str):
                decoded = content.encode("utf-8")
            else:
                decoded = None
            self._dispatch(events.FileReadResult(
                content=decoded,
                error=ev.get("error"),
            ))
        elif t == "file_write_result":
            self._dispatch(events.FileWriteResult(error=ev.get("error")))
        elif t == "file_picked":
            self._dispatch(events.FilePicked(
                request_id=ev.get("request_id", ""),
                paths=[str(p) for p in ev.get("paths", [])],
            ))
        elif t == "file_pick_cancelled":
            self._dispatch(events.FilePickCancelled(
                request_id=ev.get("request_id", ""),
            ))
        elif t == "permission_inventory":
            entries = ev.get("entries") or []
            if not isinstance(entries, list):
                entries = []
            self._dispatch(events.PermissionInventory(
                entries=entries,
                notice=str(ev.get("notice") or ""),
                status=str(ev.get("status") or ""),
            ))
        elif t == "host_log_result":
            content = ev.get("content")
            self._dispatch(events.HostLogResult(
                content=content.encode("utf-8") if isinstance(content, str) else None,
                path=ev.get("path"),
                error=ev.get("error"),
                refused=ev.get("refused"),
            ))
        elif t == "agent_tree_result":
            self._dispatch(_agent_tree_event(ev))
        elif t == "capability_decision":
            self._handle_capability_decision(ev)
        elif t == "ui_action":
            self._handle_ui_action(ev)
        elif t == "check_list_action":
            self._check_list_action(ev["serial"])
        elif t == "list_action_resolved":
            if ev.get("serial") == self._action_checkpoint:
                self._action_checkpoint = None
                if (action := ev.get("action")) is not None:
                    self._handle_ui_action(action)
        elif t == "command_invoked":
            self._handle_command_invoked(ev)
        elif t == "focus_changed":
            self._handle_focus_changed(ev)
        elif t == "focus_gained":
            self._dispatch(events.FocusGained())
        elif t == "focus_lost":
            self._dispatch(events.FocusLost())
        elif t == "pane_shown":
            self._dispatch(events.PaneShown())
        elif t == "pane_hidden":
            self._dispatch(events.PaneHidden())
        elif t == "capability_granted":
            self._dispatch(events.CapabilityGranted(name=ev.get("name", "")))
        elif t == "capability_denied":
            self._dispatch(events.CapabilityDenied(name=ev.get("name", "")))
        elif t == "resize":
            self._handle_resize(ev)
        elif t == "request_full_tree":
            self._force_full_tree = True
            _host_log("info", "tree resync requested by host; next frame is a full tree")
            _emit({"type": "schedule_render", "after_ms": 16})
        elif t == "shutdown":
            self._running = False
        elif t == "theme":
            from ._theme import theme as _theme
            _theme.update_from(ev.get("colors"))
            _emit({"type": "schedule_render", "after_ms": 16})
        elif t == "state_changed":
            self._handle_state_changed(ev)
        elif t == "pipe_message":
            self._handle_pipe_message(ev)
        elif t == "directed_pipe_opened":
            self._handle_pipe_opened(ev)
        elif t == "directed_pipe_open_refused":
            self._handle_pipe_open_refused(ev)
        elif t == "directed_pipe_incoming":
            self._handle_pipe_incoming(ev)
        elif t == "pipe_closed":
            self._handle_pipe_closed(ev)

    def _handle_pipe_opened(self, ev: dict) -> None:
        request_id = str(ev["request_id"])
        pipe_id = str(ev["pipe_id"])
        generation = int(ev["generation"])
        _, waiting = self._pipe_requests.pop(request_id, (pipe_id, []))
        self._pipe_live[generation] = pipe_id
        # A newer request for the name keeps the name; this one's sends were
        # written for this connection all the same.
        if self._pipe_names.get(pipe_id) == request_id:
            self._pipe_names[pipe_id] = generation
        for payload in waiting:
            _emit({"type": "pipe_send", "generation": generation, "payload": payload})
        self._dispatch(events.PipeOpened(pipe_id=pipe_id, handle=generation))

    def _handle_pipe_open_refused(self, ev: dict) -> None:
        request_id = str(ev["request_id"])
        pipe_id = str(ev["pipe_id"])
        # The sends waiting on a refused request had no connection; they
        # go nowhere.
        self._pipe_requests.pop(request_id, None)
        if self._pipe_names.get(pipe_id) == request_id:
            del self._pipe_names[pipe_id]
        self._dispatch(events.PipeOpenRefused(pipe_id=pipe_id, reason=str(ev["reason"])))

    def _handle_pipe_incoming(self, ev: dict) -> None:
        pipe_id = str(ev["pipe_id"])
        generation = int(ev["generation"])
        self._pipe_live[generation] = pipe_id
        if not isinstance(self._pipe_names.get(pipe_id), str):
            self._pipe_names[pipe_id] = generation
        self._dispatch(events.PipeIncoming(
            pipe_id=pipe_id,
            handle=generation,
            peer_pane_id=int(ev["peer_pane_id"]),
        ))

    def _handle_pipe_closed(self, ev: dict) -> None:
        pipe_id = str(ev["pipe_id"])
        generation = int(ev["generation"])
        self._pipe_live.pop(generation, None)
        # A late close never unbinds a newer connection of the same name.
        if self._pipe_names.get(pipe_id) == generation:
            del self._pipe_names[pipe_id]
        self._dispatch(events.PipeClosed(
            pipe_id=pipe_id, handle=generation, reason=str(ev["reason"]),
        ))

    def _pipe_send(self, pipe: str | int, payload) -> None:
        if isinstance(pipe, bool) or not isinstance(pipe, (str, int)):
            raise TypeError(f"PipeSend pipe must be a pipe name or handle, not {pipe!r}")
        # The value as it is now: the app may change the object it passed
        # before a waiting send goes out.
        # A payload the wire refuses is refused here, not when it stops waiting.
        payload = json.loads(_dump_line({"type": "pipe_send", "payload": payload}))["payload"]
        if isinstance(pipe, int):
            if pipe not in self._pipe_live:
                self._drop_send(pipe, f"pipe handle {pipe} is not open (its connection closed or never existed)")
                return
            _emit({"type": "pipe_send", "generation": pipe, "payload": payload})
            return
        binding = self._pipe_names.get(pipe)
        if binding is None:
            self._drop_send(
                pipe,
                f"pipe {pipe!r} is not open: open it with PipeOpenDirected, "
                "or send on a handle from PipeOpened, PipeIncoming or PipeMessage",
            )
            return
        if isinstance(binding, int):
            _emit({"type": "pipe_send", "generation": binding, "payload": payload})
            return
        waiting = self._pipe_requests[binding][1]
        if len(waiting) >= _PIPE_WAITING_LIMIT:
            raise RuntimeError(
                f"pipe {pipe!r}: {len(waiting)} sends are already waiting for the host "
                "to open it; wait for PipeOpened before sending more"
            )
        waiting.append(payload)

    def _drop_send(self, pipe: str | int, reason: str) -> None:
        """Drop a send that has no live connection. The app is told with
        events.PipeSendDropped once the current effects are applied; a drop
        made while it is being told is only logged, so a handler that sends
        again cannot loop."""
        print(f"plexi_sdk: PipeSend dropped: {reason}", file=sys.stderr, flush=True)
        if not self._telling_dropped_sends:
            self._dropped_sends.append(events.PipeSendDropped(pipe=pipe, reason=reason))

    def _tell_dropped_sends(self) -> None:
        if self._telling_dropped_sends:
            return
        self._telling_dropped_sends = True
        try:
            while self._dropped_sends:
                self._dispatch(self._dropped_sends.pop(0), schedule_render=False)
        finally:
            self._telling_dropped_sends = False

    def _handle_pipe_message(self, ev: dict) -> None:
        pipe_id = str(ev["pipe_id"])
        payload = ev.get("payload")
        handle = int(ev["generation"])
        payload_json = (
            json.dumps(payload, separators=_JSON_SEPARATORS)
            if payload is not None
            else None
        )
        self._dispatch(events.PipeMessage(
            handle=handle,
            payload=events.PipePayload(json=payload_json),
            pipe_id=pipe_id,
            data=payload,
        ))

    def _state_save_base(self, scope: str) -> tuple[str | None, int, str | None]:
        return (
            self._state_bindings.get(scope),
            self._state_generations.get(scope, 0),
            self._state_revisions.get(scope),
        )

    def _handle_state_changed(self, ev: dict) -> None:
        scope = ev.get("scope") or self._scopes[0]
        if scope not in self._confirmed_values:
            _host_log("error", f"state_changed for undeclared scope '{scope}'")
            return
        queue = self._pending_saves[scope]
        source = str(ev.get("source", "external"))
        error = ev.get("error")
        save_id = ev.get("save_id")
        save = None
        if source in ("saved", "conflict", "write_error"):
            save = next((pending for pending in queue if pending.save_id == save_id), None)
            if save is None:
                return
            queue.remove(save)

        old_base = self._state_save_base(scope)
        binding = ev.get("binding", old_base[0])
        generation = ev.get("state_generation", old_base[1])
        revision = ev.get("revision", old_base[2])
        values = ev.get("payload")
        observes_current = binding == old_base[0] or source == "retarget"
        if observes_current and generation >= old_base[1] and isinstance(values, dict):
            self._confirmed_values[scope] = deepcopy(values)
            self._state_bindings[scope] = binding
            self._state_generations[scope] = generation
            self._state_revisions[scope] = revision

        if save is not None and save.visible_base == old_base:
            # The host owns the chain. Advance the optimistic display on
            # success, or stop using that chain as the base for new edits.
            new_base = self._state_save_base(scope)
            committed = (
                source == "saved" and observes_current
                and new_base == (binding, generation, revision)
            )
            # A refusal can arrive before admitted saves. Only later saves
            # could have used this edit as their base.
            for dependent in queue:
                if dependent.save_id > save.save_id and dependent.visible_base == old_base:
                    dependent.visible_base = new_base if committed else None

        self._dispatch(events.StateChanged(
            scope=scope,
            values=deepcopy(self._confirmed_values[scope]),
            source=source,
            error=error,
            save_id=save_id,
            attempted=deepcopy(save.attempted) if save else None,
            code=ev.get("code"),
        ))

    def _handle_init(self, ev: dict) -> None:
        protocol = ev.get("protocol")
        if protocol != PROTOCOL_VERSION:
            raise RuntimeError(
                f"this plexi_sdk speaks {PROTOCOL_VERSION} but the host sent "
                f"{protocol!r}; run the plugin with the SDK bundled with this Plexi"
            )
        self._plugin_id = ev.get("plugin_id", "")
        command_handlers = ev.get("command_handlers")
        if isinstance(command_handlers, dict):
            self._command_handlers = command_handlers
        self._workspace_root = ev.get("workspace_root", "")
        self._capabilities = ev.get("capabilities", [])
        self._keyed_tree_delta = "keyed_tree_delta" in ev.get("feature_flags", [])
        # Host-provided launch args (plexi view open <id> -- <args>, scene
        # `open` args). Under the CPython-in-WASM bridge the process argv
        # carries no app args, so the init event is their only route to
        # init(size, args); argv args stay authoritative for bare
        # `python -m plexi_sdk._v3_process app.py <args>` runs.
        host_args = [str(arg) for arg in ev.get("args", [])]
        if host_args:
            self._launch_args = host_args

        from ._theme import theme as _theme
        _theme.update_from(ev.get("theme"))

        scopes = ev.get("state_scopes")
        if isinstance(scopes, list) and scopes:
            self._scopes = [str(s) for s in scopes]
        self._confirmed_values = {s: {} for s in self._scopes}
        states = ev.get("states")
        if isinstance(states, dict):
            for scope_name in self._scopes:
                scoped_state = states.get(scope_name)
                if isinstance(scoped_state, dict):
                    self._confirmed_values[scope_name] = deepcopy(scoped_state)
        self._pane_values = {s: {} for s in self._scopes}
        self._persisted_paths = {s: set() for s in self._scopes}
        self._pending_saves = {s: deque() for s in self._scopes}
        self._state_bindings = dict(ev.get("state_bindings") or {})
        self._state_revisions = dict(ev.get("state_revisions") or {})
        self._state_generations = dict(ev.get("state_generations") or {})

        _emit({
            "type": "ready",
            "sdk": sdk.SDK_ID,
            "features_used": [],
        })

        self._set_state(in_view=False)
        size = ev.get("size")
        if not isinstance(size, (list, tuple)) or len(size) != 2:
            size = [ev.get("width", 0.0), ev.get("height", 0.0)]
        self._phase = "init"
        init_effects = _v3_errors.call_entry(
            self._module, "init", tuple(size), self._launch_args
        )
        refused = self._apply_effects(init_effects)
        if refused:
            raise refused[0]
        self._tell_dropped_sends()

    def _handle_render(self, ev: dict) -> None:
        now = time.monotonic()
        elapsed = 0.0 if self._last_render_time is None else now - self._last_render_time
        self._last_render_time = now
        self._frame_id += 1
        frame_id = ev.get("frame_id", self._frame_id)

        timer_ids = ev.get("timer_ids", [])
        if isinstance(timer_ids, list):
            for timer_id in timer_ids:
                self._dispatch_timer(timer_id, schedule_render=False)

        self._dispatch(
            events.RenderFrame(frame_id=self._frame_id, elapsed=elapsed),
            schedule_render=False,
        )

        self._phase = "view"
        self._set_state(in_view=True)
        encoded = None
        try:
            try:
                root = _v3_errors.call_entry(self._module, "view")
            finally:
                self._set_state(in_view=False)
            if root is not None:
                from ._adapter import _encode_uitree
                encoded = _encode_uitree(root)
                self._emit_tree(frame_id, encoded)
        except (_v3_errors.NonFiniteNumberError, _v3_errors.InvalidSelectListError) as error:
            reason = str(error)
            if encoded is not None:
                # Serialization knows wire offsets. Diagnose against the SDK
                # components only on failure, without changing the delta base.
                def check_data(name: str, data: dict) -> None:
                    field = _nonfinite_field(data, name, set())
                    if field is not None:
                        raise _v3_errors.NonFiniteNumberError(f"{field} must be finite")

                try:
                    _encode_uitree(root, check_data=check_data)
                except _v3_errors.NonFiniteNumberError as field_error:
                    reason = str(field_error)
            _emit({"type": "render_refusal", "reason": reason})
        except MemoryError:
            raise
        except Exception as error:
            # The host keeps the last tree it was sent.
            self._report_error(error)
        self._phase = None

        _emit({"type": "frame_done", "frame_id": frame_id})

    def _emit_tree(self, frame_id, encoded: dict) -> None:
        """Emit the frame's UI tree as a full frame or a positional delta.

        Node identity is the arena index (encoder ids are arena positions), so
        a delta is only valid while the tree keeps the same shape: same root,
        same node count, same per-slot key. Any structural change — and the
        first frame, and any host-requested resync — sends the full tree, so
        the host never has to guess what a patch applies to. Relies on the
        documented `view()` purity contract: nodes are rebuilt every frame,
        never cached and mutated in place across frames.

        A delta is only a win when it is actually smaller than the frame it
        replaces. On a full-motion canvas, where every command changes every
        frame, each changed command is re-sent wrapped in its own index — so
        the delta can come out slightly *larger* than the full frame. Both
        encodings are already supported by the host decoder, so the smaller of
        the two wins — measured by serialising both on the first delta-eligible
        frame after any full frame and every `_TREE_SIZE_CHECK_INTERVAL` frames
        after, and remembered in between (see the interval's docstring for why
        measuring every frame is not affordable).
        """
        # Stable arena ids are an extension negotiated with the host. Older
        # hosts still interpret a node id as its positional arena slot, so
        # changing ids for their full frames would make their next delta patch
        # the wrong node.
        if getattr(self, "_keyed_tree_delta", False):
            encoded = self._stabilize_tree_ids(encoded)
        _emit_line(self._encode_tree_update(frame_id, encoded))
        self._last_tree = encoded
        self._force_full_tree = False

    def _encode_tree_update(self, frame_id: int, encoded: dict) -> str:
        prev = self._last_tree
        nodes = encoded["nodes"]
        full = {"type": "component_tree", "frame_id": frame_id, "tree": encoded}
        if self._force_full_tree or prev is None or encoded["root"] != prev["root"]:
            self._tree_size_check_in = 0
            return _dump_line(full)
        measure = self._tree_size_check_in <= 0
        if self._prefer_full_tree and not measure:
            self._tree_size_check_in -= 1
            return _dump_line(full)
        old_by_id = {node["id"]: node for node in prev["nodes"]}
        new_by_id = {node["id"]: node for node in nodes}
        added = [node for node in nodes if node["id"] not in old_by_id]
        removed = [node["id"] for node in prev["nodes"] if node["id"] not in new_by_id]
        structural = self._keyed_structure_only(prev, encoded)
        if (added or removed or structural) and not (self._keyed_tree_delta and structural):
            self._tree_size_check_in = 0
            return _dump_line(full)
        changed: list[dict] = []
        for node in nodes:
            old = old_by_id.get(node["id"])
            if old is None:
                continue
            if node == old:
                continue
            if node["key"] != old["key"]:
                self._tree_size_check_in = 0
                return _dump_line(full)
            changed.append(_node_patch(node, old))
        delta = {"type": "tree_delta", "frame_id": frame_id, "changed": changed}
        if added or removed:
            delta.update({"added": added, "removed": removed})
        delta_line = _dump_line(delta)
        if measure:
            full_line = _dump_line(full)
            self._prefer_full_tree = len(full_line) <= len(delta_line)
            self._tree_size_check_in = _TREE_SIZE_CHECK_INTERVAL
            return full_line if self._prefer_full_tree else delta_line
        self._tree_size_check_in -= 1
        return delta_line

    def _stabilize_tree_ids(self, encoded: dict) -> dict:
        """Give keyed paths durable arena ids while leaving unkeyed frames positional."""
        prev_by_key = {node["key"]: node["id"] for node in (self._last_tree or {}).get("nodes", [])}
        keys = [node["key"] for node in encoded["nodes"]]
        next_id = getattr(self, "_next_tree_node_id", 0)
        if not isinstance(next_id, int):
            next_id = 0
        # Never reuse an id that appeared in a prior full tree. In particular,
        # a duplicate-key frame cannot retain keys, but it must not fall back
        # to positional ids that collide with ids already handed out.
        next_id = max([next_id, *(node["id"] + 1 for node in (self._last_tree or {}).get("nodes", []))])
        mapping: dict[int, int] = {}
        if len(keys) != len(set(keys)):
            # Duplicate keys cannot identify a durable node. Give this whole
            # frame fresh ids so it remains a valid full tree and forces a
            # clean resync point for the next keyed frame.
            for node in encoded["nodes"]:
                mapping[node["id"]] = next_id
                next_id += 1
        else:
            used_ids = set(prev_by_key.values())
            for node in encoded["nodes"]:
                old_id = node["id"]
                stable_id = prev_by_key.get(node["key"])
                if stable_id is None:
                    while next_id in used_ids:
                        next_id += 1
                    stable_id = next_id
                    next_id += 1
                mapping[old_id] = stable_id
                used_ids.add(stable_id)
        self._next_tree_node_id = next_id
        def remap_data(data: dict) -> dict:
            data = dict(data)
            for field, many in CONTAINER_FIELDS.get(data.get("type"), ()):
                if field in data:
                    data[field] = ([mapping[item] for item in data[field]] if many
                                   else mapping[data[field]])
            return data
        return {"root": mapping[encoded["root"]], "nodes": [
            {**node, "id": mapping[node["id"]], "data": remap_data(node["data"])}
            for node in encoded["nodes"]
        ]}

    @staticmethod
    def _keyed_structure_only(previous: dict, current: dict) -> bool:
        """Whether all changed child lists contain direct explicit Keyed children."""
        old_by_id = {node["id"]: node for node in previous["nodes"]}
        new_by_id = {node["id"]: node for node in current["nodes"]}
        old_keys = {node["key"] for node in previous["nodes"]}
        new_keys = {node["key"] for node in current["nodes"]}
        if not all("/@" in key for key in old_keys ^ new_keys):
            return False
        saw_structure = bool(old_keys ^ new_keys)
        for node_id in old_by_id.keys() & new_by_id.keys():
            old, new = old_by_id[node_id], new_by_id[node_id]
            if child_refs(old["data"]) == child_refs(new["data"]):
                continue
            saw_structure = True
            parent_key = new["key"] + "/@"
            for child_id in [*child_refs(old["data"]), *child_refs(new["data"])]:
                child = old_by_id.get(child_id) or new_by_id.get(child_id)
                if child is None or not child["key"].startswith(parent_key):
                    return False
        return saw_structure

    def _handle_key(self, ev: dict, *, schedule_render: bool = True) -> None:
        key = _normalize_key(ev.get("key", ""))
        mods = ev.get("modifiers", {})
        modifiers = events.Modifiers(
            ctrl=bool(mods.get("ctrl", False)),
            shift=bool(mods.get("shift", False)),
            alt=bool(mods.get("alt", False)),
            meta=bool(mods.get("meta", False)),
        )
        self._dispatch(events.KeyEvent(
            key=key,
            modifiers=modifiers,
            pressed=bool(ev.get("pressed", True)),
        ), schedule_render=schedule_render)

    def _handle_key_events(self, ev: dict) -> None:
        key_events = ev.get("events", [])
        if not isinstance(key_events, list):
            return
        handled = False
        for key_event in key_events:
            if isinstance(key_event, dict):
                self._handle_key(key_event, schedule_render=False)
                handled = True
        if handled:
            _emit({"type": "schedule_render", "after_ms": 16})

    def _handle_mouse(self, ev: dict) -> None:
        self._dispatch(events.MouseEvent(
            x=float(ev.get("x", 0.0)),
            y=float(ev.get("y", 0.0)),
            button=ev.get("button"),
            pressed=bool(ev.get("pressed", False)),
            scroll_x=float(ev.get("scroll_x", 0.0)),
            scroll_y=float(ev.get("scroll_y", 0.0)),
        ))

    def _handle_timer(self, ev: dict) -> None:
        self._dispatch_timer(
            ev.get("timer_id", ""),
            schedule_render=False,
        )

    def _dispatch_timer(self, timer_id, *, schedule_render: bool) -> None:
        try:
            parsed_id = int(timer_id)
        except (ValueError, TypeError):
            return
        self._dispatch(
            events.TimerFired(id=parsed_id),
            schedule_render=schedule_render,
        )

    def _handle_component_event(self, ev: dict) -> None:
        node_id = ev.get("node_id", "")
        event_type = ev.get("event_type", "")
        if event_type == "click" and node_id:
            self._dispatch(events.UiAction(handler_id=node_id))

    def _handle_ui_action(self, ev: dict) -> None:
        handler_id = ev.get("handler_id", "")
        args = ev.get("args", {})
        if args != {}:
            _host_log("warn", "refused arguments for UI action")
            return
        if handler_id:
            self._dispatch(events.UiAction(
                handler_id=handler_id,
                node_key=ev.get("node_key"),
                action_id=ev.get("action_id"),
                item_key=ev.get("item_key"),
                args=args,
            ))

    def _check_list_action(self, serial: int) -> None:
        """Give the host the view after earlier inputs, preserving that state until delivery."""
        from ._adapter import _encode_uitree

        self._action_checkpoint = serial
        self._phase = "view"
        self._set_state(in_view=True)
        try:
            root = _v3_errors.call_entry(self._module, "view")
            tree = _encode_uitree(root) if root is not None else None
            _emit({"type": "list_action_tree", "serial": serial, "tree": tree})
        except (_v3_errors.NonFiniteNumberError, _v3_errors.InvalidSelectListError) as error:
            _host_log("warn", f"refused list action view: {error}")
            _emit({"type": "list_action_tree", "serial": serial, "tree": None})
        except MemoryError:
            raise
        except Exception as error:
            self._report_error(error)
            _emit({"type": "list_action_tree", "serial": serial, "tree": None})
        finally:
            self._set_state(in_view=False)

    def _handle_command_invoked(self, ev: dict) -> None:
        command_id = ev.get("command_id")
        if not isinstance(command_id, str) or not (handler_id := self._command_handlers.get(command_id)):
            _host_log("warn", f"refused unknown manifest command {command_id!r}")
            return
        args = ev.get("args")
        if args != {}:
            _host_log("warn", f"refused arguments for manifest command {command_id!r}")
            return
        self._dispatch(events.CommandInvoked(
            handler_id=handler_id, command_id=command_id, args=args
        ))

    def _handle_focus_changed(self, ev: dict) -> None:
        self._dispatch(events.FocusChanged(
            timestamp=ev.get("timestamp", ""),
            duration_secs=int(ev.get("duration_secs", 0)),
            reason=ev.get("reason", "focus_changed"),
            pane_id=ev.get("pane_id"),
            context_name=ev.get("context_name"),
            context_root=ev.get("context_root"),
            cwd=ev.get("cwd"),
        ))

    def _handle_text_submitted(self, ev: dict) -> None:
        tid = ev.get("id", "")
        value = ev.get("value", "")
        if tid:
            self._dispatch(events.UiValueChange(handler_id=tid, value=value))

    def _handle_http_response(self, ev: dict) -> None:
        req_id = ev.get("request_id")
        tag = ev.get("tag")
        if tag is None and isinstance(req_id, str):
            tag = self._http_tags.pop(req_id, req_id)
        error = ev.get("error")
        raw_status = ev.get("status")
        if isinstance(raw_status, int):
            status = raw_status
        else:
            status = 0 if error else 200
        raw_body = ev.get("body")
        if isinstance(raw_body, (bytes, bytearray)):
            body = bytes(raw_body)
        elif isinstance(raw_body, list):
            body = bytes(raw_body)
        elif isinstance(raw_body, str) and raw_body:
            body = raw_body.encode("utf-8")
        elif error:
            body = str(error).encode("utf-8")
        else:
            body = b""
        raw_headers = ev.get("headers")
        headers: list[tuple[str, str]] = []
        if isinstance(raw_headers, dict):
            for k, v in raw_headers.items():
                if isinstance(v, list):
                    for item in v:
                        headers.append((str(k), str(item)))
                else:
                    headers.append((str(k), str(v)))
        elif isinstance(raw_headers, list):
            for item in raw_headers:
                if isinstance(item, (list, tuple)) and len(item) == 2:
                    headers.append((str(item[0]), str(item[1])))
        truncated = bool(ev.get("truncated", False))
        refused = ev.get("refused")
        self._dispatch(events.HttpResponse(
            status=status,
            headers=headers,
            body=body,
            error=str(error) if error is not None else None,
            request_id=str(req_id) if req_id is not None else None,
            tag=str(tag) if tag is not None else None,
            truncated=truncated,
            refused=str(refused) if refused else None,
        ))

    def _handle_mcp_message(self, ev: dict) -> None:
        """Parse one server line. A server that emits non-JSON is a protocol
        violation the app must see — it is reported as a close, never dropped,
        because a silently skipped reply strands the request that asked for
        it."""
        server_id = ev.get("server_id", "")
        raw = ev.get("message", "")
        try:
            message = json.loads(raw)
        except json.JSONDecodeError as e:
            self._dispatch(events.McpClosed(
                server_id=server_id,
                reason=f"MCP server sent a line that is not JSON: {e}",
            ))
            return
        if not isinstance(message, dict):
            self._dispatch(events.McpClosed(
                server_id=server_id,
                reason=f"MCP server sent a {type(message).__name__}, expected a JSON-RPC object",
            ))
            return
        self._dispatch(events.McpMessage(server_id=server_id, message=message, raw=raw))

    def _handle_capability_decision(self, ev: dict) -> None:
        granted = ev.get("granted", False)
        capability = ev.get("capability", "")
        if granted:
            if capability and capability not in self._capabilities:
                self._capabilities.append(capability)
            self._dispatch(events.CapabilityGranted(name=capability))
        else:
            self._dispatch(events.CapabilityDenied(name=capability))

    def _handle_resize(self, ev: dict) -> None:
        w = float(ev.get("width", 0.0))
        h = float(ev.get("height", 0.0))
        self._dispatch(events.Resize(width=w, height=h))

    def _dispatch(self, event, *, schedule_render: bool = True) -> None:
        self._set_state(in_view=False)
        self._phase = "update"
        try:
            refused = self._apply_effects(
                _v3_errors.call_entry(self._module, "update", event)
            )
        except MemoryError:
            raise
        except Exception as exc:
            refused = [exc]
            if isinstance(event, events.ToolCall):
                # Nothing else will answer this call.
                _emit({
                    "type": "tool_result",
                    "call_id": event.call_id,
                    "error": f"{type(exc).__name__}: {_v3_errors.message_text(exc)}",
                })
        for error in refused:
            self._report_error(error)
        self._phase = None
        self._tell_dropped_sends()
        if schedule_render:
            _emit({"type": "schedule_render", "after_ms": 16})

    def _report_error(self, exc: Exception) -> None:
        """Tell the host about an exception the plugin outlives."""
        _emit({
            "type": "plugin_error",
            **_v3_errors.fatal_error_fields(
                exc,
                phase=self._phase or "runtime",
                plugin_root=self._plugin_root,
                module=self._module,
            ),
        })

    def _visible_save(self, scope: str) -> _PendingSave | None:
        base = self._state_save_base(scope)
        return next(
            (save for save in reversed(self._pending_saves[scope]) if save.visible_base == base),
            None,
        )

    def _visible_durable_values(self, scope: str) -> dict:
        save = self._visible_save(scope)
        return save.payload if save else self._confirmed_values[scope]

    def _resolve_scope(self, scope: str | None) -> str:
        if scope is None:
            return self._scopes[0]
        if scope not in self._confirmed_values:
            raise ValueError(
                f"state scope '{scope}' is not declared in this plugin's manifest "
                f"[state] scopes {self._scopes}"
            )
        return scope

    def _set_state(self, in_view: bool) -> None:
        visible = {}
        for scope in self._scopes:
            values = dict(self._visible_durable_values(scope))
            self._merge_state_effect(values, self._pane_values[scope])
            visible[scope] = values
        snapshot = StateSnapshot(
            visible[self._scopes[0]],
            {},
            visible,
            tuple(self._scopes),
        )
        setattr(sdk, "_state", snapshot)
        setattr(sdk, "_in_view", in_view)
        _v3_state._state = snapshot
        _v3_state._in_view = in_view

    def _state_key_conflict(
        self, scope: str, paths: set[tuple[str, ...]], others: set[tuple[str, ...]],
    ) -> _v3_errors.StateKeyConflictError | None:
        overlap = _v3_state._overlapping_paths(paths, others)
        if not overlap:
            return None
        names = ", ".join(sorted(map(_v3_state._path_label, overlap)))
        _host_log("info", f"refused SetState and PersistState of {names} in scope '{scope}'")
        return _v3_errors.StateKeyConflictError(
            f"SetState and PersistState both use {names} in scope '{scope}'. The pane value "
            "would hide the saved value. Use a different key for the pane value, or write "
            "this key only with PersistState."
        )

    def _apply_effects(self, app_effects) -> list[Exception]:
        """Apply each effect or refuse it, in order, and return the refusals."""
        # An `update` that yields its effects must finish before any applies.
        app_effects = list(app_effects or [])
        refused: list[Exception] = []
        state_changed = False
        for effect in app_effects:
            state_changed |= isinstance(effect, (effects.SetState, effects.PersistState))
            try:
                self._apply_effect(effect)
            except MemoryError:
                raise
            except Exception as exc:
                refused.append(exc)
        if state_changed:
            self._set_state(in_view=False)
        return refused

    def _apply_effect(self, effect) -> None:
        """Apply one effect. Emit before recording: a message that cannot be
        sent then leaves nothing recorded for it."""
        if isinstance(effect, effects.SetState):
            scope = self._resolve_scope(effect.scope)
            paths = _v3_state._state_paths(effect.data)
            if conflict := self._state_key_conflict(scope, paths, self._persisted_paths[scope]):
                raise conflict
            self._merge_state_effect(self._pane_values[scope], effect.data)
        elif isinstance(effect, effects.PersistState):
            scope = self._resolve_scope(effect.scope)
            paths = _v3_state._state_paths(effect.data)
            base = self._state_save_base(scope)
            predecessor = self._visible_save(scope)
            observed = predecessor.observed_revision if predecessor else base[2]
            attempted = deepcopy(effect.data)
            snapshot = deepcopy(predecessor.payload if predecessor else self._confirmed_values[scope])
            self._merge_state_effect(snapshot, attempted)
            save = _PendingSave(self._next_save_id, base, observed, snapshot, attempted)
            request = {
                "type": "save_plugin_state",
                "scope": scope,
                "binding": base[0],
                "save_id": save.save_id,
                "expected_revision": observed,
                "payload": snapshot,
            }
            if predecessor is not None:
                request["predecessor_save_id"] = predecessor.save_id
            _emit(request)
            conflict = self._state_key_conflict(
                scope, paths, _v3_state._state_paths(self._pane_values[scope])
            )
            self._persisted_paths[scope] |= paths
            self._pending_saves[scope].append(save)
            self._next_save_id += 1
            _flush_emit_batch()
            if conflict is not None:
                # A conflict never costs the plugin a save.
                raise conflict
        elif isinstance(effect, effects.SetStatus):
            _emit({"type": "status_summary", "text": effect.text})
        elif isinstance(effect, effects.SetTitle):
            _emit({"type": "set_title", "title": effect.title})
        elif isinstance(effect, effects.SetTimer):
            _emit({
                "type": "set_timer",
                "timer_id": str(effect.id),
                "after_ms": int(effect.delay_ms),
                "repeat": bool(effect.repeat),
            })
        elif isinstance(effect, effects.CancelTimer):
            _emit({"type": "cancel_timer", "timer_id": str(effect.id)})
        elif isinstance(effect, effects.SetSchedulerMode):
            payload: dict = {"type": "set_scheduler_mode", "mode": effect.mode}
            if effect.fps is not None:
                payload["fps"] = int(effect.fps)
            _emit(payload)
        elif isinstance(effect, effects.HttpFetch):
            req_id = effect.request_id or effect.tag or str(uuid.uuid4())
            payload = {
                "type": "http_request",
                "request_id": req_id,
                "method": effect.method,
                "url": effect.resolved_url(),
            }
            if effect.headers:
                payload["headers"] = effect.headers
            if effect.body is not None:
                payload["body"] = (
                    effect.body.decode("utf-8", errors="replace")
                    if isinstance(effect.body, (bytes, bytearray))
                    else str(effect.body)
                )
            _emit(payload)
            if effect.tag:
                self._http_tags[req_id] = effect.tag
        elif isinstance(effect, effects.McpConnect):
            _emit({
                "type": "mcp_connect",
                "request_id": effect.request_id,
                "server_id": effect.server_id,
            })
        elif isinstance(effect, effects.McpSend):
            # Serialized here, not host-side: the app owns the MCP
            # protocol, and the transport only moves lines.
            line = json.dumps(effect.message, separators=(",", ":"))
            if "\n" in line:
                raise ValueError(
                    "McpSend.message serializes to a string containing a newline; "
                    "JSON-RPC framing is line-delimited and the message would split"
                )
            _emit({
                "type": "mcp_send",
                "server_id": effect.server_id,
                "message": line,
            })
        elif isinstance(effect, effects.McpDisconnect):
            _emit({"type": "mcp_disconnect", "server_id": effect.server_id})
        elif isinstance(effect, effects.CliOperation):
            if not isinstance(effect.values, dict):
                raise TypeError(
                    "CliOperation.values must be a dict of typed slot values, got "
                    f"{type(effect.values).__name__}"
                )
            _emit({
                "type": "cli_operation",
                "request_id": effect.request_id,
                "operation_id": effect.operation_id,
                "values": effect.values,
            })
        elif isinstance(effect, effects.CliOperationCancel):
            _emit({"type": "cli_operation_cancel", "request_id": effect.request_id})
        elif isinstance(effect, effects.FileRead):
            _emit({"type": "file_read", "path": effect.path})
        elif isinstance(effect, effects.OpenFilePicker):
            _emit({
                "type": "open_file_picker",
                "request_id": effect.request_id,
                "filter": list(effect.filter),
                "multiple": bool(effect.multiple),
                "mode": effect.mode,
            })
        elif isinstance(effect, effects.FileWrite):
            content = effect.content
            if not isinstance(content, (bytes, bytearray)):
                raise TypeError(
                    "FileWrite.content must be bytes, got "
                    f"{type(content).__name__}; encode text with .encode()"
                )
            if len(content) > effects.MAX_FILE_IO_BYTES:
                raise ValueError(
                    f"FileWrite payload is {len(content)} bytes, over the "
                    f"{effects.MAX_FILE_IO_BYTES}-byte per-call file I/O limit"
                )
            # Base64 keeps arbitrary bytes intact across the JSON bridge;
            # the host decodes `content_b64` and writes binary-exact.
            _emit({
                "type": "file_write",
                "path": effect.path,
                "content_b64": base64.b64encode(bytes(content)).decode("ascii"),
            })
        elif isinstance(effect, effects.ReadPermissionDecisions):
            _emit({"type": "read_permission_decisions"})
        elif isinstance(effect, effects.PermissionDecision):
            _emit({
                "type": "permission_decision",
                "id": effect.id,
                "action": effect.action,
            })
        elif isinstance(effect, effects.ReadHostLog):
            _emit({"type": "read_host_log", "max_bytes": int(effect.max_bytes)})
        elif isinstance(effect, effects.ReadAgentTree):
            _emit({"type": "read_agent_tree", "watch": bool(effect.watch)})
        elif isinstance(effect, effects.FocusAgentPane):
            _emit({"type": "focus_agent_pane", "pane_id": int(effect.pane_id)})
        elif isinstance(effect, effects.RequestCapability):
            _emit({
                "type": "capability_request",
                "request_id": str(uuid.uuid4()),
                "capability": effect.name,
            })
        elif isinstance(effect, effects.CloseSelf):
            _emit({"type": "close_self"})
        elif isinstance(effect, effects.ExposeTools):
            _emit({
                "type": "expose_tools",
                "tools": [
                    {
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                        "output_schema": tool.output_schema,
                        "timeout_ms": tool.timeout_ms,
                        "read_only": tool.read_only,
                    }
                    for tool in effect.tools
                ],
            })
        elif isinstance(effect, effects.ToolResult):
            payload = {"type": "tool_result", "call_id": effect.call_id}
            if effect.output_json is not None:
                payload["output_json"] = effect.output_json
            if effect.error is not None:
                payload["error"] = effect.error
            if effect.error_code is not None:
                payload["error_code"] = effect.error_code
            _emit(payload)
        elif isinstance(effect, effects.DeclareEventStreams):
            _emit({
                "type": "declare_event_streams",
                "streams": [
                    {
                        "name": stream.name,
                        "schema_json": stream.schema_json,
                        "description": stream.description,
                    }
                    for stream in effect.streams
                ],
            })
        elif isinstance(effect, effects.EmitEvent):
            _emit({
                "type": "emit_event",
                "event": effect.event,
                "actor": effect.actor,
                "actor_id": effect.actor_id,
                "caused_by": effect.caused_by,
                "summary": effect.summary,
                "resource_id": effect.resource_id,
                "resource_scope": effect.resource_scope,
                "revision_after": effect.revision_after,
                "payload_json": effect.payload_json,
                "state_ref": effect.state_ref,
                "revision_before": effect.revision_before,
                "rollback_token": effect.rollback_token,
                "changed_resources": effect.changed_resources,
                "suggested_trigger": effect.suggested_trigger,
            })
        elif isinstance(effect, effects.SubscribeEventStreams):
            _emit({
                "type": "subscribe_event_streams",
                "request_id": effect.request_id,
                "plugin_id": effect.plugin_id,
                "event_names": effect.event_names,
                "payload_mode": effect.payload_mode,
                "trigger_mode": effect.trigger_mode,
                "resource_id": effect.resource_id,
            })
        elif isinstance(effect, effects.UnsubscribeEventStreams):
            _emit({
                "type": "unsubscribe_event_streams",
                "request_id": effect.request_id,
                "subscription_id": effect.subscription_id,
            })
        elif isinstance(effect, effects.PipeOpenDirected):
            pipe_id = str(effect.pipe_id)
            # Checked again here: the effect may have been changed after
            # it was made. A request is never recorded for a name the
            # host would refuse.
            effects.PipeOpenDirected(pipe_id, effect.target_pane_id)
            request_id = f"pipe-{self._next_pipe_request + 1}"
            _emit({
                "type": "pipe_open_directed",
                "request_id": request_id,
                "pipe_id": pipe_id,
                "target_pane_id": int(effect.target_pane_id),
            })
            self._next_pipe_request += 1
            # Sends by this name from here on belong to this request.
            self._pipe_requests[request_id] = (pipe_id, [])
            self._pipe_names[pipe_id] = request_id
        elif isinstance(effect, effects.PipeSend):
            self._pipe_send(effect.pipe, effect.payload)
        elif isinstance(effect, effects.AiQuery):
            _emit({
                "type": "ai_query",
                "request_id": str(effect.request_id),
                "system": effect.system,
                "messages": [_ai_message_wire(i, m) for i, m in enumerate(effect.messages)],
            })
        else:
            raise TypeError(
                f"plugin {self._plugin_id!r}: update() returned "
                f"{type(effect).__name__}, which is not a supported effect"
            )

    @staticmethod
    def _merge_state_effect(scoped: dict, updates: dict) -> None:
        """Apply an effect while preserving independent component updates."""
        component_updates = updates.get(_COMPONENT_STATE_NAMESPACE)
        if not isinstance(component_updates, dict):
            scoped.update(updates)
            return
        scoped.update({
            key: value
            for key, value in updates.items()
            if key != _COMPONENT_STATE_NAMESPACE
        })
        existing = scoped.get(_COMPONENT_STATE_NAMESPACE)
        components = dict(existing) if isinstance(existing, dict) else {}
        for component_key, values in component_updates.items():
            previous = components.get(component_key)
            merged = dict(previous) if isinstance(previous, dict) else {}
            if isinstance(values, dict):
                merged.update(values)
            else:
                merged = values
            components[component_key] = merged
        scoped[_COMPONENT_STATE_NAMESPACE] = components


def _agent_tree_event(ev: dict) -> "events.AgentTreeChanged":
    """Decode an ``agent_tree_result``. Rows keep only the declared fields;
    a malformed row is dropped rather than shown half-read."""
    names = {f for f in events.AgentTreeRow.__dataclass_fields__}
    rows = []
    for raw in ev.get("rows") or ():
        if not isinstance(raw, dict) or not isinstance(raw.get("pane_id"), int):
            continue
        fields = {k: v for k, v in raw.items() if k in names}
        if not isinstance(fields.get("rollup"), (dict, type(None))):
            fields["rollup"] = None
        rows.append(events.AgentTreeRow(**fields))
    context_id = ev.get("context_id")
    return events.AgentTreeChanged(
        rows=tuple(rows),
        context_id=context_id if isinstance(context_id, int) else None,
        error=ev.get("error"),
        refused=ev.get("refused"),
    )


def _host_log(level: str, msg: str) -> None:
    _emit({"type": "log", "level": level, "message": msg})


def _exit_with_fatal_error(exc: Exception, *, phase: str, plugin_root: Path, module) -> NoReturn:
    """Send the structured `fatal_error` report for `exc`, then end the process.

    The report replaces CPython's own stderr traceback: the host leads with the
    plugin's exception instead of a generic "exited before responding".
    """
    _emit({
        "type": "fatal_error",
        **_v3_errors.fatal_error_fields(
            exc, phase=phase, plugin_root=plugin_root, module=module
        ),
    })
    raise SystemExit(1) from None


def main(argv: list[str] | None = None) -> None:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args:
        raise SystemExit("usage: python -m plexi_sdk._v3_runtime <app.py> [args...]")
    plugin_path = Path(args[0]).resolve()
    launch_args = args[1:]
    _v3_state._host_log = _host_log
    try:
        runtime = PluginRuntime(plugin_path, launch_args)
    except Exception as exc:
        _exit_with_fatal_error(
            exc, phase="import", plugin_root=plugin_path.parent, module=None
        )
    runtime.run()


if __name__ == "__main__":
    main()
