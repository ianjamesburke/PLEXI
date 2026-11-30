use super::primitives::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// Live state information supplied with Init.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Default)]
pub struct InitState {
    /// Declared state scopes in manifest order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_scopes: Vec<String>,
    /// Confirmed values by declared state scope.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub states: HashMap<String, serde_json::Value>,
    /// Opaque identities of the live state bindings by scope.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub state_bindings: HashMap<String, String>,
    /// Observed file revisions by scope. Null when the file could not be read.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub state_revisions: HashMap<String, Option<String>>,
    /// Observation generations by scope.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub state_generations: HashMap<String, u64>,
}

#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum StateChangeCode {
    /// The pane's save window is full. Retry after an admitted save resolves.
    Busy,
}

#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlexiEvent {
    /// Sent exactly once on startup. App must reply with DrawCommand::Ready.
    Init {
        /// Protocol version string, e.g. "pgap/5". App must refuse unknown versions.
        protocol: String,
        /// Stable identifier for this plugin instance, e.g. "audio-recorder".
        plugin_id: String,
        /// The workspace root this plugin was launched from.
        /// Hard invariant: all SecretGet calls are scoped to this directory.
        workspace_root: PathBuf,
        /// Capabilities granted to this plugin (declared in manifest or runtime-prompted).
        /// e.g. ["audio.record", "fs.read"]
        capabilities: Vec<String>,
        /// Additive feature flags. Unknown flags are ignored.
        /// e.g. ["media_v1", "pane_groups_v1"]
        feature_flags: Vec<String>,
        /// compact/regular threshold sent to SDK so ctx.size_class matches host behaviour.
        /// Defaults match SDK constants COMPACT_DEFAULT (280) / REGULAR_DEFAULT (480).
        #[serde(default = "default_compact_threshold")]
        compact_threshold: f32,
        #[serde(default = "default_regular_threshold")]
        regular_threshold: f32,
        /// Active host theme as a `role -> #rrggbb` map (see `Colors::to_theme_map`).
        /// Lets plugin-drawn chrome track the host theme (light/dark + user overrides).
        /// Empty map ⇒ plugin falls back to its built-in dark constants.
        #[serde(default)]
        theme: std::collections::HashMap<String, String>,
        /// Launch arguments passed via `plexi view open <id> -- <args>` or
        /// programmatic SpawnPane. Also forwarded as subprocess argv for
        /// backward compatibility. Empty when no args were provided.
        #[serde(default)]
        args: Vec<String>,
        /// Manifest command IDs mapped to their Python handler names.
        /// The SDK uses this map to resolve CommandInvoked events after Init.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        command_handlers: BTreeMap<String, String>,
        /// Pre-seeded plugin state for headless rendering (--state flag).
        /// When present, the SDK populates self.state before calling on_init.
        /// Omitted in live (non-headless) Init events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<serde_json::Value>,
        #[serde(flatten)]
        state_info: Box<InitState>,
        /// Initial pane width in logical pixels. Plugins use this to size
        /// layout before the first Resize event arrives.
        #[serde(default)]
        width: f32,
        /// Initial pane height in logical pixels.
        #[serde(default)]
        height: f32,
    },
    /// Request a new frame. App replies with DrawCommands terminated by FrameDone.
    Render {
        frame_id: u64,
        /// Current surface rect the plugin should draw into.
        rect: Rect,
        /// Actual rendered canvas width from the previous frame's component tree.
        /// Zero on the first frame (no prior render). Not SDK-exposed; plugins that
        /// need their own size track it themselves via `init(size)` + `Resize`.
        #[serde(default)]
        canvas_width: f32,
        /// Actual rendered canvas height from the previous frame's component tree.
        /// Zero on the first frame (no prior render). Not SDK-exposed; plugins that
        /// need their own size track it themselves via `init(size)` + `Resize`.
        #[serde(default)]
        canvas_height: f32,
    },
    /// Surface was resized. App should re-layout and request a new frame.
    Resize { width: f32, height: f32 },
    /// User input event.
    Key {
        key: String,
        modifiers: Modifiers,
        pressed: bool,
    },
    /// Mouse click at logical coordinates within the plugin surface.
    Click {
        x: f32,
        y: f32,
        button: MouseButton,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
    },
    /// Pointer button pressed (fires on the frame the button goes down).
    MouseDown {
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: Modifiers,
    },
    /// Pointer button released (fires on the frame the button goes up).
    MouseUp {
        x: f32,
        y: f32,
        button: MouseButton,
        modifiers: Modifiers,
    },
    /// Pointer moved over the plugin surface. Only fires when the plugin has opted in
    /// via `DrawCommand::SetMouseTracking { enabled: true }`. Pane-local
    /// coordinates; `buttons` lists which buttons are currently held.
    MouseMove {
        x: f32,
        y: f32,
        buttons: Vec<MouseButton>,
        modifiers: Modifiers,
    },
    /// User submitted a command via the command bar.
    Command { text: String },
    /// Semantic action dispatched by `plexi pane action <pane_id> <action> [args...]`.
    /// Plugins receive this in `on_event` and dispatch on `action` name.
    /// `args` is empty when no extra arguments were provided.
    Action {
        /// Action name, e.g. "refresh", "navigate-to", "add-item".
        action: String,
        /// Optional positional arguments forwarded as-is from the CLI.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },
    /// A widget callback or activation of a named view action.
    UiAction {
        handler_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_key: Option<String>,
        #[serde(default)]
        args: BTreeMap<String, serde_json::Value>,
    },
    /// A palette selection of a command declared by the target Python plugin.
    CommandInvoked {
        command_id: String,
        /// Named arguments. Current manifest commands accept only an empty object.
        args: std::collections::BTreeMap<String, serde_json::Value>,
    },
    /// Response to a runtime CapabilityRequest.
    CapabilityDecision {
        request_id: String,
        capability: String,
        granted: bool,
    },
    /// Secret broker response. value is None when denied.
    SecretValue { key: String, value: Option<String> },
    /// Native WASM plugin runtime file read result.
    FileReadResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<u8>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Native WASM plugin runtime directory listing result.
    FileListResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entries: Option<Vec<FileListEntry>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Run lifecycle update from the host.
    RunUpdate {
        run_id: String,
        /// One of: "pending" | "running" | "blocked_on_user" | "completed" | "failed"
        status: String,
        payload: serde_json::Value,
    },
    /// A message on directed pipe connection `generation` (JSON mode only;
    /// binary mode travels on the side channel).
    PipeMessage {
        pipe_id: String,
        generation: u64,
        payload: serde_json::Value,
    },
    /// Pane group CWD broadcast. **Declared, never constructed** — no host path
    /// emits this today; `sync_plugin_cwd` reassigns `workspace_root` in place
    /// instead. Do not cite it as the mechanism behind a cwd-scoping symptom.
    PathChanged { cwd: PathBuf },
    /// App is being backgrounded (host window losing focus, plugin no longer visible).
    Suspend,
    /// App is being foregrounded again.
    Resume,
    /// App is being closed. Process must exit within a short timeout.
    Shutdown,
    /// Host theme changed through Plexi configuration.
    /// App should update its color state; the next render will pick up the new colors.
    Theme {
        /// Updated role → #rrggbb map. Same roles as the Init `theme` field.
        colors: std::collections::HashMap<String, String>,
    },
    /// Confirmation that a SpawnView request succeeded.
    ViewOpened {
        /// The pane_id of the newly spawned view pane.
        pane_id: u64,
        type_id: String,
    },
    /// Confirmation that a SpawnPane request succeeded (#592).
    PaneSpawned {
        pane_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// SpawnPane could not be fulfilled (#592). `reason` is a human-readable error.
    PaneSpawnError {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Response to `HostRequest::QueryContextState` (#1518).
    ContextStateResponse {
        state: ContextState,
    },
    /// Binary pipe opened — plugin connects to `socket_path` as a unix socket client.
    PipeOpened {
        pipe_id: String,
        socket_path: String,
    },
    /// This app's `PipeOpenDirected` `request_id` was accepted: sends name
    /// connection `generation`.
    DirectedPipeOpened {
        request_id: String,
        pipe_id: String,
        generation: u64,
    },
    /// This app's `PipeOpenDirected` `request_id` was refused; nothing opened.
    DirectedPipeOpenRefused {
        request_id: String,
        pipe_id: String,
        reason: PipeOpenRefusal,
    },
    /// Another view opened directed pipe `pipe_id` to this app as
    /// connection `generation`. Sent before the connection's first message.
    DirectedPipeIncoming {
        pipe_id: String,
        generation: u64,
        peer_pane_id: u64,
    },
    /// Directed pipe connection `generation` ended. Sends naming it are
    /// dropped; a reopen is a new connection with a new generation.
    PipeClosed {
        pipe_id: String,
        generation: u64,
        reason: PipeCloseReason,
    },
    /// Binary pipe backpressure — host dropped `dropped_frames` frames from the ring.
    PipeOverrun {
        pipe_id: String,
        dropped_frames: u64,
    },
    /// Drop a JSON payload into the plugin's `on_inject` hook.
    /// Sent at startup with persisted plugin state (workspace if available, else global).
    /// Also usable from `pgap_test_harness` to seed deterministic state.
    InjectState { payload: serde_json::Value },
    /// A state snapshot or save result. A full pane save window returns `write_error` with code `busy` immediately.
    /// A saved result means the temporary file synced and the rename succeeded.
    /// Admitted save results are ordered across scopes for the originating guest.
    StateChanged {
        scope: String,
        /// Full confirmed values for the scope. Null for a busy refusal.
        payload: serde_json::Value,
        /// Reason for a conflict, write failure, or invalid backing file.
        #[serde(default)]
        error: Option<String>,
        /// Typed reason for a save refusal when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<StateChangeCode>,
        /// One of saved, conflict, write_error, external, or retarget.
        source: String,
        /// Opaque identity of the state binding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
        /// Observed revision, if readable.
        #[serde(default)]
        revision: Option<String>,
        /// Save ID echoed on terminal results. External and retarget omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        save_id: Option<u64>,
        /// Observation generation for this scope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_generation: Option<u64>,
    },
    /// DEPRECATED: superseded by the `state` field on Init.
    /// Kept for backwards compatibility with older SDK versions. The headless
    /// renderer no longer sends this event.
    RenderSeed { payload: serde_json::Value },
    /// Host broker response to a `DrawCommand::HttpRequest`. `error` is present
    /// when the request failed; `body` may still carry a partial response.
    HttpResponse {
        request_id: String,
        status: u16,
        body: String,
        #[serde(default)]
        error: Option<String>,
    },
    /// Sent when the user responds to a notification that included a notify_id.
    ///
    /// - `action_label`: what was clicked — "acknowledge" for the default,
    ///   the option label for a choice, "submit" for input, or "cancel" if
    ///   dismissed with Esc (only possible when `required = false`).
    /// - `value`: option `value` for choice kind, typed text for input kind,
    ///   absent otherwise.
    NotifyAction {
        notify_id: String,
        action_label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// Fired when a SetTimer timer expires.
    Timer { timer_id: String },
    /// Fired when a `load_image` request completes (success or failure).
    /// `status` is "ok" or "error". `message` carries the error detail on failure.
    ImageLoaded {
        handle: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Response to a `DrawCommand::MeasureText` request.
    /// `width` and `height` are in logical pixels at the requested font size.
    TextMeasured {
        request_id: String,
        width: f32,
        height: f32,
    },
    /// Response to a `ControlCommand::MeasureTextWrapped` request.
    /// `height` is the pixel height of the text when wrapped at the requested width,
    /// clamped to `max_lines` rows if specified.
    TextWrappedMeasured { request_id: String, height: f32 },
    /// Clipboard paste forwarded into the focused view pane.
    ///
    /// Emitted whenever the host observes `egui::Event::Paste(text)` while an
    /// view pane has keyboard focus. The text is the OS clipboard contents at
    /// paste time, already decoded to UTF-8 by egui. Plugins receive this both
    /// for Cmd+V chords and for OS-menu / right-click → Paste actions.
    ///
    /// Pre-#200 plugins shelled out to `pbpaste` for this; that workaround is
    /// macOS-only and races with focus changes. This event is the portable
    /// path.
    Paste { text: String },
    /// Response to a `DrawCommand::AiQuery`. Either `content` is `Some` (success)
    /// or `error` is `Some` (failure) — the two are mutually exclusive. Token
    /// counts are zero on error.
    ///
    /// `error` is set when:
    ///   - the plugin does not declare the `ai.query` capability ("capability denied")
    ///   - the host backend cannot be reached (e.g. missing API key, Ollama not running)
    ///   - the upstream backend returned an error mid-stream
    AiResponse {
        request_id: String,
        content: Option<String>,
        tokens_in: u32,
        tokens_out: u32,
        error: Option<String>,
    },
    /// Incremental token chunk from a streaming ai_query response.
    /// Sent live while the turn runs, before the final `AiResponse`.
    /// The final `AiResponse` is still sent with complete content + token counts.
    AiStreamChunk {
        request_id: String,
        /// Incremental text delta (may be empty for the final chunk before AiResponse)
        delta: String,
        /// Incremental reasoning ("thinking") delta from a reasoning model.
        /// Carried separately from `delta`; a chunk holds one or the other.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        /// True on the last chunk before AiResponse fires
        #[serde(default)]
        done: bool,
    },
    /// Host-to-plugin tool invocation (#399). The broker calls a tool exposed via
    /// `DrawCommand::ExposeTools` by sending this event to the owning pane.
    /// The plugin must reply with `DrawCommand::ToolResult { call_id, … }`.
    ToolCall {
        call_id: String,
        name: String,
        input_json: String,
        /// Broker identity of the caller (e.g. `"agent:chess-opponent"` or
        /// a plugin id). The SDK stamps `caused_by` on events emitted while
        /// this call is being serviced.
        caller_id: String,
        /// Host-stamped authorization envelope. Absent on legacy WASM guests;
        /// Python plugins receive it beside the model arguments.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization: Option<String>,
    },
    /// Response to a `DrawCommand::ListAudioDevices` request (#277).
    /// Both vectors are always present — empty when enumeration finds no
    /// devices of that direction. `error` is set only when device
    /// enumeration itself failed (host without an audio host driver, etc).
    AudioDevicesListed {
        request_id: String,
        inputs: Vec<AudioDeviceWire>,
        outputs: Vec<AudioDeviceWire>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Sent when a `DrawCommand::AudioCapture` successfully opened the device
    /// and started delivering PCM frames on `pipe_id`. The `sample_rate`,
    /// `channels`, and `buffer_size` are the actual negotiated values — the
    /// plugin must use these (not its requested values) when interpreting frames.
    AudioCaptureStarted {
        pipe_id: String,
        sample_rate: u32,
        channels: u16,
        buffer_size: u32,
        device_name: String,
    },
    /// Sent when a `DrawCommand::AudioCapture` could not be honoured —
    /// permission denied, bad device id, no devices, cpal failure.
    AudioCaptureError { pipe_id: String, error: String },
    /// Response to a `DrawCommand::ListMidiDevices` request (#320).
    /// Both vectors are always present — empty when CoreMIDI finds no
    /// endpoints of that direction. `error` is set only when MIDI subsystem
    /// itself failed to enumerate (CoreMIDI unavailable, etc).
    MidiDevicesListed {
        request_id: String,
        inputs: Vec<MidiPortWire>,
        outputs: Vec<MidiPortWire>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Sent when a `DrawCommand::OpenMidiInput` successfully opened the port
    /// and started forwarding incoming MIDI byte streams to the binary pipe
    /// at `pipe_id`. The host emitted `PipeOpened { pipe_id, socket_path }`
    /// just before this event so the plugin can connect to the socket.
    MidiInputOpened {
        pipe_id: String,
        port_id: String,
        port_name: String,
    },
    /// Sent when `DrawCommand::OpenMidiInput` could not be honoured —
    /// permission denied, port not found, CoreMIDI failure.
    MidiInputError { pipe_id: String, error: String },
    /// Sent when `DrawCommand::SendMidi` could not be honoured. Successful
    /// sends produce no event (fire-and-forget); only failures surface.
    MidiSendError { port_id: String, error: String },
    /// Sent when a `DrawCommand::OpenVideo` succeeded (#345). The host has
    /// allocated the binary pipe (look for the preceding `PipeOpened`),
    /// started the decoder, and is now pumping RGBA8 frames into the pipe.
    /// `handle_id` is the opaque handle the plugin passes to subsequent
    /// `SetVideoState` / `CloseVideo` commands.
    VideoOpenAck {
        request_id: String,
        handle_id: u64,
        width: u32,
        height: u32,
        fps: f32,
        duration_ms: u64,
    },
    /// Sent when `DrawCommand::OpenVideo` could not be honoured (#345) —
    /// capability denied, source not found, decoder error, or the
    /// production stub's `NotImplemented` (until #346 ships).
    VideoOpenError { request_id: String, error: String },
    /// Response to `DrawCommand::RequestLinkedTerminal` (#78). Carries the
    /// pane id of the freshly-opened terminal so subsequent
    /// `RunInLinkedTerminal` / `InsertPathToken` / etc. calls can reference
    /// it. `terminal_pane_id` is the same `PaneId` (`u64`) the host uses
    /// internally — pass it back verbatim.
    ///
    /// Plugins without `terminal.bindings` never receive this event; the
    /// request is dropped at the routing layer with a capability-denied
    /// log line.
    LinkedTerminalReady {
        request_id: String,
        terminal_pane_id: u64,
    },
    /// Response to `DrawCommand::RequestCommandPreview` (#78). Returns the
    /// command verbatim plus the linked terminal's current cwd so the plugin
    /// can render a confirmation modal that says "this would run in
    /// /tmp/foo". `would_run_in_cwd` is the host's best-effort snapshot of
    /// the terminal child's cwd at request time — never an expansion of
    /// shell history or alias.
    CommandPreview {
        request_id: String,
        command: String,
        would_run_in_cwd: String,
    },
    /// Emitted by host to plugin when Escape is pressed and the plugin's nav stack
    /// depth is > 0. The plugin handles this by popping its own internal view
    /// and emitting `DrawCommand::PopNav` to decrement the host counter.
    NavBack { view_id: String },

    /// Response to `DrawCommand::OpenFilePicker`. At least one file was selected.
    /// `paths` contains the absolute, canonicalized paths chosen by the user.
    /// Each path is already registered as a scoped fs grant for this pane, so
    /// the plugin can pass it verbatim to `file_read` / `file_write`.
    FilePicked {
        request_id: String,
        paths: Vec<String>,
    },

    /// Response to `DrawCommand::OpenFilePicker` when the user cancelled the
    /// dialog without selecting a file, or the plugin lacks `fs.pick` capability.
    FilePickCancelled { request_id: String },

    /// Chunk of stdout/stderr bytes from an active `DrawCommand::StreamProcess`
    /// child. `bytes` is a raw byte array (values 0–255); decode with
    /// `bytes(event['bytes'])` in Python. Delivered at up to ~30 Hz.
    StreamChunk {
        correlation_id: String,
        channel: StreamChannel,
        bytes: Vec<u8>,
    },
    /// Terminal event for a `DrawCommand::StreamProcess` child. Sent when the
    /// child exits, on `CancelProcess`, or on capability denial. The SDK
    /// iterator unblocks after this event.
    StreamEnd {
        correlation_id: String,
        exit_code: i32,
    },

    /// Emitted by the host when the scroll offset for a `BeginScroll` region
    /// changes (mouse wheel, drag). The plugin should re-render using `offset_y`
    /// as the vertical translation applied to all content within that region.
    ///
    /// `id` matches the `id` from the `DrawCommand::BeginScroll` that declared
    /// the region. `offset_y` is always >= 0 and clamped to
    /// `max(0, content_height - viewport_height)`.
    ScrollOffset { id: String, offset_y: f32 },

    /// Emitted when the mouse wheel moves over a view pane that has no
    /// host-managed scroll region or list_view under the cursor.
    /// `delta_y` is the raw `smooth_scroll_delta.y` value from egui (positive =
    /// scroll up). SDK `Scrollable` components call `handle_scroll(delta_y)` from
    /// the plugin's `on_scroll_delta` handler.
    Scroll { delta_y: f32 },

    /// Emitted when j/k/up/down changes the list selection.
    /// `id` matches the `list_view` id field; `index` is the new selected index.
    ListSelect { id: String, index: usize },

    /// Emitted when Enter is pressed on the selected item.
    /// `id` matches the `list_view` id field; `index` is the activated item index.
    ListActivate { id: String, index: usize },

    /// Fired when a user interacts with a node that has `Interactive` wrapping or
    /// when a Button/Input node is activated.
    ComponentEvent {
        /// Matches the `node_id` on the Interactive/Button/Input node.
        node_id: String,
        /// One of: "click", "hover_enter", "hover_exit", "submit", "change"
        event_type: String,
        /// Optional payload (e.g. current text value for "change" events on Input)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json::Value>,
    },

    // ── Undo rollback (src/host/plugin_timeline.rs, Phase B) ─────────────
    /// Host asks the plugin whether `resource_id` is still at
    /// `expected_revision` before rolling back a checkpoint. The plugin must
    /// answer with `HostRequest::RollbackVerifyResult` carrying its current
    /// revision; rollback only proceeds on an exact match.
    RollbackVerify {
        checkpoint_id: String,
        resource_id: String,
        expected_revision: String,
    },

    /// Host instructs the plugin to roll `resource_id` back using the
    /// `rollback_token` the plugin supplied when it emitted the reversible
    /// event. Sent only after a successful `RollbackVerify` round-trip.
    RollbackApply {
        checkpoint_id: String,
        resource_id: String,
        rollback_token: String,
    },

    /// Response to `HostRequest::SubscribePluginEvents`. Exactly one of
    /// `subscription_id` / `error` is set.
    PluginEventsSubscribed {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subscription_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Response to `HostRequest::DeclareEventStreams`.
    DeclareEventStreamsResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        streams: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Response to `HostRequest::EmitEvent`.
    EmitEventResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Response to `HostRequest::UnsubscribePluginEvents`.
    PluginEventsUnsubscribed {
        request_id: String,
        removed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// One subscribed plugin event, delivered to the subscriber pane. Content
    /// beyond the event identity is shaped by the subscription's
    /// `payload_mode`; `trigger_mode` tells the subscriber (Phase C: the
    /// agent runtime) how it is allowed to react.
    PluginEvent {
        subscription_id: String,
        /// Publisher plugin id.
        plugin_id: String,
        /// Stream name, e.g. `"move.played"`.
        event: String,
        /// Host-assigned timeline id of the underlying event.
        event_id: u64,
        resource_id: String,
        trigger_mode: crate::commands::TriggerMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_ref: Option<String>,
        /// RFC 3339.
        created_at: String,
    },

    /// Response to `HostRequest::ListUndoCheckpoints`: undo checkpoints,
    /// newest first, serialized with the spec's checkpoint metadata fields
    /// plus `status` (`active | verifying | rolled_back | conflict`).
    UndoCheckpoints {
        request_id: String,
        checkpoints: Vec<serde_json::Value>,
    },
}

/// Why a directed pipe connection ended, as told to an end that lives on.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PipeCloseReason {
    /// The other end's view closed.
    PeerClosed,
    /// The other end's app reloaded; its new instance holds none of the old one's pipes.
    PeerReloaded,
    /// An end of the connection moved to another context; both ends are told.
    Moved,
}

impl PipeCloseReason {
    /// Every reason, so room held for a close fits whichever one it carries.
    pub const ALL: [Self; 3] = [Self::PeerClosed, Self::PeerReloaded, Self::Moved];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PeerClosed => "peer_closed",
            Self::PeerReloaded => "peer_reloaded",
            Self::Moved => "moved",
        }
    }
}

/// Why the host refused a `PipeOpenDirected`.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PipeOpenRefusal {
    /// The app lacks the `pipe.open` capability.
    Denied,
    /// No pane has the target id.
    NoTarget,
    /// The target pane is not a plugin view.
    NotAPlugin,
    /// The target is in another context.
    OutOfReach,
    /// The id is already open between other views in this context.
    InUse,
    /// An end already uses the id for a pipe of another kind.
    NameConflict,
    /// The opener sits in no pane the host can place in a context.
    OpenerUnplaced,
    /// The target could not be told of the connection.
    TargetUnavailable,
    /// The opener has no room now for another connection's close: it holds
    /// too many connections, or its input is full.
    OpenerFull,
    /// The id is longer than [`MAX_PIPE_ID_BYTES`].
    NameTooLong,
}

/// Longest directed pipe id, in UTF-8 bytes, mirrored (and enforced first)
/// in the Python SDK's `effects.MAX_PIPE_ID_BYTES`. The host holds room in a
/// Python opener's stdin for an open's answer, which names the pipe, so an
/// SDK request is never recorded for a name the host would refuse.
pub const MAX_PIPE_ID_BYTES: usize = 256;

impl PipeOpenRefusal {
    /// Every reason, so room held for an answer fits whichever one it carries.
    pub const ALL: [Self; 10] = [
        Self::Denied,
        Self::NoTarget,
        Self::NotAPlugin,
        Self::OutOfReach,
        Self::InUse,
        Self::NameConflict,
        Self::OpenerUnplaced,
        Self::TargetUnavailable,
        Self::OpenerFull,
        Self::NameTooLong,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::NoTarget => "no_target",
            Self::NotAPlugin => "not_a_plugin",
            Self::OutOfReach => "out_of_reach",
            Self::InUse => "in_use",
            Self::NameConflict => "name_conflict",
            Self::OpenerUnplaced => "opener_unplaced",
            Self::TargetUnavailable => "target_unavailable",
            Self::OpenerFull => "opener_full",
            Self::NameTooLong => "name_too_long",
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct FileListEntry {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_event_serializes_pane_dimensions() {
        let event = PlexiEvent::Init {
            protocol: "pgap/5".to_string(),
            plugin_id: "test".to_string(),
            workspace_root: std::path::PathBuf::from("/tmp"),
            capabilities: vec![],
            feature_flags: vec![],
            compact_threshold: 280.0,
            regular_threshold: 480.0,
            theme: std::collections::HashMap::new(),
            args: vec![],
            command_handlers: BTreeMap::new(),
            state: None,
            width: 800.0,
            height: 450.0,
            state_info: Default::default(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["width"], 800.0);
        assert_eq!(v["height"], 450.0);
    }

    #[test]
    fn init_event_round_trips_optional_command_handlers() {
        let mut wire = serde_json::json!({
            "type": "init",
            "protocol": "pgap/5",
            "plugin_id": "spell",
            "workspace_root": "/tmp",
            "capabilities": [],
            "feature_flags": [],
        });
        let old_init: PlexiEvent = serde_json::from_value(wire.clone()).unwrap();
        assert!(serde_json::to_value(old_init)
            .unwrap()
            .get("command_handlers")
            .is_none());

        let handlers = serde_json::json!({"spell.check": "check_document"});
        wire["command_handlers"] = handlers.clone();
        let init: PlexiEvent = serde_json::from_value(wire).unwrap();
        assert_eq!(
            serde_json::to_value(init).unwrap()["command_handlers"],
            handlers
        );
    }

    #[test]
    fn init_event_deserializes_without_dimensions() {
        let json = r#"{"type":"init","protocol":"pgap/5","plugin_id":"test","workspace_root":"/tmp","capabilities":[],"feature_flags":[]}"#;
        let event: PlexiEvent = serde_json::from_str(json).unwrap();
        match event {
            PlexiEvent::Init { width, height, .. } => {
                assert_eq!(width, 0.0);
                assert_eq!(height, 0.0);
            }
            _ => panic!("expected Init"),
        }
    }
}
