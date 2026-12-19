use crate::ui::theme::Colors;

/// The result of an overlay's or plugin's keyboard handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyDisposition {
    /// The handler consumed the event; downstream handlers must not run.
    Consumed,
    /// The handler did not consume the event; pass to the next handler.
    Passthrough,
}

/// Context passed to a plugin during rendering.
pub struct ViewRenderContext<'a> {
    pub colors: &'a Colors,
    /// Host pane id of the pane being rendered. Plugins use it to register their
    /// text surfaces against `SurfaceKey::Pane(pane_id)` so the post-frame
    /// focus reconciler can project host input ownership onto egui focus.
    pub pane_id: u64,
    /// True when this frame carries injected input (pane IPC keys, host-key
    /// IPC, scheduled pointer frames), never desktop input. A view that draws
    /// a destructive dialog passes it to `ActionModal::destructive_input`
    /// (stint 1513) so an injected key or click cannot run that action.
    pub synthetic_input: bool,
}

/// The view instance that emitted a request: its pane slot and incarnation.
/// A reply goes to that instance, never to whatever view later occupies the
/// slot (stint 1632).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewEmitter {
    pub(crate) pane_id: u64,
    pub(crate) incarnation: crate::host::pane::ViewIncarnation,
}

/// The kernel identity and authority of a builtin view's live agent process.
pub struct ChildCallBinding<'a> {
    pub(crate) pid: u32,
    pub(crate) start: crate::platform::process::ProcStart,
    pub(crate) authority: &'a std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>,
}

/// Commands a plugin can issue back to the system.
pub enum ViewCommand {
    /// The Assistant sent a prompt to Pi: a turn began (stint 2094).
    AssistantTurnStarted {
        pane_id: Option<u64>,
        turn_id: String,
    },
    AssistantTurnResult {
        pane_id: Option<u64>,
        turn_id: String,
        body: serde_json::Value,
    },
    Fleet(crate::app::agents_view::FleetAction),
    /// A right-click on an item asks for the host actions menu at `at`
    /// (stint 1940). The host stamps the pane when it drains the command.
    ShowActions {
        pane_id: Option<u64>,
        at: egui::Pos2,
        /// The item menu or the view's whole Actions menu (stint 1938).
        set: crate::host::keys::ViewCommandSet,
    },
    /// The person changed the shared Explorer preferences in one Explorer.
    SetExplorerPrefs(crate::file_browser::ExplorerPrefs),
    /// The person chose the Assistant tool mode for the emitting pane's
    /// context. The host stamps the pane when it drains the command.
    SetAssistantToolMode {
        pane_id: Option<u64>,
        mode: crate::config::AssistantToolMode,
    },
    /// A capability-gated effect returned by a WASM component. The plugin model
    /// executes it through the same host services that native plugins use.
    WasmHostEffect {
        pane_id: u64,
        effect: crate::host::wasm_pane::WasmHostEffect,
        /// The view that emitted the effect, stamped at drain like
        /// `SpawnView::emitter`.
        emitter: Option<ViewEmitter>,
    },
    /// Register the plugin's v3.7 connector tools with the host broker.
    ExposeTools {
        tools: Vec<plexi_protocol::AiTool>,
        emitter: Option<ViewEmitter>,
    },
    /// Resolve a pending v3.7 connector tool call.
    ToolResult {
        emitter: Option<ViewEmitter>,
        call_id: String,
        output_json: Option<String>,
        error: Option<String>,
        error_code: Option<String>,
    },
    /// Route one plugin-event request through the host-owned timeline and broker.
    PluginEventRequest {
        request: plexi_protocol::HostRequest,
        pane_id: Option<u64>,
    },
    /// Execute an Assistant host tool against live host state without shelling
    /// out to the CLI. The host replies directly to the blocked model worker.
    AssistantHostTool {
        cancel: crate::plexi_ai::CancelToken,
        name: String,
        input_json: String,
        origin_pane_id: u64,
        origin_context_id: u64,
        reply: std::sync::mpsc::SyncSender<crate::plexi_ai::tool_dispatch::ToolCallResult>,
    },
    /// Request the host to spawn a new view pane.
    /// `layout`: "split_h" (right), "split_v" (below, default), or "overlay".
    /// `args`: passed as argv to the child process.
    SpawnView {
        type_id: String,
        layout: Option<String>,
        args: Vec<String>,
        /// The view that emitted the request: the one recipient of its
        /// reply. Bridges leave it `None`; the host stamps it when it drains
        /// the view's commands (stint 1632).
        emitter: Option<ViewEmitter>,
    },
    /// Unified spawn (#592). Mirrors DrawCommand::SpawnPane after capability check.
    SpawnPane {
        type_id: String,
        layout: String,
        args: Vec<String>,
        from_pane_id: Option<u64>,
        request_id: Option<String>,
        target_context: Option<u64>,
        /// The view that emitted the request, stamped at drain like
        /// `SpawnView::emitter`.
        emitter: Option<ViewEmitter>,
    },
    /// Forward a capability-gated pane read/control `HostRequest` (ListPanes,
    /// FocusPane, SendToPane, ...) into the host's pane-IPC handler — the
    /// same code path CLI requests take over PLEXI_SOCKET (stint 0013/0014).
    /// Emitted by `routing.rs` after the `panes.read` / `panes.control`
    /// capability check passes.
    ForwardPaneRequest {
        request: plexi_protocol::HostRequest,
        /// Who asked: a builtin view on the person's gesture, or a plugin
        /// guest (stint 1285).
        origin: crate::broker::caller::RequestOrigin,
    },
    /// Request the host to cd sibling terminals (same split container) to `cwd`.
    CdRequest {
        cwd: String,
        sender_pane_id: u64,
    },
    /// Deliver a JSON message on directed pipe connection `generation`
    /// (#286, stint 1681): the guest names the generation when it emits the
    /// send, and the host delivers it to the sender's peer on that connection
    /// only while it is live.
    DeliverPipeMessage {
        sender_pane_id: u64,
        generation: u64,
        payload: serde_json::Value,
        /// The sending view instance, stamped at drain.
        emitter: Option<ViewEmitter>,
    },
    /// End directed pipe connection `generation` at one end's request: the
    /// other end is told `PipeClosed { peer_closed }` (stint 1681).
    CloseDirectedPipe {
        sender_pane_id: u64,
        generation: u64,
        /// The closing view instance, stamped at drain.
        emitter: Option<ViewEmitter>,
    },
    /// Request a *directed* JSON pipe (#286) to the view now in
    /// `target_pane_id`. The host answers `request_id` with
    /// `DirectedPipeOpened` or `DirectedPipeOpenRefused` (stint 1681).
    OpenDirectedPipe {
        sender_pane_id: u64,
        request_id: String,
        pipe_id: String,
        target_pane_id: u64,
        /// The opening view instance, stamped at drain.
        emitter: Option<ViewEmitter>,
        /// Room the opener holds for this request's answer and for its
        /// connection's close, set when the opener's runtime takes the
        /// request (stint 1681). `None` until then, and for an opener that
        /// is not a directed-pipe endpoint, which no answer can reach.
        admission: Option<crate::host::pane::OpenAdmission>,
    },
    /// Deliver a RunUpdate event to the pane that originally issued the run,
    /// identified by its type_id.
    DeliverRunUpdate {
        originator_type_id: String,
        event: plexi_protocol::PlexiEvent,
    },
    /// A notification that carries a notify_id and awaits a user response.
    /// The legacy server-side `NotificationAction` list is handled in
    /// `routing.rs` as side effects (resume_run / open_intent / run_command)
    /// BEFORE this command is emitted — it does not participate in the UI.
    /// User-facing buttons are carried via `kind = "choice"` + `options`.
    ShowNotification {
        notify_id: String,
        sender_pane_id: u64,
        /// Stable context identity the notification originated from.
        source_context_id: u64,
        title: String,
        body: String,
        kind: plexi_protocol::NotifyKind,
        options: Vec<plexi_protocol::NotifyOption>,
        input_prompt: Option<String>,
        required: bool,
        /// Visibility scope. `Global` notifications are always visible;
        /// `Context` notifications are only visible in their source context.
        scope: plexi_protocol::NotifyScope,
        /// Inline base64-encoded image attachment (#74). Decoded + cached
        /// into a texture on first render. Decoded size > 50 KB triggers a
        /// placeholder badge instead — never crash the host on bad input.
        image_inline: Option<plexi_protocol::NotificationImage>,
        /// Pipe-referenced image (#74). Drained from the binary ring lazily
        /// when the notification is visible. Layout: `width: u32 LE`,
        /// `height: u32 LE`, then RGBA bytes. Mutually exclusive with
        /// `image_inline` — if both set, inline wins.
        image_pipe_id: Option<String>,
        timeout_secs: Option<u64>,
        on_dismiss: Option<String>,
    },
    /// Route a NotifyAction event back to the view pane that sent the Notify.
    DeliverNotifyAction {
        pane_id: u64,
        notify_id: String,
        action_label: String,
        value: Option<String>,
        /// Path to write the chosen value for host-originated blocking notifications.
        response_file: Option<String>,
        /// Host-side action to execute synchronously. Format: `"action_type:action_arg"`.
        host_action: Option<String>,
    },
    /// Canvas Terminal Binding Primitives (#78). The host opens a fresh
    /// terminal next to `sender_pane_id`, sets the new terminal as the
    /// sender plugin's `linked_pane_id`, and emits
    /// `PlexiEvent::LinkedTerminalReady { request_id, terminal_pane_id }`
    /// back to the sender. `cwd` falls back to the sender's
    /// `workspace_root` when `None`.
    RequestLinkedTerminal {
        sender_pane_id: u64,
        request_id: String,
        cwd: Option<String>,
        label: Option<String>,
        /// Where to place the new terminal relative to the requesting plugin
        /// pane. `false` (default) splits side-by-side with the terminal on
        /// the right; `true` stacks it underneath. Process plugins use the
        /// side-by-side default; the CLI renderer requests `true` so its form
        /// sits above its output terminal.
        place_below: bool,
    },
    /// Canvas Terminal Binding Primitives (#78). Inject `command` into the
    /// referenced terminal's PTY. With `echo: true`, the command is
    /// followed by `\n` so the shell executes it; the user sees the typed
    /// command and its output. With `echo: false`, the host still writes
    /// the command + newline (PTY-level echo is shell-controlled — we don't
    /// suppress it from the host side; the flag is preserved on the wire
    /// so a future revision can wire shell-aware silent-execute).
    RunInLinkedTerminal {
        sender_pane_id: u64,
        terminal_pane_id: u64,
        command: String,
        echo: bool,
    },
    /// Canvas Terminal Binding Primitives (#78). Inject a path token at
    /// the referenced terminal's cursor. `Replace` mode prefixes a
    /// Ctrl-W (kill-word) so the shell's readline removes the partial
    /// word before the path is written. Paths containing shell
    /// metacharacters are POSIX-quoted by the host before injection.
    InsertPathToken {
        sender_pane_id: u64,
        terminal_pane_id: u64,
        path: String,
        mode: plexi_protocol::PathTokenMode,
    },
    /// Canvas Terminal Binding Primitives (#78). Compute a no-execute
    /// preview of `command` for the referenced terminal. Host responds
    /// with `PlexiEvent::CommandPreview { request_id, command,
    /// would_run_in_cwd }` to `sender_pane_id`. `would_run_in_cwd` is the
    /// host's best-effort snapshot of the terminal child's cwd.
    RequestCommandPreview {
        sender_pane_id: u64,
        request_id: String,
        terminal_pane_id: u64,
        command: String,
    },
    /// Canvas Terminal Binding Primitives (#78). Open a workspace
    /// artifact via the host's pane router (OpenInPane → file browser
    /// for dirs, Launch Services for files), or shell out to `open`
    /// with `-R` (RevealInFinder) / no flag (OpenWithDefault) on macOS.
    OpenArtifact {
        sender_pane_id: u64,
        path: String,
        mode: plexi_protocol::ArtifactOpenMode,
        /// Whether a person's own input asked for this. A view emits the
        /// narrow `Synthetic(None)` placeholder; the host overwrites it when
        /// it drains the command, from the frame that carried the input
        /// (stint 1979), so a view can never claim a person's authority.
        origin: plexi_host_model::picker::InputOrigin,
    },
    /// Query rolled-up ContextState for a context (#1518).
    /// Forwarded to the host because only it has the full context tree.
    QueryContextState {
        sender_pane_id: u64,
        context_id: u64,
    },
    /// Focus a live agent pane of the sender's own context (`agents.follow`,
    /// stint 2200). The host focuses it only if it is a live row of that
    /// context's agent tree; nothing is sent to the agent.
    FocusAgentPane {
        sender_pane_id: u64,
        pane_id: u64,
    },
}

impl ViewCommand {
    /// The command's variant name, for traces.
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Self::Fleet(_) => "Fleet",
            Self::ShowActions { .. } => "ShowActions",
            Self::SetExplorerPrefs(_) => "SetExplorerPrefs",
            Self::SetAssistantToolMode { .. } => "SetAssistantToolMode",
            Self::WasmHostEffect { .. } => "WasmHostEffect",
            Self::ExposeTools { .. } => "ExposeTools",
            Self::ToolResult { .. } => "ToolResult",
            Self::PluginEventRequest { .. } => "PluginEventRequest",
            Self::AssistantTurnStarted { .. } => "AssistantTurnStarted",
            Self::AssistantTurnResult { .. } => "AssistantTurnResult",
            Self::AssistantHostTool { .. } => "AssistantHostTool",
            Self::SpawnView { .. } => "SpawnView",
            Self::SpawnPane { .. } => "SpawnPane",
            Self::ForwardPaneRequest { .. } => "ForwardPaneRequest",
            Self::CdRequest { .. } => "CdRequest",
            Self::DeliverPipeMessage { .. } => "DeliverPipeMessage",
            Self::CloseDirectedPipe { .. } => "CloseDirectedPipe",
            Self::OpenDirectedPipe { .. } => "OpenDirectedPipe",
            Self::DeliverRunUpdate { .. } => "DeliverRunUpdate",
            Self::ShowNotification { .. } => "ShowNotification",
            Self::DeliverNotifyAction { .. } => "DeliverNotifyAction",
            Self::RequestLinkedTerminal { .. } => "RequestLinkedTerminal",
            Self::RunInLinkedTerminal { .. } => "RunInLinkedTerminal",
            Self::InsertPathToken { .. } => "InsertPathToken",
            Self::RequestCommandPreview { .. } => "RequestCommandPreview",
            Self::OpenArtifact { .. } => "OpenArtifact",
            Self::QueryContextState { .. } => "QueryContextState",
            Self::FocusAgentPane { .. } => "FocusAgentPane",
        }
    }
}

/// The trait all Plexi plugins implement.
///
/// Plugins live inside `Pane::App` runtimes.
/// Routing and ledger tags for one external Assistant turn.
///
/// `conversation_id` keeps an external turn off the desktop transcript.
/// `join_desktop` opts into that transcript. `client` and `kind` are the
/// ledger tags from `assistant send --client/--kind`.
pub struct ExternalTurnOpts {
    pub conversation_id: Option<String>,
    pub join_desktop: bool,
    pub status_for: Option<String>,
    pub client: Option<String>,
    pub kind: Option<String>,
}

/// How a view's document came to be, from its one read of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DocumentLoad {
    /// The file was read.
    Loaded,
    /// The file was missing at read time: an empty, unsaved new document.
    New,
    /// The read failed for another reason.
    Failed(String),
}

impl DocumentLoad {
    /// Why a view in this state is not the file a caller asked to open, if it
    /// is not. A new document is the file only when the caller is creating it.
    pub(crate) fn refusal(self, creating: bool) -> Option<String> {
        match self {
            Self::Loaded => None,
            Self::New if creating => None,
            Self::New => Some("the file was not on disk when the editor read it".to_string()),
            Self::Failed(reason) => Some(reason),
        }
    }
}

pub trait View: Send {
    /// Unique stable identifier, e.g. `"file_browser"`. Used for serialisation.
    fn type_id(&self) -> &'static str;

    /// Pending approval this plugin is showing, when it is an approval surface.
    fn approval_request_id(&self) -> Option<String> {
        None
    }

    /// Human-readable display name shown in the pane title.
    fn display_name(&self) -> String;

    /// A builtin with a header action reserves the band with PaneHeader
    /// and returns the remaining rectangle for the title or tab strip.
    fn pane_header(
        &mut self,
        _ui: &mut egui::Ui,
        _ctx: &ViewRenderContext<'_>,
        _tabs: usize,
        _state: Option<&plexi_protocol::AgentState>,
        _admitted: bool,
    ) -> Option<egui::Rect> {
        None
    }

    /// Render the plugin into the given Ui region.
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>);

    /// Handle raw key input before the plugin's own render pass.
    /// Return `Consumed` to prevent downstream handlers from seeing the event.
    ///
    /// Reads from the frame's [`crate::app::input_router::PlexiInput`] ownership
    /// buffer (via `input.key_pressed(..)` / `input.events()` /
    /// `input.modifiers()`) rather than `ctx.input()`, so a plugin and the global
    /// hotkey allowlist can never both claim the same key.
    fn handle_key(&mut self, _input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        KeyDisposition::Passthrough
    }

    /// Drain any commands the plugin has queued since the last call.
    /// Plugins that navigate internally (e.g. file browser) push commands here
    /// so the host can act on them each frame without changing the trait signature.
    fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        vec![]
    }

    /// Report the containment decision for a pending `OpenArtifact` command.
    fn artifact_guard_finished(
        &mut self,
        _path: &str,
        _mode: plexi_protocol::ArtifactOpenMode,
        _allowed: bool,
    ) {
    }

    /// Bind host-owned runtime identity before any external work is serviced.
    fn bind_host_identity(&mut self, _pane_id: u64, _context_id: u64) {}

    fn child_call_binding(&self) -> Option<ChildCallBinding<'_>> {
        None
    }

    /// Revoke the bound child's authority and stop it at logical pane removal.
    fn stop_bound_child(&mut self) {}

    /// Pump asynchronous work while the plugin's context is off-screen.
    fn background_tick(&mut self) {}

    /// Whether `background_tick` can currently make progress.
    fn needs_background_tick(&self) -> bool {
        false
    }

    /// Returns true if this plugin wants to capture all keyboard input, preventing
    /// host shortcuts (Cmd+HJKL, Cmd+Enter, etc.) from firing while it is focused.
    /// Only `Cmd+Q` and `Cmd+W` remain active when capture is true.
    fn keyboard_capture(&self) -> bool {
        false
    }

    /// Whether bare Enter submits the current pane action even while one of its
    /// declarative text inputs owns egui focus. Plugins opt in only where Enter
    /// has no text-editing meaning; the dispatcher delivers that key before
    /// returning the rest of the input buffer to the focused `TextEdit`.
    fn submit_on_focused_text_input_enter(&self) -> bool {
        false
    }

    /// Whether the view runs this Cmd chord while one of its text inputs owns
    /// egui focus. Every chord it does not claim stays with the field.
    fn runs_chord_while_typing(&self, _chord: &crate::app::input_router::PlexiInput) -> bool {
        false
    }

    /// Returns true if the plugin wants to close itself (e.g. after saving).
    fn wants_close(&self) -> bool {
        false
    }

    /// A user-initiated close asks the plugin first. Returning false vetoes the
    /// close: the plugin shows its own prompt (unsaved buffer) and sets
    /// `wants_close` once the user decides. Programmatic closes (CLI,
    /// context close, forced host stop) do not ask.
    fn request_close(&mut self) -> bool {
        true
    }

    /// A user quit can be paused for an unsaved-changes dialog. The host
    /// resumes the quit when the dialog is resolved without closing the pane.
    fn request_quit(&mut self) -> bool {
        self.request_close()
    }

    /// Pending file-loss decision. The host gives it exclusive modal focus.
    fn unsaved_changes_dialog(&self) -> Option<crate::ui::dialog::UnsavedChangesDialog> {
        None
    }

    fn resolve_unsaved_changes(&mut self, _choice: crate::ui::dialog::UnsavedChangesChoice) {}

    /// Off-paint servicing of external state the plugin mirrors (files on disk).
    /// Runs from `App::logic` every pass for every pane, including panes in
    /// hidden windows and inactive contexts, so it must be cheap when idle.
    /// Plugins arm their own watcher lazily with `wake`. Returns true when
    /// visible state changed.
    fn service_external(
        &mut self,
        _wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        false
    }

    /// Called when the linked terminal's CWD changes.
    /// Plugins that track directories (like the file browser) should update.
    fn sync_cwd(&mut self, _new_cwd: &std::path::Path) {}

    /// Whether this builtin is a directed-pipe endpoint: it takes
    /// `DirectedPipeIncoming`, `DirectedPipeOpened`, `DirectedPipeOpenRefused`,
    /// `PipeClosed` and `PipeMessage` through `queue_outbound_event`, each
    /// one as it arrives. Builtins are not endpoints unless they opt in, so
    /// an open to one is refused rather than reported to an end that drops
    /// it (stint 1681).
    fn accepts_directed_pipe_events(&self) -> bool {
        false
    }

    /// Queue a PlexiEvent to be sent to the plugin on the next flush.
    /// Used to deliver host-originated events (e.g. ViewOpened) back to
    /// external process plugins. Built-in plugins ignore this by default.
    fn queue_outbound_event(&mut self, _event: plexi_protocol::PlexiEvent) {}

    /// Host-owned disabled view retains the original plugin record without executing it.
    fn disabled_plugin_record(&self) -> Option<&crate::workspace::SavedPane> {
        None
    }

    /// Serialise plugin state to JSON for workspace persistence.
    fn serialize_state(&self) -> Option<serde_json::Value> {
        None
    }

    /// Restore plugin state from a previously serialised value.
    fn restore_state(&mut self, _state: &serde_json::Value) {}

    /// Show the host's current Explorer preferences. Only the Explorer does.
    fn apply_explorer_prefs(&mut self, _prefs: &crate::file_browser::ExplorerPrefs) {}

    /// Show the root of the context this view lives in, given again whenever
    /// it changes or the view moves to another context. Only the Explorer
    /// uses it, to stop Esc at the root.
    fn show_context_root(&mut self, _root: Option<&std::path::Path>) {}

    /// Show the Assistant tool mode chosen for this view's context, `None`
    /// when none is chosen yet. Given again on every external-I/O pass.
    fn show_assistant_tool_mode(&mut self, _mode: Option<crate::config::AssistantToolMode>) {}

    /// The plugin's current internal font size in points, if supported.
    #[cfg(test)]
    fn font_size(&self) -> Option<f32> {
        None
    }

    /// Adjust the plugin's internal font size by `delta` points (positive = larger).
    /// Only implemented by plugins with their own font size, e.g. TextEditorView, FileBrowserView.
    fn adjust_font_size(&mut self, _delta: f32) {}

    /// Reset the plugin's internal font size to its default value.
    fn reset_font_size(&mut self) {}

    /// Seed text for the rename-pane overlay. `None` falls back to the pane's
    /// current name. TextEditorView returns the note's frontmatter title so
    /// renaming edits the title rather than the timestamp filename.
    fn rename_seed(&self) -> Option<String> {
        None
    }

    /// Called when the user renames this plugin's pane. TextEditorView persists
    /// the new name into the note's frontmatter `title`.
    fn on_pane_renamed(&mut self, _name: &str) {}

    /// The `display_name` this view had before its own name changed (the
    /// Explorer moving to another folder), once per change. The host then
    /// renames a pane that still carries that name.
    fn take_renamed_from(&mut self) -> Option<String> {
        None
    }

    /// The note this plugin currently has open, if any. The command palette
    /// lists notes that are open in a pane, so it asks every builtin plugin
    /// rather than scanning the notes dir. Plugins that are not note editors —
    /// and TextEditorView on an ordinary file — return `None`.
    fn open_note_path(&self) -> Option<&std::path::Path> {
        None
    }

    /// Read-only, plugin-owned semantic details appended to `plexi pane state`.
    /// Production state is authoritative; callers may only serialize it.
    fn semantic_state(&self) -> Option<serde_json::Value> {
        None
    }

    /// Submit a text turn through a builtin plugin's normal interactive path.
    /// Only the host Assistant implements this; the response path is owned by
    /// the plugin so callers cannot bypass its model or permission loop.
    fn submit_external_turn(
        &mut self,
        _text: String,
        _request_id: String,
        _response_file: String,
        _opts: ExternalTurnOpts,
    ) -> Result<(), String> {
        Err("this plugin does not accept external turns".to_string())
    }

    /// Deliver a host file/URL drop through the plugin's production handler.
    fn drop_file(&mut self, _path_or_url: &str) -> Result<serde_json::Value, String> {
        Err("this plugin does not accept file drops".to_string())
    }

    /// Pull a prepared file edit into this pane. The text editor previews it
    /// and leaves the buffer alone until a pointer click accepts it.
    fn sync_change_set(&mut self) -> bool {
        false
    }

    /// How this view came by the document it was opened on: `None` for a
    /// view with no document.
    fn document_load(&self) -> Option<DocumentLoad> {
        None
    }

    /// Open-buffer snapshot for change-set conflict checks. Other plugins have none.
    fn editor_buffer(&self) -> Option<crate::host::changes::OpenEditorBuffer> {
        None
    }

    /// Receive the host-owned fleet projection without disk or socket reads.
    fn sync_agents_view(&mut self, _view: &crate::agent::fleet::AgentsView) {}

    /// True once after a builtin editor saves `config.toml` so the host can
    /// immediately reload config and `[keys]` bindings without waiting on a
    /// filesystem watcher or restart.
    fn take_config_saved(&mut self) -> bool {
        false
    }

    /// Show the stable command ID in the config editor opened for assignment.
    fn show_binding_hint_for(&mut self, _path: &std::path::Path, _id: &'static str) {}

    /// Switch an open `commands.toml` editor between workspace and global scope.
    fn switch_commands_scope(&mut self) -> bool {
        false
    }

    /// True when this builtin editor currently owns keyboard shortcuts like
    /// `Cmd+/` (toggle line comment) so the host does not intercept them.
    fn captures_editor_shortcuts(&self) -> bool {
        false
    }

    /// The registry commands this view offers for its current state, with
    /// the scope they act on (stint 1937). Captured when a palette or menu
    /// opens; `run_command` receives that scope back.
    fn commands(&self) -> Option<crate::host::keys::ViewCommands> {
        None
    }

    /// Run one of [`Self::commands`] on the scope captured with it, with the
    /// values its fields collected (empty for a command without fields).
    /// Refuses, naming the command and why, when that scope or those values
    /// no longer hold.
    fn run_command(
        &mut self,
        id: &str,
        _scope: &crate::host::keys::ViewCommandScope,
        _args: &[String],
    ) -> Result<(), String> {
        Err(format!("{id} is not a command of this view."))
    }

    /// Whether `run_command` would accept `args` for `id` on `scope`, checked
    /// when the palette's form is submitted so a refusal stays in the form
    /// (stint 1394). Changes nothing.
    fn check_command(
        &self,
        _id: &str,
        _scope: &crate::host::keys::ViewCommandScope,
        _args: &[String],
    ) -> Result<(), String> {
        Ok(())
    }

    /// The completion of field `field` of `id`'s form, given every field's
    /// current value; `None` when nothing completes it. Reads only.
    fn complete_command_field(
        &self,
        _id: &str,
        _scope: &crate::host::keys::ViewCommandScope,
        _field: usize,
        _values: &[String],
    ) -> Option<String> {
        None
    }

    /// Where the actions menu opens for the keyboard route, and which of
    /// the view's commands it lists: at the selected item with the commands
    /// that act on it (stint 1940), or, with nothing selected, the view's
    /// whole menu at its Actions control (stint 1938). `None` opens every
    /// command at the pane's top-left corner.
    fn keyboard_actions_menu(&self) -> Option<(egui::Pos2, crate::host::keys::ViewCommandSet)> {
        None
    }

    /// Concrete-type access for host tests that assert on plugin-internal state
    /// through `ViewRuntime::Builtin`'s `dyn App`. Test-only: the sole consumer
    /// is `HostHarness` (`src/testing/`), which is `#[cfg(test)]`.
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}
