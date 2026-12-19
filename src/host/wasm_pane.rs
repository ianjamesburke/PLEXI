// WasmPane — the pane-level driver around a `WasmView`.
//
// Implements the synchronous Elm effect loop: external input (keys, mouse,
// resize, focus) is queued, `tick` fires due timers and drains the queue, and
// each `update` effect is executed against host services — system stats from a
// pluggable `SystemStatsSource`, ms timers tracked here off frame time, and
// title/status/close surfaced for the pane chrome. Effects that spawn results
// (get-system-stats, timer-fired) push follow-up input events back onto the
// same queue, so the loop converges within one tick. No async runtime.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::host::guest_text;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_queue::ArrayQueue;
use url::Url;

use crate::broker::gate::PermissionMonitor;
use crate::broker::Decision;
use crate::app::view_trait::KeyDisposition;
use crate::host::services::{
    default_picker_service, FilePickOutcome, FilePickRequest, HttpResponse as HostHttpResponse,
    NetService, PickerService, UreqNetService,
};
use crate::media::audio::{start_output_stream, OutputSession};
use crate::plexi_ai::broker::{AiBroker, LiveAiBroker};
use plexi_protocol::{
    parse_enum, AiMessage as ProtocolAiMessage, EventStreamDecl as ProtocolEventStreamDecl,
    PluginEventActor, TriggerMode,
};
use crate::ui::theme::Colors;

use super::wasm_render::RenderResult;
use super::wasm_view::list_input::{ListKeyInput, TargetedAction, route_keys};
use super::wasm_view::bindings::plexi::platform::types::{
    AiQueryEffect, AiResponseEvent, AiStreamChunkEvent, DeclareEventStreamsEffect,
    DeclareToolsEffect, EmitEventEffect, EventSubscriptionResultEvent,
    EventUnsubscriptionResultEvent, FilePickedEvent, FilePickerMode as WitFilePickerMode,
    FileReadEffect, FileWriteEffect, HttpFetchEffect, HttpResponse as WitHttpResponse,
    OpenFilePickerEffect, PipeIncomingEvent, PipeMessageEvent, PipeOpenRefusedEvent,
    PipeOpenedEvent, PipePayload, PluginEventEvent, SubscribeEventStreamsEffect, ToolCallEvent,
    ToolResultEffect, UiValueChangeEvent, UnsubscribeEventStreamsEffect,
};
use super::wasm_view::{
    admission::legacy_action, Effect, InputEvent, KeyEvent, ListSelections, Modifiers, MouseButton,
    MouseEvent, Point, StateSnapshot, SurfaceEvent, SystemStats, UiNodeData, UiTree, ViewFailure,
    WasmView,
};

/// A GPU surface the host allocated for the guest's `surface-node`.
/// `width`/`height` are physical pixels (`logical × alloc_ppp`, stint 0527);
/// the guest-facing UI tree keeps declaring logical points.
struct SurfaceState {
    handle: u64,
    width: u32,
    height: u32,
    /// Display scale the surface was allocated for. A change (display move,
    /// scale change) frees the surface so it reallocates at the new
    /// resolution.
    alloc_ppp: f32,
}

/// A WASM effect that requires the live host rather than the pane-local effect
/// loop. `PlexiApp` drains these and returns the corresponding WIT input event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmHostEffect {
    ClipboardRead,
    ClipboardWrite {
        text: String,
    },
    Notify {
        title: String,
        body: String,
        icon: Option<String>,
    },
    Spawn {
        plugin_id: String,
        layout: Option<String>,
        args: Vec<String>,
    },
    SubscribeEvents {
        request_id: String,
        plugin_id: String,
        event_names: Vec<String>,
        payload_mode: plexi_protocol::PayloadMode,
        trigger_mode: plexi_protocol::TriggerMode,
        resource_id: Option<String>,
    },
    UnsubscribeEvents {
        request_id: String,
        subscription_id: String,
    },
    DeclareTools {
        tools: Vec<plexi_protocol::AiTool>,
    },
    ToolResult {
        call_id: String,
        output_json: Option<String>,
        error: Option<String>,
        error_code: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct WasmInputSender {
    queue: Arc<ArrayQueue<InputEvent>>,
    repaint: Option<egui::Context>,
}

impl WasmInputSender {
    fn send(&self, event: InputEvent) -> Result<(), String> {
        self.queue
            .push(event)
            .map_err(|_| "WASM input queue is full".to_string())?;
        if let Some(ctx) = &self.repaint {
            ctx.request_repaint();
        }
        Ok(())
    }

    pub(crate) fn send_tool_call(
        &self,
        call_id: String,
        name: String,
        input_json: String,
        caller_id: String,
    ) -> Result<(), String> {
        self.send(InputEvent::ToolCall(ToolCallEvent {
            call_id,
            name,
            input_json,
            caller_id,
        }))
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> (Self, Arc<ArrayQueue<InputEvent>>) {
        let queue = Arc::new(ArrayQueue::new(16));
        (
            Self {
                queue: Arc::clone(&queue),
                repaint: None,
            },
            queue,
        )
    }
}

/// Source of system metrics for the `get-system-stats` effect. Production uses
/// a sysinfo-backed implementation; tests use a fake with fixed values.
pub trait SystemStatsSource: Send {
    fn read(&mut self) -> SystemStats;
}

/// Production [`SystemStatsSource`] backed by `sysinfo`. CPU usage needs two
/// refreshes spaced by a real interval to be meaningful, so the first read
/// after construction reports 0% and subsequent reads (driven by the plugin's
/// poll timer, ≥1s apart) are accurate. Disk and network byte-rates require
/// interval deltas the host does not yet track and are reported as 0.
pub struct SysinfoStats {
    sys: sysinfo::System,
}

impl SysinfoStats {
    pub fn new() -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        SysinfoStats { sys }
    }
}

impl SystemStatsSource for SysinfoStats {
    fn read(&mut self) -> SystemStats {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let load = sysinfo::System::load_average();
        SystemStats {
            cpu_usage_pct: self.sys.global_cpu_usage(),
            memory_used_bytes: self.sys.used_memory(),
            memory_total_bytes: self.sys.total_memory(),
            disk_read_bps: 0,
            disk_write_bps: 0,
            net_rx_bps: 0,
            net_tx_bps: 0,
            uptime_secs: sysinfo::System::uptime(),
            load_avg_one_min: load.one as f32,
        }
    }
}

struct Timer {
    id: u32,
    delay_ms: u32,
    repeat: bool,
    next_fire_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsAccess {
    Read,
    Write,
}

#[derive(Clone, Default)]
pub struct WasmAccessPolicy {
    fs_read_roots: Vec<PathBuf>,
    fs_write_roots: Vec<PathBuf>,
    /// The subset of write roots granted as directories (folder picks). Only
    /// these permit subdirectory creation; a save-*file* grant never does.
    fs_write_dirs: Vec<PathBuf>,
    net_hosts: Vec<String>,
}

impl WasmAccessPolicy {
    fn grant_fs_read_root(&mut self, root: impl Into<PathBuf>) {
        match canonicalize_scope(root.into(), true) {
            Ok(path) => self.fs_read_roots.push(path),
            Err(e) => log::warn!("wasm access: fs read grant ignored: {e}"),
        }
    }

    fn grant_fs_write_root(&mut self, root: impl Into<PathBuf>) {
        match canonicalize_scope(root.into(), false) {
            Ok(path) => self.fs_write_roots.push(path),
            Err(e) => log::warn!("wasm access: fs write grant ignored: {e}"),
        }
    }

    fn grant_net_host(&mut self, host: impl Into<String>) {
        let host = host.into().to_ascii_lowercase();
        if !host.is_empty() {
            self.net_hosts.push(host);
        }
    }

    /// Register one picker-granted path (stint 0508) as both a read and a
    /// write root. Unlike manifest scopes, a save-as target may not exist
    /// yet, so a missing path resolves through its canonicalized parent.
    /// `is_dir` marks a folder pick, whose subtree may be created and written;
    /// a file pick (open/save) grants only that path. Returns the canonical
    /// path the grant covers.
    fn grant_picked_path(
        &mut self,
        path: impl Into<PathBuf>,
        is_dir: bool,
    ) -> Result<PathBuf, String> {
        let resolved = canonicalize_scope(path.into(), false)?;
        self.fs_read_roots.push(resolved.clone());
        self.fs_write_roots.push(resolved.clone());
        if is_dir {
            self.fs_write_dirs.push(resolved.clone());
        }
        Ok(resolved)
    }

    fn extend(&mut self, other: &Self) {
        self.fs_read_roots.extend(other.fs_read_roots.iter().cloned());
        self.fs_write_roots.extend(other.fs_write_roots.iter().cloned());
        self.fs_write_dirs.extend(other.fs_write_dirs.iter().cloned());
        self.net_hosts.extend(other.net_hosts.iter().cloned());
    }

    fn first_root(&self, access: FsAccess) -> Option<&Path> {
        self.fs_roots(access).first().map(PathBuf::as_path)
    }

    fn fs_roots(&self, access: FsAccess) -> &[PathBuf] {
        match access {
            FsAccess::Read => &self.fs_read_roots,
            FsAccess::Write => &self.fs_write_roots,
        }
    }

    fn is_allowed_path(&self, access: FsAccess, path: &Path) -> bool {
        self.fs_roots(access)
            .iter()
            .any(|root| path.starts_with(root))
    }

    /// Whether `path` lies within a directory (folder-pick) grant, so it may be
    /// created as a directory. A save-*file* grant is never a directory grant,
    /// so its path can never be turned into a writable directory tree.
    fn is_within_write_dir(&self, path: &Path) -> bool {
        self.fs_write_dirs.iter().any(|dir| path.starts_with(dir))
    }

    fn allows_host(&self, url: &str) -> Result<(), String> {
        let parsed = Url::parse(url).map_err(|e| format!("invalid url: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| "url has no host".to_string())?
            .to_ascii_lowercase();
        if self.net_hosts.iter().any(|allowed| {
            allowed == "*"
                || allowed == &host
                || allowed
                    .strip_prefix("*.")
                    .is_some_and(|suffix| host.ends_with(&format!(".{suffix}")))
        }) {
            Ok(())
        } else {
            Err(format!("net host '{host}' not granted"))
        }
    }
}

pub(crate) fn canonicalize_scope(path: PathBuf, require_existing: bool) -> Result<PathBuf, String> {
    if require_existing {
        return std::fs::canonicalize(&path)
            .map_err(|e| format!("resolve {}: {e}", path.display()));
    }
    canonicalize_for_create(&path)
}

/// Resolves a path that may not exist yet by canonicalizing its deepest
/// existing ancestor and re-appending the not-yet-created tail. Lets a guest
/// lay down a new nested file — a project bundle's `media/<hash>.wav`, or a
/// save-as into a folder the user just named — inside a grant whose directories
/// do not exist on disk yet. Callers must have already rejected `..`/prefix
/// components, so every tail segment is a plain name.
pub(crate) fn canonicalize_for_create(path: &Path) -> Result<PathBuf, String> {
    if path.symlink_metadata().is_ok() {
        return std::fs::canonicalize(path).map_err(|e| format!("resolve {}: {e}", path.display()));
    }
    let mut node = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        let parent = node
            .parent()
            .ok_or_else(|| format!("path has no existing ancestor: {}", path.display()))?;
        let name = node
            .file_name()
            .ok_or_else(|| format!("path has no file name: {}", path.display()))?;
        tail.push(name.to_os_string());
        if parent.symlink_metadata().is_ok() {
            let mut resolved = std::fs::canonicalize(parent)
                .map_err(|e| format!("resolve {}: {e}", parent.display()))?;
            resolved.extend(tail.iter().rev());
            return Ok(resolved);
        }
        node = parent;
    }
}

/// Canonicalize a picker-returned path for grant registration. Save-as
/// targets may not exist yet, so a missing path resolves through its parent.
pub(crate) fn canonicalize_picked_path(path: &Path) -> Result<PathBuf, String> {
    canonicalize_scope(path.to_path_buf(), false)
}

fn refuse_host_owned(resolved: &Path, raw: &str) -> Result<(), String> {
    let channel_prefix = b".plexi-";
    for component in resolved.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let bytes = name.as_encoded_bytes();
        if bytes.eq_ignore_ascii_case(b".git")
            || bytes.eq_ignore_ascii_case(b".plexi")
            || bytes
                .get(..channel_prefix.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(channel_prefix))
        {
            let raw = guest_text::shown(raw);
            let name = guest_text::shown(&name.to_string_lossy());
            let error = format!("protected path {raw}: component {name}");
            log::info!("guest filesystem access refused: {error}");
            return Err(error);
        }
    }
    Ok(())
}

/// Resolve a plugin-supplied relative path inside `root`, rejecting absolute
/// paths, `..` components, and symlink escapes. `for_write` permits a
/// not-yet-existing final component as long as its parent resolves inside the
/// jail. Shared across WASM and Python guest runtimes.
pub(crate) fn resolve_jailed_path(
    root: &Path,
    raw: &str,
    for_write: bool,
) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    if path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(format!("path escapes workspace: {raw}"));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("canonicalize workspace {}: {error}", root.display()))?;
    let candidate = root.join(path);
    let resolved = if for_write && candidate.symlink_metadata().is_err() {
        let parent = candidate
            .parent()
            .ok_or_else(|| "path has no parent".to_string())?;
        parent
            .canonicalize()
            .map(|parent| parent.join(candidate.file_name().unwrap_or_default()))
            .map_err(|error| format!("resolve workspace path {raw}: {error}"))?
    } else {
        candidate
            .canonicalize()
            .map_err(|error| format!("resolve workspace path {raw}: {error}"))?
    };
    if !resolved.starts_with(&canonical_root) {
        return Err(format!("path escapes workspace through symlink: {raw}"));
    }
    refuse_host_owned(&resolved, raw)?;
    Ok(resolved)
}

/// Resolve a plugin-supplied fs path against the workspace jail and picker
/// grants (stint 0508). Relative paths stay jailed to `workspace_root` via
/// [`resolve_jailed_path`]; absolute paths are accepted only when they resolve
/// under a picker-granted root with canonicalize + symlink-escape discipline.
pub(crate) fn resolve_plugin_fs_path(
    workspace_root: &Path,
    granted_roots: &[PathBuf],
    raw: &str,
    for_write: bool,
) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    if path.is_absolute() {
        if path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(format!("path escapes granted scope: {raw}"));
        }
        let resolved = canonicalize_scope(path.to_path_buf(), !for_write)?;
        if granted_roots.iter().any(|root| resolved.starts_with(root)) {
            refuse_host_owned(&resolved, raw)?;
            return Ok(resolved);
        }
        return Err(format!(
            "absolute path is outside every picker-granted scope: {raw}"
        ));
    }
    resolve_jailed_path(workspace_root, raw, for_write)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmCapabilityPrompt {
    /// Fresh per prompt (stint 1498); the consent guard arms on it.
    request_id: u64,
    capability_id: String,
}

impl WasmCapabilityPrompt {
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    pub fn capability_id(&self) -> &str {
        &self.capability_id
    }
}

/// Live RT-audio output for an audio-world plugin. The host UI thread tops up
/// `ring` from the guest's `process-output`; the cpal callback owned by
/// `_session` drains it on the audio thread. Negotiated `sample_rate`/`channels`
/// come from the device and may differ from what the guest requested — the
/// guest is driven at the negotiated values so pitch stays correct.
struct AudioOut {
    ring: Arc<ArrayQueue<f32>>,
    _session: OutputSession,
    handle: u32,
    sample_rate: u32,
    channels: u32,
    buffer_frames: u32,
    state: u64,
}

pub struct WasmPane {
    app: WasmView,
    stats: Box<dyn SystemStatsSource>,
    queue: VecDeque<InputEvent>,
    timers: Vec<Timer>,
    wants_close: bool,
    pending_title: Option<String>,
    pending_status: Option<String>,
    audio: Option<AudioOut>,
    surface: Option<SurfaceState>,
    /// Scopes granted outside the broker (test fixtures only in the host).
    access: WasmAccessPolicy,
    /// Picked paths; usable only while `fs.pick` is allowed at the use.
    picked: WasmAccessPolicy,
    /// Every capability id this pane has known: link-time imports and
    /// requests. Candidates only; each is decided live at use.
    capability_ids: HashSet<String>,
    /// Session-only answers from this pane's prompt. A standing broker
    /// denial still wins over them, and a remembered answer never lands
    /// here, so a revoke reaches the open pane (stint 1238 slice 5).
    session_grants: HashSet<String>,
    session_blocks: HashSet<String>,
    pending_capability_prompts: VecDeque<WasmCapabilityPrompt>,
    monitor: Option<Arc<PermissionMonitor>>,
    permission_workspace_root: PathBuf,
    deferred_ai_queries: VecDeque<AiQueryEffect>,
    net: Arc<dyn NetService>,
    ai_broker: Arc<dyn AiBroker>,
    /// Declares and emits for the host, which resolves this pane's plugin
    /// and context at use (stint 1238 slice 6).
    event_requests: Vec<crate::app::view_trait::ViewCommand>,
    pane_id: u64,
    http_tx: Sender<InputEvent>,
    http_rx: Receiver<InputEvent>,
    /// File-picker backend (stint 0508); scripted in tests / under
    /// `PLEXI_PICKER_SCRIPT` so agents can drive picks without a dialog.
    picker: Arc<dyn PickerService>,
    picker_tx: Sender<(String, bool, FilePickOutcome)>,
    picker_rx: Receiver<(String, bool, FilePickOutcome)>,
    pending_host_effects: VecDeque<WasmHostEffect>,
    external_inputs: Arc<ArrayQueue<InputEvent>>,
    /// Current display scale, set by the live pane every frame. Surfaces
    /// allocate at physical resolution (`logical × ppp`); headless contexts
    /// (tests, `plexi view render`) keep the 1.0 default.
    pixels_per_point: f32,
}

impl WasmPane {
    pub fn new(app: WasmView, stats: Box<dyn SystemStatsSource>) -> Self {
        let (http_tx, http_rx) = mpsc::channel();
        let (picker_tx, picker_rx) = mpsc::channel();
        WasmPane {
            app,
            stats,
            queue: VecDeque::new(),
            timers: Vec::new(),
            wants_close: false,
            pending_title: None,
            pending_status: None,
            audio: None,
            surface: None,
            access: WasmAccessPolicy::default(),
            picked: WasmAccessPolicy::default(),
            capability_ids: HashSet::new(),
            session_grants: HashSet::new(),
            session_blocks: HashSet::new(),
            pending_capability_prompts: VecDeque::new(),
            monitor: None,
            permission_workspace_root: PathBuf::new(),
            deferred_ai_queries: VecDeque::new(),
            net: Arc::new(UreqNetService::new()),
            ai_broker: Arc::new(LiveAiBroker::from_current_config()),
            event_requests: Vec::new(),
            pane_id: 0,
            http_tx,
            http_rx,
            picker: default_picker_service(),
            picker_tx,
            picker_rx,
            pending_host_effects: VecDeque::new(),
            external_inputs: Arc::new(ArrayQueue::new(256)),
            pixels_per_point: 1.0,
        }
    }

    /// Set the pane's current display scale. When it changes while a surface
    /// is allocated, the surface is freed so the next `ensure_surface`
    /// reallocates at the new physical resolution and re-delivers
    /// `surface-ready` to the guest.
    pub fn set_pixels_per_point(&mut self, ppp: f32) {
        if !ppp.is_finite() || ppp <= 0.0 {
            return;
        }
        self.pixels_per_point = ppp;
        if let Some(s) = &self.surface {
            if (s.alloc_ppp - ppp).abs() > f32::EPSILON {
                log::info!(
                    "wasm gpu: ppp changed {} -> {ppp}; freeing surface (texture {}) for realloc",
                    s.alloc_ppp,
                    s.handle
                );
                self.app.free_surface(s.handle);
                self.surface = None;
            }
        }
    }

    #[cfg(test)]
    fn grant_fs_read_root(&mut self, root: impl Into<PathBuf>) {
        self.access.grant_fs_read_root(root);
    }

    #[cfg(test)]
    fn grant_fs_write_root(&mut self, root: impl Into<PathBuf>) {
        self.access.grant_fs_write_root(root);
    }

    #[cfg(test)]
    fn grant_net_host(&mut self, host: impl Into<String>) {
        self.access.grant_net_host(host);
    }

    #[cfg(test)]
    fn set_net_service(&mut self, net: Arc<dyn NetService>) {
        self.net = net;
    }

    #[cfg(test)]
    fn set_picker_service(&mut self, picker: Arc<dyn PickerService>) {
        self.picker = picker;
    }

    #[cfg(test)]
    fn set_ai_broker(&mut self, ai_broker: Arc<dyn AiBroker>) {
        self.ai_broker = ai_broker;
    }

    pub fn set_pane_id(&mut self, pane_id: u64) {
        self.pane_id = pane_id;
    }

    /// Who this component is, as admission verified it when it started.
    pub(crate) fn origin(&self) -> &crate::host::plugin_admission::GuestOrigin {
        self.app.origin()
    }
    /// Stamp the host-established context this instance lives in — called
    /// alongside `set_pane_id` at pane placement (stint 0724 Phase D).
    /// Always called AFTER `set_pane_id` (see the placement closure in
    /// `pane_ops/create.rs`), so `self.pane_id` is already the real id here —
    /// that ordering is what lets this same call also stamp the owning scope
    /// onto the instance's typed-pipe registry (Phase D 2/2), since both
    /// halves of `Scope::Pane` are only known once both setters have run.
    pub fn set_context_id(&mut self, context_id: u64) {
        self.app.set_pipe_owner(crate::host::scope::Scope::Pane {
            pane_id: self.pane_id,
            context_id,
        });
    }

    pub fn register_directed_pipe(&mut self, pipe_id: &str, generation: u64) -> Result<(), String> {
        self.app.register_directed_pipe(pipe_id, generation)
    }

    #[cfg(test)]
    pub fn has_pipe_reader(&self, pipe_id: &str) -> bool {
        self.app.has_pipe_reader(pipe_id)
    }

    pub fn close_directed_pipe(&mut self, pipe_id: &str, generation: u64) {
        self.app.close_directed_pipe(pipe_id, generation);
    }

    pub fn directed_pipe_handle(&self, generation: u64) -> Option<u32> {
        self.app.directed_pipe_handle(generation)
    }

    pub fn take_pipe_request(&mut self, request_id: &str) -> Option<u32> {
        self.app.take_pipe_request(request_id)
    }

    /// The pipe commands and event declares/emits the guest made since the
    /// last call, for the host to serve.
    pub fn take_view_commands(&mut self) -> Vec<crate::app::view_trait::ViewCommand> {
        let mut commands = self.app.take_pipe_commands();
        commands.append(&mut self.event_requests);
        commands
    }

    #[cfg(test)]
    pub fn open_binary_pipe_for_test(&mut self, id: &str) -> Result<u32, String> {
        self.app.open_binary_pipe_for_test(id)
    }

    #[cfg(test)]
    pub fn send_binary_for_test(&mut self, handle: u32, frame: Vec<u8>) -> Result<(), String> {
        self.app.send_binary_for_test(handle, frame)
    }

    /// Bind the pane to the broker that decides each capability at use.
    /// `capability_ids` are the ids the launch checked (its link-time
    /// validation); they grant nothing by themselves.
    pub fn with_broker(
        mut self,
        workspace_root: PathBuf,
        monitor: Option<Arc<PermissionMonitor>>,
        capability_ids: impl IntoIterator<Item = String>,
    ) -> Self {
        self.capability_ids.extend(capability_ids);
        self.permission_workspace_root = workspace_root;
        self.monitor = monitor;
        self
    }

    /// Run the guest's `init`, execute its startup effects, and converge the
    /// resulting input queue (e.g. the first stats request).
    pub fn init(
        &mut self,
        snapshot: &super::wasm_view::StateSnapshot,
        size: (f32, f32),
        now_ms: u64,
        args: &[String],
    ) -> wasmtime::Result<()> {
        let effects = self.app.init(snapshot, size, args)?;
        for e in effects {
            self.exec(e, now_ms);
        }
        self.drain(now_ms)?;
        // The guest opens its audio stream during init; start the host output
        // and prime the ring once it has.
        self.start_audio();
        self.pump_audio()?;
        // If the guest's view declares a surface-node, allocate its GPU texture
        // and deliver `surface-ready` so it can set up its pipeline and render.
        self.ensure_surface(now_ms)
    }

    /// Enqueue an external input event for the next `tick`.
    pub fn push_input(&mut self, event: InputEvent) {
        self.queue.push_back(event);
    }

    pub(crate) fn input_sender(&self, repaint: egui::Context) -> WasmInputSender {
        WasmInputSender {
            queue: Arc::clone(&self.external_inputs),
            repaint: Some(repaint),
        }
    }

    fn collect_external_inputs(&mut self) {
        while let Some(event) = self.external_inputs.pop() {
            self.queue.push_back(event);
        }
    }

    fn has_external_inputs(&self) -> bool {
        !self.external_inputs.is_empty()
    }

    fn has_pending_inputs(&self) -> bool {
        !self.queue.is_empty() || self.has_external_inputs()
    }

    /// Deliver a semantic action from the host command surface through the
    /// same guest `update()` path as a rendered button click.
    pub fn dispatch_ui_action(
        &mut self,
        handler_id: impl Into<String>,
        now_ms: u64,
    ) -> wasmtime::Result<()> {
        let handler_id = handler_id.into();
        log::info!(
            "wasm ui: host action handler '{handler_id}'",
            handler_id = guest_text::shown(&handler_id)
        );
        self.queue
            .push_back(InputEvent::UiAction(legacy_action(handler_id)));
        self.drain(now_ms)
    }

    /// Hand one UI event to the guest's `update()` directly, never behind
    /// queued inputs: a node activation (stint 1600) drains the queue,
    /// validates its ref, then calls this with nothing in between. The
    /// action's own follow-up effects run afterwards.
    fn deliver_ui_input(&mut self, event: InputEvent, now_ms: u64) -> wasmtime::Result<()> {
        let effects = self.app.update(&event)?;
        for effect in effects {
            self.exec(effect, now_ms);
        }
        self.drain(now_ms)
    }

    #[cfg(test)]
    pub fn has_pending_capability_prompt(&self) -> bool {
        !self.pending_capability_prompts.is_empty()
    }

    pub fn pending_capability_prompt(&self) -> Option<&WasmCapabilityPrompt> {
        self.pending_capability_prompts.front()
    }

    pub fn decide_next_capability_prompt(&mut self, granted: bool) {
        self.decide_next_capability_prompt_inner(granted, None);
    }

    /// Remember the decision: a standing row, so it takes the prompt's
    /// evidence (stint 1285).
    pub(crate) fn decide_next_capability_prompt_remembered(
        &mut self,
        granted: bool,
        evidence: crate::broker::consent::DecisionEvidence,
    ) {
        self.decide_next_capability_prompt_inner(granted, Some(evidence));
    }

    fn decide_next_capability_prompt_inner(
        &mut self,
        granted: bool,
        evidence: Option<crate::broker::consent::DecisionEvidence>,
    ) {
        let remember = evidence.is_some();
        let Some(prompt) = self.pending_capability_prompts.pop_front() else {
            return;
        };
        let capability_id = prompt.capability_id;
        self.trace_capability(
            &capability_id,
            if granted { "allow" } else { "deny" },
            if remember {
                "wasm_prompt_remembered"
            } else {
                "wasm_prompt_session"
            },
        );
        self.capability_ids.insert(capability_id.clone());
        self.session_blocks.remove(&capability_id);
        self.session_grants.remove(&capability_id);
        let stored = remember && self.remember_decision(&capability_id, granted, evidence.as_ref());
        if !stored {
            if granted {
                self.session_grants.insert(capability_id.clone());
            } else {
                self.session_blocks.insert(capability_id.clone());
            }
        }
        if granted {
            self.queue
                .push_back(InputEvent::CapabilityGranted(capability_id.clone()));
            if capability_id == "ai.query" {
                self.dispatch_deferred_ai_queries();
            }
        } else {
            self.queue
                .push_back(InputEvent::CapabilityDenied(capability_id.clone()));
            if capability_id == "ai.query" {
                self.deny_deferred_ai_queries();
            }
        }
        log::info!(
            "wasm capability: decision plugin_id={} capability={} granted={}",
            self.app.plugin_id(),
            guest_text::shown(&capability_id),
            granted
        );
        // `permission_workspace_root` is the plugin's own workspace root — set at
        // launch via `Self::with_broker` — so it doubles as
        // this event's context root with no new lookup. Empty (the
        // pre-launch default) means "not yet known": route global-only.
        let context_root = (!self.permission_workspace_root.as_os_str().is_empty())
            .then_some(self.permission_workspace_root.as_path());
        crate::host::event_log::emit_scoped(
            crate::host::event_log::HostEvent::PermissionDecision {
                plugin_id: self.app.plugin_id().to_string(),
                capability: capability_id,
                granted,
                timestamp: crate::host::event_log::now_timestamp(),
            },
            context_root,
        );
    }

    /// Store a remembered answer as the broker's standing row, its only
    /// home. False when nothing was stored; the caller keeps the answer for
    /// this pane's session only.
    fn remember_decision(
        &self,
        capability_id: &str,
        granted: bool,
        evidence: Option<&crate::broker::consent::DecisionEvidence>,
    ) -> bool {
        let Some(monitor) = &self.monitor else {
            log::error!(
                "wasm capability: {} for {} not remembered: no permission monitor; kept for this pane only",
                guest_text::shown(capability_id),
                self.app.plugin_id()
            );
            return false;
        };
        let choice = if granted { "grant_always" } else { "deny_always" };
        let Some(covered) = evidence.and_then(|e| e.admit(capability_id, choice).ok()) else {
            log::error!(
                "wasm capability: {} for {} not remembered: the prompt's evidence does not cover {choice}; kept for this pane only",
                guest_text::shown(capability_id),
                self.app.plugin_id()
            );
            return false;
        };
        let decision = if granted { Decision::Allow } else { Decision::Deny };
        match monitor.grant_capability_id(
            covered,
            self.app.plugin_id(),
            self.app.origin().package(),
            &self.permission_workspace_root,
            capability_id,
            decision,
        ) {
            Ok(()) => {
                log::info!(
                    "wasm capability: remembered plugin_id={} capability={} granted={granted}",
                    self.app.plugin_id(),
                    guest_text::shown(capability_id)
                );
                true
            }
            Err(error) => {
                log::error!(
                    "wasm capability: {} for {}: {error}; kept for this pane only",
                    guest_text::shown(capability_id),
                    self.app.plugin_id()
                );
                false
            }
        }
    }

    /// Fire any due timers and drain the input queue. `now_ms` is monotonic
    /// elapsed milliseconds since the pane started.
    pub fn tick(&mut self, now_ms: u64) -> wasmtime::Result<()> {
        self.collect_external_inputs();
        self.collect_http_results();
        self.collect_picker_results();
        self.fire_timers(now_ms);
        self.drain(now_ms)?;
        self.pump_audio()?;
        self.ensure_surface(now_ms)
    }

    /// True once a live audio output stream is running. The live pane uses this
    /// to keep requesting repaints so the ring stays topped up.
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Start the host output stream if the guest opened one and it isn't running
    /// yet. A device failure is logged and leaves the pane silent — never fatal.
    fn start_audio(&mut self) {
        if self.audio.is_some() {
            return;
        }
        let Some((handle, rate, channels, buffer_frames)) = self.app.output_stream_config() else {
            return;
        };
        // Ring holds ~8 buffers so a stalled UI thread doesn't underrun audibly.
        let capacity = (buffer_frames.max(1) * channels.max(1) * 8) as usize;
        let ring = Arc::new(ArrayQueue::new(capacity));
        match start_output_stream(rate, channels as u16, Arc::clone(&ring)) {
            Ok(session) => {
                let sample_rate = session.sample_rate;
                let channels = session.channels;
                log::info!(
                    "wasm audio: output stream started (stream {handle}, {sample_rate} Hz, {channels} ch)"
                );
                self.audio = Some(AudioOut {
                    ring,
                    _session: session,
                    handle,
                    sample_rate,
                    channels,
                    buffer_frames,
                    state: 0,
                });
            }
            Err(e) => log::warn!("wasm audio: output stream failed, pane stays silent: {e}"),
        }
    }

    /// Top up the audio ring from the guest's `process-output` while it has room
    /// for at least one more buffer. Runs on the UI thread (which owns the
    /// Store); the cpal callback only pops, so the RT thread never re-enters
    /// wasmtime.
    fn pump_audio(&mut self) -> wasmtime::Result<()> {
        let Some(audio) = self.audio.as_mut() else {
            return Ok(());
        };
        let frame_samples = (audio.buffer_frames * audio.channels) as usize;
        while audio.ring.capacity() - audio.ring.len() >= frame_samples {
            let (samples, next) = self.app.audio_process_output(
                audio.handle,
                audio.buffer_frames,
                audio.channels,
                audio.sample_rate,
                audio.state,
            )?;
            audio.state = next;
            for s in samples {
                if audio.ring.push(s).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Allocate the GPU surface and deliver `surface-ready` the first time the
    /// guest's view declares a surface-node. Idempotent: a no-op once allocated
    /// or when the plugin has no gpu capability.
    fn ensure_surface(&mut self, now_ms: u64) -> wasmtime::Result<()> {
        if self.surface.is_some() || !self.app.has_gpu() {
            return Ok(());
        }
        let tree = self.view()?;
        let Some((logical_w, logical_h)) = first_surface_dims(&tree) else {
            return Ok(());
        };
        // Allocate at physical resolution (stint 0527): the composited rect is
        // `logical` points = `logical × ppp` pixels on screen, so a texture
        // allocated at logical dimensions gets bilinearly upscaled and every
        // HiDPI view pane renders at half resolution. The guest-facing
        // coordinate space stays logical — `surface-ready` reports the
        // guest's declared dimensions, its NDC render passes fill the whole
        // (physical) attachment, and its view tree keeps declaring logical
        // points — so plugin code is untouched.
        let ppp = self.pixels_per_point;
        let width = ((logical_w as f32) * ppp).round().max(1.0) as u32;
        let height = ((logical_h as f32) * ppp).round().max(1.0) as u32;
        let Some(handle) = self.app.alloc_surface(width, height) else {
            return Ok(());
        };
        log::info!(
            "wasm gpu: surface allocated {width}x{height} physical \
             ({logical_w}x{logical_h} logical @ ppp {ppp}) (texture {handle})"
        );
        self.surface = Some(SurfaceState {
            handle,
            width,
            height,
            alloc_ppp: ppp,
        });
        self.queue.push_back(InputEvent::SurfaceReady(SurfaceEvent {
            texture_handle: handle,
            width: logical_w,
            height: logical_h,
        }));
        self.drain(now_ms)
    }

    /// Read the current surface texture back to an RGBA image, if a surface is
    /// allocated. Test-only: pixel assertions in gate tests. Live composition
    /// never blocks the UI thread on a synchronous readback.
    #[cfg(test)]
    pub fn read_surface(&self) -> Option<image::RgbaImage> {
        let s = self.surface.as_ref()?;
        self.app.read_surface(s.handle)
    }

    /// Surface dimensions, if allocated.
    pub fn surface_size(&self) -> Option<(u32, u32)> {
        self.surface.as_ref().map(|s| (s.width, s.height))
    }

    /// sRGB view of the live surface texture for zero-copy egui compositing.
    pub fn surface_srgb_view(&self) -> Option<wgpu::TextureView> {
        let s = self.surface.as_ref()?;
        self.app.surface_srgb_view(s.handle)
    }

    /// Surface readbacks performed by this pane's device (capture path only).
    pub fn surface_readbacks(&self) -> u64 {
        self.app.surface_readbacks()
    }

    /// Queue a nonblocking copy of the live surface for the dedicated-device
    /// fallback (no shared render state to composite into directly).
    pub fn request_surface_readback(&mut self) -> Result<(), String> {
        let handle = self
            .surface
            .as_ref()
            .ok_or_else(|| "no surface allocated".to_string())?
            .handle;
        self.app.request_surface_readback(handle)
    }

    /// Drain the newest completed dedicated-device surface frame, if ready.
    pub fn take_surface_readback(&mut self) -> Option<Result<image::RgbaImage, String>> {
        self.app.take_surface_readback()
    }

    pub fn view(&mut self) -> wasmtime::Result<UiTree> {
        self.app.view()
    }

    /// Route typed-node interactions collected during rendering back into the
    /// guest's normal `update()` loop.
    pub fn apply_render_result(
        &mut self,
        result: RenderResult,
        now_ms: u64,
        epoch: u128,
    ) -> wasmtime::Result<bool> {
        let mut queued = false;
        for handler_id in result.actions {
            log::info!(
                "wasm ui: action handler '{handler_id}'",
                handler_id = guest_text::shown(&handler_id)
            );
            self.queue
                .push_back(InputEvent::UiAction(legacy_action(handler_id)));
            queued = true;
        }
        queued |= !result.selection_changes.is_empty();
        self.queue
            .extend(result.selection_changes.into_iter().map(InputEvent::UiValueChange));
        for action in result.named_actions {
            self.queue.push_back(InputEvent::UiAction(action));
            queued = true;
        }
        for (handler_id, value) in result.value_changes {
            log::info!(
                "wasm ui: value-change handler '{handler_id}'",
                handler_id = guest_text::shown(&handler_id)
            );
            self.queue
                .push_back(InputEvent::UiValueChange(UiValueChangeEvent {
                    handler_id,
                    value,
                }));
            queued = true;
        }
        // Canvas pointer events (click and press/move/release drag samples,
        // stint 0510), already inverted into the plugin's declared canvas space.
        for click in result.canvas_clicks {
            log::info!(
                "wasm ui: mouse ({:.1},{:.1}) button={:?} pressed={}",
                click.x,
                click.y,
                click.button,
                click.pressed
            );
            self.queue.push_back(InputEvent::Mouse(MouseEvent {
                position: Point {
                    x: click.x,
                    y: click.y,
                },
                button: click.button.map(|name| match name {
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    _ => MouseButton::Left,
                }),
                pressed: click.pressed,
                scroll_delta: None,
            }));
            queued = true;
        }
        if queued {
            self.drain(now_ms)?;
        }
        for action in result.targeted_actions {
            queued |= self.deliver_list_action(&action, now_ms, epoch)?;
        }
        Ok(queued)
    }

    fn deliver_list_action(
        &mut self, action: &TargetedAction, now_ms: u64, epoch: u128,
    ) -> wasmtime::Result<bool> {
        self.drain(now_ms)?;
        // The last good view may stay painted over a refused one, so it can
        // name an item the guest no longer offers.
        let event = match self.app.refresh_view() {
            Ok(tree) => action.resolve(&tree, epoch).map_err(|error| error.to_string()),
            Err(ViewFailure::Refused(reason)) => Err(reason),
            Err(ViewFailure::Trapped(error)) => return Err(error),
        };
        match event {
            Ok(event) => {
                self.deliver_ui_input(InputEvent::UiAction(event), now_ms)?;
                Ok(true)
            }
            Err(error) => {
                log::info!("plugin UI action refused: {error}");
                Ok(false)
            }
        }
    }

    pub fn wants_close(&self) -> bool {
        self.wants_close
    }

    /// Earliest pending timer deadline (monotonic ms), if any. The live render
    /// loop uses this to schedule the next repaint so timers fire on time
    /// without busy-polling.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.timers.iter().map(|t| t.next_fire_ms).min()
    }

    /// The cadence the plugin declared for itself: the shortest repeating timer it
    /// registered. A surface plugin drives its simulation off a repeating timer, so
    /// that interval *is* its requested frame rate — the host's `FrameClock`
    /// paces to it rather than a construction-time constant. `None` when the plugin
    /// declared no repeating timer, which leaves the clock at its default.
    ///
    /// `set-timer` is the general timer API, so this reads a cadence out of a
    /// signal that is not exclusively about frames: a surface plugin whose *only*
    /// repeating timer is a slow status poll gets paced at that poll rate. That
    /// is the honest reading of what the plugin asked to be woken at — and input
    /// still forces an immediate repaint of its own accord — but a dedicated
    /// frame-cadence signal in the WIT world would say it outright. Adding one
    /// is an ABI change, deliberately out of scope for stint 0552.
    pub fn declared_frame_interval(&self) -> Option<Duration> {
        self.timers
            .iter()
            .filter(|t| t.repeat && t.delay_ms > 0)
            .map(|t| t.delay_ms)
            .min()
            .map(|ms| Duration::from_millis(ms as u64))
    }

    pub fn take_title(&mut self) -> Option<String> {
        self.pending_title.take()
    }

    pub fn take_status(&mut self) -> Option<String> {
        self.pending_status.take()
    }

    pub fn take_host_effects(&mut self) -> Vec<WasmHostEffect> {
        self.pending_host_effects.drain(..).collect()
    }

    pub fn complete_host_effect(&mut self, event: InputEvent) {
        self.queue.push_back(event);
    }

    fn fire_timers(&mut self, now_ms: u64) {
        let mut fired: Vec<u32> = Vec::new();
        self.timers.retain_mut(|t| {
            if now_ms >= t.next_fire_ms {
                fired.push(t.id);
                if t.repeat {
                    t.next_fire_ms = now_ms + t.delay_ms as u64;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
        for id in fired {
            self.queue.push_back(InputEvent::TimerFired(id));
        }
    }

    fn collect_http_results(&mut self) {
        while let Ok(event) = self.http_rx.try_recv() {
            self.queue.push_back(event);
        }
    }

    fn drain(&mut self, now_ms: u64) -> wasmtime::Result<()> {
        while let Some(event) = self.queue.pop_front() {
            let effects = self.app.update(&event)?;
            for e in effects {
                self.exec(e, now_ms);
            }
        }
        Ok(())
    }

    fn exec(&mut self, effect: Effect, now_ms: u64) {
        match effect {
            Effect::GetSystemStats => {
                let stats = self.stats.read();
                self.queue.push_back(InputEvent::SystemStatsResult(stats));
            }
            Effect::SetTimer(_) | Effect::CancelTimer(_) if !self.admit_use("timer") => {
                let name = if matches!(effect, Effect::SetTimer(_)) {
                    "set_timer"
                } else {
                    "cancel_timer"
                };
                log::info!(
                    "plugin::{}: {name} denied: missing capability timer",
                    guest_text::shown(self.app.plugin_id())
                );
            }
            Effect::SetTimer(t) => {
                let next_fire_ms = now_ms + t.delay_ms as u64;
                if let Some(existing) = self.timers.iter_mut().find(|x| x.id == t.id) {
                    existing.delay_ms = t.delay_ms;
                    existing.repeat = t.repeat;
                    existing.next_fire_ms = next_fire_ms;
                } else {
                    self.timers.push(Timer {
                        id: t.id,
                        delay_ms: t.delay_ms,
                        repeat: t.repeat,
                        next_fire_ms,
                    });
                }
            }
            Effect::CancelTimer(id) => {
                self.timers.retain(|t| t.id != id);
            }
            Effect::SetTitle(title) => {
                self.pending_title = Some(guest_text::guest_line(
                    self.app.plugin_id(),
                    "title",
                    &title,
                    guest_text::MAX_TITLE_CHARS,
                ));
            }
            Effect::SetStatus(status) => {
                self.pending_status = Some(status);
            }
            Effect::CloseSelf => {
                self.wants_close = true;
            }
            Effect::RequestCapability(cap) => {
                self.request_capability(cap);
            }
            Effect::FileRead(req) => {
                log::info!("wasm fs: file-read {}", guest_text::shown(&req.path));
                let result = self.read_file(req);
                if result.is_err() {
                    self.reask_scopes("fs:read:");
                }
                self.queue.push_back(InputEvent::FileReadResult(result));
            }
            Effect::FileWrite(req) => {
                log::info!("wasm fs: file-write {}", guest_text::shown(&req.path));
                let result = self.write_file(req);
                if result.is_err() {
                    self.reask_scopes("fs:write:");
                }
                self.queue.push_back(InputEvent::FileWriteResult(result));
            }
            Effect::HttpFetch(req) => {
                log::info!(
                    "wasm net: {} {}",
                    guest_text::shown(&req.method),
                    guest_text::shown(&req.url)
                );
                self.fetch_http(req);
            }
            Effect::AiQuery(req) => {
                log::info!("wasm ai: ai-query {}", guest_text::shown(&req.request_id));
                self.handle_ai_query(req);
            }
            Effect::DeclareEventStreams(req) => {
                log::info!("wasm events: declare {} stream(s)", req.streams.len());
                match Self::declare_request(req) {
                    Ok(request) => self.request_event_publish(request),
                    Err(error) => self
                        .queue
                        .push_back(InputEvent::DeclareEventStreamsResult(Err(error))),
                }
            }
            Effect::EmitEvent(req) => {
                log::info!("wasm events: emit '{}'", guest_text::shown(&req.event));
                match Self::emit_request(req) {
                    Ok(request) => self.request_event_publish(request),
                    Err(error) => self.queue.push_back(InputEvent::EmitEventResult(Err(error))),
                }
            }
            Effect::SubscribeEventStreams(req) => self.subscribe_event_streams(req),
            Effect::UnsubscribeEventStreams(req) => self.unsubscribe_event_streams(req),
            Effect::DeclareTools(req) => self.declare_tools(req),
            Effect::ToolResult(req) => self.tool_result(req),
            Effect::ClipboardRead => {
                self.queue_host_effect("clipboard.read", WasmHostEffect::ClipboardRead, |err| {
                    InputEvent::ClipboardReadResult(Err(err))
                })
            }
            Effect::ClipboardWrite(text) => self.queue_host_effect(
                "clipboard.write",
                WasmHostEffect::ClipboardWrite { text },
                |err| InputEvent::ClipboardWriteResult(Err(err)),
            ),
            Effect::Notify(req) => self.queue_host_effect(
                "notify",
                WasmHostEffect::Notify {
                    title: guest_text::guest_line(
                        self.app.plugin_id(),
                        "notification title",
                        &req.title,
                        guest_text::MAX_TITLE_CHARS,
                    ),
                    body: guest_text::guest_paragraph(
                        self.app.plugin_id(),
                        "notification body",
                        &req.body,
                        guest_text::MAX_LINE_CHARS,
                    ),
                    icon: req.icon,
                },
                |err| InputEvent::NotifyResult(Err(err)),
            ),
            Effect::Spawn(req) => self.queue_host_effect(
                "spawn.plugin",
                WasmHostEffect::Spawn {
                    plugin_id: req.plugin_id,
                    layout: req.layout,
                    args: req.args,
                },
                |err| InputEvent::SpawnResult(Err(err)),
            ),
            Effect::OpenFilePicker(req) => {
                log::info!(
                    "wasm picker: open-file-picker request_id={} mode={:?} multiple={} filter={:?}",
                    guest_text::shown(&req.request_id),
                    req.mode,
                    req.multiple,
                    guest_text::shown_list(&req.filter)
                );
                self.open_file_picker(req);
            }
        }
    }

    /// Service one `open-file-picker` effect (stint 0508). The dialog (or
    /// scripted queue) runs on a background thread; the outcome re-enters the
    /// pane through `picker_rx` in `collect_picker_results`, where the picked
    /// paths become fs grants before `file-picked` reaches the guest.
    fn open_file_picker(&mut self, req: OpenFilePickerEffect) {
        if !self.admit_use("fs.pick") {
            log::info!(
                "wasm picker: request {} denied: missing capability fs.pick",
                guest_text::shown(&req.request_id)
            );
            self.queue
                .push_back(InputEvent::FilePickCancelled(req.request_id));
            return;
        }
        let is_folder = matches!(req.mode, WitFilePickerMode::Folder);
        let request = FilePickRequest {
            filter: req.filter,
            multiple: req.multiple,
            mode: match req.mode {
                WitFilePickerMode::Open => plexi_protocol::FilePickerMode::Open,
                WitFilePickerMode::Folder => plexi_protocol::FilePickerMode::Folder,
                WitFilePickerMode::Save => plexi_protocol::FilePickerMode::Save,
            },
        };
        let picker = Arc::clone(&self.picker);
        let tx = self.picker_tx.clone();
        std::thread::spawn(move || {
            let outcome = picker.pick(&request);
            let _ = tx.send((req.request_id, is_folder, outcome));
        });
    }

    /// Drain finished picker requests: register grants for picked paths, then
    /// queue the guest-facing event. Cancellation creates no grant and leaves
    /// no request state behind.
    fn collect_picker_results(&mut self) {
        while let Ok((request_id, is_folder, outcome)) = self.picker_rx.try_recv() {
            match outcome {
                FilePickOutcome::Picked(paths) => {
                    let mut granted = Vec::new();
                    for path in paths {
                        match self.picked.grant_picked_path(&path, is_folder) {
                            Ok(resolved) => {
                                log::info!(
                                    "wasm picker: fs grant registered for picked path {}",
                                    resolved.display()
                                );
                                granted.push(resolved.display().to_string());
                            }
                            Err(error) => {
                                log::error!(
                                    "wasm picker: picked path {} not granted: {error}",
                                    path.display()
                                );
                            }
                        }
                    }
                    if granted.is_empty() {
                        log::error!(
                            "wasm picker: pick {request_id}: no picked path could be granted; cancelling", request_id = guest_text::shown(&request_id)
                        );
                        self.queue
                            .push_back(InputEvent::FilePickCancelled(request_id));
                    } else {
                        self.queue
                            .push_back(InputEvent::FilePicked(FilePickedEvent {
                                request_id,
                                paths: granted,
                            }));
                    }
                }
                FilePickOutcome::Cancelled => {
                    log::info!(
                        "wasm picker: pick {request_id} cancelled",
                        request_id = guest_text::shown(&request_id)
                    );
                    self.queue
                        .push_back(InputEvent::FilePickCancelled(request_id));
                }
            }
        }
    }

    fn queue_host_effect(
        &mut self,
        capability_id: &str,
        effect: WasmHostEffect,
        denied: impl FnOnce(String) -> InputEvent,
    ) {
        let granted = self.admit_use(capability_id);
        if granted {
            log::info!(
                "wasm effect: plugin_id={} capability={} queued",
                self.app.plugin_id(),
                guest_text::shown(capability_id)
            );
            self.pending_host_effects.push_back(effect);
        } else {
            log::info!(
                "wasm effect: denied plugin_id={} capability={capability_id}",
                self.app.plugin_id(),
                capability_id = guest_text::shown(capability_id)
            );
            self.queue
                .push_back(denied(format!("capability '{capability_id}' is required")));
        }
    }

    fn request_capability(&mut self, capability_id: String) {
        log::info!(
            "wasm capability: request plugin_id={} capability={}",
            self.app.plugin_id(),
            guest_text::shown(&capability_id)
        );
        self.capability_ids.insert(capability_id.clone());
        match self.live_decision(&capability_id) {
            (Some(Decision::Allow), mechanism) => {
                self.trace_capability(&capability_id, "allow", mechanism);
                self.queue
                    .push_back(InputEvent::CapabilityGranted(capability_id));
                return;
            }
            (Some(Decision::Deny), mechanism) => {
                self.trace_capability(&capability_id, "deny", mechanism);
                self.queue
                    .push_back(InputEvent::CapabilityDenied(capability_id));
                return;
            }
            _ => {}
        }
        self.trace_capability(&capability_id, "ask", "wasm_queue");
        if self
            .pending_capability_prompts
            .iter()
            .any(|prompt| prompt.capability_id == capability_id)
        {
            return;
        }
        self.pending_capability_prompts
            .push_back(WasmCapabilityPrompt {
                request_id: crate::broker::consent::next_consent_request_id(),
                capability_id,
            });
    }

    /// The file and network scopes allowed at this moment: each scoped id
    /// the pane knows is decided live, and picked paths count only while
    /// `fs.pick` is allowed.
    fn live_access(&self) -> WasmAccessPolicy {
        let mut access = self.access.clone();
        if self.allows("fs.pick") {
            access.extend(&self.picked);
        }
        for capability_id in &self.capability_ids {
            let scoped = capability_id.starts_with("fs:read:")
                || capability_id.starts_with("fs:write:")
                || capability_id.starts_with("net:fetch:");
            if !scoped || !self.allows(capability_id) {
                continue;
            }
            if let Some(path) = capability_id.strip_prefix("fs:read:") {
                access.grant_fs_read_root(PathBuf::from(path));
            } else if let Some(path) = capability_id.strip_prefix("fs:write:") {
                access.grant_fs_write_root(PathBuf::from(path));
            } else if let Some(host) = capability_id.strip_prefix("net:fetch:") {
                access.grant_net_host(host);
            }
        }
        access
    }

    /// The decision on `capability_id` at this use, and where it came from.
    /// A standing broker denial wins; then this pane's session-only answer;
    /// then a standing broker allow. A stored ask, or nothing, is undecided.
    fn live_decision(&self, capability_id: &str) -> (Option<Decision>, &'static str) {
        let stored = self.monitor.as_ref().and_then(|monitor| {
            monitor.capability_decision(
                self.app.plugin_id(),
                self.app.origin().package(),
                &self.permission_workspace_root,
                capability_id,
            )
        });
        if stored == Some(Decision::Deny) {
            (Some(Decision::Deny), "grant_store")
        } else if self.session_blocks.contains(capability_id) {
            (Some(Decision::Deny), "wasm_session")
        } else if self.session_grants.contains(capability_id) {
            (Some(Decision::Allow), "wasm_session")
        } else if stored == Some(Decision::Allow) {
            (Some(Decision::Allow), "grant_store")
        } else {
            (None, "wasm_undecided")
        }
    }

    fn allows(&self, capability_id: &str) -> bool {
        self.live_decision(capability_id).0 == Some(Decision::Allow)
    }

    /// Admit one use of `capability_id`, tracing the live decision. Each
    /// refusal is traced at info. An undecided id the pane already knows
    /// (declared or requested) asks again, so a person can restore what a
    /// revoke or reset took from an open pane; an id never asked for is
    /// refused without a prompt, as before.
    fn admit_use(&mut self, capability_id: &str) -> bool {
        let (decision, mechanism) = self.live_decision(capability_id);
        let granted = decision == Some(Decision::Allow);
        self.trace_capability(capability_id, if granted { "allow" } else { "deny" }, mechanism);
        if !granted {
            log::info!(
                "wasm capability: refused plugin_id={} capability={} mechanism={mechanism}",
                self.app.plugin_id(),
                guest_text::shown(capability_id)
            );
            if decision.is_none() && self.capability_ids.contains(capability_id) {
                self.request_capability(capability_id.to_string());
            }
        }
        granted
    }

    /// After a refused use of a file or network scope, ask again for each
    /// known scope id of that kind that is undecided now (revoked or reset
    /// while the pane was open). The refused use itself is not retried.
    fn reask_scopes(&mut self, prefix: &str) {
        let mut undecided: Vec<String> = self
            .capability_ids
            .iter()
            .filter(|id| id.starts_with(prefix) && self.live_decision(id).0.is_none())
            .cloned()
            .collect();
        undecided.sort();
        for capability_id in undecided {
            self.request_capability(capability_id);
        }
    }

    /// The requesting principal of this pane's runtime checks: its plugin and,
    /// once placed, its pane.
    fn principal(&self) -> crate::broker::principal::Principal {
        crate::broker::principal::Principal::plugin_in_pane(self.app.plugin_id(), self.pane_id)
    }

    fn trace_capability(&self, capability_id: &str, decision: &str, mechanism: &str) {
        crate::broker::principal::AdmissionTrace {
            principal: &self.principal(),
            effect: capability_id,
            resource_class: "capability",
            decision,
            mechanism,
            call_id: "",
            outcome_ref: "",
        }
        .emit();
    }

    fn handle_ai_query(&mut self, req: AiQueryEffect) {
        let (decision, mechanism) = self.live_decision("ai.query");
        if decision == Some(Decision::Allow) {
            self.trace_capability("ai.query", "allow", mechanism);
            self.dispatch_ai_query(req);
            return;
        }
        if decision == Some(Decision::Deny) {
            self.trace_capability("ai.query", "deny", mechanism);
            log::info!(
                "wasm capability: refused plugin_id={} capability=ai.query mechanism={mechanism}",
                self.app.plugin_id()
            );
            self.queue_ai_denied(req.request_id, "capability denied: ai.query blocked");
            return;
        }
        if self.deferred_ai_queries.len() >= 16 {
            self.trace_capability("ai.query", "deny", "wasm_queue_full");
            self.queue_ai_denied(
                req.request_id,
                "capability withheld: too many deferred ai.query requests pending consent",
            );
            return;
        }
        self.request_capability("ai.query".to_string());
        self.deferred_ai_queries.push_back(req);
    }

    fn dispatch_deferred_ai_queries(&mut self) {
        let deferred = std::mem::take(&mut self.deferred_ai_queries);
        for req in deferred {
            self.dispatch_ai_query(req);
        }
    }

    fn deny_deferred_ai_queries(&mut self) {
        let deferred = std::mem::take(&mut self.deferred_ai_queries);
        for req in deferred {
            self.queue_ai_denied(req.request_id, "capability denied: ai.query");
        }
    }

    fn queue_ai_denied(&mut self, request_id: String, message: &str) {
        self.queue
            .push_back(InputEvent::AiResponse(AiResponseEvent {
                request_id,
                content: None,
                tokens_in: 0,
                tokens_out: 0,
                error: Some(message.to_string()),
            }));
    }

    fn dispatch_ai_query(&mut self, req: AiQueryEffect) {
        let request_id = req.request_id;
        let query = super::plugin_ai_query::PluginAiQuery {
            plugin_id: self.app.plugin_id().to_string(),
            system: req.system,
            messages: req
                .messages
                .into_iter()
                .map(|msg| ProtocolAiMessage {
                    role: msg.role,
                    content: msg.content,
                })
                .collect(),
        };
        let chunk_tx = self.http_tx.clone();
        let chunk_request_id = request_id.clone();
        let on_delta: super::plugin_ai_query::OnDelta = Box::new(move |d| {
            let event = match d {
                crate::plexi_ai::turn_loop::TurnDelta::Text(text) => {
                    InputEvent::AiStreamChunk(AiStreamChunkEvent {
                        request_id: chunk_request_id.clone(),
                        delta: text.to_string(),
                        reasoning: None,
                        done: false,
                    })
                }
                crate::plexi_ai::turn_loop::TurnDelta::Reasoning(reasoning) => {
                    InputEvent::AiStreamChunk(AiStreamChunkEvent {
                        request_id: chunk_request_id.clone(),
                        delta: String::new(),
                        reasoning: Some(reasoning.to_string()),
                        done: false,
                    })
                }
                // App-facing `ai.query` streams carry only text and
                // reasoning; tool-call generation progress drives the
                // assistant transcript, not plugin protocol events.
                crate::plexi_ai::turn_loop::TurnDelta::ToolCallProgress { .. } => return,
            };
            if let Err(e) = chunk_tx.send(event) {
                log::warn!("wasm ai: stream receiver dropped: {e}");
            }
        });
        let tx = self.http_tx.clone();
        let done_request_id = request_id.clone();
        let deliver: super::plugin_ai_query::Deliver = Box::new(move |response| {
            let _ = tx.send(InputEvent::AiStreamChunk(AiStreamChunkEvent {
                request_id: done_request_id.clone(),
                delta: String::new(),
                reasoning: None,
                done: true,
            }));
            let _ = tx.send(InputEvent::AiResponse(AiResponseEvent {
                request_id: done_request_id,
                content: response.content,
                tokens_in: response.tokens_in,
                tokens_out: response.tokens_out,
                error: response.error,
            }));
        });
        let call = super::plugin_ai_query::CallId::next();
        if let Err(error) = super::plugin_ai_query::spawn(
            Arc::clone(&self.ai_broker),
            call,
            query,
            on_delta,
            deliver,
        ) {
            log::error!(
                "wasm ai: plugin {} call {call}: worker thread spawn failed: {error}",
                self.app.plugin_id()
            );
            self.queue_ai_denied(
                request_id,
                &format!("ai.query: worker thread spawn failed: {error}"),
            );
        }
    }

    /// Hand a declare or emit to the host, which answers through
    /// `queue_outbound_event` like any host request.
    fn request_event_publish(&mut self, request: plexi_protocol::HostRequest) {
        self.event_requests
            .push(crate::app::view_trait::ViewCommand::PluginEventRequest {
                request,
                pane_id: None,
            });
    }

    fn declare_request(
        req: DeclareEventStreamsEffect,
    ) -> Result<plexi_protocol::HostRequest, String> {
        let mut streams = Vec::with_capacity(req.streams.len());
        for stream in req.streams {
            let schema = serde_json::from_str::<serde_json::Value>(&stream.schema_json)
                .map_err(|e| format!("declare_event_streams: invalid schema json: {e}"))?;
            streams.push(ProtocolEventStreamDecl {
                name: stream.name,
                schema,
                description: stream.description,
            });
        }
        Ok(plexi_protocol::HostRequest::DeclareEventStreams { streams })
    }

    fn emit_request(req: EmitEventEffect) -> Result<plexi_protocol::HostRequest, String> {
        let payload = match req.payload_json {
            Some(json) => Some(
                serde_json::from_str::<serde_json::Value>(&json)
                    .map_err(|e| format!("emit_event: invalid payload json: {e}"))?,
            ),
            None => None,
        };
        let actor = parse_enum::<PluginEventActor>("plugin event actor", &req.actor)?;
        let suggested_trigger = req
            .suggested_trigger
            .as_deref()
            .map(|raw| parse_enum::<TriggerMode>("trigger mode", raw))
            .transpose()?;
        Ok(plexi_protocol::HostRequest::EmitEvent {
            event: req.event,
            actor,
            actor_id: req.actor_id,
            caused_by: req.caused_by,
            summary: req.summary,
            resource_id: req.resource_id,
            resource_scope: req.resource_scope,
            revision_after: req.revision_after,
            payload,
            state_ref: req.state_ref,
            revision_before: req.revision_before,
            rollback_token: req.rollback_token,
            changed_resources: req.changed_resources,
            suggested_trigger,
        })
    }

    fn subscribe_event_streams(&mut self, req: SubscribeEventStreamsEffect) {
        let payload_mode =
            parse_enum::<plexi_protocol::PayloadMode>("payload mode", &req.payload_mode);
        let trigger_mode = parse_enum::<TriggerMode>("trigger mode", &req.trigger_mode);
        match (payload_mode, trigger_mode) {
            (Ok(payload_mode), Ok(trigger_mode)) => {
                log::info!(
                    "wasm events: subscribe plugin_id={} publisher={} streams={:?}",
                    self.app.plugin_id(),
                    guest_text::shown(&req.plugin_id),
                    guest_text::shown_list(&req.event_names)
                );
                self.pending_host_effects
                    .push_back(WasmHostEffect::SubscribeEvents {
                        request_id: req.request_id,
                        plugin_id: req.plugin_id,
                        event_names: req.event_names,
                        payload_mode,
                        trigger_mode,
                        resource_id: req.resource_id,
                    });
            }
            (Err(error), _) | (_, Err(error)) => {
                self.queue.push_back(InputEvent::EventSubscriptionResult(
                    EventSubscriptionResultEvent {
                        request_id: req.request_id,
                        subscription_id: None,
                        error: Some(error),
                    },
                ));
            }
        }
    }

    fn unsubscribe_event_streams(&mut self, req: UnsubscribeEventStreamsEffect) {
        log::info!(
            "wasm events: unsubscribe plugin_id={} subscription={}",
            self.app.plugin_id(),
            guest_text::shown(&req.subscription_id)
        );
        self.pending_host_effects
            .push_back(WasmHostEffect::UnsubscribeEvents {
                request_id: req.request_id,
                subscription_id: req.subscription_id,
            });
    }

    fn declare_tools(&mut self, req: DeclareToolsEffect) {
        let parsed = req
            .tools
            .into_iter()
            .map(|tool| {
                let input_schema =
                    serde_json::from_str(&tool.input_schema_json).map_err(|error| {
                        format!("tool '{}': invalid input schema: {error}", tool.name)
                    })?;
                let output_schema =
                    serde_json::from_str(&tool.output_schema_json).map_err(|error| {
                        format!("tool '{}': invalid output schema: {error}", tool.name)
                    })?;
                Ok(plexi_protocol::AiTool {
                    name: tool.name,
                    description: tool.description,
                    input_schema,
                    output_schema,
                    timeout_ms: tool.timeout_ms,
                    read_only: tool.read_only,
                })
            })
            .collect::<Result<Vec<_>, String>>();
        match parsed {
            Ok(tools) => {
                log::info!(
                    "wasm tools: plugin_id={} declared {} tool(s)",
                    self.app.plugin_id(),
                    tools.len()
                );
                self.pending_host_effects
                    .push_back(WasmHostEffect::DeclareTools { tools });
            }
            Err(error) => self
                .queue
                .push_back(InputEvent::DeclareToolsResult(Err(error))),
        }
    }

    fn tool_result(&mut self, req: ToolResultEffect) {
        log::info!(
            "wasm tools: plugin_id={} completed call_id={}",
            self.app.plugin_id(),
            guest_text::shown(&req.call_id)
        );
        self.pending_host_effects
            .push_back(WasmHostEffect::ToolResult {
                call_id: req.call_id,
                output_json: req.output_json,
                error: req.error,
                error_code: None,
            });
    }

    fn scoped_path(
        &self,
        access: FsAccess,
        path: &str,
        require_existing_file: bool,
    ) -> Result<PathBuf, String> {
        let raw = Path::new(path);
        if raw
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(format!("path not allowed: {path}"));
        }
        let scopes = self.live_access();
        let full = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            let root = scopes
                .first_root(access)
                .ok_or_else(|| "no filesystem scope granted".to_string())?;
            root.join(raw)
        };
        let resolved = if require_existing_file {
            std::fs::canonicalize(&full).map_err(|e| format!("resolve {}: {e}", full.display()))?
        } else {
            canonicalize_for_create(&full)?
        };
        if scopes.is_allowed_path(access, &resolved) {
            refuse_host_owned(&resolved, path)?;
            Ok(resolved)
        } else {
            log::info!(
                "wasm fs: refused plugin_id={} path outside the scope allowed now",
                self.app.plugin_id()
            );
            Err(format!("path outside granted scope: {}", full.display()))
        }
    }

    fn read_file(&self, req: FileReadEffect) -> Result<Vec<u8>, String> {
        let path = self.scoped_path(FsAccess::Read, &req.path, true)?;
        let bytes = std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        if bytes.len() > crate::host::MAX_FILE_IO_BYTES {
            return Err(format!(
                "read {}: file is {} bytes, over the {}-byte per-call file I/O limit",
                path.display(),
                bytes.len(),
                crate::host::MAX_FILE_IO_BYTES
            ));
        }
        Ok(bytes)
    }

    fn write_file(&self, req: FileWriteEffect) -> Result<(), String> {
        let path = self.scoped_path(FsAccess::Write, &req.path, false)?;
        if req.content.len() > crate::host::MAX_FILE_IO_BYTES {
            return Err(format!(
                "write {}: payload is {} bytes, over the {}-byte per-call file I/O limit",
                path.display(),
                req.content.len(),
                crate::host::MAX_FILE_IO_BYTES
            ));
        }
        // Create intermediate directories inside a folder grant so a guest can
        // lay down a nested asset (e.g. a project bundle's `media/` folder)
        // without a separate mkdir affordance. Only directories strictly below
        // a granted write root are created: a save-*file* grant (root == the
        // file) never has its path materialised as a directory tree.
        if let Some(parent) = path.parent() {
            if self.live_access().is_within_write_dir(parent) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("write {}: create parent dir: {e}", path.display()))?;
            }
        }
        std::fs::write(&path, req.content).map_err(|e| format!("write {}: {e}", path.display()))
    }

    fn fetch_http(&mut self, req: HttpFetchEffect) {
        if let Err(e) = self.live_access().allows_host(&req.url) {
            log::warn!("wasm net: denied {}: {e}", guest_text::shown(&req.url));
            self.reask_scopes("net:fetch:");
            self.queue_denied_http(e);
            return;
        }
        let net = Arc::clone(&self.net);
        let tx = self.http_tx.clone();
        let headers: HashMap<String, String> = req.headers.into_iter().collect();
        let body = req
            .body
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        spawn_http_fetch_worker(net, req.method, req.url, headers, body, move |response| {
            let _ = tx.send(InputEvent::HttpResponse(host_http_to_wit(response)));
        });
    }

    fn queue_denied_http(&mut self, message: String) {
        self.queue
            .push_back(InputEvent::HttpResponse(WitHttpResponse {
                status: 403,
                headers: vec![("x-plexi-error".to_string(), "capability-denied".to_string())],
                body: message.into_bytes(),
            }));
    }
}

/// Shared background HTTP worker dispatcher for WASM and Python guest runtimes.
pub(crate) fn spawn_http_fetch_worker(
    net: Arc<dyn NetService>,
    method: String,
    url: String,
    headers: HashMap<String, String>,
    body: Option<String>,
    on_done: impl FnOnce(HostHttpResponse) + Send + 'static,
) {
    std::thread::spawn(move || {
        let response = net.http(
            &method,
            &url,
            &headers,
            body.as_deref(),
            crate::host::services::DEFAULT_MAX_HTTP_BODY_BYTES,
        );
        on_done(response);
    });
}

fn host_http_to_wit(response: HostHttpResponse) -> WitHttpResponse {
    let mut headers = Vec::new();
    for (name, values) in response.response_headers {
        for value in values {
            headers.push((name.clone(), value));
        }
    }
    if response.truncated {
        // The WIT response has no truncation field; surface the cut honestly
        // instead of letting a capped body read as the full document.
        headers.push(("x-plexi-body-truncated".to_string(), "true".to_string()));
    }
    let body = match response.error {
        Some(err) if response.body.is_empty() => err.into_bytes(),
        Some(err) => format!("{}\n{}", response.body, err).into_bytes(),
        None => response.body.into_bytes(),
    };
    WitHttpResponse {
        status: response.status,
        headers,
        body,
    }
}

// ─── Live adapter ───────────────────────────────────────────────────────────
//
// `LiveWasmPane` bridges the time-injected, headless [`WasmPane`] to the host's
// live egui render loop. It owns the monotonic clock (so `WasmPane` stays pure
// and testable), runs `init` lazily on the first frame once the pane size is
// known, translates egui key input into guest `InputEvent`s using the host's
// printable-vs-named key split, and renders the guest's view
// tree each frame. A fatal guest/runtime error is captured and shown in place
// rather than propagated — a misbehaving WASM plugin must never crash the host.

pub struct LiveWasmPane {
    inner: WasmPane,
    /// Consent input guard for this pane's capability prompt (stint 1498).
    capability_guard: crate::broker::consent::ConsentGuard,
    started: Instant,
    spawn_name: String,
    title: Option<String>,
    pending_init: Option<StateSnapshot>,
    error: Option<String>,
    pub(crate) failures: super::plugin_failure::PluginFailures,
    view_before_reload: Option<UiTree>,
    last_view_refusal: Option<(u64, String)>,
    /// Concatenated text of the last rendered view tree. Lets the headless
    /// scene runner assert on rendered content without re-entering the guest.
    #[cfg(test)]
    last_text: String,
    /// Monotonic generation of the tree handed to the renderer. This runtime
    /// re-evaluates `view()` every frame, so every painted tree is genuinely
    /// new; the counter is what host-owned edit buffers reconcile against
    /// (stint 0720).
    tree_seq: u64,
    /// Runtime-neutral semantics retained from the last committed guest tree.
    semantic_state: crate::host::pane::SemanticPaneState,
    list_selections: ListSelections,
    /// Launch epoch every node ref this pane mints is bound to
    /// (`crate::host::node_ref`), so a ref never outlives its pane.
    epoch: u128,
    /// A text input a node activation asked to focus; claimed on the next
    /// paint if the ref still resolves on the tree being painted.
    focus_request: Option<crate::host::node_ref::NodeRef>,
    /// egui texture id of the guest surface, registered once into the host's
    /// shared renderer and sampled live (zero-copy). `None` until first present
    /// or when no shared device exists (headless).
    surface_id: Option<egui::TextureId>,
    /// Dimensions backing `surface_id`; a change forces re-registration.
    surface_dims: Option<(u32, u32)>,
    /// Readback fallback: an egui texture re-uploaded each frame when no shared
    /// wgpu device is available (eframe built without the wgpu backend). The
    /// slow path the zero-copy registration replaces; kept for resilience.
    fallback_tex: Option<egui::TextureHandle>,
    /// Host-owned fixed-timestep pacing for the surface.
    clock: super::wasm_frame::FrameClock,
    /// Host-owned wall-clock metrics. Plugins display these; they never invent FPS.
    telemetry: super::wasm_frame::FrameTelemetry,
    /// Wall-clock instant of the previous presented frame, for interval metrics.
    last_present: Option<Instant>,
    /// Guest clock for a surface pane, advanced only by whole fixed timesteps
    /// the [`FrameClock`](super::wasm_frame::FrameClock) granted. `None` until
    /// the first surface step anchors it to pane-elapsed time. Kept in
    /// nanoseconds because the grid is not a whole number of milliseconds — at
    /// 60 Hz, truncating each 16.666 ms step to 16 ms would bleed 40 ms of guest
    /// time per real second.
    sim_ns: Option<u64>,
    /// Launch arguments (`plexi view open <path> -- <args>`), forwarded to the
    /// guest's `init` as its argv. Empty for palette/registry launches.
    launch_args: Vec<String>,
}

impl LiveWasmPane {
    /// Who this pane's component is, as admission verified it when it
    /// started (stint 1733).
    pub(crate) fn origin(&self) -> &crate::host::plugin_admission::GuestOrigin {
        self.inner.origin()
    }

    /// Build a live pane. `init` is deferred to the first `ui` call, when the
    /// egui region size is known. `snapshot` is the persisted state to restore.
    pub fn new(
        inner: WasmPane,
        spawn_name: impl Into<String>,
        snapshot: StateSnapshot,
        launch_args: Vec<String>,
    ) -> Self {
        LiveWasmPane {
            inner,
            started: Instant::now(),
            capability_guard: Default::default(),
            spawn_name: spawn_name.into(),
            title: None,
            pending_init: Some(snapshot),
            error: None,
            failures: Default::default(),
            view_before_reload: None,
            last_view_refusal: None,
            #[cfg(test)]
            last_text: String::new(),
            tree_seq: 0,
            semantic_state: crate::host::pane::SemanticPaneState::empty("wasm"),
            list_selections: ListSelections::default(),
            epoch: uuid::Uuid::new_v4().as_u128(),
            focus_request: None,
            surface_id: None,
            surface_dims: None,
            fallback_tex: None,
            clock: super::wasm_frame::FrameClock::new(60),
            telemetry: super::wasm_frame::FrameTelemetry::new(240),
            last_present: None,
            sim_ns: None,
            launch_args,
        }
    }

    /// Enough launch context to relaunch this exact WASM component through
    /// the normal open path on a workspace restore (stint 0680): the entry
    /// its origin names.
    pub(crate) fn launch_spec(&self) -> crate::workspace::SavedViewLaunch {
        crate::workspace::SavedViewLaunch::Wasm {
            wasm_path: self.origin().entry().to_path_buf(),
            args: self.launch_args.clone(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// The clock the guest sees: the host's fixed grid once a surface pane has
    /// started stepping, wall time otherwise. Every path that hands the guest a
    /// timestamp goes through here, so a timer can never be armed in one domain
    /// and fired in another.
    fn guest_now_ms(&self) -> u64 {
        self.sim_ns
            .map(|ns| ns / 1_000_000)
            .unwrap_or_else(|| self.now_ms())
    }

    /// Advance a surface pane by the host's fixed timestep, returning the guest
    /// clock afterwards and the step the clock granted.
    ///
    /// This is the whole host-owned pacing contract in one place: retarget the
    /// clock at the cadence the plugin declared, ask it how many fixed sim steps
    /// this repaint is owed, run exactly that many, and discard the remainder it
    /// refused to grant. A dropped step is skipped, never banked and replayed
    /// later — that is what keeps a long stall from spiralling.
    ///
    /// Dropped *time*, however, still advances the guest clock. The guest gets
    /// one clock, quantised to the fixed grid but tracking wall time to within a
    /// step; a stalled pane skips simulation rather than falling permanently
    /// behind. Letting it lag instead would split the pane into two clock
    /// domains — timers armed from `background_tick`/`dispatch_ui_action` run on
    /// wall time — and those timers would then fire a whole stall late.
    fn step_surface(
        &mut self,
        now_inst: Instant,
        wall_ms: u64,
    ) -> wasmtime::Result<(u64, super::wasm_frame::FrameStep)> {
        let declared = self.inner.declared_frame_interval();
        let before = self.clock.target_interval();
        self.clock.retarget(declared);
        if self.clock.target_interval() != before {
            log::info!(
                "plugin::{}: surface frame clock retargeted {}ms -> {}ms ({})",
                self.spawn_name,
                before.as_millis(),
                self.clock.target_interval().as_millis(),
                if declared.is_some() {
                    "plugin-declared cadence"
                } else {
                    "plugin declares none; host default"
                },
            );
        }
        let step = self.clock.advance(now_inst);
        self.telemetry.record_dropped(step.dropped);
        let dt_ns = (self.clock.target_interval().as_nanos() as u64).max(1);
        // The very first grid point IS the arming instant: the guest's timers
        // were set against `wall_ms`, so stepping past it before the first tick
        // would fire them a whole interval early.
        let mut sim_ns = self
            .sim_ns
            .unwrap_or_else(|| (wall_ms * 1_000_000).saturating_sub(dt_ns));
        let mut result = Ok(());
        for _ in 0..step.steps {
            sim_ns += dt_ns;
            result = self.inner.tick(sim_ns / 1_000_000);
            if result.is_err() {
                break;
            }
        }
        // Skipped simulation, not skipped time.
        sim_ns += dt_ns * step.dropped as u64;
        self.sim_ns = Some(sim_ns);
        result.map(|()| (sim_ns / 1_000_000, step))
    }

    /// Delay to request for the next surface repaint. Routes through the shared
    /// [`repaint_delay_until`](super::wasm_frame::repaint_delay_until) so the
    /// egui predicted-frame compensation stays identical to the CPython path.
    fn surface_repaint_delay(&self, now_inst: Instant, predicted_frame: Duration) -> Duration {
        super::wasm_frame::repaint_delay_until(
            now_inst + self.clock.target_interval(),
            now_inst,
            predicted_frame,
        )
    }

    /// True while the plugin is alive (no fatal error, has not asked to close).
    /// `ViewRuntime::lifecycle` reads it to report running vs exited.
    pub fn is_running(&self) -> bool {
        self.error.is_none() && !self.inner.wants_close()
    }

    /// Text content of the most recently rendered view. Only the scene runner
    /// reads it, and the scene runner is itself `cfg(test)` — production reads
    /// the same content through `semantic_state`.
    #[cfg(test)]
    pub fn last_render_text(&self) -> &str {
        &self.last_text
    }

    fn fail(&mut self, ctx: &str, e: impl std::fmt::Display) {
        let raw = format!("{ctx}: {e}");
        self.failures.reloading = false;
        self.failures
            .record(self.inner.app.plugin_id(), "The WASM plugin stopped", &raw);
        self.error = Some(guest_text::guest_paragraph(
            &self.spawn_name,
            "error",
            &raw,
            guest_text::MAX_LINE_CHARS,
        ));
    }

    pub(crate) fn has_admitted_view(&self) -> bool {
        self.inner.app.last_admitted_view().is_some() || self.view_before_reload.is_some()
    }

    pub(crate) fn inherit_reload_view(&mut self, previous: &mut Self) {
        self.view_before_reload = previous
            .inner
            .app
            .last_admitted_view()
            .cloned()
            .or_else(|| previous.view_before_reload.take());
        // Painting the kept view stores selections, which belong to it alone.
        self.list_selections = std::mem::take(&mut previous.list_selections);
        self.failures = std::mem::take(&mut previous.failures);
        self.failures.begin_reload();
    }

    pub(crate) fn state_for_reload(
        &self,
    ) -> Result<(super::wasm_state::StateStore, bool), String> {
        self.inner.app.state_for_reload()
    }

    pub(crate) fn set_context_root(&mut self, root: &std::path::Path) {
        self.inner.app.set_context_root(root);
    }

    pub(crate) fn launch_args(&self) -> &[String] {
        &self.launch_args
    }

    fn refresh_view(&mut self) -> Option<UiTree> {
        if self.error.is_none() {
            match self.inner.app.refresh_view() {
                Ok(tree) => {
                    let reloaded = self.view_before_reload.take().is_some();
                    if reloaded {
                        self.list_selections = ListSelections::default();
                    }
                    if reloaded || self.failures.reloading {
                        self.failures.latest = None;
                        self.failures.reloading = false;
                    }
                    self.last_view_refusal = None;
                    return Some(tree);
                }
                Err(ViewFailure::Refused(reason)) => {
                    // Multiple paints of the same guest state are one refusal.
                    let refusal = (self.inner.app.update_revision, reason);
                    if self.last_view_refusal.as_ref() != Some(&refusal) {
                        self.failures.reloading = false;
                        self.failures.record(
                            self.inner.app.plugin_id(),
                            &refusal.1,
                            "The host refused a WASM UI update.",
                        );
                        self.last_view_refusal = Some(refusal);
                    }
                }
                Err(ViewFailure::Trapped(error)) => self.fail("view", format_args!("{error:#}")),
            }
        }
        self.inner
            .app
            .last_admitted_view()
            .or(self.view_before_reload.as_ref())
            .cloned()
    }

    pub fn wants_close(&self) -> bool {
        self.inner.wants_close()
    }

    pub fn display_name(&self) -> String {
        self.title
            .clone()
            .unwrap_or_else(|| self.spawn_name.clone())
    }

    pub(crate) fn semantic_state(&self) -> &crate::host::pane::SemanticPaneState {
        &self.semantic_state
    }

    fn commit_semantics(&mut self, tree: &UiTree) {
        self.list_selections.retain(tree);
        #[cfg(test)]
        {
            self.last_text = tree.visible_text();
        }
        self.semantic_state = crate::host::pane::SemanticPaneState::from_wasm_tree(
            tree,
            self.epoch,
            &self.list_selections,
        );
    }

    #[cfg(test)]
    pub fn has_pending_capability_prompt(&self) -> bool {
        self.inner.has_pending_capability_prompt()
    }

    pub(crate) fn pending_capability_prompt_id(&self) -> Option<u64> {
        self.inner
            .pending_capability_prompt()
            .map(|prompt| prompt.request_id())
    }

    /// Test hook: the current capability prompt appeared `ago` before now.
    #[cfg(test)]
    pub(crate) fn backdate_capability_guard(&mut self, ago: std::time::Duration) {
        self.capability_guard.backdate(ago);
    }

    /// Test hook: run one guest effect as the guest's effect loop would.
    #[cfg(test)]
    pub(crate) fn exec_effect_for_test(&mut self, effect: Effect) {
        self.inner.exec(effect, 0);
    }

    pub fn set_pane_id(&mut self, pane_id: u64) {
        self.inner.set_pane_id(pane_id);
    }

    pub fn set_context_id(&mut self, context_id: u64) {
        self.inner.set_context_id(context_id);
    }

    pub fn register_directed_pipe(&mut self, pipe_id: &str, generation: u64) -> Result<(), String> {
        self.inner.register_directed_pipe(pipe_id, generation)
    }

    #[cfg(test)]
    pub fn has_pipe_reader(&self, pipe_id: &str) -> bool {
        self.inner.has_pipe_reader(pipe_id)
    }

    pub fn close_directed_pipe(&mut self, pipe_id: &str, generation: u64) {
        self.inner.close_directed_pipe(pipe_id, generation);
    }

    #[cfg(test)]
    pub fn directed_pipe_handle(&self, generation: u64) -> Option<u32> {
        self.inner.directed_pipe_handle(generation)
    }

    #[cfg(test)]
    pub fn open_binary_pipe_for_test(&mut self, id: &str) -> Result<u32, String> {
        self.inner.open_binary_pipe_for_test(id)
    }

    #[cfg(test)]
    pub fn send_binary_for_test(&mut self, handle: u32, frame: Vec<u8>) -> Result<(), String> {
        self.inner.send_binary_for_test(handle, frame)
    }

    #[cfg(test)]
    pub fn open_json_pipe_for_test(&mut self, id: &str) -> Result<u32, String> {
        self.inner.app.open_json_pipe_for_test(id)
    }

    #[cfg(test)]
    pub fn directed_handle_count_for_test(&self) -> usize {
        self.inner.app.directed_handle_count_for_test()
    }

    pub fn take_host_effects(&mut self) -> Vec<WasmHostEffect> {
        self.inner.take_host_effects()
    }

    /// Run the guest's deferred `init` now, as its first render would.
    #[cfg(test)]
    pub fn init_now_for_test(&mut self) {
        if let Some(snapshot) = self.pending_init.take() {
            self.inner
                .init(&snapshot, (400.0, 300.0), 0, &self.launch_args)
                .expect("wasm guest init");
        }
    }

    /// The directed pipe opens, sends and closes the guest made through the
    /// `pipes` import since the last call (stint 1681).
    pub fn take_view_commands(&mut self) -> Vec<crate::app::view_trait::ViewCommand> {
        self.inner.take_view_commands()
    }

    pub(crate) fn input_sender(&self, repaint: egui::Context) -> WasmInputSender {
        self.inner.input_sender(repaint)
    }

    pub(crate) fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        let _ = self.try_queue_outbound_event(event);
    }

    /// Convert `event` to the guest's input event and queue it, failing when
    /// the guest has stopped running or the conversion has nothing to name
    /// (a connection with no handle, an unknown request). The failure is
    /// logged here.
    pub(crate) fn try_queue_outbound_event(
        &mut self,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), String> {
        if !self.is_running() {
            log::info!("wasm input: dropping host event for a guest that is not running");
            return Err("the guest is not running".to_string());
        }
        let event = match event {
            plexi_protocol::PlexiEvent::PluginEventsSubscribed {
                request_id,
                subscription_id,
                error,
            } => InputEvent::EventSubscriptionResult(EventSubscriptionResultEvent {
                request_id,
                subscription_id,
                error,
            }),
            plexi_protocol::PlexiEvent::PluginEventsUnsubscribed {
                request_id,
                removed,
                error,
            } => InputEvent::EventUnsubscriptionResult(EventUnsubscriptionResultEvent {
                request_id,
                removed,
                error,
            }),
            plexi_protocol::PlexiEvent::PluginEvent {
                subscription_id,
                plugin_id,
                event,
                event_id,
                resource_id,
                trigger_mode,
                summary,
                payload,
                state_ref,
                created_at,
            } => InputEvent::PluginEvent(PluginEventEvent {
                subscription_id,
                plugin_id,
                event,
                event_id,
                resource_id,
                trigger_mode: format!("{trigger_mode:?}").to_ascii_lowercase(),
                summary,
                payload_json: payload.map(|value| value.to_string()),
                state_ref,
                created_at,
            }),
            plexi_protocol::PlexiEvent::DeclareEventStreamsResult { streams, error } => {
                InputEvent::DeclareEventStreamsResult(match (streams, error) {
                    (Some(streams), None) => Ok(streams),
                    (_, Some(error)) => Err(error),
                    _ => Err("declare event streams returned no result".to_string()),
                })
            }
            plexi_protocol::PlexiEvent::EmitEventResult { sequence, error } => {
                InputEvent::EmitEventResult(match (sequence, error) {
                    (Some(sequence), None) => Ok(sequence),
                    (_, Some(error)) => Err(error),
                    _ => Err("emit event returned no result".to_string()),
                })
            }
            plexi_protocol::PlexiEvent::PipeMessage {
                pipe_id,
                generation,
                payload,
            } => {
                // The handle was bound to this connection when the host
                // registered it; nothing is registered lazily by name.
                let Some(handle) = self.inner.directed_pipe_handle(generation) else {
                    log::warn!(
                        "wasm input: dropping PipeMessage on '{pipe_id}' connection {generation}, which has no handle",
                        pipe_id = guest_text::shown(&pipe_id)
                    );
                    return Err("the event names no handle or request this guest holds".to_string());
                };
                InputEvent::PipeMessage(PipeMessageEvent {
                    handle,
                    payload: PipePayload::Json(payload.to_string()),
                })
            }
            plexi_protocol::PlexiEvent::PipeClosed {
                pipe_id,
                generation,
                reason,
            } => {
                // Delivered on the handle the connection was bound to; the
                // host drops that binding only after this event is mapped.
                let Some(handle) = self.inner.directed_pipe_handle(generation) else {
                    log::warn!(
                        "wasm input: '{pipe_id}' connection {generation} closed ({}) but has no handle",
                        reason.as_str(),
                        pipe_id = guest_text::shown(&pipe_id)
                    );
                    return Err("the event names no handle or request this guest holds".to_string());
                };
                InputEvent::PipeClosed(handle)
            }
            plexi_protocol::PlexiEvent::DirectedPipeOpened {
                request_id,
                pipe_id,
                generation,
            } => {
                let Some(request) = self.inner.take_pipe_request(&request_id) else {
                    log::warn!(
                        "wasm input: open of '{pipe_id}' answered as connection {generation}, but request '{request_id}' is unknown",
                        pipe_id = guest_text::shown(&pipe_id),
                        request_id = guest_text::shown(&request_id)
                    );
                    return Err("the event names no handle or request this guest holds".to_string());
                };
                match self.inner.directed_pipe_handle(generation) {
                    Some(handle) => InputEvent::PipeOpened(PipeOpenedEvent { request, handle }),
                    // The guest closed the connection's handle before the
                    // answer arrived (an open of a pipe it already held, then
                    // a close, in one update). The request still gets its one
                    // answer.
                    None => {
                        log::info!(
                            "wasm input: open of '{pipe_id}' answered as connection {generation}, whose handle the guest closed; refusing request {request}",
                            pipe_id = guest_text::shown(&pipe_id)
                        );
                        InputEvent::PipeOpenRefused(PipeOpenRefusedEvent {
                            request,
                            reason: "closed".to_string(),
                        })
                    }
                }
            }
            plexi_protocol::PlexiEvent::DirectedPipeOpenRefused {
                request_id,
                pipe_id,
                reason,
            } => {
                let Some(request) = self.inner.take_pipe_request(&request_id) else {
                    log::warn!(
                        "wasm input: refusal of '{pipe_id}' ({}) answers unknown request '{request_id}'",
                        reason.as_str(),
                        pipe_id = guest_text::shown(&pipe_id),
                        request_id = guest_text::shown(&request_id)
                    );
                    return Err("the event names no handle or request this guest holds".to_string());
                };
                InputEvent::PipeOpenRefused(PipeOpenRefusedEvent {
                    request,
                    reason: reason.as_str().to_string(),
                })
            }
            plexi_protocol::PlexiEvent::DirectedPipeIncoming {
                pipe_id,
                generation,
                peer_pane_id,
            } => {
                let Some(handle) = self.inner.directed_pipe_handle(generation) else {
                    log::warn!(
                        "wasm input: incoming '{pipe_id}' connection {generation} has no handle",
                        pipe_id = guest_text::shown(&pipe_id)
                    );
                    return Err("the event names no handle or request this guest holds".to_string());
                };
                InputEvent::PipeIncoming(PipeIncomingEvent {
                    handle,
                    id: pipe_id,
                    peer_pane: peer_pane_id,
                })
            }
            other => {
                log::warn!("wasm input: unsupported host event {other:?}");
                return Err("the guest has no input event for it".to_string());
            }
        };
        self.inner.push_input(event);
        Ok(())
    }

    pub(crate) fn background_tick(&mut self) {
        if self.pending_init.is_some() || self.error.is_some() {
            return;
        }
        if let Err(error) = self.inner.tick(self.guest_now_ms()) {
            self.fail("background step", error);
            return;
        }
        if let Some(tree) = self.refresh_view() {
            self.commit_semantics(&tree);
        }
    }

    #[cfg(test)]
    pub(crate) fn timer_deadline_for_test(&self) -> Option<u64> {
        self.inner.next_deadline_ms()
    }

    pub(crate) fn needs_background_tick(&self) -> bool {
        self.error.is_none() && self.inner.has_pending_inputs()
    }

    /// Deliver `plexi pane action` to the guest and refresh the cached semantic
    /// tree immediately so pane-state callers observe the resulting view.
    pub fn dispatch_ui_action(&mut self, handler_id: impl Into<String>) -> Result<(), String> {
        if let Some(error) = &self.error {
            return Err(format!("WASM plugin is in an error state: {error}"));
        }
        if self.pending_init.is_some() || self.view_before_reload.is_some() {
            return Err("WASM plugin has not rendered its initial frame yet".to_string());
        }
        if let Err(error) = self
            .inner
            .dispatch_ui_action(handler_id, self.guest_now_ms())
        {
            self.fail("action", format_args!("{error:#}"));
            return Err(format!("WASM action failed: {error}"));
        }
        let tree = self.current_tree()?;
        self.commit_semantics(&tree);
        Ok(())
    }

    /// Resolve `reference` on the guest's current tree (`view()` is
    /// synchronous, so this is the tree a delivery would act on).
    pub(crate) fn resolve_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
    ) -> Result<u32, String> {
        let tree = self.current_tree()?;
        crate::host::node_ref::resolve(&tree, self.epoch, reference)
    }

    fn current_tree(&mut self) -> Result<UiTree, String> {
        if let Some(error) = &self.error {
            return Err(format!("WASM plugin is in an error state: {error}"));
        }
        if self.pending_init.is_some() {
            return Err("WASM plugin has no committed tree yet (not initialized)".to_string());
        }
        let tree = self.refresh_view();
        if let Some(error) = &self.error {
            return Err(format!("WASM plugin is in an error state: {error}"));
        }
        tree.filter(|_| self.view_before_reload.is_none())
            .ok_or_else(|| "WASM plugin has no committed tree yet".to_string())
    }

    /// Check and deliver a node activation in one step. Every input queued
    /// before this request runs first, so the tree checked is the tree the
    /// action reaches; then the action goes straight to the guest's
    /// `update()` with nothing in between, never behind a queue.
    pub(crate) fn activate_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
    ) -> Result<crate::host::node_ref::Activation, crate::host::node_ref::ActivationFailure> {
        use crate::host::node_ref::{Activation, ActivationFailure};
        if let Some(error) = &self.error {
            return Err(format!("WASM plugin is in an error state: {error}").into());
        }
        if self.pending_init.is_some() {
            return Err("WASM plugin has no committed tree yet (not initialized)"
                .to_string()
                .into());
        }
        let now = self.guest_now_ms();
        if let Err(error) = self.inner.tick(now) {
            self.fail("queued work before node activation", &error);
            return Err(format!(
                "WASM plugin failed running work queued before the activation: {error}"
            )
            .into());
        }
        let tree = self.current_tree()?;
        let activation = crate::host::node_ref::resolve_activation(
            &tree, self.epoch, reference, &self.list_selections,
        )?;
        let delivered = match &activation {
            Activation::Action(action) => {
                log::info!(
                    "wasm ui: node activation handler '{handler_id}'",
                    handler_id = guest_text::shown(action)
                );
                self.inner
                    .deliver_ui_input(InputEvent::UiAction(legacy_action(action.clone())), now)
            }
            Activation::SelectListItem(click) => self
                .list_selections
                .select_by_ref(click, |event| {
                    self.inner.deliver_ui_input(InputEvent::UiValueChange(event), now)
                })
                .map(|_| ()),
            Activation::Fold(click) => self
                .list_selections
                .fold_by_ref(click, &tree, |event| {
                    self.inner.deliver_ui_input(InputEvent::UiValueChange(event), now)
                }),
            Activation::Focus(_) => {
                self.focus_request = Some(*reference);
                return Ok(activation);
            }
            Activation::TargetedAction(action) => {
                let event = action.resolve(&tree, self.epoch)?;
                self.inner.deliver_ui_input(InputEvent::UiAction(event), now)
            }
        };
        if let Err(error) = delivered {
            self.fail("node activation", format_args!("{error:#}"));
            return Err(ActivationFailure::DeliveredThenFailed(format!(
                "the guest's update failed: {error}"
            )));
        }
        let tree = self
            .current_tree()
            .map_err(ActivationFailure::DeliveredThenFailed)?;
        self.commit_semantics(&tree);
        Ok(activation)
    }

    pub(crate) fn cancel_node_focus_request(&mut self) {
        self.focus_request = None;
    }

    /// The focus request's text input on the tree about to be painted, or
    /// `None` (logged) when the ref no longer resolves there.
    fn take_focus_request(&mut self, tree: &UiTree) -> Option<u32> {
        let reference = self.focus_request.take()?;
        match crate::host::node_ref::resolve(tree, self.epoch, &reference) {
            Ok(id) => Some(id),
            Err(error) => {
                log::info!(
                    "plugin::{}: node focus request dropped: {error}",
                    self.spawn_name
                );
                None
            }
        }
    }

    pub fn complete_host_effect(&mut self, event: InputEvent) {
        self.inner.complete_host_effect(event);
    }

    pub fn draw_capability_modal(
        &mut self,
        ctx: &egui::Context,
        colors: &Colors,
        synthetic_frame: bool,
    ) {
        let Some(prompt) = self.inner.pending_capability_prompt() else {
            return;
        };
        let capability_id = prompt.capability_id().to_string();
        let now = Instant::now();
        self.capability_guard
            .present(prompt.request_id(), ctx.cumulative_pass_nr(), now);
        let input = self.capability_guard.input(now, synthetic_frame);
        if !input.armed {
            ctx.request_repaint_after(self.capability_guard.remaining(now));
        }
        let actions = capability_prompt_actions();
        let response =
            capability_prompt_modal(&actions)
                .consent_input(input)
                .show(ctx, colors, |ui| {
                    crate::ui::typography::caption(
                        ui,
                        format!("{} requests:", self.display_name()),
                        colors,
                    );
                    crate::ui::typography::caption(ui, capability_id.clone(), colors);
                    crate::ui::typography::caption(
                        ui,
                        "Always decisions are saved for this plugin and workspace.",
                        colors,
                    );
                });

        if let Some((granted, remember)) = capability_prompt_decision(&response) {
            if remember {
                match self.capability_guard.witness(crate::broker::consent::ConsentDecision {
                    displayed: prompt.request_id(),
                    target: &capability_id,
                    choice: if granted { "grant_always" } else { "deny_always" },
                    refuses: !granted,
                    now,
                    synthetic: synthetic_frame,
                }) {
                    Ok(evidence) => self
                        .inner
                        .decide_next_capability_prompt_remembered(granted, evidence),
                    Err(error) => {
                        log::info!("wasm capability: remembered decision refused: {error}");
                        return;
                    }
                }
            } else {
                self.inner.decide_next_capability_prompt(granted);
            }
            if let Err(e) = self.inner.drain(self.guest_now_ms()) {
                self.fail("capability decision", e);
            }
            ctx.request_repaint();
        }
    }

    fn step_for_ui(&mut self, ui: &egui::Ui, now: &mut u64) {
        let size = ui.available_size();
        // The guest clock, not wall time: a surface pane whose texture is
        // momentarily freed (a display-scale change) still takes the non-surface
        // branch below, and must not arm timers in a different domain than the
        // one the surface path fires them in.
        // Keep the guest's surface allocation in sync with the display scale
        // (stint 0527) — a display move/scale change frees and reallocates.
        self.inner.set_pixels_per_point(ui.ctx().pixels_per_point());

        let stepped = if let Some(snapshot) = self.pending_init.take() {
            log::info!(
                "plugin::{}: wasm init argc={}",
                self.spawn_name,
                self.launch_args.len()
            );
            self.inner
                .init(&snapshot, (size.x, size.y), *now, &self.launch_args)
        } else if self.inner.surface_size().is_some() {
            // Surface panes are paced by the host clock, not by the repaint
            // rate: the guest advances in whole fixed steps on its own clock.
            self.step_surface(Instant::now(), *now).map(|(sim, _)| {
                *now = sim;
            })
        } else {
            self.inner.tick(*now)
        };
        if let Err(e) = stepped {
            self.fail("step", format_args!("{e:#}"));
            return;
        }

        if let Some(t) = self.inner.take_title() {
            self.title = Some(t);
        }
        let _ = self.inner.take_status();
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        colors: &Colors,
        pending_click: Option<crate::host::pane::PendingPaneClick>,
        pane_key: u64,
    ) {
        let mut now = self.guest_now_ms();
        if self.error.is_none() {
            self.step_for_ui(ui, &mut now);
        }
        let Some(tree) = self.refresh_view() else {
            return;
        };
        // Composite the guest's GPU render zero-copy: register its surface
        // texture into the host's shared egui renderer once and sample it live.
        // The guest re-renders into the same texture every frame, so the
        // registration stays valid — no readback, no per-frame upload. Headless
        // contexts (no shared render state) draw the surface-node placeholder.
        let present_start = Instant::now();
        let surface_tid: Option<egui::TextureId> = match self.inner.surface_size() {
            Some((w, h)) => match super::wasm_gpu::host_render_state() {
                // Preferred: register the guest texture into egui's shared
                // renderer once and sample it live. No readback, no upload.
                // Linear filtering is inert at integer ppp — the surface is
                // allocated at physical resolution and composited into a
                // pixel-snapped rect (1:1 texel→pixel, stint 0527) — and
                // remains only as the fractional-ppp resampling fallback.
                Some(rs) => {
                    if self.surface_id.is_none() || self.surface_dims != Some((w, h)) {
                        if let Some(view) = self.inner.surface_srgb_view() {
                            let mut renderer = rs.renderer.write();
                            let id = renderer.register_native_texture(
                                &rs.device,
                                &view,
                                wgpu::FilterMode::Linear,
                            );
                            if let Some(old) = self.surface_id.replace(id) {
                                renderer.free_texture(&old);
                            }
                            self.surface_dims = Some((w, h));
                        }
                    }
                    self.surface_id
                }
                // Fallback: no shared device. Keep an N-buffered async readback
                // ring in flight so the UI thread never blocks on `poll(Wait)`:
                // queue this frame's copy, then upload whichever previous copy
                // has finished. The texture lags by at most a couple of frames
                // instead of stalling until the current one completes.
                None => {
                    if let Err(e) = self.inner.request_surface_readback() {
                        log::warn!(
                            "wasm present: async surface readback request failed for {}: {e}",
                            self.spawn_name
                        );
                    }
                    match self.inner.take_surface_readback() {
                        Some(Ok(img)) => {
                            let color = egui::ColorImage::from_rgba_unmultiplied(
                                [w as usize, h as usize],
                                img.as_raw(),
                            );
                            match &mut self.fallback_tex {
                                Some(tex) => tex.set(color, egui::TextureOptions::LINEAR),
                                none => {
                                    *none = Some(ui.ctx().load_texture(
                                        format!("wasm-surface-{}", self.spawn_name),
                                        color,
                                        egui::TextureOptions::LINEAR,
                                    ));
                                }
                            }
                        }
                        Some(Err(e)) => {
                            log::warn!(
                                "wasm present: async surface readback failed for {}: {e}",
                                self.spawn_name
                            );
                        }
                        // Nothing completed yet this frame; keep showing the
                        // most recently uploaded texture rather than stalling.
                        None => {}
                    }
                    self.fallback_tex.as_ref().map(|t| t.id())
                }
            },
            None => None,
        };
        self.tree_seq += 1;
        let interactive = self.error.is_none() && self.view_before_reload.is_none();
        let focus_node = interactive
            .then(|| self.take_focus_request(&tree))
            .flatten();
        if self.view_before_reload.is_some() {
            ui.disable();
        }
        let result = super::wasm_render::render_ui_tree_with_canvas_fits(
            ui,
            &tree,
            colors,
            surface_tid,
            None,
            pending_click.filter(|_| interactive),
            focus_node,
            Some(crate::ui::focus::SurfaceKey::Pane(pane_key)),
            self.tree_seq,
            &self.list_selections,
            self.epoch,
        );
        if !interactive {
            self.commit_semantics(&tree);
            return;
        }
        match self.inner.apply_render_result(result, now, self.epoch) {
            Ok(true) => {
                if let Some(tree) = self.refresh_view() {
                    self.commit_semantics(&tree);
                }
                ui.ctx().request_repaint();
            }
            Ok(false) => self.commit_semantics(&tree),
            Err(e) => {
                self.fail("input", format_args!("{e:#}"));
                return;
            }
        }

        // Host-owned telemetry for surface plugins. The clock itself already
        // advanced in `step_surface` (it gates the guest's sim steps); here we
        // only record the wall-clock measurements. The guest never measures its
        // own frame rate.
        if self.inner.surface_size().is_some() {
            let now_inst = Instant::now();
            if let Some(prev) = self.last_present {
                self.telemetry
                    .record_frame(now_inst.saturating_duration_since(prev));
            }
            self.last_present = Some(now_inst);
            self.telemetry.record_present(present_start.elapsed());
            // Sampled, not per-frame, so presentation logging never taxes the
            // hot path the way the old per-frame readback/upload logs did.
            if self.telemetry.frames().is_multiple_of(120) {
                // `readbacks` should stay 0 on the zero-copy path; a climbing
                // count means this pane is on the readback fallback.
                log::info!(
                    "wasm present: surface={} fps={:.0} p95_interval={:.1}ms p95_present={:.2}ms dropped={} readbacks={}",
                    self.spawn_name,
                    self.telemetry.fps(),
                    self.telemetry.p95_interval_ms(),
                    self.telemetry.p95_present_ms(),
                    self.telemetry.dropped(),
                    self.inner.surface_readbacks(),
                );
            }
        }

        // Schedule the next repaint from the soonest active cadence — egui
        // coalesces multiple requests to the earliest. Surface plugins pace at the
        // host frame clock; audio tops up its ring; timers fire on deadline.
        let has_surface = self.inner.surface_size().is_some();
        if has_surface {
            let predicted_frame = Duration::from_secs_f32(ui.input(|input| input.predicted_dt));
            let delay = self.surface_repaint_delay(Instant::now(), predicted_frame);
            ui.ctx().request_repaint_after(delay);
        }
        if self.inner.has_audio() {
            ui.ctx().request_repaint_after(Duration::from_millis(15));
        } else if !has_surface {
            if let Some(deadline) = self.inner.next_deadline_ms() {
                ui.ctx()
                    .request_repaint_after(Duration::from_millis(deadline.saturating_sub(now)));
            }
        }
    }

    /// Translate egui key input into guest `InputEvent::Key`s and enqueue them.
    ///
    /// WASM guests match key names literally — there is no SDK normalization
    /// layer as there is for Python plugins — so the host emits the canonical short
    /// dialect via [`canonical_key_name`] (`up`/`down`/`left`/`right`, `space`,
    /// `enter`, `escape`, lowercase letters/digits, literal punctuation). Both
    /// press and release edges are forwarded so plugins can track held state (a game
    /// paddle, a key being held down); OS auto-repeat is collapsed and Cmd-chords
    /// are reserved for host shortcuts. See [`translate_key_event`].
    pub fn handle_key(&mut self, input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        if self.view_before_reload.is_some() {
            return KeyDisposition::Passthrough;
        }
        let mut consumed = false;
        let has_key_asterisk = input.events().iter().any(|ev| {
            matches!(
                ev,
                egui::Event::Key { key, modifiers, .. }
                    if canonical_key_name_for_event(*key, *modifiers) == "*"
            )
        });
        for event in input.events() {
            match event {
                egui::Event::Key { key, modifiers, .. } => {
                    // Bare Escape is reserved for the host CloseView binding
                    // (keys.rs, `BindingContext::ViewActive`). Reporting it
                    // consumed claims Escape out of the frame's input buffer
                    // before `poll_actions` can fire CloseView, so the focused
                    // WASM pane never closes on Escape. Skip it — never forward
                    // to the guest, never count toward `consumed`. Cmd+Escape
                    // (context zoom-out) is already dropped by
                    // `translate_key_event`.
                    if *key == egui::Key::Escape && !modifiers.command {
                        continue;
                    }
                    if let Some(ke) = translate_key_event(event) {
                        self.inner.push_input(InputEvent::Key(ke));
                    }
                    consumed = true;
                }
                // Text composition (shift-resolved characters, IME) is reserved
                // for a future text-input channel; game/command plugins consume the
                // raw key edges above. Physical NumpadMultiply emits only
                // `Event::Text("*")` with no `Event::Key`, so synthesize a `*`
                // key tap when no `Event::Key` already produced `"*"`.
                egui::Event::Text(t) => {
                    if t == "*" && !has_key_asterisk {
                        for pressed in [true, false] {
                            self.inner.push_input(InputEvent::Key(KeyEvent {
                                key: "*".into(),
                                modifiers: Modifiers {
                                    ctrl: false,
                                    shift: false,
                                    alt: false,
                                    meta: false,
                                },
                                pressed,
                            }));
                        }
                    }
                    consumed = true;
                }
                _ => {}
            }
        }
        if consumed {
            KeyDisposition::Consumed
        } else {
            KeyDisposition::Passthrough
        }
    }

    pub(crate) fn handle_list_keys(
        &mut self,
        input: &mut crate::app::input_router::PlexiInput,
        pane: u64,
        focused: egui::Id,
        ctx: &egui::Context,
    ) -> bool {
        if input.events().is_empty() {
            return false;
        }
        let Ok(tree) = self.current_tree() else { return false };
        let Some(routed) = route_keys(&tree, &self.list_selections, focused, pane, self.epoch, input, ctx)
        else { return false };
        let now = self.guest_now_ms();
        for event in routed {
            let result = match event {
                ListKeyInput::Guest(events) => {
                    self.handle_key(&crate::app::input_router::PlexiInput::synthetic(
                        events, input.modifiers(),
                    ));
                    Ok(())
                }
                ListKeyInput::Selection(event) => {
                    self.inner.push_input(InputEvent::UiValueChange(event));
                    Ok(())
                }
                ListKeyInput::Action(action) => {
                    self.inner.deliver_list_action(&action, now, self.epoch).map(|_| ())
                }
            };
            if let Err(error) = result {
                self.fail("list input", format_args!("{error:#}"));
                break;
            }
        }
        true
    }

    /// Forward the one bare Escape that released a declarative TextInput.
    /// Ordinary `handle_key` continues to reserve Escape for host CloseView.
    pub fn handle_text_input_escape(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> KeyDisposition {
        let mut consumed = false;
        for event in input.events() {
            let is_bare_escape = matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.is_none()
            );
            if is_bare_escape {
                if let Some(key) = translate_key_event(event) {
                    self.inner.push_input(InputEvent::Key(key));
                    consumed = true;
                }
            }
        }
        if consumed {
            KeyDisposition::Consumed
        } else {
            KeyDisposition::Passthrough
        }
    }
}

/// Dimensions of the first `surface-node` in the tree, if any. The host uses
/// these to allocate the backing GPU texture.
fn first_surface_dims(tree: &UiTree) -> Option<(u32, u32)> {
    tree.nodes.iter().find_map(|n| match &n.data {
        UiNodeData::Surface(s) => Some((s.width, s.height)),
        _ => None,
    })
}

/// Canonical guest key name for an egui key — the single source of truth for
/// both Python and WASM guests. Navigation and whitespace keys get short names
/// (`up`/`down`/`left`/`right`, `space`, `enter`, `escape`, …); digits and
/// punctuation get their literal character; letters and any unmapped key fall
/// back to the lowercased egui name (which is the bare character for letters).
/// Guests match these strings directly, so this table IS the contract.
pub(crate) fn canonical_key_name(key: egui::Key) -> String {
    use egui::Key::*;
    match key {
        ArrowUp => "up".into(),
        ArrowDown => "down".into(),
        ArrowLeft => "left".into(),
        ArrowRight => "right".into(),
        Space => "space".into(),
        Enter => "enter".into(),
        Escape => "escape".into(),
        Tab => "tab".into(),
        Backspace => "backspace".into(),
        Delete => "delete".into(),
        Home => "home".into(),
        End => "end".into(),
        PageUp => "pageup".into(),
        PageDown => "pagedown".into(),
        Insert => "insert".into(),
        Num0 => "0".into(),
        Num1 => "1".into(),
        Num2 => "2".into(),
        Num3 => "3".into(),
        Num4 => "4".into(),
        Num5 => "5".into(),
        Num6 => "6".into(),
        Num7 => "7".into(),
        Num8 => "8".into(),
        Num9 => "9".into(),
        Minus => "-".into(),
        Equals => "=".into(),
        Plus => "+".into(),
        OpenBracket => "[".into(),
        CloseBracket => "]".into(),
        OpenCurlyBracket => "{".into(),
        CloseCurlyBracket => "}".into(),
        Backslash => "\\".into(),
        Semicolon => ";".into(),
        Colon => ":".into(),
        Quote => "'".into(),
        Backtick => "`".into(),
        Comma => ",".into(),
        Period => ".".into(),
        Slash => "/".into(),
        Pipe => "|".into(),
        Questionmark => "?".into(),
        Exclamationmark => "!".into(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

/// Resolve the canonical guest key name for a key event, accounting for
/// shifted punctuation keys that `egui::Key` has no dedicated enum variant for
/// (notably `Shift+8` → `"*"`).
pub(crate) fn canonical_key_name_for_event(key: egui::Key, modifiers: egui::Modifiers) -> String {
    if key == egui::Key::Num8
        && modifiers.shift
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.command
        && !modifiers.mac_cmd
    {
        return "*".into();
    }
    canonical_key_name(key)
}

/// Translate a single egui event into a guest key edge, or `None` when it
/// carries nothing the guest should see: a non-key event, OS auto-repeat
/// (collapsed so a physical press fires once), or a Cmd-chord (reserved for host
/// shortcuts). Both press and release edges are returned so plugins can track held
/// state — this is what makes hold-to-move game input work.
pub(crate) fn translate_key_event(event: &egui::Event) -> Option<KeyEvent> {
    let egui::Event::Key {
        key,
        pressed,
        repeat,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.command || *repeat {
        return None;
    }
    Some(KeyEvent {
        key: canonical_key_name_for_event(*key, *modifiers),
        modifiers: Modifiers {
            ctrl: modifiers.ctrl,
            shift: modifiers.shift,
            alt: modifiers.alt,
            meta: modifiers.command,
        },
        pressed: *pressed,
    })
}

/// The capability prompt's actions, shared with its keyboard test.
pub(crate) fn capability_prompt_actions() -> [crate::ui::dialog::DialogAction<'static>; 4] {
    [
        crate::ui::dialog::DialogAction::new(
            "grant_once",
            "Grant once",
            crate::ui::button::ButtonKind::Primary,
        )
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Enter"],
            egui::Modifiers::NONE,
            egui::Key::Enter,
        )),
        crate::ui::dialog::DialogAction::new(
            "grant_always",
            "Always allow",
            crate::ui::button::ButtonKind::Primary,
        )
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Shift", "Enter"],
            egui::Modifiers::SHIFT,
            egui::Key::Enter,
        )),
        crate::ui::dialog::DialogAction::new(
            "deny_once",
            "Deny once",
            crate::ui::button::ButtonKind::Secondary,
        )
        .refuses()
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Esc"],
            egui::Modifiers::NONE,
            egui::Key::Escape,
        )),
        crate::ui::dialog::DialogAction::new(
            "deny_always",
            "Always deny",
            crate::ui::button::ButtonKind::Danger,
        )
        .refuses()
        .shortcut(crate::ui::dialog::DialogShortcut::new(
            &["Shift", "Esc"],
            egui::Modifiers::SHIFT,
            egui::Key::Escape,
        )),
    ]
}

/// `(granted, remember)` for the capability prompt's answer, if one was given.
/// The WASM prompt uses it directly; the Python prompt through
/// [`capability_prompt_choice`].
pub(crate) fn capability_prompt_decision(
    response: &crate::ui::dialog::DialogResponse<'_>,
) -> Option<(bool, bool)> {
    match response.selected {
        Some("grant_once") => Some((true, false)),
        Some("grant_always") => Some((true, true)),
        Some("deny_once") => Some((false, false)),
        Some("deny_always") => Some((false, true)),
        _ if response.dismissed => Some((false, false)),
        _ => None,
    }
}

/// The broker choice for the Python capability prompt's answer (stint
/// 1489). Dismissing it denies this one request.
pub(crate) fn capability_prompt_choice(
    response: &crate::ui::dialog::DialogResponse<'_>,
) -> Option<crate::broker::gate::ApprovalChoice> {
    use crate::broker::gate::ApprovalChoice;
    capability_prompt_decision(response).map(|decision| match decision {
        (true, false) => ApprovalChoice::Once,
        (true, true) => ApprovalChoice::Always,
        (false, false) => ApprovalChoice::Deny,
        (false, true) => ApprovalChoice::DenyAlways,
    })
}

pub(crate) fn capability_prompt_modal<'a>(
    actions: &'a [crate::ui::dialog::DialogAction<'a>],
) -> crate::ui::dialog::ActionModal<'a> {
    crate::ui::dialog::ActionModal::new(
        "wasm_capability_prompt_overlay",
        "Capability request",
        actions,
    )
    .focus_surface(crate::ui::focus::SurfaceKey::Overlay(
        crate::app::input_owner::OverlaySurface::Layer(crate::app::FocusKind::CapabilityModal),
    ))
    .width(crate::overlays::MODAL_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::super::wasm_view::bindings::plexi::platform::types::{
        AiMessage as WitAiMessage, EventStreamDecl as WitEventStreamDecl, NotificationEffect,
        SpawnEffect, TimerEffect,
    };
    use super::*;
    use crate::host::services::HttpResponse as HostHttpResponse;
    use crate::host::wasm_state::StateStore;
    use crate::host::wasm_view::{KeyEvent, Modifiers, StateSnapshot, WasmView};
    use crate::plexi_ai::broker::AiBrokerRequest;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/sysmon.wasm")
    }

    fn counter_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/counter.wasm")
    }

    struct FakeStats {
        cpu: f32,
    }
    impl SystemStatsSource for FakeStats {
        fn read(&mut self) -> SystemStats {
            SystemStats {
                cpu_usage_pct: self.cpu,
                memory_used_bytes: 8u64 << 30,
                memory_total_bytes: 16u64 << 30,
                disk_read_bps: 0,
                disk_write_bps: 0,
                net_rx_bps: 0,
                net_tx_bps: 0,
                uptime_secs: 0,
                load_avg_one_min: 0.0,
            }
        }
    }

    fn pane(cpu: f32) -> WasmPane {
        let app = WasmView::load_ephemeral_run("sysmon-pane", &fixture(), StateStore::ephemeral())
            .expect("load");
        let mut p = WasmPane::new(app, Box::new(FakeStats { cpu }));
        p.session_grants.insert("timer".to_string());
        p
    }

    fn counter_pane() -> WasmPane {
        let app = WasmView::load_ephemeral_run(
            "counter-pane",
            &counter_fixture(),
            StateStore::ephemeral(),
        )
        .expect("load counter");
        WasmPane::new(app, Box::new(FakeStats { cpu: 0.0 }))
    }

    /// Stint 1681 (review round 3): a guest that opens a connection it
    /// already holds and closes that handle in the same update still gets
    /// exactly one answer to the open. The answer names a connection whose
    /// handle is gone, so it is refused `closed`.
    #[test]
    fn an_open_answered_after_its_handle_closed_gets_exactly_one_refusal() {
        let mut live = LiveWasmPane::new(
            counter_pane(),
            "counter",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.inner.register_directed_pipe("p", 7).expect("register");
        let handle = live.inner.directed_pipe_handle(7).expect("handle");
        let request = live.inner.app.open_directed_for_test("p", 2).expect("open");
        live.inner.app.close_pipe_for_test(handle).expect("close");
        live.inner.queue.clear();
        let opened = plexi_protocol::PlexiEvent::DirectedPipeOpened {
            request_id: format!("wasm-open-{request}"),
            pipe_id: "p".to_string(),
            generation: 7,
        };
        live.queue_outbound_event(opened.clone());
        live.queue_outbound_event(opened);
        let answers: Vec<_> = live
            .inner
            .queue
            .iter()
            .filter_map(|event| match event {
                InputEvent::PipeOpened(opened) => Some((opened.request, "opened".to_string())),
                InputEvent::PipeOpenRefused(refused) => {
                    Some((refused.request, refused.reason.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(answers, vec![(request, "closed".to_string())]);
    }

    /// Stint 1600: a WASM node activation resolves on a fresh `view()` and
    /// runs the guest's `update()` before returning, so the next view already
    /// shows the result; the ref read before it is stale afterwards because
    /// the count text in its scope changed.
    #[test]
    fn node_activation_runs_the_guest_update_before_returning() {
        use crate::host::node_ref::{Activation, NodeRef};
        let mut live = LiveWasmPane::new(
            counter_pane(),
            "counter",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        let snapshot = live.pending_init.take().expect("deferred init");
        live.inner
            .init(&snapshot, (400.0, 300.0), 0, &[])
            .expect("init");
        live.background_tick();
        let increment = live
            .semantic_state()
            .nodes
            .iter()
            .find(|n| n.label.as_deref() == Some("Increment"))
            .and_then(|n| n.r#ref.clone())
            .expect("Increment ref");
        let increment = NodeRef::parse(&increment).expect("minted ref parses");

        assert_eq!(
            live.activate_node(&increment),
            Ok(Activation::Action("increment".to_string()))
        );
        let tree = live.inner.view().expect("view");
        assert!(
            tree.visible_text().contains("Count: 1"),
            "the guest updated before activate_node returned: {}",
            tree.visible_text()
        );
        let stale = live.activate_node(&increment).expect_err("scope changed");
        assert!(
            matches!(&stale, crate::host::node_ref::ActivationFailure::Refused(r) if r.contains("stale")),
            "{stale}"
        );
        assert!(live
            .inner
            .view()
            .expect("view")
            .visible_text()
            .contains("Count: 1"));
    }

    /// Stint 1600 (Codex round 1, finding 2): work queued before a node
    /// activation runs before the ref is checked. Here a queued action
    /// changes the count text in the Increment button's scope, so the ref read
    /// before it is refused, nothing of the refused activation is queued, and
    /// only the earlier action ever reaches the guest.
    #[test]
    fn node_activation_runs_prior_queued_work_before_checking_the_ref() {
        use crate::host::node_ref::{ActivationFailure, NodeRef};
        let mut live = LiveWasmPane::new(
            counter_pane(),
            "counter",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        let snapshot = live.pending_init.take().expect("deferred init");
        live.inner
            .init(&snapshot, (400.0, 300.0), 0, &[])
            .expect("init");
        live.background_tick();
        let increment = live
            .semantic_state()
            .nodes
            .iter()
            .find(|n| n.label.as_deref() == Some("Increment"))
            .and_then(|n| n.r#ref.clone())
            .expect("Increment ref");
        let increment = NodeRef::parse(&increment).expect("minted ref parses");

        live.inner.complete_host_effect(InputEvent::UiAction(
            legacy_action("increment".to_string()),
        ));
        let refused = live
            .activate_node(&increment)
            .expect_err("queued work changed the scope");
        assert!(
            matches!(&refused, ActivationFailure::Refused(r) if r.contains("stale")),
            "{refused}"
        );
        assert!(
            !live.inner.has_pending_inputs(),
            "a refused activation is never queued"
        );
        live.background_tick();
        let text = live.inner.view().expect("view").visible_text();
        assert!(
            text.contains("Count: 1"),
            "only the queued action ran: {text}"
        );
    }

    #[test]
    fn timer_capability_rejects_set_without_grant() {
        let mut p = counter_pane();
        let logs = crate::testing::test_log::capture();
        p.exec(
            Effect::SetTimer(TimerEffect {
                id: 7,
                delay_ms: 20,
                repeat: true,
            }),
            100,
        );
        assert!(p.timers.is_empty(), "ungranted timer must not be armed");
        assert!(logs.records().contains(&(
            log::Level::Info,
            "plugin::counter-pane: set_timer denied: missing capability timer".to_string(),
        )));
    }

    #[test]
    fn timer_capability_rejects_cancel_without_grant() {
        let mut p = counter_pane();
        p.timers.push(Timer {
            id: 7,
            delay_ms: 20,
            repeat: true,
            next_fire_ms: 120,
        });
        let logs = crate::testing::test_log::capture();
        p.exec(Effect::CancelTimer(7), 100);
        assert_eq!(
            p.timers.len(),
            1,
            "ungranted cancel must preserve the timer"
        );
        assert_eq!(p.timers[0].next_fire_ms, 120);
        assert!(logs.records().contains(&(
            log::Level::Info,
            "plugin::counter-pane: cancel_timer denied: missing capability timer".to_string(),
        )));
    }

    #[test]
    fn timer_capability_admits_set_replace_and_cancel() {
        let mut p = counter_pane();
        p.session_grants.insert("timer".to_string());
        for (delay_ms, repeat) in [(20, false), (40, true)] {
            p.exec(
                Effect::SetTimer(TimerEffect {
                    id: 7,
                    delay_ms,
                    repeat,
                }),
                100,
            );
            assert_eq!(p.timers.len(), 1);
            assert_eq!(p.timers[0].id, 7);
            assert_eq!(p.timers[0].delay_ms, delay_ms);
            assert_eq!(p.timers[0].repeat, repeat);
            assert_eq!(p.timers[0].next_fire_ms, 100 + u64::from(delay_ms));
        }
        p.exec(Effect::CancelTimer(7), 100);
        assert!(p.timers.is_empty());
    }

    /// Stint 0724 Phase D 2/2: `WasmPane::set_context_id` — always called
    /// right after `set_pane_id` from the pane-placement closure in
    /// `pane_ops/create.rs` — must stamp the owning `Scope::Pane` onto this
    /// instance's typed-pipe registry (`WasmView`'s `HostCtx.pipes`), matching
    /// the SAME pane_id/context_id the placement closure assigned. This is
    /// the one owner-scope test the sub-phase requires: it proves the field
    /// is populated and correct at creation, without inventing a cross-pane
    /// consumption check that doesn't exist today (typed pipes are one
    /// registry per pane by construction — see `typed_pipes.rs`'s own
    /// `directed_pipe_routes_to_target_pane_only` test).
    #[test]
    fn typed_pipe_owner_stamped_at_placement_matches_pane_context() {
        let mut pane = counter_pane();
        assert_eq!(
            pane.app.pipe_owner(),
            None,
            "owner must be unstamped before pane placement runs its setters"
        );

        pane.set_pane_id(42);
        pane.set_context_id(7);

        assert_eq!(
            pane.app.pipe_owner(),
            Some(&crate::host::scope::Scope::Pane {
                pane_id: 42,
                context_id: 7,
            }),
            "set_context_id must stamp the owning Scope::Pane using the SAME \
             pane_id set_pane_id just assigned"
        );
    }

    #[test]
    fn queued_host_event_marks_inactive_wasm_pane_ready_to_tick() {
        let mut pane = counter_pane();
        assert!(!pane.has_pending_inputs());
        pane.complete_host_effect(InputEvent::EventUnsubscriptionResult(
            EventUnsubscriptionResultEvent {
                request_id: "unsub-1".to_string(),
                removed: true,
                error: None,
            },
        ));
        assert!(pane.has_pending_inputs());
    }

    fn key(k: &str) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: k.to_string(),
            modifiers: Modifiers {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false,
            },
            pressed: true,
        })
    }

    fn file_read(path: &str) -> Effect {
        Effect::FileRead(FileReadEffect {
            path: path.to_string(),
        })
    }

    fn file_write(path: &str, content: &[u8]) -> Effect {
        Effect::FileWrite(FileWriteEffect {
            path: path.to_string(),
            content: content.to_vec(),
        })
    }

    fn http_fetch(url: &str) -> Effect {
        Effect::HttpFetch(HttpFetchEffect {
            url: url.to_string(),
            method: "GET".to_string(),
            headers: vec![("accept".to_string(), "text/plain".to_string())],
            body: None,
        })
    }

    fn pop_event(p: &mut WasmPane) -> InputEvent {
        p.queue.pop_front().expect("queued event")
    }

    fn request_capability(capability_id: impl Into<String>) -> Effect {
        Effect::RequestCapability(capability_id.into())
    }

    /// Stint 1344 guard: a WASM guest names hostile text in every effect the
    /// pane executes, before and after the WASM-form grants (`fs:read:<dir>`,
    /// `fs:write:<dir>`, `net:fetch:<host>` and the session capabilities), with
    /// one read that succeeds on a hostile file name. No captured log line,
    /// debug included, may hold a raw control, bidi or invisible character.
    /// This runs at pane level: the host's own handling of the effects it
    /// queues (`dispatch.rs`) only runs in a live host, and lines logged on
    /// other threads (HTTP and AI workers) cannot be captured.
    #[test]
    fn wasm_guest_cannot_put_raw_text_in_any_log_line() {
        let capture = crate::testing::test_log::capture_with_debug();
        let dir = tempfile::tempdir().unwrap();
        let readable = dir.path().join("evil\u{1b}[31m.txt");
        std::fs::write(&readable, "x").unwrap();
        let h = format!("\u{1b}]0;F\u{7}\u{202e}\u{200b}\nFORGED{}", "x".repeat(300));
        let effects = |h: &str| {
            vec![
                file_read(&readable.display().to_string()),
                Effect::DeclareTools(DeclareToolsEffect {
                    tools: vec![
                        super::super::wasm_view::bindings::plexi::platform::types::ToolDecl {
                            name: h.to_string(),
                            description: h.to_string(),
                            input_schema_json: h.to_string(),
                            output_schema_json: r#"{"type":"object"}"#.to_string(),
                            timeout_ms: None,
                            read_only: true,
                        },
                    ],
                }),
                Effect::ToolResult(ToolResultEffect {
                    call_id: h.to_string(),
                    output_json: Some(h.to_string()),
                    error: Some(h.to_string()),
                }),
                Effect::SetTitle(h.to_string()),
                Effect::SetStatus(h.to_string()),
                file_read(h),
                file_write(h, b"x"),
                http_fetch(h),
                ai_query(h),
                declare_stream(h),
                emit_event(h),
                open_picker(h, WitFilePickerMode::Open, false),
                Effect::SubscribeEventStreams(SubscribeEventStreamsEffect {
                    request_id: h.to_string(),
                    plugin_id: h.to_string(),
                    event_names: vec![h.to_string()],
                    payload_mode: h.to_string(),
                    trigger_mode: h.to_string(),
                    resource_id: Some(h.to_string()),
                }),
                Effect::UnsubscribeEventStreams(UnsubscribeEventStreamsEffect {
                    request_id: h.to_string(),
                    subscription_id: h.to_string(),
                }),
                Effect::ClipboardWrite(h.to_string()),
                Effect::Notify(NotificationEffect {
                    title: h.to_string(),
                    body: h.to_string(),
                    icon: None,
                }),
                Effect::Spawn(SpawnEffect {
                    plugin_id: h.to_string(),
                    layout: Some(h.to_string()),
                    args: vec![h.to_string()],
                }),
                request_capability(h),
            ]
        };
        let mut p = pane(0.0);
        for effect in effects(&h) {
            p.exec(effect, 0);
        }
        let _ = p.dispatch_ui_action(h.clone(), 0);
        let fs_read = format!("fs:read:{}", dir.path().display());
        let fs_write = format!("fs:write:{}", dir.path().display());
        for capability in [
            fs_read.as_str(),
            fs_write.as_str(),
            "net:fetch:example.invalid",
            "clipboard.write",
            "notify",
            "spawn.plugin",
        ] {
            p.exec(request_capability(capability), 0);
            p.decide_next_capability_prompt(true);
        }
        for effect in effects(&h) {
            p.exec(effect, 0);
        }
        assert!(
            !capture.lines().is_empty(),
            "the pane's lines must be captured"
        );
        for line in capture.lines() {
            if let Some(bad) = line.chars().find(|c| guest_text::is_unsafe_to_print(*c)) {
                panic!(
                    "raw {bad:?} in a log line: {:?}",
                    line.chars().take(120).collect::<String>()
                );
            }
        }
    }

    /// Stint 1344: a WASM guest's title reaches the pane label, `pane list`,
    /// `pane state` and the consent caption, so it is escaped and capped to
    /// the title cap where it arrives.
    #[test]
    fn guest_title_is_escaped_and_capped_to_the_title_cap() {
        let mut p = pane(0.0);
        let hostile = format!("\u{1b}[31mred\nforged\u{202e}{}", "A".repeat(500));
        p.exec(Effect::SetTitle(hostile), 0);
        let title = p.take_title().expect("title");
        assert!(
            !title.chars().any(guest_text::is_unsafe_to_print),
            "{title:?}"
        );
        assert!(
            title.starts_with("\\u{1b}[31mred\\nforged\\u{202e}"),
            "{title:?}"
        );
        assert!(title.ends_with(guest_text::TRUNCATED));
        // 128 characters kept; 3 of them escaped (+5, +1, +7), then the marker.
        assert_eq!(
            title.chars().count(),
            guest_text::MAX_TITLE_CHARS + 13 + guest_text::TRUNCATED.len()
        );
    }

    /// Stint 1344: a WASM guest's notification title and body are made safe
    /// before they reach the notification card and the log.
    #[test]
    fn guest_notification_text_is_escaped_where_it_arrives() {
        let mut p = pane(0.0);
        grant_capability(&mut p, "notify");
        p.exec(
            Effect::Notify(NotificationEffect {
                title: "T\u{1b}[2J".to_string(),
                body: "line one\nline two\u{200b}".to_string(),
                icon: None,
            }),
            0,
        );
        let effects = p.take_host_effects();
        let Some(WasmHostEffect::Notify { title, body, .. }) = effects.first() else {
            panic!("notify effect: {effects:?}");
        };
        assert_eq!(title, "T\\u{1b}[2J");
        assert_eq!(body, "line one\nline two\\u{200b}");
    }

    #[test]
    fn protected_effects_require_a_grant_then_leave_for_the_live_host() {
        let mut p = pane(0.0);

        p.exec(Effect::ClipboardRead, 0);
        assert!(p.take_host_effects().is_empty());
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::ClipboardReadResult(Err(_))
        ));

        p.exec(Effect::ClipboardWrite("secret".to_string()), 0);
        assert!(p.take_host_effects().is_empty());
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::ClipboardWriteResult(Err(_))
        ));

        grant_capability(&mut p, "clipboard.read");
        p.exec(Effect::ClipboardRead, 0);
        assert_eq!(p.take_host_effects(), vec![WasmHostEffect::ClipboardRead]);
        p.complete_host_effect(InputEvent::ClipboardReadResult(Ok(Some(
            "copied".to_string(),
        ))));
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::ClipboardReadResult(Ok(Some(text))) if text == "copied"
        ));

        grant_capability(&mut p, "clipboard.write");
        p.exec(Effect::ClipboardWrite("secret".to_string()), 0);
        assert_eq!(
            p.take_host_effects(),
            vec![WasmHostEffect::ClipboardWrite {
                text: "secret".to_string()
            }]
        );

        p.complete_host_effect(InputEvent::ClipboardWriteResult(Ok(())));
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::ClipboardWriteResult(Ok(()))
        ));
    }

    #[test]
    fn notify_and_spawn_round_trip_through_live_host_effect_queue() {
        let mut p = pane(0.0);
        grant_capability(&mut p, "notify");
        grant_capability(&mut p, "spawn.plugin");

        p.exec(
            Effect::Notify(NotificationEffect {
                title: "Saved".to_string(),
                body: "Document saved".to_string(),
                icon: None,
            }),
            0,
        );
        p.exec(
            Effect::Spawn(SpawnEffect {
                plugin_id: "com.plexi.counter".to_string(),
                layout: Some("split_h".to_string()),
                args: vec!["--demo".to_string()],
            }),
            0,
        );
        assert_eq!(
            p.take_host_effects(),
            vec![
                WasmHostEffect::Notify {
                    title: "Saved".to_string(),
                    body: "Document saved".to_string(),
                    icon: None,
                },
                WasmHostEffect::Spawn {
                    plugin_id: "com.plexi.counter".to_string(),
                    layout: Some("split_h".to_string()),
                    args: vec!["--demo".to_string()],
                },
            ]
        );
        p.complete_host_effect(InputEvent::NotifyResult(Ok(())));
        p.complete_host_effect(InputEvent::SpawnResult(Ok(42)));
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::NotifyResult(Ok(()))
        ));
        assert!(matches!(pop_event(&mut p), InputEvent::SpawnResult(Ok(42))));
    }

    fn grant_capability(p: &mut WasmPane, capability_id: &str) {
        p.exec(request_capability(capability_id.to_string()), 0);
        assert_eq!(
            p.pending_capability_prompt()
                .map(WasmCapabilityPrompt::capability_id),
            Some(capability_id)
        );
        p.decide_next_capability_prompt(true);
        match pop_event(p) {
            InputEvent::CapabilityGranted(granted) => assert_eq!(granted, capability_id),
            other => panic!("expected capability-granted event, got {other:?}"),
        }
    }

    struct FakeNet;

    impl NetService for FakeNet {
        fn http(
            &self,
            method: &str,
            url: &str,
            headers: &HashMap<String, String>,
            body: Option<&str>,
            _max_body_bytes: u64,
        ) -> HostHttpResponse {
            let mut response_headers = HashMap::new();
            response_headers.insert("content-type".to_string(), vec!["text/plain".to_string()]);
            HostHttpResponse {
                status: 201,
                truncated: false,
                body: format!(
                    "{method} {url} accept={} body={}",
                    headers.get("accept").map(String::as_str).unwrap_or(""),
                    body.unwrap_or("")
                ),
                error: None,
                response_headers,
            }
        }
    }

    struct FakeAiBroker {
        calls: Arc<AtomicUsize>,
    }

    impl AiBroker for FakeAiBroker {
        fn dispatch(
            &self,
            request: AiBrokerRequest,
            on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
        ) -> crate::plexi_ai::broker::AiBrokerResponse {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.agent, None, "plugin AI runs on the default entry");
            assert_eq!(request.messages.len(), 1);
            on_delta(crate::plexi_ai::turn_loop::TurnDelta::Text("stream "));
            crate::plexi_ai::broker::AiBrokerResponse::ok("stream final".to_string(), 3, 4)
        }
    }

    fn ai_query(request_id: &str) -> Effect {
        Effect::AiQuery(AiQueryEffect {
            request_id: request_id.to_string(),
            system: "You are concise.".to_string(),
            messages: vec![WitAiMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
        })
    }

    fn declare_stream(name: &str) -> Effect {
        Effect::DeclareEventStreams(DeclareEventStreamsEffect {
            streams: vec![WitEventStreamDecl {
                name: name.to_string(),
                schema_json: r#"{"type":"object"}"#.to_string(),
                description: Some("test stream".to_string()),
            }],
        })
    }

    fn emit_event(name: &str) -> Effect {
        Effect::EmitEvent(EmitEventEffect {
            event: name.to_string(),
            actor: "plugin".to_string(),
            actor_id: None,
            caused_by: None,
            summary: "Moved".to_string(),
            resource_id: "game-1".to_string(),
            resource_scope: Some("game".to_string()),
            revision_after: "rev-1".to_string(),
            payload_json: Some(r#"{"move":"e4"}"#.to_string()),
            state_ref: None,
            revision_before: None,
            rollback_token: None,
            changed_resources: vec!["game-1".to_string()],
            suggested_trigger: Some("conversation".to_string()),
        })
    }

    fn collect_async_events(p: &mut WasmPane, min_events: usize) {
        for _ in 0..50 {
            p.collect_http_results();
            if p.queue.len() >= min_events {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn open_picker(request_id: &str, mode: WitFilePickerMode, multiple: bool) -> Effect {
        Effect::OpenFilePicker(OpenFilePickerEffect {
            request_id: request_id.to_string(),
            filter: vec![],
            multiple,
            mode,
        })
    }

    fn scripted_picker(
        outcomes: Vec<crate::host::services::FilePickOutcome>,
    ) -> Arc<dyn PickerService> {
        Arc::new(crate::host::services::ScriptedPickerService::from_outcomes(
            outcomes,
        ))
    }

    fn collect_picker_events(p: &mut WasmPane, min_events: usize) {
        for _ in 0..100 {
            p.collect_picker_results();
            if p.queue.len() >= min_events {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Without `fs.pick`, the picker never runs: the guest gets an immediate
    /// `file-pick-cancelled` and no fs grant is created.
    #[test]
    fn file_pick_without_capability_cancels_and_grants_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"secret").expect("seed");

        let mut p = pane(0.0);
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![secret.clone()]),
        ]));
        p.exec(open_picker("pick-1", WitFilePickerMode::Open, false), 0);

        match pop_event(&mut p) {
            InputEvent::FilePickCancelled(request_id) => assert_eq!(request_id, "pick-1"),
            other => panic!("expected file-pick-cancelled, got {other:?}"),
        }
        p.exec(file_read(&secret.to_string_lossy()), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Err(msg)) => {
                assert!(msg.contains("scope"), "unexpected error: {msg}");
            }
            other => panic!("expected denied file-read-result, got {other:?}"),
        }
    }

    /// A scripted pick grants exactly the picked file: reading it through the
    /// delivered absolute path succeeds while a sibling stays rejected.
    #[test]
    fn file_pick_grants_scoped_read_and_rejects_outside_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let picked = dir.path().join("picked.txt");
        let sibling = dir.path().join("sibling.txt");
        std::fs::write(&picked, b"picked bytes").expect("seed picked");
        std::fs::write(&sibling, b"nope").expect("seed sibling");

        let mut p = pane(0.0);
        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![picked.clone()]),
        ]));
        p.exec(open_picker("pick-2", WitFilePickerMode::Open, false), 0);
        collect_picker_events(&mut p, 1);

        let delivered = match pop_event(&mut p) {
            InputEvent::FilePicked(event) => {
                assert_eq!(event.request_id, "pick-2");
                assert_eq!(event.paths.len(), 1);
                event.paths[0].clone()
            }
            other => panic!("expected file-picked, got {other:?}"),
        };
        assert_eq!(
            std::path::PathBuf::from(&delivered),
            picked.canonicalize().expect("canonical picked")
        );

        p.exec(file_read(&delivered), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, b"picked bytes"),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }

        p.exec(file_read(&sibling.to_string_lossy()), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Err(msg)) => {
                assert!(
                    msg.contains("outside granted scope"),
                    "unexpected error: {msg}"
                );
            }
            other => panic!("expected denied file-read-result, got {other:?}"),
        }
    }

    /// A save-as pick grants a path that does not exist yet; writing then
    /// reading it back through the grant round-trips.
    #[test]
    fn save_pick_grants_new_path_for_write_and_read_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("exported.txt");

        let mut p = pane(0.0);
        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![target.clone()]),
        ]));
        p.exec(open_picker("save-1", WitFilePickerMode::Save, false), 0);
        collect_picker_events(&mut p, 1);

        let delivered = match pop_event(&mut p) {
            InputEvent::FilePicked(event) => event.paths[0].clone(),
            other => panic!("expected file-picked, got {other:?}"),
        };
        p.exec(file_write(&delivered, b"exported"), 0);
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::FileWriteResult(Ok(()))
        ));
        p.exec(file_read(&delivered), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, b"exported"),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }
    }

    /// A folder pick grants the subtree: files under the picked directory are
    /// readable and writable through absolute paths.
    #[test]
    fn folder_pick_grants_subtree_access() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).expect("mkdir");
        std::fs::write(nested.join("inner.txt"), b"inner").expect("seed");

        let mut p = pane(0.0);
        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![dir.path().to_path_buf()]),
        ]));
        p.exec(open_picker("folder-1", WitFilePickerMode::Folder, false), 0);
        collect_picker_events(&mut p, 1);

        let root = match pop_event(&mut p) {
            InputEvent::FilePicked(event) => std::path::PathBuf::from(&event.paths[0]),
            other => panic!("expected file-picked, got {other:?}"),
        };
        let inner = root.join("nested/inner.txt");
        p.exec(file_read(&inner.to_string_lossy()), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, b"inner"),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }
        let created = root.join("nested/created.txt");
        p.exec(file_write(&created.to_string_lossy(), b"created"), 0);
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::FileWriteResult(Ok(()))
        ));
    }

    /// A save-mode (file) pick grants exactly that file — its path can never be
    /// turned into a writable directory tree, even though directory creation is
    /// now allowed under folder grants.
    #[test]
    fn save_file_grant_cannot_be_written_as_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("export.wav"); // does not exist yet

        let mut p = pane(0.0);
        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![file.clone()]),
        ]));
        p.exec(open_picker("save-1", WitFilePickerMode::Save, false), 0);
        collect_picker_events(&mut p, 1);
        let granted = match pop_event(&mut p) {
            InputEvent::FilePicked(event) => std::path::PathBuf::from(&event.paths[0]),
            other => panic!("expected file-picked, got {other:?}"),
        };

        // Writing under the granted file must fail: the file grant is not a
        // directory, so its path is never created as one.
        let child = granted.join("evil.txt");
        p.exec(file_write(&child.to_string_lossy(), b"x"), 0);
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::FileWriteResult(Err(_))
        ));

        // The exact granted file still writes.
        p.exec(file_write(&granted.to_string_lossy(), b"wav"), 0);
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::FileWriteResult(Ok(()))
        ));
    }

    /// Cancelling is first-class: the guest gets `file-pick-cancelled`, no
    /// grant exists afterwards, and no request state lingers.
    #[test]
    fn cancelled_pick_reaches_guest_without_grants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("never-granted.txt");
        std::fs::write(&path, b"never").expect("seed");

        let mut p = pane(0.0);
        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Cancelled,
        ]));
        p.exec(open_picker("pick-3", WitFilePickerMode::Open, false), 0);
        collect_picker_events(&mut p, 1);

        match pop_event(&mut p) {
            InputEvent::FilePickCancelled(request_id) => assert_eq!(request_id, "pick-3"),
            other => panic!("expected file-pick-cancelled, got {other:?}"),
        }
        p.exec(file_read(&path.to_string_lossy()), 0);
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::FileReadResult(Err(_))
        ));
        p.collect_picker_results();
        assert!(p.queue.is_empty(), "no dangling picker state after cancel");
    }

    // init runs startup effects: the first get-system-stats resolves through
    // the stats source and the view shows the CPU percentage.
    #[test]
    fn init_resolves_first_stats() -> wasmtime::Result<()> {
        let mut p = pane(42.0);
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        assert!(p.view()?.visible_text().contains("42.0%"));
        Ok(())
    }

    // The repeating poll timer (id 1, 2000ms) fires once elapsed time passes
    // its deadline, requesting fresh stats that reflect the updated source.
    #[test]
    fn poll_timer_refreshes_stats() -> wasmtime::Result<()> {
        let mut p = pane(10.0);
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        assert!(p.view()?.visible_text().contains("10.0%"));

        p.stats = Box::new(FakeStats { cpu: 88.0 });
        p.tick(2_500)?; // past the 2000ms poll deadline
        assert!(p.view()?.visible_text().contains("88.0%"));
        Ok(())
    }

    // 'q' maps to a close-self effect, surfaced to the pane as wants_close.
    #[test]
    fn q_closes() -> wasmtime::Result<()> {
        let mut p = pane(5.0);
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        assert!(!p.wants_close());
        p.push_input(key("q"));
        p.tick(10)?;
        assert!(p.wants_close());
        Ok(())
    }

    // '=' x3 raises the poll interval to 5000ms; the next fire only occurs at
    // the new deadline, not the old 2000ms one.
    #[test]
    fn equals_raises_poll_interval() -> wasmtime::Result<()> {
        let mut p = pane(7.0);
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        for _ in 0..3 {
            p.push_input(key("="));
        }
        p.tick(100)?;
        // a tick at 3000ms would have fired the old 2000ms timer; with a 5000ms
        // interval there is exactly one pending timer at next_fire 100+5000.
        assert_eq!(p.timers.len(), 1);
        assert_eq!(p.timers[0].delay_ms, 5000);
        assert_eq!(p.timers[0].next_fire_ms, 5100);
        Ok(())
    }

    #[test]
    fn file_read_returns_bytes_inside_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("hello.txt");
        std::fs::write(&path, b"hello wasm").expect("seed");

        let mut p = pane(0.0);
        p.grant_fs_read_root(dir.path());
        p.exec(file_read("hello.txt"), 0);

        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, b"hello wasm"),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }
    }

    #[test]
    fn file_read_outside_scope_returns_error() {
        let root = tempfile::tempdir().expect("root tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_path = outside.path().join("secret.txt");
        std::fs::write(&outside_path, b"nope").expect("seed outside");

        let mut p = pane(0.0);
        p.grant_fs_read_root(root.path());
        p.exec(file_read(&outside_path.to_string_lossy()), 0);

        match pop_event(&mut p) {
            InputEvent::FileReadResult(Err(msg)) => {
                assert!(
                    msg.contains("outside granted scope"),
                    "unexpected error: {msg}"
                );
            }
            other => panic!("expected denied file-read-result, got {other:?}"),
        }
    }

    #[test]
    fn file_write_round_trips_through_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = pane(0.0);
        p.grant_fs_write_root(dir.path());
        p.exec(file_write("out.txt", b"written"), 0);

        match pop_event(&mut p) {
            InputEvent::FileWriteResult(Ok(())) => {}
            other => panic!("expected successful file-write-result, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("out.txt")).expect("read written file"),
            b"written"
        );
    }

    #[test]
    fn both_guest_file_adapters_refuse_host_owned_targets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("workspace");
        for directory in [".git", ".GIT", ".plexi/plugin_states", ".plexi-alpha"] {
            std::fs::create_dir_all(root.join(directory)).expect("protected directory");
        }
        std::os::unix::fs::symlink(".git", root.join("alias")).expect("git alias");
        let linked_root = root.with_file_name("linked-workspace");
        std::os::unix::fs::symlink(&root, &linked_root).expect("workspace alias");
        let mut native = pane(0.0);
        assert_eq!(
            native.access.grant_picked_path(&linked_root, true),
            Ok(root.clone())
        );
        let python_roots = std::slice::from_ref(&root);
        for relative in [
            ".git/config",
            ".GIT/config",
            ".plexi/plugin_states/x",
            ".plexi-alpha/config.toml",
            "alias/config",
        ] {
            let canary = root.join(relative);
            std::fs::write(&canary, b"canary").expect("seed canary");
            let absolute = canary.to_str().expect("UTF-8 path");
            native.exec(file_read(relative), 0);
            let read = pop_event(&mut native);
            native.exec(file_write(relative, b"changed"), 0);
            let write = pop_event(&mut native);
            for for_write in [false, true] {
                let workspace = resolve_plugin_fs_path(&root, python_roots, relative, for_write);
                let picked = resolve_plugin_fs_path(&root, python_roots, absolute, for_write);
                assert!(
                    matches!(&workspace, Err(message) if message.contains("protected path"))
                        && matches!(&picked, Err(message) if message.contains("protected path")),
                    "{relative} for_write={for_write}: Python workspace={workspace:?}, picker={picked:?}, native read={read:?}, write={write:?}"
                );
            }
            assert!(
                matches!(&read, InputEvent::FileReadResult(Err(message))
                    if message.contains("protected path"))
                    && matches!(&write, InputEvent::FileWriteResult(Err(message))
                        if message.contains("protected path")),
                "{relative}: native read={read:?}, write={write:?}"
            );
            assert_eq!(std::fs::read(&canary).expect("read canary"), b"canary");
        }

        let missing = "new/.git/config";
        native.exec(file_read(missing), 0);
        assert!(matches!(
            pop_event(&mut native),
            InputEvent::FileReadResult(Err(_))
        ));
        native.exec(file_write(missing, b"changed"), 0);
        let write = pop_event(&mut native);
        assert!(
            matches!(&write, InputEvent::FileWriteResult(Err(message))
                if message.contains("protected path")),
            "{missing}: native write={write:?}"
        );
        assert!(!root.join("new").exists());

        for relative in [
            "ordinary.txt",
            ".gitignore",
            ".github/x.yml",
            "media/a/b.wav",
        ] {
            let path = root.join(relative);
            native.exec(file_write(relative, b"ordinary"), 0);
            assert!(matches!(
                pop_event(&mut native),
                InputEvent::FileWriteResult(Ok(()))
            ));
            native.exec(file_read(relative), 0);
            assert!(matches!(
                pop_event(&mut native),
                InputEvent::FileReadResult(Ok(bytes)) if bytes == b"ordinary"
            ));
            for for_write in [false, true] {
                assert_eq!(
                    resolve_plugin_fs_path(&linked_root, python_roots, relative, for_write),
                    Ok(path.clone())
                );
            }
        }
    }

    #[test]
    fn write_through_a_dangling_link_is_refused() {
        let dir = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside workspace");
        let root = dir.path().canonicalize().expect("canonical workspace");
        std::fs::create_dir(root.join(".git")).expect("git directory");
        let mut native = pane(0.0);
        native
            .access
            .grant_picked_path(&root, true)
            .expect("native folder grant");

        for target in [root.join(".git/planted"), outside.path().join("planted")] {
            let dangling = root.join("dangling");
            std::os::unix::fs::symlink(&target, &dangling).expect("dangling link");
            let python = resolve_plugin_fs_path(&root, &[], "dangling", true);
            native.exec(file_write("dangling", b"changed"), 0);
            let write = pop_event(&mut native);
            assert!(
                matches!(&python, Err(message) if message.contains("resolve"))
                    && matches!(&write, InputEvent::FileWriteResult(Err(message))
                        if message.contains("resolve"))
                    && !target.exists(),
                "{}: Python workspace={python:?}, native write={write:?}",
                target.display()
            );
            std::fs::remove_file(&dangling).expect("remove dangling link");
        }
    }

    #[test]
    fn file_write_then_read_round_trips_binary_exact() {
        // Every byte value, including invalid UTF-8 and NULs (stint 0509).
        let payload: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = pane(0.0);
        p.grant_fs_write_root(dir.path());
        p.grant_fs_read_root(dir.path());

        p.exec(file_write("clip.bin", &payload), 0);
        match pop_event(&mut p) {
            InputEvent::FileWriteResult(Ok(())) => {}
            other => panic!("expected successful file-write-result, got {other:?}"),
        }

        p.exec(file_read("clip.bin"), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, payload),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }
    }

    #[test]
    fn file_write_over_size_limit_returns_named_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = pane(0.0);
        p.grant_fs_write_root(dir.path());
        p.exec(
            Effect::FileWrite(FileWriteEffect {
                path: "big.bin".to_string(),
                content: vec![0u8; crate::host::MAX_FILE_IO_BYTES + 1],
            }),
            0,
        );
        match pop_event(&mut p) {
            InputEvent::FileWriteResult(Err(msg)) => {
                assert!(
                    msg.contains(&crate::host::MAX_FILE_IO_BYTES.to_string()),
                    "error must name the limit: {msg}"
                );
                assert!(
                    !dir.path().join("big.bin").exists(),
                    "oversize write must not touch disk"
                );
            }
            other => panic!("expected denied file-write-result, got {other:?}"),
        }
    }

    #[test]
    fn http_fetch_round_trips_via_net_service() {
        let mut p = pane(0.0);
        p.grant_net_host("api.test");
        p.set_net_service(Arc::new(FakeNet));
        p.exec(http_fetch("https://api.test/status"), 0);

        for _ in 0..20 {
            p.collect_http_results();
            if !p.queue.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        match pop_event(&mut p) {
            InputEvent::HttpResponse(resp) => {
                assert_eq!(resp.status, 201);
                assert_eq!(
                    resp.body,
                    b"GET https://api.test/status accept=text/plain body="
                );
                assert_eq!(
                    resp.headers,
                    vec![("content-type".to_string(), "text/plain".to_string())]
                );
            }
            other => panic!("expected http-response, got {other:?}"),
        }
    }

    #[test]
    fn http_fetch_denied_host_returns_403_response() {
        let mut p = pane(0.0);
        p.set_net_service(Arc::new(FakeNet));
        p.exec(http_fetch("https://api.test/status"), 0);

        match pop_event(&mut p) {
            InputEvent::HttpResponse(resp) => {
                assert_eq!(resp.status, 403);
                assert!(String::from_utf8_lossy(&resp.body).contains("not granted"));
            }
            other => panic!("expected denied http-response, got {other:?}"),
        }
    }

    #[test]
    fn request_capability_grant_and_deny_queue_guest_events() {
        let mut p = pane(0.0);
        let granted_cap = "unknown:feature";
        p.exec(request_capability(granted_cap), 0);
        assert!(p.has_pending_capability_prompt());
        p.decide_next_capability_prompt(true);
        match pop_event(&mut p) {
            InputEvent::CapabilityGranted(cap) => assert_eq!(cap, granted_cap),
            other => panic!("expected capability-granted, got {other:?}"),
        }

        p.exec(request_capability(granted_cap), 0);
        match pop_event(&mut p) {
            InputEvent::CapabilityGranted(cap) => assert_eq!(cap, granted_cap),
            other => panic!("expected session grant auto-answer, got {other:?}"),
        }

        let denied_cap = "fs:read:/nope";
        p.exec(request_capability(denied_cap), 0);
        assert!(p.has_pending_capability_prompt());
        p.decide_next_capability_prompt(false);
        match pop_event(&mut p) {
            InputEvent::CapabilityDenied(cap) => assert_eq!(cap, denied_cap),
            other => panic!("expected capability-denied, got {other:?}"),
        }

        p.exec(request_capability(denied_cap), 0);
        match pop_event(&mut p) {
            InputEvent::CapabilityDenied(cap) => assert_eq!(cap, denied_cap),
            other => panic!("expected session deny auto-answer, got {other:?}"),
        }
    }

    /// Stint 1238 step 1: a native WASM pane's capability checks trace its
    /// plugin and pane instance as the requesting principal.
    #[test]
    fn wasm_runtime_check_traces_its_plugin_instance_principal() {
        use crate::broker::gate::gate_log_contains;

        let mut p = pane(0.0);
        p.set_pane_id(4242);
        let plugin_id = p.app.plugin_id().to_string();
        p.exec(request_capability("clipboard.read"), 0);
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id}#4242 effect=clipboard.read resource_class=capability decision=ask mechanism=wasm_queue"
        )));
        p.decide_next_capability_prompt(false);
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id}#4242 effect=clipboard.read resource_class=capability decision=deny mechanism=wasm_prompt_session"
        )));
        p.exec(request_capability("clipboard.read"), 0);
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id}#4242 effect=clipboard.read resource_class=capability decision=deny mechanism=wasm_session"
        )));
    }

    /// Stint 1238 characterisation matrix, native WASM rows (see
    /// `crate::broker::admission_matrix`). Launch goes through
    /// `PermissionMonitor::materialize_wasm_sets` and `with_broker`, as
    /// `open_wasm_view_pane` does; the guest
    /// then asks with `request-capability`. One pane is reused with its
    /// capability state cleared between cells, so the fixture compiles once.
    #[test]
    fn wasm_runtime_admission_matrix() {
        use crate::broker::admission_matrix::{self as matrix, Family, Mech, Outcome, Runtime};
        use crate::broker::gate::PermissionMonitor;

        // The fixture pane's own id: each use is decided for the pane's plugin.
        const PLUGIN: &str = "sysmon-pane";
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let ws = tempfile::tempdir().unwrap();
        let ws = ws.path();
        let families = [
            Family::FsRead,
            Family::FsWrite,
            Family::Network,
            Family::Ai,
            Family::Clipboard,
            Family::Panes,
            Family::Notify,
        ];
        let mut reused = Some(pane(0.0));
        let checked = matrix::verify(Runtime::Wasm, &families, ws, |_, id, state| {
            let monitor = PermissionMonitor::ephemeral();
            matrix::seed_plugin_capability(&monitor, PLUGIN, ws, id, state);
            let declared: HashSet<String> = if matrix::plugin_declares(state) {
                HashSet::from([id.to_string()])
            } else {
                HashSet::new()
            };
            let (granted, blocked) = monitor.materialize_wasm_sets(
                &crate::broker::principal::PluginInstance::new(PLUGIN, None),
                &crate::host::plugin_admission::test_package(PLUGIN),
                ws,
                &declared,
            );
            let mech = if matrix::manifest_minted(&monitor, PLUGIN, id) {
                Mech::ManifestAsGrant
            } else {
                Mech::LaunchRow
            };
            let mut p = reused.take().expect("pane");
            p.session_grants.clear();
            p.session_blocks.clear();
            p.capability_ids.clear();
            p.pending_capability_prompts.clear();
            p.queue.clear();
            let mut p = p.with_broker(
                ws.to_path_buf(),
                Some(monitor.clone()),
                granted.into_iter().chain(blocked),
            );
            p.exec(request_capability(id.to_string()), 0);
            let observed = if p.has_pending_capability_prompt() {
                (Outcome::Ask, Mech::WasmQueue)
            } else {
                match pop_event(&mut p) {
                    InputEvent::CapabilityGranted(_) => (Outcome::Admit, mech),
                    InputEvent::CapabilityDenied(_) => (Outcome::Deny, mech),
                    other => panic!("{id} {state:?}: unexpected event {other:?}"),
                }
            };
            reused = Some(p);
            observed
        });
        assert_eq!(checked, 9 * matrix::STATES.len());
    }

    /// Stint 1489 (Codex round 2, finding 1): a Python plugin's exact
    /// `ai.query` grants (a spent "Grant once", or a plugin-wide "Always
    /// allow") answer only exact Python requests. A WASM pane launched with
    /// the same plugin id and workspace gets no AI capability from them: its
    /// request asks.
    #[test]
    fn python_exact_grants_never_become_wasm_launch_capabilities() {
        use crate::broker::gate::{Admission, AdmitRequest, ApprovalChoice, PermissionMonitor};
        use crate::broker::{ActorScope, TargetType};

        // The fixture pane's own id, so the WASM check reads the same rows.
        const PLUGIN: &str = "sysmon-pane";
        let ws = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::ephemeral();
        let admit = || {
            monitor.admit_plugin_capability(
                AdmitRequest {
                    call_id: "pycap_ai",
                    tool: "ai.query",
                    input_json: r#"{"request":"fp-ai"}"#,
                    principal: &crate::broker::principal::Principal::plugin_in_pane(PLUGIN, 4),
                    actor_scope: ActorScope::User,
                    trust_origin: "host",
                    workspace_root: ws.path(),
                    context_id: 9,
                    package_id: "",
                    instance_id: 4,
                    target_type: TargetType::Capability,
                },
                &crate::broker::ask::Ask::capability("ai.query", None),
            )
        };
        let wasm_asks = |monitor: &Arc<PermissionMonitor>| {
            let (granted, blocked) = monitor.materialize_wasm_sets(
                &crate::broker::principal::PluginInstance::new(PLUGIN, None),
                &crate::host::plugin_admission::test_package(PLUGIN),
                ws.path(),
                &HashSet::from(["ai.query".to_string()]),
            );
            let mut p = pane(0.0).with_broker(
                ws.path().to_path_buf(),
                Some(monitor.clone()),
                granted.into_iter().chain(blocked),
            );
            p.exec(request_capability("ai.query"), 0);
            p.has_pending_capability_prompt()
        };

        let Admission::Required { pending_request_id } = admit() else {
            panic!("the first Python request asks");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Once)
            .unwrap();
        let Admission::Proceed { grant_id, .. } = admit() else {
            panic!("the granted request proceeds");
        };
        monitor.consume_once(&grant_id, None);
        assert!(
            wasm_asks(&monitor),
            "a spent Python once grant admits no WASM AI effect"
        );

        let Admission::Required { pending_request_id } = admit() else {
            panic!("the spent grant asks again");
        };
        monitor
            .approve_pending(&pending_request_id, ApprovalChoice::Always)
            .unwrap();
        assert!(matches!(admit(), Admission::Proceed { .. }));
        assert!(
            wasm_asks(&monitor),
            "a Python always grant is not a WASM launch capability"
        );
    }

    /// Stint 1238 slice 5: a remembered decision lands only in the broker,
    /// so a revoke reaches the open pane (its next request asks) and a
    /// restart brings nothing back.
    #[test]
    fn wasm_remembered_decision_is_revoked_in_the_open_pane_and_after_restart() {
        use crate::broker::gate::PermissionMonitor;
        use crate::broker::Decision;

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let ws = tempfile::tempdir().unwrap();
        let cap = "clipboard.read";
        let plugin = "sysmon-pane";
        let grant_id = format!("cap:{plugin}:{cap}");
        // The running host's monitor is open before the pane decides.
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let mut p = pane(0.0).with_broker(
            ws.path().to_path_buf(),
            Some(monitor.clone()),
            std::iter::empty(),
        );
        p.exec(request_capability(cap), 0);
        p.decide_next_capability_prompt_remembered(
            true,
            crate::broker::consent::DecisionEvidence::for_test(cap, "grant_always"),
        );
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::CapabilityGranted(_)
        ));
        assert!(!p.session_grants.contains(cap), "no pane copy of a remembered answer");
        assert!(!profile.path().join("permissions.toml").exists());
        assert!(monitor
            .grant_store()
            .records()
            .iter()
            .any(|record| record.grant_id == grant_id && record.decision == Decision::Allow));
        p.exec(
            Effect::ClipboardRead,
            0,
        );
        assert!(matches!(
            p.take_host_effects().as_slice(),
            [WasmHostEffect::ClipboardRead]
        ));

        assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
        // The effect itself is refused in the open pane, and asks again.
        p.exec(Effect::ClipboardRead, 0);
        assert!(p.take_host_effects().is_empty(), "a revoked read ran");
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::ClipboardReadResult(Err(_))
        ));
        assert_eq!(
            p.pending_capability_prompt()
                .map(WasmCapabilityPrompt::capability_id),
            Some(cap)
        );
        let restarted = PermissionMonitor::reload_for_test(profile.path());
        assert_eq!(restarted.capability_decision(plugin, &crate::host::plugin_admission::test_package(plugin), ws.path(), cap), None);
        let (granted, _) = restarted.materialize_wasm_sets(
            &crate::broker::principal::PluginInstance::new(plugin, None),
            &crate::host::plugin_admission::test_package(plugin),
            ws.path(),
            &HashSet::from([cap.to_string()]),
        );
        assert!(!granted.contains(cap), "a revoked grant came back on restart");
    }

    /// Without `remember`, the decision lives only in the pane's session set:
    /// nothing reaches the monitor or a legacy file. A standing denial filed
    /// later still wins over it at the next use.
    #[test]
    fn wasm_session_decision_stays_in_the_pane() {
        use crate::broker::gate::PermissionMonitor;

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let ws = tempfile::tempdir().unwrap();
        let cap = "clipboard.read";
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let mut p = pane(0.0).with_broker(
            ws.path().to_path_buf(),
            Some(monitor.clone()),
            std::iter::empty(),
        );
        p.exec(request_capability(cap), 0);
        p.decide_next_capability_prompt(true);
        assert!(p.session_grants.contains(cap));
        assert!(!profile.path().join("permissions.toml").exists());
        assert!(!monitor
            .grant_store()
            .records()
            .iter()
            .any(|record| record.target_id == cap));
        pop_event(&mut p);

        crate::broker::admission_matrix::seed_plugin_capability(
            &monitor,
            "sysmon-pane",
            ws.path(),
            cap,
            crate::broker::admission_matrix::GrantState::Denied,
        );
        p.exec(Effect::ClipboardRead, 0);
        assert!(p.take_host_effects().is_empty(), "a denied read ran");
    }

    // ── Host-owned surface pacing (stint 0552) ──────────────────────────────
    //
    // sysmon declares a repeating poll timer, which is exactly the shape a
    // surface plugin uses to declare its cadence, so these drive the real pacing
    // path without needing a GPU surface allocated.

    fn live_pane() -> LiveWasmPane {
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "sysmon",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.inner
            .init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])
            .expect("init");
        live
    }

    #[test]
    fn declared_frame_interval_reports_the_apps_repeating_cadence() {
        let live = live_pane();
        let declared = live
            .inner
            .declared_frame_interval()
            .expect("plugin declared a repeating cadence");
        assert_eq!(
            declared,
            Duration::from_millis(live.inner.timers[0].delay_ms as u64)
        );
        assert_ne!(
            declared,
            live.clock.target_interval(),
            "fixture must declare something other than the constructed 60 Hz \
             for this suite to prove anything"
        );
    }

    #[test]
    fn surface_step_retargets_the_clock_at_the_declared_rate() {
        let mut live = live_pane();
        let declared = live.inner.declared_frame_interval().expect("declared");
        live.step_surface(Instant::now(), 0).expect("step");
        assert_eq!(
            live.clock.target_interval(),
            declared.clamp(
                super::super::wasm_frame::MIN_TARGET_INTERVAL,
                super::super::wasm_frame::MAX_TARGET_INTERVAL,
            )
        );
    }

    #[test]
    fn surface_steps_drive_the_guest_clock_by_whole_fixed_steps() {
        let mut live = live_pane();
        let t0 = Instant::now();
        // The baseline step lands ON the arming instant, not one interval past
        // it — otherwise every surface plugin fires its frame timer early on the
        // first paint after init.
        let (baseline, _) = live.step_surface(t0, 7_000).expect("baseline");
        assert_eq!(baseline, 7_000);

        // Three whole intervals plus a partial: three steps, remainder banked.
        let dt = live.clock.target_interval();
        let (sim, step) = live
            .step_surface(t0 + dt * 3 + dt / 2, 7_000)
            .expect("step");
        assert_eq!(step.steps, 3);
        assert_eq!(step.dropped, 0);
        assert_eq!(sim, 7_000 + (dt * 3).as_millis() as u64);
    }

    #[test]
    fn surface_guest_clock_keeps_sub_millisecond_step_remainder() {
        let mut live = live_pane();
        // No declared cadence: the host default is 16.666… ms, which truncates
        // to 16 ms per step and would bleed ~40 ms of guest time per second.
        live.inner.timers.clear();
        let t0 = Instant::now();
        let dt = live.clock.target_interval();
        let (baseline, _) = live.step_surface(t0, 0).expect("baseline");
        for i in 1..=60 {
            live.step_surface(t0 + dt * i, 0).expect("step");
        }
        let elapsed = live.guest_now_ms() - baseline;
        assert!(
            (999..=1001).contains(&elapsed),
            "60 steps of the default cadence must be ~1s of guest time, got {elapsed}ms"
        );
    }

    #[test]
    fn surface_catch_up_is_bounded_and_the_remainder_is_dropped_not_deferred() {
        let mut live = live_pane();
        let t0 = Instant::now();
        let (after_baseline, _) = live.step_surface(t0, 0).expect("baseline");
        let declared = live.clock.target_interval();
        let dt = declared.as_millis() as u64;

        // A 20-interval stall: simulate up to the clock's bound, drop the rest.
        let (sim, step) = live.step_surface(t0 + declared * 20, 0).expect("stall");
        assert!(
            step.steps > 0 && step.steps < 20,
            "catch-up must be bounded, ran {} steps",
            step.steps
        );
        assert_eq!(step.steps + step.dropped, 20, "no owed step goes missing");
        assert_eq!(live.telemetry.dropped(), step.dropped as u64);
        // Simulation was skipped, but the guest clock still tracks wall time —
        // it must not strand a whole stall behind.
        assert_eq!(sim, after_baseline + dt * 20);

        // Dropped steps are never repaid: the next on-cadence repaint grants
        // exactly one, with no backlog.
        let dropped_so_far = live.telemetry.dropped();
        let (next, step) = live
            .step_surface(t0 + declared * 20 + declared, 0)
            .expect("next");
        assert_eq!(step.steps, 1);
        assert_eq!(step.dropped, 0);
        assert_eq!(next, sim + dt);
        assert_eq!(live.telemetry.dropped(), dropped_so_far);
    }

    #[test]
    fn guest_timestamps_follow_the_surface_clock_once_it_starts_stepping() {
        let mut live = live_pane();
        assert!(
            live.sim_ns.is_none(),
            "a pane that has not stepped a surface runs on wall time"
        );
        let (sim, _) = live.step_surface(Instant::now(), 4_000).expect("step");
        assert_eq!(live.guest_now_ms(), sim);
    }

    #[test]
    fn surface_repaint_delay_includes_the_egui_predicted_frame() {
        let mut live = live_pane();
        live.step_surface(Instant::now(), 0).expect("step");
        let predicted = Duration::from_millis(8);
        let now = Instant::now();
        assert_eq!(
            live.surface_repaint_delay(now, predicted),
            live.clock.target_interval() + predicted
        );
    }

    #[test]
    fn live_wasm_pane_reports_pending_capability_prompt_for_focus() {
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        assert!(!live.has_pending_capability_prompt());
        live.inner.exec(request_capability("fs:read:/tmp"), 0);
        assert!(live.has_pending_capability_prompt());
        live.inner.decide_next_capability_prompt(false);
        assert!(!live.has_pending_capability_prompt());
    }

    #[test]
    fn fs_read_effect_is_blocked_until_scoped_capability_grant() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), b"hello wasm").expect("seed");
        let mut p = pane(0.0);

        p.exec(file_read("hello.txt"), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Err(msg)) => {
                assert!(msg.contains("no filesystem scope granted"));
            }
            other => panic!("expected denied file-read-result, got {other:?}"),
        }

        let capability = format!("fs:read:{}", dir.path().display());
        grant_capability(&mut p, &capability);
        p.exec(file_read("hello.txt"), 0);
        match pop_event(&mut p) {
            InputEvent::FileReadResult(Ok(bytes)) => assert_eq!(bytes, b"hello wasm"),
            other => panic!("expected successful file-read-result, got {other:?}"),
        }
    }

    #[test]
    fn fs_write_effect_is_blocked_until_scoped_capability_grant() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = pane(0.0);

        p.exec(file_write("out.txt", b"written"), 0);
        match pop_event(&mut p) {
            InputEvent::FileWriteResult(Err(msg)) => {
                assert!(msg.contains("no filesystem scope granted"));
            }
            other => panic!("expected denied file-write-result, got {other:?}"),
        }

        let capability = format!("fs:write:{}", dir.path().display());
        grant_capability(&mut p, &capability);
        p.exec(file_write("out.txt", b"written"), 0);
        match pop_event(&mut p) {
            InputEvent::FileWriteResult(Ok(())) => {}
            other => panic!("expected successful file-write-result, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("out.txt")).expect("read written file"),
            b"written"
        );
    }

    #[test]
    fn http_fetch_effect_is_blocked_until_scoped_capability_grant() {
        let mut p = pane(0.0);
        p.set_net_service(Arc::new(FakeNet));

        p.exec(http_fetch("https://api.test/status"), 0);
        match pop_event(&mut p) {
            InputEvent::HttpResponse(resp) => assert_eq!(resp.status, 403),
            other => panic!("expected denied http-response, got {other:?}"),
        }

        grant_capability(&mut p, "net:fetch:api.test");
        p.exec(http_fetch("https://api.test/status"), 0);

        for _ in 0..20 {
            p.collect_http_results();
            if !p.queue.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        match pop_event(&mut p) {
            InputEvent::HttpResponse(resp) => assert_eq!(resp.status, 201),
            other => panic!("expected allowed http-response, got {other:?}"),
        }
    }

    #[test]
    fn ai_query_denied_does_not_call_broker() {
        let mut p = pane(0.0);
        let calls = Arc::new(AtomicUsize::new(0));
        p.set_ai_broker(Arc::new(FakeAiBroker {
            calls: Arc::clone(&calls),
        }));
        p.exec(request_capability("ai.query"), 0);
        p.decide_next_capability_prompt(false);
        match pop_event(&mut p) {
            InputEvent::CapabilityDenied(capability) => assert_eq!(capability, "ai.query"),
            other => panic!("expected capability-denied, got {other:?}"),
        }

        p.exec(ai_query("q-denied"), 0);
        match pop_event(&mut p) {
            InputEvent::AiResponse(resp) => {
                assert_eq!(resp.request_id, "q-denied");
                assert!(resp.content.is_none());
                assert!(resp.error.as_deref().unwrap_or_default().contains("denied"));
            }
            other => panic!("expected denied ai-response, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ai_query_granted_streams_and_returns_final_response() {
        let mut p = pane(0.0);
        let calls = Arc::new(AtomicUsize::new(0));
        p.set_ai_broker(Arc::new(FakeAiBroker {
            calls: Arc::clone(&calls),
        }));
        grant_capability(&mut p, "ai.query");

        p.exec(ai_query("q-ok"), 0);
        collect_async_events(&mut p, 3);

        match pop_event(&mut p) {
            InputEvent::AiStreamChunk(chunk) => {
                assert_eq!(chunk.request_id, "q-ok");
                assert_eq!(chunk.delta, "stream ");
                assert!(!chunk.done);
            }
            other => panic!("expected ai-stream-chunk, got {other:?}"),
        }
        match pop_event(&mut p) {
            InputEvent::AiStreamChunk(chunk) => {
                assert_eq!(chunk.request_id, "q-ok");
                assert!(chunk.done);
            }
            other => panic!("expected final ai-stream-chunk, got {other:?}"),
        }
        match pop_event(&mut p) {
            InputEvent::AiResponse(resp) => {
                assert_eq!(resp.request_id, "q-ok");
                assert_eq!(resp.content.as_deref(), Some("stream final"));
                assert_eq!(resp.tokens_in, 3);
                assert_eq!(resp.tokens_out, 4);
                assert!(resp.error.is_none());
            }
            other => panic!("expected final ai-response, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Declares and emits cross to the host, which resolves the pane's
    /// plugin and context at use; the pane records nothing itself.
    #[test]
    fn plugin_event_publishes_cross_the_host_boundary() {
        use crate::app::view_trait::ViewCommand;
        let mut p = pane(0.0);
        p.exec(declare_stream("move.played"), 0);
        p.exec(emit_event("move.played"), 0);
        let commands = p.take_view_commands();
        assert!(matches!(
            &commands[..],
            [
                ViewCommand::PluginEventRequest {
                    request: plexi_protocol::HostRequest::DeclareEventStreams { streams },
                    pane_id: None,
                },
                ViewCommand::PluginEventRequest {
                    request: plexi_protocol::HostRequest::EmitEvent { event, resource_id, .. },
                    pane_id: None,
                },
            ] if streams[0].name == "move.played" && event == "move.played" && resource_id == "game-1"
        ));
        assert!(p.queue.is_empty(), "the host answers, not the pane");
    }

    #[test]
    fn plugin_event_emit_with_invalid_payload_is_refused_in_the_pane() {
        let mut p = pane(0.0);
        let Effect::EmitEvent(mut emit) = emit_event("move.played") else {
            unreachable!()
        };
        emit.payload_json = Some("{".to_string());
        p.exec(Effect::EmitEvent(emit), 0);
        match pop_event(&mut p) {
            InputEvent::EmitEventResult(Err(msg)) => assert!(msg.contains("invalid payload json")),
            other => panic!("expected emit-event error, got {other:?}"),
        }
        assert!(p.take_view_commands().is_empty());
    }

    #[test]
    fn subscribe_and_unsubscribe_effects_cross_the_host_boundary() {
        let mut p = pane(0.0);
        p.exec(
            Effect::SubscribeEventStreams(SubscribeEventStreamsEffect {
                request_id: "subscribe-1".to_string(),
                plugin_id: "python-notes".to_string(),
                event_names: vec!["note.saved".to_string()],
                payload_mode: "full".to_string(),
                trigger_mode: "conversation".to_string(),
                resource_id: Some("note-1".to_string()),
            }),
            0,
        );
        assert_eq!(
            p.take_host_effects(),
            vec![WasmHostEffect::SubscribeEvents {
                request_id: "subscribe-1".to_string(),
                plugin_id: "python-notes".to_string(),
                event_names: vec!["note.saved".to_string()],
                payload_mode: plexi_protocol::PayloadMode::Full,
                trigger_mode: plexi_protocol::TriggerMode::Conversation,
                resource_id: Some("note-1".to_string()),
            }]
        );

        p.exec(
            Effect::UnsubscribeEventStreams(UnsubscribeEventStreamsEffect {
                request_id: "unsubscribe-1".to_string(),
                subscription_id: "sub-1".to_string(),
            }),
            0,
        );
        assert_eq!(
            p.take_host_effects(),
            vec![WasmHostEffect::UnsubscribeEvents {
                request_id: "unsubscribe-1".to_string(),
                subscription_id: "sub-1".to_string(),
            }]
        );
    }

    #[test]
    fn subscribed_host_event_enters_wasm_update_queue() {
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "sysmon",
            StateSnapshot { entries: vec![] },
            vec![],
        );
        live.queue_outbound_event(plexi_protocol::PlexiEvent::PluginEvent {
            subscription_id: "sub-1".to_string(),
            plugin_id: "python-notes".to_string(),
            event: "note.saved".to_string(),
            event_id: 9,
            resource_id: "note-1".to_string(),
            trigger_mode: plexi_protocol::TriggerMode::Conversation,
            summary: Some("Saved note".to_string()),
            payload: Some(serde_json::json!({"title": "Hello"})),
            state_ref: None,
            created_at: "2026-07-13T00:00:00Z".to_string(),
        });

        let event = live.inner.queue.pop_front().expect("queued PluginEvent");
        let InputEvent::PluginEvent(event) = event else {
            panic!("expected PluginEvent, got {event:?}");
        };
        assert_eq!(event.subscription_id, "sub-1");
        assert_eq!(event.plugin_id, "python-notes");
        assert_eq!(event.event, "note.saved");
        assert_eq!(event.payload_json.as_deref(), Some(r#"{"title":"Hello"}"#));
    }

    #[test]
    fn tool_declarations_require_both_json_schemas() {
        let mut p = pane(0.0);
        p.exec(
            Effect::DeclareTools(DeclareToolsEffect {
                tools: vec![
                    super::super::wasm_view::bindings::plexi::platform::types::ToolDecl {
                        name: "notes.search".to_string(),
                        description: "Search notes".to_string(),
                        input_schema_json: r#"{"type":"object"}"#.to_string(),
                        output_schema_json: r#"{"type":"array"}"#.to_string(),
                        timeout_ms: Some(2_000),
                        read_only: true,
                    },
                ],
            }),
            0,
        );
        let effects = p.take_host_effects();
        let WasmHostEffect::DeclareTools { tools } = &effects[0] else {
            panic!("expected DeclareTools, got {:?}", effects[0]);
        };
        assert_eq!(tools[0].name, "notes.search");
        assert_eq!(tools[0].input_schema["type"], "object");
        assert_eq!(tools[0].output_schema["type"], "array");
        assert!(tools[0].read_only);

        p.exec(
            Effect::DeclareTools(DeclareToolsEffect {
                tools: vec![
                    super::super::wasm_view::bindings::plexi::platform::types::ToolDecl {
                        name: "bad".to_string(),
                        description: "Bad schema".to_string(),
                        input_schema_json: "not-json".to_string(),
                        output_schema_json: r#"{"type":"object"}"#.to_string(),
                        timeout_ms: None,
                        read_only: false,
                    },
                ],
            }),
            0,
        );
        assert!(matches!(
            pop_event(&mut p),
            InputEvent::DeclareToolsResult(Err(error)) if error.contains("invalid input schema")
        ));
    }

    // Lane B: typed-node interactions collected by the renderer are fed back
    // into the guest update loop, so a button click changes the next view.
    #[test]
    fn ui_button_click_updates_guest_view() -> wasmtime::Result<()> {
        use egui_kittest::kittest::Queryable;

        let mut p = counter_pane();
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        assert!(p.view()?.visible_text().contains("Count: 0"));

        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let mut tree_seq: u64 = 0;
        // `set_fonts` binds the `ui-medium` family on the next frame, so the
        // first frame only registers fonts (see src/ui/AGENTS.md).
        let mut fonts_ready = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::Vec2::new(400.0, 300.0))
            .build_ui_state(
                move |ui, pane| {
                    if !fonts_ready {
                        crate::ui::theme::setup_fonts(ui.ctx());
                        fonts_ready = true;
                        ui.ctx().request_repaint();
                        return;
                    }
                    let tree = pane.view().expect("view");
                    // This runtime re-evaluates `view()` every frame, so every
                    // painted tree is a new generation — mirror the live pane.
                    tree_seq += 1;
                    let result = crate::host::wasm_render::render_ui_tree_with_surface(
                        ui, &tree, &colors, None, None, tree_seq,
                    );
                    pane.apply_render_result(result, 0, 0)
                        .expect("apply interactions");
                },
                p,
            );

        harness.get_by_label("Increment").click();
        harness.run();

        let text = harness.state_mut().view()?.visible_text();
        assert!(text.contains("Count: 1"), "guest view after click:\n{text}");
        Ok(())
    }

    #[test]
    fn host_semantic_action_updates_guest_view() -> wasmtime::Result<()> {
        let mut pane = counter_pane();
        pane.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;
        assert!(pane.view()?.visible_text().contains("Count: 0"));

        pane.dispatch_ui_action("increment", 1)?;

        let text = pane.view()?.visible_text();
        assert!(
            text.contains("Count: 1"),
            "guest view after host action:\n{text}"
        );
        Ok(())
    }

    #[test]
    fn wasm_view_normalizes_committed_semantics() -> wasmtime::Result<()> {
        let mut p = counter_pane();
        p.init(&StateSnapshot { entries: vec![] }, (400.0, 300.0), 0, &[])?;

        let state = crate::host::pane::SemanticPaneState::from_wasm_tree(
            &p.view()?,
            0,
            &ListSelections::default(),
        );

        assert_eq!(state.runtime_kind, "wasm");
        assert!(state
            .nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("Increment")));
        Ok(())
    }

    // ── G7: surface-node lifecycle + input (Pong) ────────────────────────

    fn pong_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/pong.wasm")
    }

    fn pong_pane() -> WasmPane {
        let app = WasmView::load_ephemeral_run("pong", &pong_fixture(), StateStore::ephemeral())
            .expect("load pong (gpu device required)");
        let mut p = WasmPane::new(app, Box::new(FakeStats { cpu: 0.0 }));
        p.session_grants.insert("timer".to_string());
        p
    }

    // Bright (white paddle) pixels in the left paddle column [21,28].
    fn left_paddle_centroid_y(img: &image::RgbaImage) -> f32 {
        let (mut sum, mut count) = (0.0f32, 0u32);
        for y in 0..img.height() {
            for x in 21..29u32 {
                let p = img.get_pixel(x, y);
                if p[0] > 150 && p[1] > 150 && p[2] > 180 {
                    sum += y as f32;
                    count += 1;
                }
            }
        }
        assert!(count > 0, "no white paddle pixels found in left column");
        sum / count as f32
    }

    // G7: the guest declares a surface-node; the host allocates the GPU texture
    // and delivers surface-ready, the guest sets up its pipeline and renders the
    // game into it. Pressing 'w' and advancing the tick timer moves the left
    // paddle up — observable as the white paddle's centroid rising in the
    // read-back surface. Proves surface lifecycle + input + real GPU rendering.
    #[test]
    fn g7_surface_lifecycle_and_input() -> wasmtime::Result<()> {
        let mut p = pong_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;

        // Surface allocated and the guest rendered game objects into it.
        let (w, h) = p.surface_size().expect("surface allocated after init");
        assert_eq!(
            (w, h),
            (480, 320),
            "surface sized to the guest's surface-node"
        );
        let before = p.read_surface().expect("surface readback");
        let bright = before
            .pixels()
            .filter(|px| px[0] as u32 + px[1] as u32 + px[2] as u32 > 480)
            .count();
        assert!(
            bright > 100,
            "rendered surface shows game objects (paddles/ball)"
        );

        let cy_before = left_paddle_centroid_y(&before);

        // Hold 'w' (left paddle up) and fire 60 tick frames.
        p.push_input(key("w"));
        let mut t = 0u64;
        for _ in 0..61 {
            t += 16; // TICK_MS
            p.tick(t)?;
        }
        let after = p.read_surface().expect("surface readback");
        let cy_after = left_paddle_centroid_y(&after);

        assert!(
            cy_after < cy_before - 20.0,
            "left paddle moved up after 60 W frames: {cy_before} -> {cy_after}"
        );
        Ok(())
    }

    // Stint 0527: on a HiDPI display the surface allocates at physical
    // resolution (logical × ppp) so composition is 1:1 with screen pixels,
    // and a display-scale change frees + reallocates the surface with a
    // fresh surface-ready so the guest re-targets the new texture.
    #[test]
    fn surface_allocates_physical_resolution_and_reallocates_on_ppp_change() -> wasmtime::Result<()>
    {
        let mut p = pong_pane();
        p.set_pixels_per_point(2.0);
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;

        assert_eq!(
            p.surface_size(),
            Some((960, 640)),
            "surface allocated at logical (480x320) × ppp 2.0"
        );
        let img = p.read_surface().expect("surface readback");
        let bright = img
            .pixels()
            .filter(|px| px[0] as u32 + px[1] as u32 + px[2] as u32 > 480)
            .count();
        assert!(
            bright > 100,
            "guest rendered game objects into the physical-resolution texture"
        );

        // Display moves to a 1.0-scale screen: the surface is freed and the
        // next tick reallocates at the new resolution.
        p.set_pixels_per_point(1.0);
        assert!(
            p.surface_size().is_none(),
            "surface freed when the display scale changes"
        );
        p.tick(16)?;
        assert_eq!(
            p.surface_size(),
            Some((480, 320)),
            "surface reallocated at the new display scale"
        );
        Ok(())
    }

    // ── Perf gate: presentation does zero readbacks ───────────────────────────
    //
    // The whole point of the zero-copy compositor is that steady presentation
    // never reads the surface back to the CPU. This gate locks that invariant
    // deterministically (no wall-clock timing, which was historically flaky):
    //   1. the zero-copy sRGB view is obtainable (the compositing precondition),
    //   2. a long run of steady ticks reads back exactly zero times,
    //   3. the capture path is isolated — calling it reads back exactly once.
    #[test]
    fn perf_gate_presentation_reads_back_zero() -> wasmtime::Result<()> {
        let mut p = pong_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;

        // Precondition for zero-copy compositing: the surface exposes an sRGB
        // view egui can sample directly.
        assert!(
            p.surface_srgb_view().is_some(),
            "surface must expose an sRGB view for zero-copy compositing"
        );

        // Drive 300 steady frames. The tick/present path must never read back.
        let base = p.surface_readbacks();
        for f in 0..300u64 {
            p.tick(f * 16)?;
        }
        assert_eq!(
            p.surface_readbacks() - base,
            0,
            "steady presentation must not read the surface back to the CPU"
        );

        // The capture path stays available and isolated: one call, one readback.
        let before = p.surface_readbacks();
        let _img = p.read_surface().expect("capture-path readback");
        assert_eq!(
            p.surface_readbacks() - before,
            1,
            "capture readback must be on-demand and isolated from the present path"
        );
        Ok(())
    }

    // ── Perf gate: dedicated-device fallback stays off the UI thread ─────────
    //
    // The async ring's whole purpose is to keep the non-shared-device fallback
    // from blocking the UI thread on `poll(Wait)`. This locks a generous
    // wall-clock ceiling on the request -> completion round trip at the pane's
    // default 480x360 size so a regression back to synchronous readback gets
    // caught before it lands.
    #[test]
    fn async_readback_arrives_with_load_aware_budget() -> wasmtime::Result<()> {
        let mut p = pong_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        let (w, h) = p.surface_size().expect("surface allocated after init");
        let deadline =
            Instant::now() + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));

        p.request_surface_readback()
            .expect("queue async surface readback");
        let img = loop {
            if let Some(result) = p.take_surface_readback() {
                break result.expect("async surface readback succeeds");
            }
            assert!(
                Instant::now() < deadline,
                "async surface readback did not arrive by {deadline:?} at {w}x{h}"
            );
            std::thread::yield_now();
        };
        assert_eq!(img.width(), w);
        assert_eq!(img.height(), h);
        Ok(())
    }

    #[test]
    #[ignore = "perf-gate: run explicitly on a quiet machine"]
    fn perf_gate_async_readback_within_budget() -> wasmtime::Result<()> {
        let mut p = pong_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        let (w, h) = p.surface_size().expect("surface allocated after init");

        const THRESHOLD: std::time::Duration = std::time::Duration::from_millis(50);
        let start = Instant::now();
        p.request_surface_readback()
            .expect("queue async surface readback");
        let img = loop {
            if let Some(result) = p.take_surface_readback() {
                break result.expect("async surface readback succeeds");
            }
            assert!(
                start.elapsed() < THRESHOLD,
                "async surface readback exceeded {THRESHOLD:?} budget at {w}x{h}"
            );
            std::thread::yield_now();
        };
        assert_eq!(img.width(), w);
        assert_eq!(img.height(), h);
        let elapsed = start.elapsed();
        assert!(
            elapsed < THRESHOLD,
            "async surface readback took {elapsed:?}, budget {THRESHOLD:?} at {w}x{h}"
        );
        Ok(())
    }

    // ── Key translation contract (egui → guest) ───────────────────────────────
    //
    // These lock the host's egui→guest key dialect. WASM guests match these
    // strings literally (no SDK normalization layer), so the host must emit the
    // clean short form and forward both press and release edges.

    fn key_edge(k: &str, pressed: bool) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: k.to_string(),
            modifiers: Modifiers {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false,
            },
            pressed,
        })
    }

    fn egui_key(
        key: egui::Key,
        pressed: bool,
        repeat: bool,
        modifiers: egui::Modifiers,
    ) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        }
    }

    // Regression: arrows previously arrived as egui Debug names ("arrowup"),
    // which no guest matches. They must use the canonical short form.
    #[test]
    fn canonical_names_use_short_form() {
        assert_eq!(canonical_key_name(egui::Key::ArrowUp), "up");
        assert_eq!(canonical_key_name(egui::Key::ArrowDown), "down");
        assert_eq!(canonical_key_name(egui::Key::ArrowLeft), "left");
        assert_eq!(canonical_key_name(egui::Key::ArrowRight), "right");
        assert_eq!(canonical_key_name(egui::Key::Space), "space");
        assert_eq!(canonical_key_name(egui::Key::Enter), "enter");
        assert_eq!(canonical_key_name(egui::Key::Escape), "escape");
        assert_eq!(canonical_key_name(egui::Key::W), "w");
        assert_eq!(canonical_key_name(egui::Key::Num1), "1");
        assert_eq!(canonical_key_name(egui::Key::Minus), "-");
    }

    // Regression: handle_key only emitted pressed:true, so held-control plugins
    // (games) never saw the release and the paddle stuck. Both edges translate.
    #[test]
    fn both_press_and_release_edges_translate() {
        let down = translate_key_event(&egui_key(egui::Key::W, true, false, egui::Modifiers::NONE))
            .expect("press forwarded");
        assert_eq!((down.key.as_str(), down.pressed), ("w", true));

        let up = translate_key_event(&egui_key(egui::Key::W, false, false, egui::Modifiers::NONE))
            .expect("release forwarded");
        assert_eq!((up.key.as_str(), up.pressed), ("w", false));
    }

    // Arrow press translates to a short-name key edge end to end.
    #[test]
    fn arrow_press_translates_to_short_name() {
        let ev = translate_key_event(&egui_key(
            egui::Key::ArrowRight,
            true,
            false,
            egui::Modifiers::NONE,
        ))
        .expect("arrow forwarded");
        assert_eq!((ev.key.as_str(), ev.pressed), ("right", true));
    }

    // OS auto-repeat is collapsed to clean press/release edges so discrete
    // actions fire once per physical press.
    #[test]
    fn auto_repeat_is_collapsed() {
        let repeat = translate_key_event(&egui_key(
            egui::Key::ArrowRight,
            true,
            true,
            egui::Modifiers::NONE,
        ));
        assert!(repeat.is_none(), "auto-repeat must not reach the guest");
    }

    // Cmd-chords are reserved for host shortcuts and never reach the guest.
    #[test]
    fn cmd_chords_are_reserved_for_host() {
        let cmd = translate_key_event(&egui_key(
            egui::Key::N,
            true,
            false,
            egui::Modifiers::COMMAND,
        ));
        assert!(
            cmd.is_none(),
            "Cmd-chords are host shortcuts, not guest input"
        );
    }

    /// Stint 0430: bare Escape is reserved for the host CloseView binding
    /// (keys.rs, `BindingContext::ViewActive`). A focused WASM pane must report
    /// `Passthrough` for it so `poll_actions` can fire CloseView; before the fix
    /// `handle_key` reported `Consumed` for every key event, claiming Escape out
    /// of the frame buffer and starving the close. Normal keys stay `Consumed`.
    #[test]
    fn handle_key_reserves_bare_escape_for_host_close() {
        fn disposition(live: &mut LiveWasmPane, event: egui::Event) -> KeyDisposition {
            let ctx = egui::Context::default();
            let mut raw = egui::RawInput::default();
            raw.events.push(event);
            let mut out = KeyDisposition::Passthrough;
            let _ = ctx.run_ui(raw, |ui| {
                let ctx = ui.ctx();
                let input = crate::app::input_router::PlexiInput::take_from(ctx);
                out = live.handle_key(&input);
            });
            out
        }

        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );

        assert_eq!(
            disposition(
                &mut live,
                egui_key(egui::Key::Escape, true, false, egui::Modifiers::NONE)
            ),
            KeyDisposition::Passthrough,
            "bare Escape must pass through so the host CloseView binding fires"
        );
        assert_eq!(
            disposition(
                &mut live,
                egui_key(egui::Key::W, true, false, egui::Modifiers::NONE)
            ),
            KeyDisposition::Consumed,
            "normal keys are consumed and forwarded to the WASM guest"
        );
    }

    #[test]
    fn text_input_escape_bridge_encodes_bare_escape() {
        let event = egui_key(egui::Key::Escape, true, false, egui::Modifiers::NONE);
        let translated = translate_key_event(&event).expect("bare Escape has a guest encoding");
        assert_eq!(
            (translated.key.as_str(), translated.pressed),
            ("escape", true)
        );
    }

    // End-to-end: a held control moves the paddle, and releasing it stops the
    // paddle. Only possible if release edges flow through to the guest.
    #[test]
    fn pong_paddle_stops_on_release() -> wasmtime::Result<()> {
        let mut p = pong_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        let start = left_paddle_centroid_y(&p.read_surface().expect("readback"));

        let mut t = 0u64;
        p.push_input(key_edge("w", true));
        for _ in 0..30 {
            t += 16;
            p.tick(t)?;
        }
        let held = left_paddle_centroid_y(&p.read_surface().expect("readback"));

        p.push_input(key_edge("w", false));
        for _ in 0..30 {
            t += 16;
            p.tick(t)?;
        }
        let after_release = left_paddle_centroid_y(&p.read_surface().expect("readback"));

        assert!(
            held < start - 10.0,
            "paddle moved up while W held: {start} -> {held}"
        );
        assert!(
            (after_release - held).abs() < 3.0,
            "paddle held position after W released: {held} -> {after_release}"
        );
        Ok(())
    }

    // ── daw.* connector tools (stint 0517) ───────────────────────────────

    fn daw_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/daw-engine.wasm")
    }

    fn daw_pane() -> WasmPane {
        let app = WasmView::load_ephemeral_run("daw", &daw_fixture(), StateStore::ephemeral())
            .expect("load daw-engine");
        let mut p = WasmPane::new(app, Box::new(FakeStats { cpu: 0.0 }));
        p.session_grants.insert("timer".to_string());
        p
    }

    fn tool_call(call_id: &str, name: &str, input_json: &str) -> InputEvent {
        InputEvent::ToolCall(ToolCallEvent {
            call_id: call_id.to_string(),
            name: name.to_string(),
            input_json: input_json.to_string(),
            caller_id: "assistant".to_string(),
        })
    }

    /// The ToolResult host effect for `call_id`, as (output_json, error).
    fn tool_result(effects: &[WasmHostEffect], call_id: &str) -> (Option<String>, Option<String>) {
        effects
            .iter()
            .find_map(|e| match e {
                WasmHostEffect::ToolResult {
                    call_id: id,
                    output_json,
                    error,
                    error_code: _,
                } if id == call_id => Some((output_json.clone(), error.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no ToolResult for {call_id} in {effects:?}"))
    }

    fn tool_output(effects: &[WasmHostEffect], call_id: &str) -> serde_json::Value {
        let (output, error) = tool_result(effects, call_id);
        assert_eq!(error, None, "{call_id} unexpectedly errored");
        serde_json::from_str(&output.expect("ok result carries output_json"))
            .expect("tool output is JSON")
    }

    // The plugin declares the full daw.* surface at init with truthful
    // read-only flags: exactly the four read tools may auto-grant; every
    // mutation (and both POC tools) must prompt.
    #[test]
    fn daw_plugin_declares_namespaced_tools_with_correct_read_only_flags() -> wasmtime::Result<()> {
        let mut p = daw_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        let effects = p.take_host_effects();
        let tools = effects
            .iter()
            .find_map(|e| match e {
                WasmHostEffect::DeclareTools { tools } => Some(tools),
                _ => None,
            })
            .expect("init declares tools");

        let read_only: Vec<&str> = tools
            .iter()
            .filter(|t| t.read_only)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            read_only,
            vec![
                "daw.project_info",
                "daw.list_tracks",
                "daw.get_track",
                "daw.transport_state"
            ]
        );
        let mutating: Vec<&str> = tools
            .iter()
            .filter(|t| !t.read_only)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            mutating,
            vec![
                "daw.add_track",
                "daw.set_track_volume",
                "daw.mute_track",
                "daw.solo_track",
                "daw.set_bpm",
                "daw.add_clip",
                "daw.play",
                "daw.stop",
                "daw_mixdown",
                "daw_command"
            ]
        );
        for tool in tools {
            assert!(
                tool.input_schema.is_object() && tool.output_schema.is_object(),
                "{} schemas must be JSON objects",
                tool.name
            );
        }
        Ok(())
    }

    // The 0517 demo loop end to end: an assistant ToolCall reaches the guest,
    // mutates the model through DawCommand, returns a chainable ToolResult,
    // and the pane's semantic tree reflects the change. Errors surface the
    // model's reason and never rebind dangling ids.
    #[test]
    fn daw_tool_call_mutates_model_and_tree_reflects_it() -> wasmtime::Result<()> {
        let mut p = daw_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        p.take_host_effects();

        // Create a MIDI track — the headline "create a MIDI track" ask.
        p.push_input(tool_call(
            "c1",
            "daw.add_track",
            r#"{"kind":"midi","name":"Bass"}"#,
        ));
        p.tick(16)?;
        let out = tool_output(&p.take_host_effects(), "c1");
        assert_eq!(out["outcome"], "applied");
        let track_id = out["track_id"].as_u64().expect("new track id");
        assert!(
            p.view()?.visible_text().contains("Bass"),
            "tree shows the new track"
        );

        // "Reduce the volume of the bass track" — by name, then read it back
        // by id (list → set → get chaining on ids).
        p.push_input(tool_call(
            "c2",
            "daw.set_track_volume",
            r#"{"track":"bass","volume":0.25}"#,
        ));
        p.tick(32)?;
        let out = tool_output(&p.take_host_effects(), "c2");
        assert_eq!(out["outcome"], "applied");
        assert_eq!(out["track_id"], track_id);
        assert!(
            p.view()?.visible_text().contains("vol 0.25"),
            "tree shows the new volume"
        );

        p.push_input(tool_call(
            "c3",
            "daw.get_track",
            &format!(r#"{{"track":{track_id}}}"#),
        ));
        p.tick(48)?;
        let out = tool_output(&p.take_host_effects(), "c3");
        assert_eq!(out["name"], "Bass");
        assert!((out["volume"].as_f64().unwrap() - 0.25).abs() < 1e-6);

        // A dangling id is a clean not-found, never a rebind.
        p.push_input(tool_call(
            "c4",
            "daw.set_track_volume",
            r#"{"track":999,"volume":1.0}"#,
        ));
        p.tick(64)?;
        let (output, error) = tool_result(&p.take_host_effects(), "c4");
        assert_eq!(output, None);
        let error = error.expect("dangling id errors");
        assert!(error.contains("track id 999 not found"), "{error}");
        Ok(())
    }

    // ── jukebox.* transport tools + file pick (stint 0513) ───────────────

    fn jukebox_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/jukebox.wasm")
    }

    fn jukebox_pane() -> WasmPane {
        let app =
            WasmView::load_ephemeral_run("jukebox", &jukebox_fixture(), StateStore::ephemeral())
                .expect("load jukebox");
        let mut p = WasmPane::new(app, Box::new(FakeStats { cpu: 0.0 }));
        p.session_grants.insert("timer".to_string());
        p
    }

    /// Minimal float32 (format 3) WAV bytes — the exact shape the jukebox's
    /// in-guest decoder accepts, so the pick path exercises a real decode.
    fn wav_f32_bytes(samples: &[f32], rate: u32, channels: u32) -> Vec<u8> {
        let data_len = (samples.len() * 4) as u32;
        let byte_rate = rate * channels * 4;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        out.extend_from_slice(&(channels as u16).to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&((channels * 4) as u16).to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    // The jukebox declares its connector surface at init with truthful
    // read-only flags: exactly the two read tools may auto-grant; every
    // transport mutation must prompt (a mislabel would bypass the prompt).
    #[test]
    fn jukebox_declares_namespaced_tools_with_correct_read_only_flags() -> wasmtime::Result<()> {
        let mut p = jukebox_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        let effects = p.take_host_effects();
        let tools = effects
            .iter()
            .find_map(|e| match e {
                WasmHostEffect::DeclareTools { tools } => Some(tools),
                _ => None,
            })
            .expect("init declares tools");

        let read_only: Vec<&str> = tools
            .iter()
            .filter(|t| t.read_only)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(read_only, vec!["jukebox.list_files", "jukebox.now_playing"]);
        let mutating: Vec<&str> = tools
            .iter()
            .filter(|t| !t.read_only)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            mutating,
            vec![
                "jukebox.play",
                "jukebox.pause",
                "jukebox.next",
                "jukebox.set_volume"
            ]
        );
        for tool in tools {
            assert!(
                tool.input_schema.is_object() && tool.output_schema.is_object(),
                "{} schemas must be JSON objects",
                tool.name
            );
        }
        Ok(())
    }

    // The assistant drives transport end to end: each ToolCall reaches the
    // guest, mutates the pure model, returns a chainable ToolResult, and the
    // pane's semantic tree reflects the new transport state. The demo playlist
    // seeded at init makes this hermetic — no grants, no files.
    #[test]
    fn jukebox_tool_calls_drive_transport_and_tree_reflects_it() -> wasmtime::Result<()> {
        let mut p = jukebox_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        p.take_host_effects();

        // Three demo tracks are seeded at init.
        p.push_input(tool_call("t1", "jukebox.list_files", "{}"));
        p.tick(16)?;
        let out = tool_output(&p.take_host_effects(), "t1");
        assert_eq!(out["count"], 3);

        p.push_input(tool_call("t2", "jukebox.play", "{}"));
        p.tick(32)?;
        let out = tool_output(&p.take_host_effects(), "t2");
        assert_eq!(out["playing"], true);
        assert!(
            p.view()?.visible_text().contains("PLAYING"),
            "tree shows playing"
        );

        // "Skip to the next track" — advances the index and rewinds.
        p.push_input(tool_call("t3", "jukebox.next", "{}"));
        p.tick(48)?;
        let out = tool_output(&p.take_host_effects(), "t3");
        assert_eq!(out["index"], 1);

        p.push_input(tool_call("t4", "jukebox.now_playing", "{}"));
        p.tick(64)?;
        let out = tool_output(&p.take_host_effects(), "t4");
        assert_eq!(out["index"], 1);
        assert_eq!(out["playing"], true);
        assert_eq!(out["track_count"], 3);

        // "Turn it down" — a mutating tool with an argument.
        p.push_input(tool_call("t5", "jukebox.set_volume", r#"{"volume":0.4}"#));
        p.tick(80)?;
        let out = tool_output(&p.take_host_effects(), "t5");
        assert!((out["volume"].as_f64().unwrap() - 0.4).abs() < 1e-6);

        p.push_input(tool_call("t6", "jukebox.pause", "{}"));
        p.tick(96)?;
        let out = tool_output(&p.take_host_effects(), "t6");
        assert_eq!(out["playing"], false);
        assert!(
            p.view()?.visible_text().contains("STOPPED"),
            "tree shows stopped"
        );

        // A malformed mutating call is a clean error, never a silent no-op.
        p.push_input(tool_call("t7", "jukebox.set_volume", "{}"));
        p.tick(112)?;
        let (output, error) = tool_result(&p.take_host_effects(), "t7");
        assert_eq!(output, None);
        assert!(error.expect("missing volume errors").contains("volume"));
        Ok(())
    }

    // The full 0508+0509+0513 loop: `o` opens the picker, the scripted pick
    // grants + reads a real WAV, the guest decodes it in-guest, and the picked
    // track joins the playlist the assistant can then see and play.
    #[test]
    fn jukebox_pick_reads_decodes_real_wav_and_lists_it() -> wasmtime::Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let song = dir.path().join("my-song.wav");
        // 0.1s of 220 Hz mono at 48 kHz.
        let frames = 4_800usize;
        let samples: Vec<f32> = (0..frames)
            .map(|i| ((i as f32 / 48_000.0) * std::f32::consts::TAU * 220.0).sin() * 0.5)
            .collect();
        std::fs::write(&song, wav_f32_bytes(&samples, 48_000, 1)).expect("seed wav");

        let mut p = jukebox_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        p.take_host_effects();

        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Picked(vec![song.clone()]),
        ]));

        // `o` requests fs.pick; the grant opens the picker; the pick grants +
        // reads the file; the guest decodes it. The picker runs on a thread,
        // so tick until the loaded track appears (or time out).
        p.push_input(key("o"));
        let mut loaded = false;
        for i in 0..100 {
            p.tick(100 + i * 16)?;
            let tree = p.view()?.visible_text();
            if tree.contains("my-song") && !tree.contains("loading") {
                loaded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(loaded, "picked track loaded into the playlist tree");

        // The assistant now sees the picked track loaded alongside the demos.
        p.push_input(tool_call("j1", "jukebox.list_files", "{}"));
        p.tick(2_000)?;
        let out = tool_output(&p.take_host_effects(), "j1");
        assert_eq!(out["count"], 4, "3 demo tracks + 1 picked");
        let picked = out["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "my-song")
            .expect("picked track named by file stem");
        assert_eq!(picked["state"], "loaded");
        assert!(
            picked["duration_ms"].as_u64().unwrap() > 0,
            "decoded a real duration"
        );
        Ok(())
    }

    // A cancelled pick adds nothing and never wedges the plugin.
    #[test]
    fn jukebox_pick_cancel_adds_no_tracks() -> wasmtime::Result<()> {
        let mut p = jukebox_pane();
        p.init(&StateSnapshot { entries: vec![] }, (480.0, 360.0), 0, &[])?;
        p.take_host_effects();

        grant_capability(&mut p, "fs.pick");
        p.set_picker_service(scripted_picker(vec![
            crate::host::services::FilePickOutcome::Cancelled,
        ]));

        p.push_input(key("o"));
        for i in 0..40 {
            p.tick(100 + i * 16)?;
            if p.view()?.visible_text().contains("cancelled") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        p.push_input(tool_call("c1", "jukebox.list_files", "{}"));
        p.tick(2_000)?;
        let out = tool_output(&p.take_host_effects(), "c1");
        assert_eq!(out["count"], 3, "still just the demo playlist");
        Ok(())
    }

    fn open_test_capability_review(h: &mut crate::testing::HostHarness, pane: u64) {
        let (request, _) = crate::app::PlexiApp::capability_review(
            h.app.windows[h.app.active_window].panes.get(&pane).unwrap(),
        )
        .unwrap();
        assert!(h.app.open_decision_overlay_for_ask(&format!("capability-review:{pane}:{request}")));
    }

    /// Stint 1498: the capability prompt takes a decision only from a fresh,
    /// real Enter made after the arm delay; an Enter inside the delay, a held
    /// key's repeat and an injected (synthetic-frame) Enter grant nothing.
    #[test]
    fn capability_prompt_takes_only_a_fresh_real_enter_after_the_arm_delay() {
        use crate::broker::consent::ARM_DELAY;
        use crate::host::pane::ViewRuntime;
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.set_pane_id(pane_id);
        live.inner.exec(request_capability("fs:read:/tmp"), 0);
        let window = h.app.active_window;
        h.app.windows[window]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .expect("test pane is a view pane")
            .runtime = ViewRuntime::Wasm(Box::new(live));
        h.focus_pane(pane_id);
        fn wasm_of(h: &mut crate::testing::HostHarness, id: u64) -> &mut LiveWasmPane {
            let window = h.app.active_window;
            match &mut h.app.windows[window]
                .panes
                .get_mut(&id)
                .and_then(|p| p.as_view_mut())
                .expect("wasm pane")
                .runtime
            {
                ViewRuntime::Wasm(live) => live,
                _ => panic!("expected a WASM runtime"),
            }
        }
        let key = |key: egui::Key, pressed: bool, repeat: bool| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };

        h.run_frames(2);
        h.frame(key(egui::Key::Enter, true, false));
        h.frame(key(egui::Key::Enter, false, false));
        assert_eq!(h.app.focused_pane_id(), Some(pane_id));
        assert_ne!(h.app.focus_stack.top(), Some(crate::app::FocusKind::CapabilityModal));
        assert!(wasm_of(&mut h, pane_id).has_pending_capability_prompt());
        open_test_capability_review(&mut h, pane_id);
        h.frame(key(egui::Key::Enter, true, false));
        assert!(
            wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "Enter inside the arm delay granted"
        );
        wasm_of(&mut h, pane_id).backdate_capability_guard(ARM_DELAY);
        h.frame(key(egui::Key::Enter, true, true));
        h.frame(key(egui::Key::Enter, false, false));
        assert!(
            wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "a key repeat granted"
        );

        let mut injected = key(egui::Key::Enter, true, false);
        injected.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.app
            .pending_pane_inputs
            .entry(pane_id)
            .or_default()
            .push(injected);
        h.run_frames(1);
        assert!(h
            .app
            .pending_pane_inputs
            .get(&pane_id)
            .is_none_or(Vec::is_empty));
        assert!(
            wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "an injected Enter granted"
        );

        h.frame(key(egui::Key::Enter, true, false));
        h.frame(key(egui::Key::Enter, false, false));
        assert!(
            !wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "a real fresh Enter must still grant"
        );
    }

    #[test]
    fn capability_prompt_requires_reopening_after_pane_focus_changes() {
        use crate::broker::consent::ARM_DELAY;
        use crate::host::pane::ViewRuntime;
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.set_pane_id(pane_id);
        live.inner.exec(request_capability("fs:read:/tmp"), 0);
        let window = h.app.active_window;
        h.app.windows[window]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .expect("test pane is a view pane")
            .runtime = ViewRuntime::Wasm(Box::new(live));
        h.focus_pane(pane_id);
        let other = h.add_focused_terminal();
        fn wasm_of(h: &mut crate::testing::HostHarness, id: u64) -> &mut LiveWasmPane {
            let window = h.app.active_window;
            match &mut h.app.windows[window]
                .panes
                .get_mut(&id)
                .and_then(|p| p.as_view_mut())
                .expect("wasm pane")
                .runtime
            {
                ViewRuntime::Wasm(live) => live,
                _ => panic!("expected a WASM runtime"),
            }
        }
        let key = |key: egui::Key, pressed: bool| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };

        h.focus_pane(pane_id);
        open_test_capability_review(&mut h, pane_id);
        h.run_frames(1);
        wasm_of(&mut h, pane_id).backdate_capability_guard(ARM_DELAY);
        assert_eq!(h.app.focused_pane_id(), Some(pane_id));
        h.focus_pane(other);
        h.run_frames(2);
        assert_eq!(h.app.focused_pane_id(), Some(other));
        h.focus_pane(pane_id);
        h.frame(key(egui::Key::Enter, true));
        h.frame(key(egui::Key::Enter, false));
        assert!(
            wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "the prompt was armed the instant its pane regained focus"
        );

        open_test_capability_review(&mut h, pane_id);
        h.frame(key(egui::Key::Escape, true));
        h.frame(key(egui::Key::Escape, false));
        assert!(
            !wasm_of(&mut h, pane_id).has_pending_capability_prompt(),
            "a real Esc denies inside the arm delay"
        );
    }

    /// Stint 1558: the capability prompt is ActionModal's one button layout,
    /// its grant buttons disabled until armed. Evidence for the PR.
    #[test]
    fn screenshot_capability_prompt_button_row() {
        use crate::host::pane::ViewRuntime;
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.set_pane_id(pane_id);
        live.inner.exec(request_capability("fs:read:/tmp"), 0);
        let window = h.app.active_window;
        h.app.windows[window]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .expect("test pane is a view pane")
            .runtime = ViewRuntime::Wasm(Box::new(live));
        h.focus_pane(pane_id);
        open_test_capability_review(&mut h, pane_id);
        h.run_frames(2);
        h.render_png(crate::ui_tests::evidence_png!()).unwrap();
        let rows: Vec<(String, egui::Rect, bool)> = crate::ui::layout_report::snapshot(&h.app.ctx)
            .into_iter()
            .filter(|r| r.surface == "modal_action")
            .flat_map(|r| r.actions)
            .map(|a| (a.id, a.hit, a.inactive))
            .collect();
        assert_eq!(rows.len(), capability_prompt_actions().len(), "{rows:?}");
        // Four buttons do not fit the modal's width: the row stacks, first on top.
        assert!(rows.windows(2).all(|w| w[0].1.bottom() <= w[1].1.top()));
        for (id, _, inactive) in &rows {
            assert_eq!(*inactive, !id.starts_with("deny"), "{id} before arming");
        }
    }

    /// Stint 1498: a click on the capability prompt delivered on a synthetic
    /// frame grants nothing; the same click made for real still grants.
    #[test]
    fn capability_prompt_ignores_a_click_on_a_synthetic_frame() {
        use crate::broker::consent::ARM_DELAY;
        use crate::app::tests::consent_input_guard_tests::{first_modal_action, pointer};
        use crate::host::pane::ViewRuntime;
        let mut h = crate::testing::HostHarness::new();
        let pane_id = h.add_test_pane();
        let mut live = LiveWasmPane::new(
            pane(0.0),
            "wasm-test",
            StateSnapshot { entries: vec![] },
            Vec::new(),
        );
        live.set_pane_id(pane_id);
        live.inner.exec(request_capability("fs:read:/tmp"), 0);
        let window = h.app.active_window;
        h.app.windows[window]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .expect("test pane is a view pane")
            .runtime = ViewRuntime::Wasm(Box::new(live));
        h.focus_pane(pane_id);
        fn pending(h: &mut crate::testing::HostHarness, id: u64) -> bool {
            let window = h.app.active_window;
            match &h.app.windows[window]
                .panes
                .get(&id)
                .and_then(|p| p.as_view())
                .expect("wasm pane")
                .runtime
            {
                ViewRuntime::Wasm(live) => live.has_pending_capability_prompt(),
                _ => panic!("expected a WASM runtime"),
            }
        }
        open_test_capability_review(&mut h, pane_id);
        h.run_frames(1);
        let window = h.app.active_window;
        if let Some(ViewRuntime::Wasm(live)) = h.app.windows[window]
            .panes
            .get_mut(&pane_id)
            .and_then(|p| p.as_view_mut())
            .map(|v| &mut v.runtime)
        {
            live.backdate_capability_guard(ARM_DELAY);
        }
        h.run_frames(1);
        let grant = first_modal_action(&h);

        let frames = h
            .app
            .pending_pane_pointer_frames
            .entry(pane_id)
            .or_default();
        frames.push_back(pointer(grant, true));
        frames.push_back(pointer(grant, false));
        h.run_frames(3);
        assert!(pending(&mut h, pane_id), "an injected click granted");

        h.frame(pointer(grant, true));
        h.frame(pointer(grant, false));
        assert!(
            !pending(&mut h, pane_id),
            "a real click on Grant once must still grant"
        );
    }

    /// Stint 1498: a capability re-requested after a deny never inherits the
    /// denied prompt's arm state, because it is not prompted again: a deny
    /// (once or always) blocks the capability for the session.
    #[test]
    fn capability_re_request_after_a_deny_is_refused_without_a_prompt() {
        let mut p = pane(0.0);
        p.exec(request_capability("fs:read:/tmp"), 0);
        assert!(p.has_pending_capability_prompt());
        p.decide_next_capability_prompt(false);
        p.queue.clear();
        p.exec(request_capability("fs:read:/tmp"), 0);
        assert!(
            !p.has_pending_capability_prompt(),
            "a denied capability prompted again"
        );
        assert!(
            matches!(pop_event(&mut p), InputEvent::CapabilityDenied(id) if id == "fs:read:/tmp")
        );
    }
}
