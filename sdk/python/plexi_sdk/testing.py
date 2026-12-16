"""Headless snapshot testing for Plexi widgets.

Spawns the plexi binary with `--render`, feeds it DrawCommand JSON,
reads back PNG bytes. Provides pixel-level assertions and snapshot file helpers.
"""

import ast
import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time
import zlib
from pathlib import Path
from typing import Union

from plexi_sdk._protocol import PROTOCOL_VERSION

DEFAULT_BG = "#1e1e2e"

# ---------------------------------------------------------------------------
# Binary location
# ---------------------------------------------------------------------------

def _find_renderer() -> str:
    """Locate the plexi binary to invoke with `--render`.

    Checks in order:
      1. PLEXI_RENDER_BIN env var (path to a plexi binary)
      2. <repo_root>/target/release/plexi
      3. <repo_root>/target/debug/plexi

    Raises RuntimeError with build instructions if not found.
    """
    env_override = os.environ.get("PLEXI_RENDER_BIN")
    if env_override:
        if os.path.isfile(env_override) and os.access(env_override, os.X_OK):
            return env_override
        raise RuntimeError(
            f"PLEXI_RENDER_BIN is set to {env_override!r} but the file is not "
            "executable or does not exist."
        )

    # Resolve repo root relative to this file: sdk/python/plexi_sdk/testing.py
    # → walk up three parents to reach the repo root.
    repo_root = Path(__file__).resolve().parent.parent.parent.parent
    release = repo_root / "target" / "release" / "plexi"
    debug = repo_root / "target" / "debug" / "plexi"

    for candidate in (release, debug):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    raise RuntimeError(
        "plexi binary not found. Build it with:\n"
        "  cargo build --release\n"
        f"Expected at: {release}"
    )


def _is_v3_module_plugin(plugin_path: "str | Path") -> bool:
    try:
        source = Path(plugin_path).read_text()
        tree = ast.parse(source)
    except (OSError, SyntaxError):
        return False
    module_functions = {
        node.name for node in tree.body if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
    }
    return {"init", "update", "view"}.issubset(module_functions)


# ---------------------------------------------------------------------------
# Core render call
# ---------------------------------------------------------------------------

def render_draw_commands(
    commands: list[dict],
    width: int,
    height: int,
    background: str = DEFAULT_BG,
) -> bytes:
    """Feed draw commands to the headless renderer, return PNG bytes.

    Args:
        commands: list of PGAP draw command dicts (rect, text, line, …).
        width:    viewport width in pixels.
        height:   viewport height in pixels.
        background: CSS hex colour string for the background fill.

    Returns:
        Raw PNG bytes.

    Raises:
        RuntimeError if the binary is not found or exits nonzero.
    """
    renderer = _find_renderer()
    payload = json.dumps({
        "viewport": {"width": width, "height": height, "background": background},
        "draw_commands": commands,
    })
    try:
        result = subprocess.run(
            [renderer, "--render"],
            input=payload.encode(),
            capture_output=True,
            check=False,
        )
    except OSError as e:
        raise RuntimeError(f"Failed to spawn plexi --render ({renderer}): {e}") from e

    if result.returncode != 0:
        stderr = result.stderr.decode(errors="replace").strip()
        raise RuntimeError(
            f"plexi --render exited {result.returncode}: {stderr}"
        )

    return result.stdout


# ---------------------------------------------------------------------------
# PNG decoder (stdlib only — no PIL/Pillow)
# ---------------------------------------------------------------------------

def decode_png(png_bytes: bytes) -> tuple[int, int, bytes]:
    """Decode an RGBA 8-bit PNG to (width, height, raw_rgba_bytes).

    Pure stdlib implementation using zlib + struct. Only handles RGBA 8-bit
    PNGs — which is exactly what tiny-skia produces.

    Raises:
        ValueError on an unrecognised PNG or unsupported colour type/bit depth.
    """
    if not png_bytes[:8] == b"\x89PNG\r\n\x1a\n":
        raise ValueError("Not a PNG file (bad signature)")

    # Parse chunks.
    pos = 8
    width = height = 0
    raw_idat = b""

    while pos < len(png_bytes):
        length = struct.unpack_from(">I", png_bytes, pos)[0]
        chunk_type = png_bytes[pos + 4: pos + 8]
        data = png_bytes[pos + 8: pos + 8 + length]
        pos += 12 + length  # length + type(4) + data + crc(4)

        if chunk_type == b"IHDR":
            width, height = struct.unpack_from(">II", data)
            bit_depth = data[8]
            colour_type = data[9]
            if bit_depth != 8 or colour_type != 6:
                raise ValueError(
                    f"Unsupported PNG colour type={colour_type} bit_depth={bit_depth}. "
                    "Only RGBA 8-bit (colour_type=6) is supported."
                )
        elif chunk_type == b"IDAT":
            raw_idat += data
        elif chunk_type == b"IEND":
            break

    # Decompress all IDAT chunks together.
    decompressed = zlib.decompress(raw_idat)

    # Reconstruct pixel data by reversing the PNG filter on each scanline.
    bytes_per_pixel = 4  # RGBA
    stride = width * bytes_per_pixel
    raw_rgba = bytearray(stride * height)

    for row in range(height):
        filter_byte = decompressed[row * (stride + 1)]
        line_start = row * (stride + 1) + 1
        line = decompressed[line_start: line_start + stride]

        if filter_byte == 0:  # None
            raw_rgba[row * stride: (row + 1) * stride] = line
        elif filter_byte == 1:  # Sub
            out = bytearray(line)
            for i in range(bytes_per_pixel, stride):
                out[i] = (out[i] + out[i - bytes_per_pixel]) & 0xFF
            raw_rgba[row * stride: (row + 1) * stride] = out
        elif filter_byte == 2:  # Up
            out = bytearray(line)
            if row > 0:
                prev: bytes | bytearray = raw_rgba[(row - 1) * stride: row * stride]
                for i in range(stride):
                    out[i] = (out[i] + prev[i]) & 0xFF
            raw_rgba[row * stride: (row + 1) * stride] = out
        elif filter_byte == 3:  # Average
            out = bytearray(line)
            prev = raw_rgba[(row - 1) * stride: row * stride] if row > 0 else bytes(stride)
            for i in range(stride):
                a = out[i - bytes_per_pixel] if i >= bytes_per_pixel else 0
                b = prev[i]
                out[i] = (out[i] + (a + b) // 2) & 0xFF
            raw_rgba[row * stride: (row + 1) * stride] = out
        elif filter_byte == 4:  # Paeth
            out = bytearray(line)
            prev = raw_rgba[(row - 1) * stride: row * stride] if row > 0 else bytes(stride)
            for i in range(stride):
                a = out[i - bytes_per_pixel] if i >= bytes_per_pixel else 0
                b = prev[i]
                c = prev[i - bytes_per_pixel] if i >= bytes_per_pixel else 0
                p = a + b - c
                pa = abs(p - a)
                pb = abs(p - b)
                pc = abs(p - c)
                pr = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                out[i] = (out[i] + pr) & 0xFF
            raw_rgba[row * stride: (row + 1) * stride] = out
        else:
            raise ValueError(f"Unknown PNG filter byte {filter_byte} at row {row}")

    return width, height, bytes(raw_rgba)


# ---------------------------------------------------------------------------
# Pixel helpers
# ---------------------------------------------------------------------------

def pixel_at(png_bytes: bytes, x: int, y: int) -> tuple[int, int, int, int]:
    """Return (r, g, b, a) of the pixel at (x, y)."""
    width, height, raw = decode_png(png_bytes)
    if x < 0 or x >= width or y < 0 or y >= height:
        raise ValueError(f"Pixel ({x}, {y}) out of bounds for {width}×{height} image")
    idx = (y * width + x) * 4
    return raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]


def hex_to_rgba(hex_color: str) -> tuple[int, int, int, int]:
    """Convert a CSS hex color string to (r, g, b, a).

    Supports #RGB, #RRGGBB, and #RRGGBBAA.
    Alpha defaults to 255 when not specified.
    """
    s = hex_color.lstrip("#")
    if len(s) == 3:
        r = int(s[0] * 2, 16)
        g = int(s[1] * 2, 16)
        b = int(s[2] * 2, 16)
        return r, g, b, 255
    elif len(s) == 6:
        r = int(s[0:2], 16)
        g = int(s[2:4], 16)
        b = int(s[4:6], 16)
        return r, g, b, 255
    elif len(s) == 8:
        r = int(s[0:2], 16)
        g = int(s[2:4], 16)
        b = int(s[4:6], 16)
        a = int(s[6:8], 16)
        return r, g, b, a
    else:
        raise ValueError(f"Unrecognised hex color: {hex_color!r}")


def assert_pixel(
    png_bytes: bytes,
    x: int,
    y: int,
    expected: Union[str, tuple[int, int, int, int]],
    tolerance: int = 4,
) -> None:
    """Assert the pixel at (x, y) matches the expected color within per-channel tolerance.

    Args:
        png_bytes: raw PNG bytes from render_draw_commands.
        x, y:     pixel coordinates.
        expected: CSS hex string (e.g. "#ff0000") or (r, g, b, a) tuple.
        tolerance: per-channel absolute tolerance (default 4).

    Raises:
        AssertionError with a diagnostic message on mismatch.
    """
    if isinstance(expected, str):
        exp = hex_to_rgba(expected)
    else:
        exp = expected

    got = pixel_at(png_bytes, x, y)
    channels = ("r", "g", "b", "a")
    mismatches = []
    for ch, g, e in zip(channels, got, exp):
        if abs(g - e) > tolerance:
            mismatches.append(f"  {ch}: got {g}, expected {e} (diff {abs(g - e)} > tolerance {tolerance})")

    if mismatches:
        exp_hex = "#{:02x}{:02x}{:02x}{:02x}".format(*exp)
        got_hex = "#{:02x}{:02x}{:02x}{:02x}".format(*got)
        raise AssertionError(
            f"Pixel ({x}, {y}) mismatch:\n"
            f"  expected {exp_hex}, got {got_hex}\n"
            + "\n".join(mismatches)
        )


# ---------------------------------------------------------------------------
# Snapshot file helper
# ---------------------------------------------------------------------------

def save_snapshot(png_bytes: bytes, path: Union[str, Path]) -> None:
    """Write PNG bytes to path. Creates parent directories as needed."""
    p = Path(path)
    try:
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(png_bytes)
    except OSError as e:
        raise RuntimeError(f"Failed to save snapshot to {p}: {e}") from e


# ---------------------------------------------------------------------------
# PluginHarness — headless Python app subprocess runner (issue #865)
# ---------------------------------------------------------------------------


#: Either report fails a harness run. A live pane outlives a ``plugin_error``;
#: a test must not pass over one.
_ERROR_EVENTS = ("fatal_error", "plugin_error")


class PluginHarness:
    """Headless runner for Plexi Python apps.

    Spawns the app script as a subprocess, communicates over stdin/stdout
    using the PGAP v3 protocol. No display or running Plexi host required.

    Usage::

        with PluginHarness("my_app.py", width=400, height=300) as h:
            cmds = h.run(1)                  # step one render frame
            h.key("enter")                   # inject a key event
            cmds = h.run(1)                  # render again to see effects
            h.assert_pixel(10, 10, "#1e1e2e")  # pixel assertion (needs plexi binary)
    """

    def __init__(self, plugin_path: "str | Path", width: int = 800, height: int = 600,
                 timeout: float = 5.0, host_log_path: "str | Path | None" = None,
                 args: "list[str] | None" = None,
                 agent_tree: "list[dict] | None" = None) -> None:
        self._width = width
        self._height = height
        self._timeout = timeout
        # Simulates the host side of the `read_host_log` effect (stint 0444):
        # when the app requests the channel log, the harness tails this file the
        # same way the live host tails `~/.plexi-<channel>/plexi.log`. Leave it
        # None to exercise the unreachable-log path (host replies with an error).
        self._host_log_path = Path(host_log_path) if host_log_path is not None else None
        # Simulates the host side of `read_agent_tree` / `focus_agent_pane`
        # (`agents.follow`): `agent_tree` is the caller's context's rows, None
        # for a refused grant. A watch is answered once per distinct tree.
        self._agent_tree = agent_tree
        self._agent_watch = False
        self._agent_tree_sent: "list[dict] | None" = None
        #: Pane ids the app asked to focus that were live rows of its tree.
        self.focused_agent_panes: "list[int]" = []
        self._draw_commands: "list[dict]" = []
        self._frame_id = 0
        self._stdout_q: "queue.Queue[str | None]" = queue.Queue()
        self._events_seen: "list[dict]" = []
        # Host-owned keyed-list state the live host keeps per list key:
        # the selected item key and fold overrides by ("item"|"group", key).
        self._list_selected: "dict[str, str | None]" = {}
        self._list_folds: "dict[str, dict[tuple[str, str], bool]]" = {}
        # Apps emit `tree_delta` after the first frame (stint 0438); reconstruct
        # the full `component_tree` the same way the live host does so callers
        # always see a full tree regardless of the wire framing.
        from plexi_sdk._v3_delta import TreeReconstructor
        self._reconstructor = TreeReconstructor()

        import os
        import subprocess as _subprocess
        env = dict(os.environ)
        env["PYTHONPATH"] = os.pathsep.join(sys.path)

        command = [sys.executable, str(plugin_path)]
        if _is_v3_module_plugin(plugin_path):
            command = [
                sys.executable,
                "-m",
                "plexi_sdk._v3_process",
                str(plugin_path),
            ]

        self._proc = _subprocess.Popen(
            command,
            stdin=_subprocess.PIPE,
            stdout=_subprocess.PIPE,
            stderr=_subprocess.PIPE,
            text=True,
            env=env,
        )

        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._reader.start()

        # Handshake
        self._send({"type": "init", "protocol": PROTOCOL_VERSION, "plugin_id": "test-harness",
                    "workspace_root": "/tmp", "capabilities": [], "feature_flags": [],
                    "size": [float(self._width), float(self._height)],
                    "args": list(args or [])})
        ev = self._wait_for(lambda e: e.get("type") == "ready")
        if ev is None:
            stderr = self._proc.stderr.read() if self._proc.stderr else ""
            fatal = next((e for e in reversed(self._events_seen) if e.get("type") in _ERROR_EVENTS), None)
            fatal_msg = ""
            if fatal is not None:
                fatal_msg = (
                    f" fatal_error={fatal.get('message', '')!r} "
                    f"traceback={fatal.get('traceback', '')[:500]!r}"
                )
            raise RuntimeError(
                f"PluginHarness: app did not send 'ready' within {timeout}s. "
                f"stderr: {stderr[:500]!r}{fatal_msg}"
            )

    def _read_stdout(self) -> None:
        assert self._proc.stdout is not None
        for line in self._proc.stdout:
            line = line.strip()
            if line:
                self._stdout_q.put(line)
        self._stdout_q.put(None)  # EOF sentinel

    def _next_event(self, timeout: float) -> "dict | None":
        try:
            line = self._stdout_q.get(timeout=timeout)
        except queue.Empty:
            return None
        if line is None:
            return None
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            return None
        return self._reconstructor.ingest(event)

    def _fatal_event(self) -> "dict | None":
        while True:
            try:
                line = self._stdout_q.get_nowait()
            except queue.Empty:
                break
            if line is None:
                break
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            self._events_seen.append(ev)
            if ev.get("type") in _ERROR_EVENTS:
                return ev
        return next((e for e in reversed(self._events_seen) if e.get("type") in _ERROR_EVENTS), None)

    def _raise_fatal(self, ev: dict) -> None:
        raise RuntimeError(
            f"PluginHarness: {ev['type']}: {ev.get('message', '')}\n"
            f"{ev.get('traceback', '')}"
        )

    def _wait_for(self, predicate, timeout=None) -> "dict | None":
        deadline = time.monotonic() + (timeout if timeout is not None else self._timeout)
        while time.monotonic() < deadline:
            remaining = deadline - time.monotonic()
            ev = self._next_event(timeout=max(0.05, remaining))
            if ev is not None:
                self._events_seen.append(ev)
                self._answer_host_effects(ev)
                if ev.get("type") in _ERROR_EVENTS:
                    return ev if predicate(ev) else None
                if predicate(ev):
                    return ev
        return None

    def _answer_host_effects(self, ev: dict) -> None:
        """Reply to host-mediated effect requests the way the live host would.

        Handles `read_host_log` (stint 0444): tails ``host_log_path`` — matching
        the live host's tail of `~/.plexi-<channel>/plexi.log` — and replies with
        a ``host_log_result``. With no configured path or an unreadable file it
        replies with an error result so the unreachable-log UI path is testable.
        """
        kind = ev.get("type")
        if kind == "read_agent_tree":
            self._agent_watch = bool(ev.get("watch"))
            self._agent_tree_sent = None
            self._send_agent_tree()
            return
        if kind == "focus_agent_pane":
            rows = self._agent_tree or []
            if any(r.get("pane_id") == ev.get("pane_id") and r.get("live") for r in rows):
                self.focused_agent_panes.append(ev["pane_id"])
            return
        if kind != "read_host_log":
            return
        max_bytes = int(ev.get("max_bytes") or 256 * 1024)
        path = self._host_log_path
        if path is None:
            self._send({"type": "host_log_result",
                        "error": "no host log configured", "path": ""})
            return
        try:
            with open(path, "rb") as handle:
                handle.seek(0, os.SEEK_END)
                size = handle.tell()
                if size > max_bytes:
                    handle.seek(-max_bytes, os.SEEK_END)
                    handle.readline()  # drop the partial leading line
                else:
                    handle.seek(0)
                data = handle.read()
            self._send({"type": "host_log_result",
                        "content": data.decode("utf-8", errors="replace"),
                        "path": str(path)})
        except OSError as e:
            self._send({"type": "host_log_result",
                        "error": f"open {path}: {e}", "path": str(path)})

    def _send_agent_tree(self) -> None:
        if self._agent_tree is None:
            self._agent_watch = False
            self._send({"type": "agent_tree_result",
                        "error": "agents.follow was not allowed", "refused": "agents.follow"})
            return
        if self._agent_tree == self._agent_tree_sent:
            return
        self._agent_tree_sent = [dict(r) for r in self._agent_tree]
        self._send({"type": "agent_tree_result", "context_id": 1, "rows": self._agent_tree_sent})

    def set_agent_tree(self, rows: "list[dict]") -> None:
        """Change the simulated tree; a watching app gets it if it differs."""
        self._agent_tree = rows
        if self._agent_watch:
            self._send_agent_tree()

    def revoke_agent_tree(self) -> None:
        """Withdraw `agents.follow`: a watch ends with an error, later reads are refused."""
        watching, self._agent_tree, self._agent_watch = self._agent_watch, None, False
        if watching:
            self._send({"type": "agent_tree_result",
                        "error": "agents.follow was withdrawn", "refused": "agents.follow"})

    def _send(self, event: dict) -> None:
        assert self._proc.stdin is not None
        try:
            self._proc.stdin.write(json.dumps(event) + "\n")
            self._proc.stdin.flush()
        except (BrokenPipeError, OSError):
            fatal = self._fatal_event()
            if fatal is not None:
                self._raise_fatal(fatal)
            raise

    def run(self, n_frames: int = 1) -> "list[dict]":
        """Step N render frames. Returns draw commands from the last frame."""
        cmds: "list[dict]" = []
        for _ in range(n_frames):
            self._frame_id += 1
            self._send({
                "type": "render",
                "frame_id": self._frame_id,
                "rect": {"x": 0.0, "y": 0.0, "w": float(self._width), "h": float(self._height)},
            })
            cmds = []
            deadline = time.monotonic() + self._timeout
            saw_frame_done = False
            while time.monotonic() < deadline:
                remaining = deadline - time.monotonic()
                ev = self._next_event(timeout=max(0.05, remaining))
                if ev is None:
                    if self._proc.poll() is not None:
                        fatal = self._fatal_event()
                        if fatal is not None:
                            self._raise_fatal(fatal)
                        stderr = self._proc.stderr.read() if self._proc.stderr else ""
                        raise RuntimeError(
                            f"PluginHarness: app exited before frame_done. "
                            f"returncode={self._proc.returncode} stderr={stderr[:500]!r}"
                        )
                    continue
                self._events_seen.append(ev)
                self._answer_host_effects(ev)
                if ev.get("type") in _ERROR_EVENTS:
                    self._raise_fatal(ev)
                if ev.get("type") == "frame_done":
                    saw_frame_done = True
                    break
                cmds.append(ev)
            if not saw_frame_done:
                fatal = self._fatal_event()
                if fatal is not None:
                    self._raise_fatal(fatal)
                stderr = self._proc.stderr.read() if self._proc.stderr and self._proc.poll() is not None else ""
                raise RuntimeError(
                    f"PluginHarness: app did not emit frame_done within {self._timeout}s. "
                    f"stderr={stderr[:500]!r}"
                )
        self._draw_commands = cmds
        return cmds

    def key(self, key: str, modifiers: "dict | None" = None) -> None:
        """Inject a synthetic key event."""
        self._send({"type": "key", "key": key, "modifiers": modifiers or {}})

    def text_change(self, handler_id: str, value: str) -> None:
        """Deliver an edit as ``UiValueChange`` to the TextInput's ``on_change`` handler."""
        self._send({"type": "text_submitted", "id": handler_id, "value": value})

    def text_submit(self, handler_id: str) -> None:
        """Deliver Enter as a payload-free ``UiAction`` to the TextInput's ``on_submit`` handler."""
        self.ui_action(handler_id)

    def ui_action(self, handler_id: str) -> None:
        """Inject a synthetic UI action — a button/tab/node click by handler id."""
        self._send({"type": "ui_action", "handler_id": handler_id})

    def select_list_item(self, list_key: str, item_key: str) -> None:
        """Select the visible row ``item_key`` of the keyed ``SelectList`` ``list_key``,
        as a click on the row does, against the last rendered frame.

        Delivers ``UiValueChange(on_selection_change, item_key)`` when the
        selection moves, exactly as the host does; reselecting the selected row
        delivers nothing. Call :meth:`run` afterwards to see the new view.
        """
        list_node, outline = self._keyed_list(list_key)
        if item_key not in outline:
            raise KeyError(f"SelectList {list_key!r} has no item {item_key!r}")
        if self._hidden(list_key, outline, item_key):
            raise ValueError(f"SelectList {list_key!r} item {item_key!r} is inside a fold")
        self._move_selection(list_key, list_node, item_key)

    def fold_list_row(self, list_key: str, key: str, folded: bool = True) -> None:
        """Fold (or with ``folded=False`` unfold) the parent row or group ``key``
        of the keyed ``SelectList`` ``list_key``, as a click on its fold mark or
        group header does, against the last rendered frame.

        When the fold hides the selected row, the selection moves to its nearest
        visible ancestor, or to nothing under a folded group, and the plugin gets
        exactly one ``UiValueChange(on_selection_change, key_or_empty)``, as from
        the host. Call :meth:`run` afterwards to see the new view.
        """
        list_node, outline = self._keyed_list(list_key)
        groups = {group["key"] for group in list_node.get("groups") or []}
        if key in groups:
            target = ("group", key)
        elif any(item["parent"] == key for item in outline.values()):
            target = ("item", key)
        else:
            raise KeyError(f"SelectList {list_key!r} has no parent row or group {key!r}")
        self._list_folds[list_key][target] = folded
        selected = self._selected_key(list_key, list_node)
        if selected not in outline or not self._hidden(list_key, outline, selected):
            return
        lifted: "str | None" = selected
        while lifted is not None and self._hidden(list_key, outline, lifted):
            lifted = outline[lifted]["parent"]
        self._move_selection(list_key, list_node, lifted)

    # shortcut: keyed-list state follows only these calls, not refreshes; a
    # removed selected row is not moved to its neighbour as the host does it.
    def _keyed_list(self, list_key: str) -> "tuple[dict, dict[str, dict]]":
        tree = self._reconstructor._last_tree
        node = next((n for n in (tree or {}).get("nodes", [])
                     if n.get("key") == list_key and n["data"].get("type") == "select_list"), None)
        if node is None:
            raise KeyError(f"no keyed SelectList {list_key!r} in the last frame; call run() first")
        data = node["data"]
        outline = {item["key"]: item for item in data.get("items", [])}
        folds = self._list_folds.setdefault(list_key, {})
        # The host takes each key's declared fold at first appearance only.
        for item in outline.values():
            folds.setdefault(("item", item["key"]), bool(item.get("folded")))
        for group in data.get("groups") or []:
            folds.setdefault(("group", group["key"]), bool(group.get("folded")))
        return data, outline

    def _hidden(self, list_key: str, outline: "dict[str, dict]", item_key: str) -> bool:
        folds = self._list_folds[list_key]
        item = outline[item_key]
        if item.get("group") is not None and folds.get(("group", item["group"])):
            return True
        parent = item.get("parent")
        while parent is not None:
            if folds.get(("item", parent)):
                return True
            parent = outline[parent].get("parent")
        return False

    def _selected_key(self, list_key: str, list_node: dict) -> "str | None":
        if list_key in self._list_selected:
            return self._list_selected[list_key]
        return list_node.get("initial_selection")

    def _move_selection(self, list_key: str, list_node: dict, new_key: "str | None") -> None:
        old_key = self._selected_key(list_key, list_node)
        self._list_selected[list_key] = new_key
        handler = list_node.get("on_selection_change")
        if handler and old_key != new_key:
            self.text_change(handler, new_key or "")

    def ai_queries(self) -> "list[dict]":
        """Every ``ai_query`` the plugin has sent so far, as wire dicts
        (``request_id``, ``mode``, ``system``, ``messages``). The harness never
        answers them; reply with :meth:`ai_response`."""
        return [e for e in self._events_seen if e.get("type") == "ai_query"]

    def ai_response(self, request_id: str, content: "str | None" = None,
                    error: "str | None" = None, tokens_in: int = 0,
                    tokens_out: int = 0) -> None:
        """Inject the host's answer to an ``AiQuery``: ``content`` on success,
        ``error`` for a refusal or failure."""
        self._send({"type": "ai_response", "request_id": request_id,
                    "content": content, "error": error,
                    "tokens_in": tokens_in, "tokens_out": tokens_out})

    def set_focus(self, focused: bool) -> None:
        """Inject the host's per-pane focus event (``FocusGained`` / ``FocusLost``)."""
        self._send({"type": "focus_gained" if focused else "focus_lost"})

    def set_visible(self, visible: bool) -> None:
        """Inject the host's per-pane visibility event (``PaneShown`` / ``PaneHidden``)."""
        self._send({"type": "pane_shown" if visible else "pane_hidden"})

    def screenshot(self) -> bytes:
        """Render current draw commands to PNG. Requires the plexi binary."""
        return render_draw_commands(self._draw_commands, self._width, self._height)

    def assert_pixel(self, x: int, y: int,
                     expected: "str | tuple[int, int, int, int]",
                     tolerance: int = 4) -> None:
        """Assert pixel color at (x, y) against the last rendered frame."""
        assert_pixel(self.screenshot(), x, y, expected, tolerance)

    def save_snapshot(self, path: "str | Path") -> None:
        """Save the last rendered frame as a PNG file."""
        save_snapshot(self.screenshot(), path)

    def assert_no_overlap(
        self,
        *,
        min_area: float = 100.0,
        allowlist: "list[tuple[int, int]] | None" = None,
    ) -> None:
        """Assert no two non-background rect commands overlap significantly.

        Collects all ``rect`` draw commands whose area >= ``min_area`` pixels,
        excluding full-width background clears (w >= 95 % of pane width).
        Raises ``AssertionError`` with details on the first detected overlap.

        ``allowlist`` is a list of ``(i, j)`` index pairs referencing the
        **original draw command indices** in ``self._draw_commands`` (stable
        across ``min_area`` / width-threshold changes). Order within each pair
        does not matter — ``(3, 7)`` and ``(7, 3)`` are equivalent.

        Example::

            with PluginHarness("my_app.py", width=400, height=300) as h:
                h.run(1)
                h.assert_no_overlap()
        """
        allow: set = {tuple(sorted(p)) for p in (allowlist or [])}
        rects: list = []
        for idx, cmd in enumerate(self._draw_commands):
            if cmd.get("type") != "rect":
                continue
            x = float(cmd.get("x", 0.0))
            y = float(cmd.get("y", 0.0))
            w = float(cmd.get("w", 0.0))
            h = float(cmd.get("h", 0.0))
            if w * h < min_area:
                continue
            if w >= self._width * 0.95:
                continue
            rects.append((idx, (x, y, x + w, y + h)))

        for i, (idx_a, (ax1, ay1, ax2, ay2)) in enumerate(rects):
            for j, (idx_b, (bx1, by1, bx2, by2)) in enumerate(rects):
                if j <= i:
                    continue
                if tuple(sorted((idx_a, idx_b))) in allow:
                    continue
                ix1 = max(ax1, bx1)
                iy1 = max(ay1, by1)
                ix2 = min(ax2, bx2)
                iy2 = min(ay2, by2)
                if ix1 < ix2 and iy1 < iy2:
                    overlap_area = (ix2 - ix1) * (iy2 - iy1)
                    if overlap_area >= min_area:
                        raise AssertionError(
                            f"Overlapping draw rects detected: "
                            f"cmd[{idx_a}] ({ax1:.0f},{ay1:.0f}→{ax2:.0f},{ay2:.0f}) "
                            f"and cmd[{idx_b}] ({bx1:.0f},{by1:.0f}→{bx2:.0f},{by2:.0f}), "
                            f"overlap={overlap_area:.0f}px²"
                        )

    def close(self) -> None:
        """Shut down the app subprocess cleanly."""
        import subprocess as _subprocess
        try:
            if self._proc.stdin:
                self._proc.stdin.close()
        except OSError:
            pass
        try:
            self._proc.wait(timeout=5.0)
        except _subprocess.TimeoutExpired:
            self._proc.kill()

    def __enter__(self) -> "PluginHarness":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()
