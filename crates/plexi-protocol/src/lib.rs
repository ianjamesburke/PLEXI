//! The requests the Plexi CLI and a running Plexi host exchange: one JSON
//! object per line over a Unix socket, or a named pipe on Windows.

use serde::{Deserialize, Serialize};

/// A request to the running host: one JSON line on its socket. A request that
/// carries `response_file` is answered on the same connection; the name is a
/// reply token, and no file is written.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostRequest {
    /// Reveal and focus the running host window for a second app launch.
    ShowHost { response_file: String },
    /// Rename a context through the same commit handler as the desktop editor.
    ContextRename {
        context_id: u64,
        name: String,
        response_file: String,
    },
    /// Close a context, honoring the desktop confirmation policy.
    ContextClose {
        context_id: u64,
        response_file: String,
    },
    /// Set a context's parked state.
    ContextPark {
        context_id: u64,
        parked: bool,
        response_file: String,
    },
    /// Focus a pane and toggle its zoom.
    PaneZoom { pane_id: u64, response_file: String },
    /// Focus a pane and swap it with its directional neighbor.
    PaneSwap {
        pane_id: u64,
        direction: String,
        response_file: String,
    },
    /// Read the active workspace layout without pane content.
    WorkspaceSnapshot { response_file: String },
    /// Reload the running host configuration from disk.
    ReloadConfig { response_file: String },
    /// Step through the host's pane focus history.
    FocusHistory {
        forward: bool,
        response_file: String,
    },

    /// Write one info-level marker line into the running host's channel log
    /// (`~/.plexi-<channel>/plexi.log`). Sent by `plexi host log` — the
    /// sanctioned way for automated drivers (release gates, scene runners,
    /// CI) to leave start/finish summaries in the installed host's own log
    /// instead of only in their local output. Newlines are flattened so the
    /// marker stays one greppable line.
    /// Host writes `{"ok":true}` to `response_file` when set.
    LogMarker {
        /// Short tool identity prefixed to the line (e.g. "editor_gate").
        source: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Open a terminal pane. `layout` is one of "split_h", "split_right",
    /// "split_v", "split_below", "split_above", "split_left", "new_window" (a
    /// page to the right in the same context) or "tab". Without one, the pane
    /// splits beside `from_pane_id`, or the focused pane.
    /// The host answers `{"pane_id": n}` or `{"error": "..."}`.
    SpawnPane {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<String>,
        /// The command to run; an interactive shell when empty.
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_pane_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        ephemeral: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        no_focus: bool,
        /// When set, spawn the terminal into the context with this name,
        /// wherever it is. An unknown name is an error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_name: Option<String>,
        /// Inline pane name — applied immediately after spawn so the pane
        /// starts with a human-readable label instead of the default shell title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },

    /// Set the title displayed on a terminal pane's tab. Sent by `plexi pane set-title`
    /// over PLEXI_SOCKET.
    SetPaneTitle { pane_id: u64, name: String },

    /// Return the running executable's immutable build identity.
    GetBuildInfo { response_file: String },

    /// List all open panes. Host writes a JSON array to `response_file`. Sent by `plexi pane list`.
    ListPanes {
        response_file: String,
        /// When Some, only panes in this context are returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_id: Option<u64>,
    },

    /// List all open contexts. Host writes a JSON array to `response_file`.
    /// Sent by `plexi context list`.
    ListContexts { response_file: String },

    /// Query info for a specific pane by ID. Host writes JSON object to `response_file`.
    /// Sent by `plexi pane info`.
    GetPaneInfo { pane_id: u64, response_file: String },

    /// Query info for the previously focused pane. Host walks `pane_focus_history`
    /// from the end, finds the Nth live entry, and writes the same JSON shape as
    /// `GetPaneInfo` to `response_file`. `steps` defaults to 1 (immediate previous).
    /// Returns `{"error":"..."}` if history has fewer than N valid panes.
    /// Sent by `plexi pane info --previous [N]`.
    GetPreviousPaneInfo {
        response_file: String,
        #[serde(default = "one")]
        steps: u64,
    },

    /// Move UI focus to a pane by PaneId. Sent by `plexi pane focus`. Fire-and-forget.
    FocusPane { pane_id: u64 },

    /// Close a pane by PaneId. Sent by `plexi pane close`.
    ClosePane {
        pane_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Type text into a terminal (`plexi pane send`). `\n` in the text
    /// (a literal backslash-n) is sent as Enter.
    ///
    /// With `submit`, the host types the text, waits for the pane's output to
    /// settle, presses Enter, and holds the reply until the program answered.
    SendToPane {
        pane_id: u64,
        text: String,
        #[serde(default)]
        submit: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Press a key in a terminal (`plexi pane key`).
    KeyPane {
        pane_id: u64,
        /// Key string: single char ("h"), named key ("enter", "escape", "up", "down",
        /// "left", "right", "space", "backspace"), or chord ("ctrl+c", "ctrl+d").
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Read the last N lines from a terminal pane's PTY scrollback buffer.
    /// Sent by `plexi pane capture`. Host writes a JSON array of strings to `response_file`.
    CapturePane {
        pane_id: u64,
        /// Number of lines to capture from the end of the scrollback.
        lines: usize,
        response_file: String,
        /// When true, preserve trailing empty lines. Defaults to false (strip them).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        full_output: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_cursor: Option<u64>,
    },

    /// Whether the pane is working, idle or exited.
    PaneStatus { pane_id: u64, response_file: String },

    /// The pane's state, with the end of its output when `capture_lines` is set.
    GetPaneState {
        pane_id: u64,
        response_file: String,
        /// Include a terminal capture in the same response and admission.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_lines: Option<usize>,
    },

    /// Capture the live host window as a PNG through the real render
    /// pipeline (`egui::ViewportCommand::Screenshot` — actual rendered
    /// pixels, not a re-render). With `pane_id`, the image is cropped to
    /// that pane's current screen rect. Sent by `plexi host screenshot`.
    /// Host writes the PNG to `output_path` and
    /// `{"ok":true,"path":...,"width":...,"height":...}` (or
    /// `{"error":"..."}`) to `response_file`.
    Screenshot {
        #[serde(default)]
        pane_id: Option<u64>,
        output_path: String,
        response_file: String,
    },

    /// Inject a synthetic key into the host-level input path. Sent by
    /// `plexi host key` for validating host shortcuts without routing the
    /// chord through a focused pane's PTY or program.
    /// Host writes `{"ok":true}` or `{"error":"..."}` to `response_file`.
    HostKey {
        /// Single key, named key, or chord accepted by
        /// `key_str_to_egui_raw_input` (for example, `cmd+1`).
        key: String,
        response_file: String,
    },

    /// Create a new context. Sent by `plexi context new` over PLEXI_SOCKET.
    CreateContext {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root: Option<std::path::PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        windows: Vec<String>,
        /// Switch to the new context. Default false.
        #[serde(default)]
        focus: bool,
        /// If set, the host writes a JSON response (context_id, windows) to this path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Focus existing context by root, or create one. Sent by `plexi context open`.
    FocusContext {
        root: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },
    /// Set/update the root of a context. Sent by `plexi context set-root`.
    /// `context_id` targets the caller's context (PLEXI_CONTEXT_ID); when
    /// absent, the active context is used.
    SetContextRoot {
        root: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },
    /// Set/update the description of a context. Sent by `plexi context describe`.
    /// `context_id` targets the caller's context (PLEXI_CONTEXT_ID); when
    /// absent, the active context is used.
    SetContextDescription {
        description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },

    /// Request a clean host shutdown. Sent by `plexi host stop` over a direct
    /// `notify.sock` connection (never over `PLEXI_SOCKET` — `host stop` runs
    /// outside a pane by definition). The handler sets a close-pending flag
    /// consumed at the top of the next frame. When `response_file` is set the
    /// host answers just before the process exits with its real outcome
    /// (`status`, `workspace`, `remaining_processes`, `socket_released`;
    /// stint 1430). `host stop` falls back to `SIGTERM` if no answer comes.
    Shutdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_file: Option<String>,
    },
    /// Internal CLI handoff for a restart from a pane in this host. The host
    /// acknowledges acceptance on the reply stream and waits for the CLI to
    /// confirm the relaunch coordinator is detached before killing panes.
    ShutdownForRestart { response_file: String },
}

fn one() -> u64 {
    1
}

fn is_false(value: &bool) -> bool {
    !*value
}
