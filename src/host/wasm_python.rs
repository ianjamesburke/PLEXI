//! CPython-in-WASM adapter boundary for SDK v3 Python plugins.
//!
//! This module owns the deterministic host side of the Python compatibility
//! path: manifest routing, CPython bundle resolution, and JSON bridge
//! marshalling. It intentionally does not fall back to the native PGAP
//! subprocess path when the CPython WASM bundle is unavailable.

use crate::host::guest_text;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(test)]
use std::process::Command;
#[cfg(test)]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::plugin_state::{self, CommitError, PluginState, Revision};
use super::state_scope::StateScope;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use wasmtime::{Engine as WasmtimeEngine, Linker, Module, Store, UpdateDeadline};
use wasmtime_wasi::cli::{IsTerminal, StdinStream, StdoutStream};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtxBuilder};

use crate::app::registry::RuntimeExecution;

use super::wasm_frame::repaint_delay_until;
use super::wasm_view::admission;
use super::wasm_view::list_input::{ListKeyInput, TargetedAction, route_keys};
use super::wasm_view::bindings::plexi::platform::types::{
    Action, BadgeColor, BoxNode, BoxStroke, ButtonNode, ButtonStyle, CanvasArea, CanvasCircle, CanvasCommand,
    CanvasLine, CanvasNode, CanvasPoint, CanvasPolyline, CanvasRect, CanvasText, Color, ColumnNode, FooterKeyEntry, FooterKeysNode, IndexedNode,
    ListBadge, ListGroup, ListItem, ListItemNode, ListNode, MarkdownNode, PaddingNode, Paint, PaintRole, PinnedEdge, PinnedNode,
    ProgressBarNode, RolePaint, RowNode, ScrollNode, SelectList, SpaceNode, SpinnerNode, SurfaceHeaderNode, TableNode, TableRowNode, TextInputNode,
    TextNode, UiActionEvent, UiNodeData, UiTree, UiValueChangeEvent, ViewRoot,
};
#[cfg(test)]
use super::wasm_view::bindings::plexi::platform::types::{
    DeclareToolsEffect, FileReadEffect, FileWriteEffect, HttpFetchEffect, InputEvent, KeyEvent,
    StateSnapshot, TimerEffect, ToolDecl, ToolResultEffect,
};
use super::wasm_view::{Alignment, Justify, ListSelections};
#[cfg(test)]
use super::wasm_state::StateStore;
#[cfg(test)]
use super::wasm_view::{Effect, Grants, WasmView};

struct InputState {
    bytes: VecDeque<u8>,
    lifecycle: InputLifecycle,
    low_water_owner: Option<std::num::NonZeroU64>,
    /// The most bytes stdin holds, queued plus held: [`STDIN_BUFFER_HARD_CAP_BYTES`].
    cap: usize,
    /// Room held for directed-pipe control events (`control_room`).
    control: control_room::ControlHeld,
    capacity_wake: Option<control_room::CapacityWake>,
    #[cfg(test)]
    reads_held: bool,
    #[cfg(test)]
    push_hook: Option<(Vec<u8>, Arc<dyn Fn() + Send + Sync>)>,
}

enum InputLifecycle {
    Open(OpenInput),
    Closed,
}

struct OpenInput {
    waker: Option<Waker>,
    low_water: Option<LowWaterWaiter>,
}

struct LowWaterWaiter {
    token: LowWaterToken,
    threshold: std::num::NonZeroUsize,
    wake: StdinWake,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            bytes: VecDeque::new(),
            lifecycle: InputLifecycle::Open(OpenInput {
                waker: None,
                low_water: None,
            }),
            low_water_owner: None,
            cap: STDIN_BUFFER_HARD_CAP_BYTES,
            control: control_room::ControlHeld::default(),
            capacity_wake: None,
            #[cfg(test)]
            reads_held: false,
            #[cfg(test)]
            push_hook: None,
        }
    }
}

static NEXT_LOW_WATER_IDENTITY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_low_water_identity() -> Option<std::num::NonZeroU64> {
    let raw = NEXT_LOW_WATER_IDENTITY
        .try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| current.checked_add(1),
        )
        .ok()?;
    std::num::NonZeroU64::new(raw)
}

/// Wake invoked after an accepted waiter is extracted from stdin state.
/// Guest consumption invokes it on the guest runtime thread; close and
/// supersession invoke it on the thread performing those operations. Every
/// path invokes it outside the stdin mutex. It must therefore be cheap and
/// non-reentrant (in production: a repaint request, the same shape as
/// [`crate::host::mcp_client::McpWake`]).
pub type StdinWake = Arc<dyn Fn(LowWaterToken) + Send + Sync>;

/// Identity of one accepted low-water arming. It identifies pending work,
/// never a callback allocation. The owner component binds it to the stdin
/// that accepted it, while the arming component distinguishes pending work on
/// that stdin. Distinct armings may share one [`StdinWake`] and still resolve
/// independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LowWaterToken {
    owner: std::num::NonZeroU64,
    arming: std::num::NonZeroU64,
}

/// A fireable low-water boundary. Zero cannot be crossed by a byte count, so
/// it cannot be represented at the arming boundary.
pub type LowWaterThreshold = std::num::NonZeroUsize;

/// A fresh pending operation supplies its callback. Later pump passes carry
/// the returned token to prove they refer to the same logical operation.
pub enum LowWaterArmRequest {
    Fresh {
        threshold: LowWaterThreshold,
        wake: StdinWake,
    },
    Existing(LowWaterToken),
}

/// Total outcome of [`AppendableStdin::arm_low_water_wake`]. Only `Armed` and
/// `Superseded` accept new work. Every accepted token remains in the open
/// state until exactly one path extracts it for callback delivery: guest
/// consumption, close, or supersession. `Existing` observes the same token
/// still armed, the owning stdin closed, a stale same-owner token whose
/// callback was already extracted, or a token owned by another stdin.
#[must_use = "every low-water arm outcome must be handled"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowWaterArm {
    /// Buffered level is already below the threshold: deliver now; nothing
    /// was armed.
    BelowThreshold,
    /// A fresh token was installed into an empty waiter slot.
    Armed { token: LowWaterToken },
    /// The supplied token is still the installed waiter. This accepts no new
    /// operation and never fires a callback.
    StillArmed { token: LowWaterToken },
    /// A fresh token replaced another accepted token. The superseded token's
    /// callback is invoked before this operation returns.
    Superseded {
        token: LowWaterToken,
        superseded: LowWaterToken,
    },
    /// The supplied token belongs to this stdin but is no longer installed.
    /// Its callback was already extracted by a resolving path and may
    /// currently be in flight.
    Stale { token: LowWaterToken },
    /// The supplied token belongs to another stdin. Its callback remains
    /// owned by that stdin; this operation neither observes nor resolves it.
    WrongInput { token: LowWaterToken },
    /// Stdin is closed — checked before the level, because delivery can never
    /// reach the guest regardless of how empty the buffer is. Nothing was
    /// armed; the caller's pending data is undeliverable and must not be
    /// parked. An existing token owned by this stdin also returns `Closed`
    /// after close has resolved its callback.
    Closed,
    /// The identity space was exhausted. Nothing was armed.
    IdentityExhausted,
}

/// Hard ceiling on bytes buffered in a guest's stdin queue. This is the
/// enforced boundary that makes the host structurally incapable of unbounded
/// buffering on behalf of a guest: [`AppendableStdin::push`] refuses (loudly)
/// instead of growing past it. Producers that relay *externally controlled*
/// volume (the MCP pump) must gate on [`AppendableStdin::buffered_bytes`]
/// against their own watermark so backpressure engages long before this cap;
/// the cap exists so any future ungated producer — or a guest that stopped
/// consuming stdin — becomes a dropped-message error in the log, not a
/// host-killing heap. Sized far above any legitimate single message
/// (`mcp_client::MAX_LINE_BYTES` is 8 MiB) plus normal bridge traffic.
const STDIN_BUFFER_HARD_CAP_BYTES: usize = 64 * 1024 * 1024;

/// Watermark at which the MCP inbound pump stops moving server lines into
/// guest stdin. While the guest has this much unread, further lines wait in
/// the bounded [`crate::host::mcp_client::inbound_channel`], then in the OS
/// pipe, then in the server itself — the full backpressure chain. One max-size
/// MCP message may land on top of the watermark, so the hard cap keeps a wide
/// margin above `watermark + MAX_LINE_BYTES`.
const MCP_STDIN_HIGH_WATER_BYTES: usize = 8 * 1024 * 1024;
const MCP_STDIN_HIGH_WATER: LowWaterThreshold =
    LowWaterThreshold::new(MCP_STDIN_HIGH_WATER_BYTES).unwrap();

/// Cloneable WASI stdin whose producer can append bytes after instantiation.
/// Bounded: see [`STDIN_BUFFER_HARD_CAP_BYTES`].
#[derive(Clone, Default)]
pub struct AppendableStdin {
    state: Arc<Mutex<InputState>>,
}

impl AppendableStdin {
    /// Append one message's bytes, all-or-nothing. Fails without buffering
    /// anything when stdin is closed or the hard cap would be exceeded — the
    /// caller drops the message and logs; it must never retry-loop on the host
    /// thread. Checking `closed` under the same lock as the append closes the
    /// arm-below-watermark versus teardown race.
    pub fn push(&self, bytes: &[u8]) -> Result<(), WasmPythonError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let InputState {
            bytes: queued,
            lifecycle,
            cap,
            control,
            #[cfg(test)]
            push_hook,
            ..
        } = &mut *state;
        let open = match lifecycle {
            InputLifecycle::Open(open) => open,
            InputLifecycle::Closed => return Err(WasmPythonError::StdinClosed),
        };
        // Room held for control events is never ordinary room.
        if queued
            .len()
            .saturating_add(control.total())
            .saturating_add(bytes.len())
            > *cap
        {
            return Err(WasmPythonError::StdinBufferFull {
                buffered: queued.len(),
                cap: *cap,
            });
        }
        queued.extend(bytes);
        let waker = open.waker.take();
        #[cfg(test)]
        let hook = push_hook
            .as_ref()
            .filter(|(needle, _)| bytes.windows(needle.len()).any(|w| w == needle.as_slice()))
            .map(|(_, hook)| Arc::clone(hook));
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        #[cfg(test)]
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    pub fn push_json_line(&self, value: &Value) -> Result<(), WasmPythonError> {
        let mut line = serde_json::to_vec(value)
            .map_err(|error| WasmPythonError::BridgeJson(error.to_string()))?;
        line.push(b'\n');
        self.push(&line)
    }

    /// Bytes queued but not yet consumed by the guest. Producers relaying
    /// external volume gate on this before pushing more.
    pub fn buffered_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bytes
            .len()
    }

    /// Arm fresh pending work, or confirm that the token carried by an
    /// existing pending operation is still armed. Owner validation, the
    /// closed and level checks, and the state transition are atomic under the
    /// state lock. Callback invocation is deliberately outside that lock.
    pub fn arm_low_water_wake(&self, request: LowWaterArmRequest) -> LowWaterArm {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (outcome, superseded) = match request {
            LowWaterArmRequest::Existing(token) => {
                if state.low_water_owner != Some(token.owner) {
                    return LowWaterArm::WrongInput { token };
                }
                let open = match &mut state.lifecycle {
                    InputLifecycle::Open(open) => open,
                    InputLifecycle::Closed => return LowWaterArm::Closed,
                };
                let outcome = match &open.low_water {
                    Some(waiter) if waiter.token == token => LowWaterArm::StillArmed { token },
                    _ => LowWaterArm::Stale { token },
                };
                (outcome, None)
            }
            LowWaterArmRequest::Fresh { threshold, wake } => {
                if matches!(&state.lifecycle, InputLifecycle::Closed) {
                    return LowWaterArm::Closed;
                }
                let buffered = state.bytes.len();
                if buffered < threshold.get() {
                    return LowWaterArm::BelowThreshold;
                }
                let owner = match state.low_water_owner {
                    Some(owner) => owner,
                    None => {
                        let Some(owner) = next_low_water_identity() else {
                            return LowWaterArm::IdentityExhausted;
                        };
                        state.low_water_owner = Some(owner);
                        owner
                    }
                };
                let Some(arming) = next_low_water_identity() else {
                    return LowWaterArm::IdentityExhausted;
                };
                let token = LowWaterToken { owner, arming };
                let open = match &mut state.lifecycle {
                    InputLifecycle::Open(open) => open,
                    InputLifecycle::Closed => return LowWaterArm::Closed,
                };
                let previous = open.low_water.replace(LowWaterWaiter {
                    token,
                    threshold,
                    wake,
                });
                match previous {
                    Some(previous) => (
                        LowWaterArm::Superseded {
                            token,
                            superseded: previous.token,
                        },
                        Some(previous),
                    ),
                    None => (LowWaterArm::Armed { token }, None),
                }
            }
        };
        drop(state);
        if let Some(previous) = superseded {
            (previous.wake)(previous.token);
        }
        outcome
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open = match std::mem::replace(&mut state.lifecycle, InputLifecycle::Closed) {
            InputLifecycle::Open(open) => open,
            InputLifecycle::Closed => return,
        };
        let capacity_wake = state.capacity_wake.take();
        drop(state);
        if let Some(waker) = open.waker {
            waker.wake();
        }
        if let Some(wake) = capacity_wake {
            wake();
        }
        if let Some(waiter) = open.low_water {
            (waiter.wake)(waiter.token);
        }
    }
}

impl IsTerminal for AppendableStdin {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdinStream for AppendableStdin {
    fn async_stream(&self) -> Box<dyn AsyncRead + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncRead for AppendableStdin {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if state.reads_held {
            if let InputLifecycle::Open(open) = &mut state.lifecycle {
                open.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        if !state.bytes.is_empty() {
            let count = buf.remaining().min(state.bytes.len());
            let bytes: Vec<u8> = state.bytes.drain(..count).collect();
            buf.put_slice(&bytes);
            let buffered = state.bytes.len();
            let low_water = match &mut state.lifecycle {
                InputLifecycle::Open(open) => match &open.low_water {
                    Some(waiter) if buffered < waiter.threshold.get() => open.low_water.take(),
                    _ => None,
                },
                InputLifecycle::Closed => None,
            };
            let capacity_wake = state.capacity_wake.take();
            drop(state);
            if let Some(waiter) = low_water {
                (waiter.wake)(waiter.token);
            }
            if let Some(wake) = capacity_wake {
                wake();
            }
            return Poll::Ready(Ok(()));
        }
        match &mut state.lifecycle {
            InputLifecycle::Closed => Poll::Ready(Ok(())),
            InputLifecycle::Open(open) => {
                open.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[derive(Default)]
struct OutputState {
    bytes: Vec<u8>,
    closed: bool,
    writer: Option<Waker>,
}

/// Cloneable WASI output drainable without closing the guest stream. A
/// dedicated decoder thread (stint 0438) blocks on `wait_and_drain`; the
/// guest's writes and an explicit `close` wake it through the paired condvar,
/// so JSON + tree decode runs off the paint thread.
#[derive(Clone, Default)]
pub struct DrainableOutput {
    state: Arc<Mutex<OutputState>>,
    signal: Arc<std::sync::Condvar>,
    cap: Option<usize>,
}

impl DrainableOutput {
    fn live_stdout() -> Self {
        Self {
            cap: Some(256 * 1024),
            ..Self::default()
        }
    }

    /// Non-blocking drain, used by the headless one-shot path and stderr.
    pub fn drain(&self) -> Vec<u8> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.bytes)
    }

    /// Block until the guest writes bytes or the stream is closed. Returns
    /// `None` once closed and fully drained so the decoder loop can exit.
    fn wait_and_drain(&self) -> Option<Vec<u8>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !state.bytes.is_empty() {
                let bytes = std::mem::take(&mut state.bytes);
                let writer = state.writer.take();
                drop(state);
                if let Some(writer) = writer {
                    writer.wake();
                }
                return Some(bytes);
            }
            if state.closed {
                return None;
            }
            state = self.signal.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn push_bytes(&self, buf: &[u8]) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bytes.extend_from_slice(buf);
        }
        self.signal.notify_all();
    }

    /// Signal end-of-stream so a blocked decoder thread can exit.
    fn close(&self) {
        let writer = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.writer.take()
        };
        if let Some(writer) = writer {
            writer.wake();
        }
        self.signal.notify_all();
    }
}

impl IsTerminal for DrainableOutput {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for DrainableOutput {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for DrainableOutput {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        let len = self.cap.map_or(buf.len(), |cap| {
            buf.len().min(cap.saturating_sub(state.bytes.len()))
        });
        if len == 0 && !buf.is_empty() {
            state.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        state.bytes.extend_from_slice(&buf[..len]);
        drop(state);
        self.signal.notify_all();
        Poll::Ready(Ok(len))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.signal.notify_all();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub const CPYTHON_BUNDLE_VERSION: &str = "3.12.12";
#[cfg(test)]
pub const CPYTHON_WASI_SDK_VERSION: &str = "20";
pub const CPYTHON_BUNDLE_FILE: &str = "cpython-3.12.12/python.wasm";
#[cfg(test)]
pub const CPYTHON_SHIM_COMPONENT_FILE: &str = "cpython-3.12.12/plexi-python-shim.wasm";
pub const CPYTHON_BUNDLE_SHA256: &str =
    "62392f07fee032c22e3aa84be033c07105cd42424e5149058b9f5449a8deb272";
pub const CPYTHON_BUNDLE_CACHE_ENV: &str = "PLEXI_CPYTHON_BUNDLE_DIR";

/// How this binary was built, which decides what a user does about a missing
/// or damaged CPython bundle (stint 1417).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildKind {
    /// An installed Plexi: the bundle ships in its resources.
    Packaged,
    /// A source checkout: the bundle is a developer cache.
    Source,
}

impl BuildKind {
    /// The action that restores the CPython bundle for this build.
    pub fn bundle_fix(self) -> &'static str {
        match self {
            Self::Packaged => "reinstall Plexi",
            Self::Source => "run just fetch-cpython-bundle",
        }
    }
}
#[cfg(test)]
pub const BUILD_CPYTHON_SHIM_COMMAND: &str = "just wasm-python-shim";

static CPYTHON_MODULE_CACHE: LazyLock<Mutex<HashMap<PathBuf, (WasmtimeEngine, Module)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_cpython_module(path: &Path) -> Result<(WasmtimeEngine, Module), String> {
    let key = crate::platform::path::canonical_or_self(path);
    let mut cache = CPYTHON_MODULE_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(cached) = cache.get(&key) {
        return Ok(cached.clone());
    }
    let engine =
        super::wasm_engine::create_interruptible_engine().map_err(|error| error.to_string())?;
    let module = Module::from_file(&engine, path).map_err(|error| error.to_string())?;
    cache.insert(key, (engine.clone(), module.clone()));
    Ok((engine, module))
}

/// The raw CPython smoke test extends its deadline on every epoch tick.
#[cfg(test)]
fn run_without_time_limit<T>(store: &mut Store<T>) {
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Continue(1)));
}

#[derive(Debug, Error)]
pub enum WasmPythonError {
    /// The plugin's own code raised; the text is the SDK runtime's structured
    /// report, headline first (`fatal_error::GuestError::report`).
    #[error("{0}")]
    PluginRaised(String),
    #[error(
        "runtime.python_compat requires a .py entry, got '{entry}'; bytecode cannot be \
         reviewed, so point the entry at the source file"
    )]
    InvalidEntry { entry: String },
    /// The manifest entry is missing or resolves outside the plugin folder,
    /// as `registry::resolve_entry` decides for every route (stint 1398).
    #[error("{0}")]
    Entry(String),
    #[error("runtime.python_compat execution='{execution}' is not implemented yet")]
    UnsupportedExecution { execution: &'static str },
    #[error("CPython WASM bundle unavailable at {path}; fix: {fix}")]
    MissingBundle { path: PathBuf, fix: &'static str },
    #[error("CPython lifecycle shim component unavailable at {path}; run: {command}")]
    #[cfg(test)]
    MissingShimComponent {
        path: PathBuf,
        command: &'static str,
    },
    #[error("CPython WASM bundle hash is not pinned for {version}; fix: {fix}")]
    BundleHashUnpinned {
        version: &'static str,
        fix: &'static str,
    },
    #[error(
        "CPython WASM bundle hash mismatch at {path}: expected {expected}, got {actual}; fix: {fix}"
    )]
    BundleHashMismatch {
        path: PathBuf,
        expected: &'static str,
        actual: String,
        fix: &'static str,
    },
    #[error("raw WASM module ABI mismatch at {path}: {reason}")]
    #[cfg(test)]
    RawModuleAbiMismatch { path: PathBuf, reason: String },
    #[error("load CPython lifecycle shim component at {path}: {message}")]
    #[cfg(test)]
    ShimComponentLoadFailure { path: PathBuf, message: String },
    #[error("CPython lifecycle shim call '{function}' failed at {path}: {message}")]
    #[cfg(test)]
    ShimLifecycleCallFailure {
        path: PathBuf,
        function: &'static str,
        message: String,
    },
    #[error("read CPython WASM bundle at {path}: {source}")]
    ReadBundle {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid seed state: {0}")]
    HeadlessSeed(String),
    #[error("bridge JSON error: {0}")]
    BridgeJson(String),
    #[error("UI node {kind} has unread keys {keys:?}")]
    UnreadUiKeys { kind: String, keys: Vec<String> },
    #[error("start CPython WASM runtime: {0}")]
    RuntimeStart(String),
    #[error("guest stdin is closed — message dropped")]
    StdinClosed,
    #[error("guest stdin buffer full ({buffered} of {cap} bytes unread) — guest is not consuming stdin; message dropped")]
    StdinBufferFull { buffered: usize, cap: usize },
    #[error("directed pipe control room misused: {0}")]
    ControlRoom(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonLaunchConfig {
    pub plugin_id: String,
    pub plugin_dir: PathBuf,
    pub entry: PathBuf,
    pub module_name: String,
    pub launch_args: Vec<String>,
    pub workspace_root: PathBuf,
    /// The launch set: capabilities granted when the pane launched.
    pub capabilities: Vec<String>,
    /// What the manifest declares. A consent capability (`consent.rs`) must
    /// be declared here before the pane may ask for it.
    pub declared_capabilities: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub theme: std::collections::HashMap<String, String>,
    /// Validated `[state] scopes` from the manifest. Ordered; the first entry
    /// is the plugin's default scope. See `crate::host::state_scope`.
    pub state_scopes: Vec<crate::host::state_scope::StateScope>,
    /// The root of the launching pane's context, used to seed the pane's live
    /// `context_root` (which the host refreshes every frame). State paths
    /// resolve against the live value at call time — never against
    /// `workspace_root`, which stays launch-captured and serves only the
    /// `fs.read`/`fs.write` jail.
    pub context_root: PathBuf,
}

impl PythonLaunchConfig {
    pub fn from_manifest_file(plugin_dir: &Path) -> Result<Option<Self>, WasmPythonError> {
        let resolved =
            crate::app::registry::resolve_plugin_dir(plugin_dir).map_err(WasmPythonError::Entry)?;
        Self::from_resolved(&resolved)
    }

    /// The launch config for a resolved plugin: its canonical root, the exact
    /// entry the resolver checked (stint 1398), and the manifest the resolver
    /// parsed. The manifest is never read a second time (stint 1733). `None`
    /// for a standalone component, which has no manifest.
    pub(crate) fn from_resolved(
        resolved: &crate::app::registry::ResolvedPlugin,
    ) -> Result<Option<Self>, WasmPythonError> {
        let Some(installed) = resolved.installed.as_ref() else {
            return Ok(None);
        };
        if installed.runtime.execution != RuntimeExecution::Local {
            return Err(WasmPythonError::UnsupportedExecution {
                execution: installed.runtime.execution.as_str(),
            });
        }
        let entry = &installed.manifest.entry;
        // A `.pyc` entry is refused, as packaging refuses it: the image
        // leaves bytecode out, so only reviewed source runs (stint 1279 A3).
        if !entry.ends_with(".py") {
            return Err(WasmPythonError::InvalidEntry {
                entry: entry.clone(),
            });
        }
        let plugin_dir = resolved.root.as_path();
        let module_name = resolved
            .entry
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("main")
            .to_string();
        let capabilities = &installed.manifest.capabilities;
        Ok(Some(Self {
            plugin_id: resolved.owner.clone(),
            plugin_dir: plugin_dir.to_path_buf(),
            entry: resolved.entry.clone(),
            module_name,
            launch_args: Vec::new(),
            workspace_root: plugin_dir.to_path_buf(),
            declared_capabilities: capabilities.capabilities.clone(),
            capabilities: capabilities.capabilities.clone(),
            allowed_hosts: capabilities.allowed_hosts.clone(),
            theme: crate::ui::theme::colors_from_config(
                &crate::config::PlexiConfig::load_with_workspace(Some(plugin_dir)),
            )
            .to_theme_map(),
            state_scopes: installed.state_scopes.clone(),
            context_root: plugin_dir.to_path_buf(),
        }))
    }
}

/// Shape a headless seed into the scope-keyed `states` object the init
/// payload carries. A plugin that declares one scope takes a flat seed, which
/// lands in that scope. A plugin that declares several takes an object keyed
/// by scope name, so each scope can be seeded; a flat seed there is an error,
/// never a guess about which scope it meant.
pub fn headless_seed_states(
    scopes: &[crate::host::state_scope::StateScope],
    seed: Option<Value>,
) -> Result<Value, String> {
    let default_scope = scopes
        .first()
        .copied()
        .unwrap_or(crate::host::state_scope::StateScope::Global);
    let Some(seed) = seed else {
        return Ok(json!({ default_scope.as_str(): Value::Null }));
    };
    if scopes.len() <= 1 {
        return Ok(json!({ default_scope.as_str(): seed }));
    }
    let declared: Vec<&'static str> = scopes.iter().map(|scope| scope.as_str()).collect();
    let example = declared
        .iter()
        .map(|scope| format!("\"{scope}\": {{...}}"))
        .collect::<Vec<_>>()
        .join(", ");
    let Some(map) = seed.as_object() else {
        return Err(format!(
            "seed state must be a JSON object keyed by scope name, for example {{{example}}}"
        ));
    };
    let mut unknown: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|key| !declared.contains(key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "this plugin declares several [state] scopes ({}), so seed state must be keyed by scope name, for example {{{example}}}; found top-level key(s) that are not declared scopes: {}",
            declared.join(", "),
            unknown.join(", ")
        ));
    }
    Ok(seed)
}

fn python_init_payload(
    config: &PythonLaunchConfig,
    seed: Option<Value>,
    size: (f32, f32),
) -> Result<Value, WasmPythonError> {
    // Same wire shape the live pane sends: state is always scope-keyed, never
    // a flat `state` key.
    let states =
        headless_seed_states(&config.state_scopes, seed).map_err(WasmPythonError::HeadlessSeed)?;
    let scope_names: Vec<&'static str> = config
        .state_scopes
        .iter()
        .map(|scope| scope.as_str())
        .collect();
    log::info!(
        "wasm_python[{}]: headless init seeds scope(s) {:?} of declared {:?}",
        config.plugin_id,
        states.as_object().map(|m| m.keys().collect::<Vec<_>>()),
        scope_names
    );
    Ok(json!({
        "type": "init",
        "protocol": plexi_protocol::PROTOCOL_VERSION,
        "plugin_id": config.plugin_id,
        "workspace_root": config.workspace_root,
        "capabilities": config.capabilities,
        "feature_flags": ["keyed_tree_delta"],
        "states": states,
        "state_scopes": scope_names,
        "theme": config.theme,
        "args": config.launch_args,
        "size": [size.0, size.1],
    }))
}

fn cache_python_theme_for_relaunch(
    config: &mut PythonLaunchConfig,
    event: &plexi_protocol::PlexiEvent,
) {
    if let plexi_protocol::PlexiEvent::Theme { colors } = event {
        config.theme.clone_from(colors);
    }
}

#[derive(Default)]
struct GuestAbort {
    requested: AtomicBool,
    engine: OnceLock<WasmtimeEngine>,
}

const GUEST_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const GUEST_INTERRUPT_DEADLINE: Duration = Duration::from_secs(2);

/// A live CPython interpreter. The owning thread retains the Wasmtime store
/// and can be interrupted by advancing the engine's epoch during teardown.
pub struct WasmPythonRuntime {
    plugin_id: String,
    pane_id: Option<u64>,
    stdin: AppendableStdin,
    stdout: DrainableOutput,
    stderr: DrainableOutput,
    thread: Option<JoinHandle<Result<(), String>>>,
    abort: Arc<GuestAbort>,
    partial_stdout: Vec<u8>,
    /// Set by the guest thread the instant it enters `_start` — i.e. once the
    /// CPython module is compiled and instantiated and Python is executing.
    /// Everything before that point is host-side cold-start cost (a cold
    /// Wasmtime compile of the ~20 MB CPython WASI module takes seconds, and
    /// the compile cache is process-global and mutex-guarded, so a parallel
    /// caller can queue behind another one's compile). A caller polling for
    /// the plugin's first message must not charge that to the plugin.
    started: Arc<AtomicBool>,
}

impl WasmPythonRuntime {
    /// A headless guest (`plexi view render`, fixtures): it holds no grants,
    /// so it mounts the plugin folder itself rather than a captured image.
    pub fn launch(config: &PythonLaunchConfig) -> Result<Self, WasmPythonError> {
        Self::launch_with_stdout(config, &config.plugin_dir, DrainableOutput::default())
    }

    /// Start the interpreter with `app_dir` mounted read-only as `/app`. A
    /// live guest passes its captured image, never the plugin folder.
    fn launch_with_stdout(
        config: &PythonLaunchConfig,
        app_dir: &Path,
        stdout: DrainableOutput,
    ) -> Result<Self, WasmPythonError> {
        let bundle = resolve_default_cpython_bundle()?;
        let stdlib = bundle
            .parent()
            .ok_or_else(|| {
                WasmPythonError::RuntimeStart("CPython bundle has no parent".to_string())
            })?
            .join("Lib");
        let sdk = if let Some(resources) =
            crate::distribution::resources().map_err(WasmPythonError::RuntimeStart)?
        {
            resources.join("sdk")
        } else {
            unbundled_python_sdk()
        };
        if !sdk.join("plexi_sdk/_v3_process.py").is_file() {
            return Err(WasmPythonError::RuntimeStart(format!(
                "Python SDK missing at {}",
                sdk.display()
            )));
        }
        log::info!("python_compat: using SDK at {}", sdk.display());
        let stdin = AppendableStdin::default();
        let stderr = DrainableOutput::default();
        let thread_stdin = stdin.clone();
        let thread_stdout = stdout.clone();
        let thread_stderr = stderr.clone();
        let plugin_dir = app_dir.to_path_buf();
        // The entry runs beneath /app at its path inside the plugin folder, so a
        // nested entry runs the exact file that was resolved (stint 1398).
        let entry_name = config
            .entry
            .strip_prefix(&config.plugin_dir)
            .ok()
            .and_then(|relative| relative.to_str())
            .ok_or_else(|| {
                WasmPythonError::RuntimeStart(format!(
                    "Python entry {} is not a UTF-8 path inside {}",
                    config.entry.display(),
                    config.plugin_dir.display()
                ))
            })?
            .to_string();
        let plugin_id = config.plugin_id.clone();
        let started = Arc::new(AtomicBool::new(false));
        let thread_started = Arc::clone(&started);
        let thread_plugin_id = plugin_id.clone();
        let abort = Arc::new(GuestAbort::default());
        let thread_abort = Arc::clone(&abort);

        let thread = std::thread::Builder::new()
            .name(format!("plexi-python-wasm-{plugin_id}"))
            .spawn(move || {
                // However the guest thread ends (a clean exit, a startup
                // failure, a trap, an unwind), its stdin closes with it, so
                // nothing is admitted to a guest that can no longer read.
                struct CloseBridgeOnExit(AppendableStdin, DrainableOutput);
                impl Drop for CloseBridgeOnExit {
                    fn drop(&mut self) {
                        self.0.close();
                        self.1.close();
                    }
                }
                let _close_on_exit = CloseBridgeOnExit(thread_stdin.clone(), thread_stdout.clone());
                let compile_begin = std::time::Instant::now();
                let (engine, module) = cached_cpython_module(&bundle)?;
                thread_abort.engine.get_or_init(|| engine.clone());
                let compiled_in = compile_begin.elapsed();
                let mut linker = Linker::<WasiP1Ctx>::new(&engine);
                p1::add_to_linker_sync(&mut linker, |ctx| ctx).map_err(|e| e.to_string())?;
                let mut builder = WasiCtxBuilder::new();
                builder
                    .stdin(thread_stdin)
                    .stdout(thread_stdout)
                    .stderr(thread_stderr)
                    .env("PYTHONPATH", "/sdk:/app")
                    // `/app` is read-only and holds no bytecode: only reviewed
                    // source runs, and nothing tries to cache it there.
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    // Names the prefix the stdlib is mounted under, so CPython
                    // does not search for it and warn "Could not find platform
                    // dependent libraries <exec_prefix>" on every boot.
                    .env("PYTHONHOME", "/usr/local")
                    .args(&[
                        "python",
                        "-u",
                        "-m",
                        "plexi_sdk._v3_process",
                        &format!("/app/{entry_name}"),
                    ]);
                builder
                    .preopened_dir(
                        &stdlib,
                        "/usr/local/lib/python3.12",
                        DirPerms::READ,
                        FilePerms::READ,
                    )
                    .map_err(|e| e.to_string())?
                    .preopened_dir(&sdk, "/sdk", DirPerms::READ, FilePerms::READ)
                    .map_err(|e| e.to_string())?
                    .preopened_dir(&plugin_dir, "/app", DirPerms::READ, FilePerms::READ)
                    .map_err(|e| e.to_string())?;
                let mut store = Store::new(&engine, builder.build_p1());
                store.set_epoch_deadline(1);
                // A cold startup may reach this point after Drop has detached it.
                if thread_abort.requested.load(Ordering::Acquire) {
                    return Ok(());
                }
                store.epoch_deadline_callback(move |_| {
                    Ok(if thread_abort.requested.load(Ordering::Acquire) {
                        UpdateDeadline::Interrupt
                    } else {
                        UpdateDeadline::Continue(1)
                    })
                });
                let instance = linker
                    .instantiate(&mut store, &module)
                    .map_err(|e| e.to_string())?;
                let start = instance
                    .get_typed_func::<(), ()>(&mut store, "_start")
                    .map_err(|e| e.to_string())?;
                log::info!(
                    "plugin::{thread_plugin_id}: CPython WASM guest entering _start \
                     (module compiled in {compiled_in:?}, instantiated in {:?})",
                    compile_begin.elapsed() - compiled_in
                );
                thread_started.store(true, Ordering::Release);
                start.call(&mut store, ()).map_err(|e| e.to_string())
            })
            .map_err(|e| WasmPythonError::RuntimeStart(e.to_string()))?;
        log::info!("plugin::{plugin_id}: CPython WASM runtime started with read-only SDK and plugin mounts");
        Ok(Self {
            plugin_id,
            pane_id: None,
            stdin,
            stdout,
            stderr,
            thread: Some(thread),
            abort,
            partial_stdout: Vec::new(),
            started,
        })
    }

    fn set_pane_id(&mut self, pane_id: u64) {
        self.pane_id = Some(pane_id);
    }

    pub fn send(&self, event: &Value) -> Result<(), WasmPythonError> {
        self.stdin.push_json_line(event)
    }

    /// Non-blocking synchronous drain for the headless one-shot path. The live
    /// pane instead runs a dedicated decoder thread over `stdout`.
    pub fn drain_messages(&mut self) -> Result<Vec<Value>, WasmPythonError> {
        let drained = self.stdout.drain();
        self.partial_stdout.extend(drained);
        let mut messages = Vec::new();
        while let Some(newline) = self.partial_stdout.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial_stdout.drain(..=newline).collect();
            let line = &line[..line.len().saturating_sub(1)];
            if !line.is_empty() {
                messages.push(
                    serde_json::from_slice(line)
                        .map_err(|e| WasmPythonError::BridgeJson(e.to_string()))?,
                );
            }
        }
        Ok(messages)
    }

    pub fn drain_stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.drain()).into_owned()
    }

    /// Whether the guest is executing Python yet. False while the CPython
    /// module is still being compiled or instantiated on the guest thread —
    /// work that happens after `launch` returns and is not the plugin's doing.
    /// Callers that police how long the plugin takes to answer start their clock
    /// from here, so a cold compile is never reported as an unresponsive plugin.
    pub fn has_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Whether the guest thread has exited (crash, clean exit, or failed
    /// boot). Buffered stdout may still hold undrained messages after this
    /// turns true — drain once more before treating the guest as gone.
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }
}

fn wait_for_guest_exit(
    thread: &JoinHandle<Result<(), String>>,
    timeout: Duration,
    abort: Option<&GuestAbort>,
) -> bool {
    let deadline = Instant::now() + timeout;
    while !thread.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        if let Some(engine) = abort.and_then(|abort| abort.engine.get()) {
            // Retry in case a concurrent epoch callback extended the deadline
            // after the first tick, before it observed the abort request.
            engine.increment_epoch();
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    true
}

impl Drop for WasmPythonRuntime {
    fn drop(&mut self) {
        let started = Instant::now();
        let _ = self.send(&json!({"type": "shutdown"}));
        self.stdin.close();
        let Some(thread) = self.thread.take() else {
            return;
        };
        let plugin_id = &self.plugin_id;
        let pane_id = self
            .pane_id
            .map_or_else(|| "unassigned".to_string(), |id| id.to_string());
        let interrupted = !wait_for_guest_exit(&thread, GUEST_SHUTDOWN_GRACE, None);
        if interrupted {
            self.abort.requested.store(true, Ordering::Release);
            if !wait_for_guest_exit(&thread, GUEST_INTERRUPT_DEADLINE, Some(&self.abort)) {
                log::warn!(
                    "plugin::{plugin_id}: detaching CPython WASM guest thread still running after teardown interruption (pane_id={pane_id}, elapsed={:?})",
                    started.elapsed()
                );
                // Detach as a last resort: epochs cannot interrupt a thread
                // blocked inside a host call.
                return;
            }
            log::warn!(
                "plugin::{plugin_id}: CPython WASM guest teardown needed interruption (pane_id={pane_id}, elapsed={:?})",
                started.elapsed()
            );
        }
        if let Err(error) = thread.join() {
            log::error!("CPython WASM runtime thread panicked: {error:?}");
        } else if !interrupted {
            log::info!(
                "plugin::{plugin_id}: CPython WASM guest teardown completed (pane_id={pane_id}, elapsed={:?})",
                started.elapsed()
            );
        }
    }
}

/// How long the plugin itself gets to answer, measured from the moment the guest
/// starts executing Python — never from `launch`, which returns before the
/// CPython module has been compiled (see `WasmPythonRuntime::has_started`).
const HEADLESS_DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the *host* gets to make the guest runnable: a cold Wasmtime
/// compile of the CPython WASI module, plus any wait behind another caller's
/// compile on the process-global module cache. Generous on purpose — this
/// bound exists only so a wedged compile reports a diagnosable error instead
/// of hanging `plexi plugin check` forever; it is not a performance assertion.
const HEADLESS_BOOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// What a headless poll should do next once the guest has been found alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollVerdict {
    KeepWaiting,
    /// The guest never reached `_start`: the host could not compile or
    /// instantiate the CPython module within `HEADLESS_BOOT_TIMEOUT`.
    BootTimedOut,
    /// The guest is executing Python but did not answer within
    /// `HEADLESS_DEFAULT_TIMEOUT`.
    ResponseTimedOut,
}

/// The two clocks a headless probe runs, kept separate because they police two
/// different parties. `launch` returns as soon as the guest *thread* is
/// spawned; the Wasmtime compile of the CPython module happens on that thread
/// afterwards, behind a process-global cache mutex. Charging that host-side
/// cold start to the plugin's response budget is how a guest that crashes at
/// import gets misreported as an unresponsive plugin: the single budget expires
/// while the guest is still queued behind a compile, before it has run a line
/// of Python, so there is no process exit to observe yet.
struct HeadlessDeadline {
    boot_deadline: std::time::Instant,
    /// Set the first time the guest is observed executing Python.
    response_deadline: Option<std::time::Instant>,
}

impl HeadlessDeadline {
    fn new(now: std::time::Instant) -> Self {
        Self {
            boot_deadline: now + HEADLESS_BOOT_TIMEOUT,
            response_deadline: None,
        }
    }

    fn poll(&mut self, now: std::time::Instant, guest_started: bool) -> PollVerdict {
        if self.response_deadline.is_none() && guest_started {
            self.response_deadline = Some(now + HEADLESS_DEFAULT_TIMEOUT);
        }
        match self.response_deadline {
            Some(deadline) if now > deadline => PollVerdict::ResponseTimedOut,
            Some(_) => PollVerdict::KeepWaiting,
            None if now > self.boot_deadline => PollVerdict::BootTimedOut,
            None => PollVerdict::KeepWaiting,
        }
    }
}

/// One-shot headless run of a CPython-in-WASM plugin through the exact same
/// runtime the live host uses (`WasmPythonRuntime` running
/// `plexi_sdk._v3_process`) — for `plexi plugin check` / `plexi view render`.
/// Boots, waits for `ready`, sends one `render`, and returns the decoded
/// `UiTree`. Unlike the deleted native-subprocess checker, there is no
/// separate wire protocol to drift from what the live host executes.
pub fn run_headless_frame(
    config: &PythonLaunchConfig,
    size: (f32, f32),
    seed_state: Option<Value>,
) -> Result<UiTree, WasmPythonError> {
    let mut session = HeadlessPythonSession::launch(config, size, seed_state)?;
    session.render_frame(1)
}

/// Render once, then send a `ui_action` for each handler in order inside the
/// same guest session, rendering after every action. State accumulates across
/// clicks, like a real user driving the plugin. Stops at the first failed action
/// — the guest is dead or wedged and later clicks cannot succeed. Returns the
/// pre-action frame plus one `(handler_id, render result)` entry per
/// attempted action.
pub type UiActionOutcomes = (UiTree, Vec<(String, Result<UiTree, WasmPythonError>)>);

pub fn run_headless_ui_action_sequence(
    config: &PythonLaunchConfig,
    size: (f32, f32),
    seed_state: Option<Value>,
    handler_ids: &[String],
) -> Result<UiActionOutcomes, WasmPythonError> {
    let mut session = HeadlessPythonSession::launch(config, size, seed_state)?;
    let before = session.render_frame(1)?;
    let mut outcomes = Vec::with_capacity(handler_ids.len());
    for (index, handler_id) in handler_ids.iter().enumerate() {
        let result = match session
            .runtime
            .send(&json!({"type": "ui_action", "handler_id": handler_id}))
        {
            Ok(()) => session.render_frame(2 + index as u64),
            Err(e) => Err(e),
        };
        let failed = result.is_err();
        outcomes.push((handler_id.clone(), result));
        if failed {
            break;
        }
    }
    Ok((before, outcomes))
}

struct HeadlessPythonSession {
    runtime: WasmPythonRuntime,
    /// Names the plugin when guest text is made safe for an error or log.
    plugin_id: String,
    /// Previous decoded frame, so `tree_delta` frames (stint 0438) can be
    /// reconstructed the same way the live host does.
    last_tree: Option<PythonUiTree>,
    /// Guest messages drained but not yet consumed by a `wait_for`.
    inbox: VecDeque<Value>,
}

impl HeadlessPythonSession {
    fn launch(
        config: &PythonLaunchConfig,
        size: (f32, f32),
        seed_state: Option<Value>,
    ) -> Result<Self, WasmPythonError> {
        let runtime = WasmPythonRuntime::launch(config)?;
        runtime.send(&python_init_payload(config, seed_state, size)?)?;
        let mut session = Self {
            runtime,
            plugin_id: config.plugin_id.clone(),
            last_tree: None,
            inbox: VecDeque::new(),
        };
        session.wait_for(|message| message.get("type").and_then(Value::as_str) == Some("ready"))?;
        Ok(session)
    }

    /// A decoder error can quote the guest's own value (an unknown node
    /// type) and reaches the `plugin check` / `view render` output: made safe
    /// like the live pane's (stint 1344).
    fn guest_decode_error(&self, error: WasmPythonError) -> WasmPythonError {
        let error = report_ui_decode_error(&self.plugin_id, error);
        let WasmPythonError::BridgeJson(message) = error else {
            return error;
        };
        WasmPythonError::BridgeJson(guest_text::guest_line(
            &self.plugin_id,
            "decode error",
            &message,
            guest_text::MAX_LINE_CHARS,
        ))
    }

    fn render_frame(&mut self, frame_id: u64) -> Result<UiTree, WasmPythonError> {
        self.runtime
            .send(&python_render_event(frame_id, Vec::new()))?;
        let mut tree_message = None;
        self.wait_for(|message| {
            let message_type = message.get("type").and_then(Value::as_str);
            if matches!(
                message_type,
                Some("component_tree" | "tree_delta" | "render_refusal")
            ) {
                tree_message = Some(message.clone());
            }
            message_type == Some("frame_done")
                && message.get("frame_id").and_then(Value::as_u64) == Some(frame_id)
        })?;
        let message = tree_message.ok_or_else(|| {
            WasmPythonError::BridgeJson(
                "plugin emitted frame_done with no component_tree".to_string(),
            )
        })?;
        let tree = match message.get("type").and_then(Value::as_str) {
            Some("render_refusal") => {
                return Err(self.guest_decode_error(WasmPythonError::BridgeJson(
                    render_refusal_reason(&message).to_owned(),
                )));
            }
            Some("tree_delta") => {
                let base = self.last_tree.as_ref().ok_or_else(|| {
                    WasmPythonError::BridgeJson(
                        "tree_delta received before any full tree".to_string(),
                    )
                })?;
                let changed = message
                    .get("changed")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        WasmPythonError::BridgeJson(
                            "tree_delta missing 'changed' array".to_string(),
                        )
                    })?;
                apply_tree_delta(
                    base,
                    changed,
                    message.get("added").and_then(Value::as_array),
                    message.get("removed").and_then(Value::as_array),
                )
                .map_err(|error| self.guest_decode_error(error))?
            }
            _ => {
                let raw = message.get("tree").ok_or_else(|| {
                    WasmPythonError::BridgeJson("component_tree message missing 'tree'".to_string())
                })?;
                decode_python_ui_tree_value(raw).map_err(|error| self.guest_decode_error(error))?
            }
        };
        self.last_tree = Some(tree.clone());
        Ok(tree.tree)
    }

    fn wait_for(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Result<(), WasmPythonError> {
        let mut deadline = HeadlessDeadline::new(std::time::Instant::now());
        loop {
            if self.take_until(&mut matches)? {
                return Ok(());
            }
            if self.runtime.is_finished() {
                // The guest may have flushed final messages between the drain
                // above and exiting — drain once more before declaring death.
                if self.take_until(&mut matches)? {
                    return Ok(());
                }
                return Err(self.guest_death_error());
            }
            match deadline.poll(std::time::Instant::now(), self.runtime.has_started()) {
                PollVerdict::KeepWaiting => {}
                // A guest that crashed right at the deadline must still be
                // reported as a death, not a timeout: re-check the process-exit
                // signal before falling back to a timeout message. Under
                // parallel-test CPU contention the poll can reach the deadline
                // in the same window the guest thread is unwinding, and the
                // cause the caller sees must not flip based on that race.
                verdict => {
                    if self.runtime.is_finished() {
                        if self.take_until(&mut matches)? {
                            return Ok(());
                        }
                        return Err(self.guest_death_error());
                    }
                    return Err(self.timeout_error(verdict));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Drain the guest and feed its messages to `matches` in order, stopping at
    /// the first match; later messages stay queued for the next wait. A
    /// `fatal_error` or `plugin_error` ends the wait with the plugin's own
    /// exception, so the caller leads with it instead of a bare death notice:
    /// a live pane outlives a `plugin_error`, a headless run must fail on it.
    fn take_until(
        &mut self,
        matches: &mut impl FnMut(&Value) -> bool,
    ) -> Result<bool, WasmPythonError> {
        self.inbox.extend(self.runtime.drain_messages()?);
        while let Some(message) = self.inbox.pop_front() {
            if matches!(
                message.get("type").and_then(Value::as_str),
                Some("fatal_error" | "plugin_error")
            ) {
                let error = fatal_error::GuestError::decode(&self.plugin_id, &message)
                    .map_err(WasmPythonError::BridgeJson)?;
                log::info!(
                    "python_compat: headless guest reported an error: {}",
                    error.headline()
                );
                return Err(WasmPythonError::PluginRaised(error.report()));
            }
            if matches(&message) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The error returned when a deadline expires with the guest still alive.
    /// Names which clock ran out, so an unresponsive plugin is never confused with
    /// a host that could not get CPython compiled and running.
    fn timeout_error(&mut self, verdict: PollVerdict) -> WasmPythonError {
        let stderr =
            guest_text::guest_block(&self.plugin_id, "stderr", &self.runtime.drain_stderr());
        let what = match verdict {
            PollVerdict::ResponseTimedOut => {
                format!("timed out waiting for plugin response after {HEADLESS_DEFAULT_TIMEOUT:?}")
            }
            PollVerdict::BootTimedOut => format!(
                "CPython WASM guest did not start executing within {HEADLESS_BOOT_TIMEOUT:?} \
                 (module compile or instantiation is wedged)"
            ),
            PollVerdict::KeepWaiting => {
                "internal error: timeout reported while the poll said keep waiting".to_string()
            }
        };
        WasmPythonError::BridgeJson(format!(
            "{what}{}",
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!("\n  stderr:\n{stderr}")
            }
        ))
    }

    /// The error returned when the guest thread has exited before producing the
    /// awaited message and without a `fatal_error` report: a hard crash, not a
    /// plugin exception. Drains stderr so whatever it wrote rides along.
    fn guest_death_error(&self) -> WasmPythonError {
        let stderr =
            guest_text::guest_block(&self.plugin_id, "stderr", &self.runtime.drain_stderr());
        WasmPythonError::BridgeJson(format!(
            "plugin exited before responding{}",
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!("\n  stderr:\n{stderr}")
            }
        ))
    }
}

/// What the host last told a Python guest about its own pane. A new guest
/// starts unshown and unfocused, so a pane opened in view is told both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PanePresence {
    pub visible: bool,
    pub focused: bool,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PythonFramePhase {
    Booting,
    Initializing,
    Rendering,
}

pub struct LivePythonPane {
    presence: PanePresence,
    config: PythonLaunchConfig,
    /// Drop the decoder first so backpressured stdout cannot stall teardown.
    decoder: PythonOutputDecoder,
    decoder_drain: Option<DecoderDrainPass>,
    runtime: WasmPythonRuntime,
    plugin_id: String,
    title: Option<String>,
    tree: Option<Arc<PythonUiTree>>,
    awaiting_reload_frame: bool,
    list_selections: ListSelections,
    list_action_serial: u64,
    list_action_checks: HashMap<u64, ListActionCheck>,
    /// Monotonic generation of `tree`. Bumped on every swap (commit, reset) so
    /// the renderer's host-owned edit buffers can tell a newly committed guest
    /// tree from a repaint of the same stale one (stint 0720).
    tree_seq: u64,
    /// Trees staged for frame IDs still pending in `frame_scheduler`.
    pending_trees: HashMap<u64, Arc<PythonUiTree>>,
    last_unexpected_tree_at: Option<std::time::Instant>,
    /// Launch epoch every node ref this pane mints is bound to
    /// (`crate::host::node_ref`). Renewed on relaunch so no ref read before
    /// a hot reload resolves after it.
    epoch: u128,
    /// A text input a node activation asked to focus; claimed on the next
    /// paint if the ref still resolves on the tree being painted.
    focus_request: Option<crate::host::node_ref::NodeRef>,
    initialized: bool,
    ready: bool,
    frame_scheduler: PythonFrameScheduler,
    /// Egui repaint target for the decoder, installed by logic servicing and
    /// shared with the decoder so a ready frame wakes the paint loop.
    repaint: RepaintHook,
    /// The repaint this pane last scheduled, published so the decoder can let a
    /// frame ride it instead of forcing a second full-host repaint (stint 0549).
    wake_schedule: WakeSchedule,
    wants_close: bool,
    error: Option<String>,
    pub(crate) failures: super::plugin_failure::PluginFailures,
    exit_reported: bool,
    /// `Some` once the guest has sent `fatal_error`: the count of its messages
    /// dropped since. That report is final, so nothing after it is serviced.
    dropped_after_fatal: Option<u64>,
    /// stderr accumulated from a Python traceback until its unindented
    /// exception line arrives. `DrainableOutput` may split one traceback
    /// across several non-blocking drains.
    pending_traceback_stderr: String,
    timers: std::collections::HashMap<String, PythonTimer>,
    pending_timer_events: Vec<String>,
    viewport_size: Option<(f32, f32)>,
    perf_started_at: std::time::Instant,
    perf_frames: u64,
    perf_host_time: std::time::Duration,
    perf_guest_frames: u64,
    perf_guest_roundtrip: std::time::Duration,
    perf_json_decode: std::time::Duration,
    perf_tree_decode: std::time::Duration,
    perf_stdout_bytes: usize,
    perf_ui_render: std::time::Duration,
    perf_canvas_render: std::time::Duration,
    /// Per-scope in-memory copy of persisted state, keyed by declared scope.
    persisted_states: HashMap<StateScope, ScopeState>,
    state_save_tx: crate::app::ui_mailbox::UiMailbox<StateSaveCompletion>,
    state_save_rx: crate::app::ui_mailbox::MailboxReceiver<StateSaveCompletion>,
    state_saves: VecDeque<PendingStateSave>,
    state_save_history: HashMap<u64, StateSaveReceipt>,
    /// Evictable receipts keyed by submission sequence, with guest IDs as values.
    resolved_state_save_receipts: BTreeMap<u64, u64>,
    highest_state_save_id: Option<u64>,
    next_state_save: u64,
    deferred_state_notices: HashSet<StateScope>,
    /// The root of this pane's context, refreshed by the host on every `ui`
    /// pass. State paths resolve against this at persist time, so
    /// `plexi context set-root` redirects where context-scoped state lands
    /// without a relaunch.
    context_root: PathBuf,
    http_tx: std::sync::mpsc::Sender<(String, crate::host::services::HttpResponse)>,
    http_rx: std::sync::mpsc::Receiver<(String, crate::host::services::HttpResponse)>,
    /// Replaces the live broker for `ai_query` (stint 1450): a recording broker
    /// or a live broker with a test backend.
    #[cfg(test)]
    ai_broker: Option<Arc<dyn crate::plexi_ai::broker::AiBroker>>,
    /// Finished `ai_query` calls from worker threads.
    ai_tx: std::sync::mpsc::Sender<AiCompletion>,
    ai_rx: std::sync::mpsc::Receiver<AiCompletion>,
    /// Calls dispatched and not yet drained, also by a guest since replaced.
    /// Caps the pane's workers and keeps it serviced from `background_tick`
    /// while it is in an inactive context.
    ai_inflight: usize,
    /// When each kind of `ai.query` refusal was last traced at info.
    ai_refusal_traced_at: HashMap<&'static str, std::time::Instant>,
    /// Live MCP server processes this pane opened (stint 0382), keyed by the
    /// configured server id. Dropped with the pane, which kills every child.
    mcp_connections: connections::McpLinks,
    /// User-owned `mcp_servers.toml`, loaded on first connect. `None` until
    /// then so a pane that never touches MCP never reads the file.
    mcp_registry: Option<crate::host::mcp_client::McpServerRegistry>,
    /// Bounded by `mcp_client::inbound_channel` — a flooding server blocks on
    /// its own pipe instead of growing this pane's heap.
    mcp_tx: std::sync::mpsc::SyncSender<(String, crate::host::mcp_client::McpLine)>,
    mcp_rx: std::sync::mpsc::Receiver<(String, crate::host::mcp_client::McpLine)>,
    /// Edge-latch for backpressure logging: `pump_mcp_inbound` stalling behind
    /// the stdin watermark is logged once on engage and once on release, never
    /// per frame.
    mcp_backpressured: bool,
    /// A closed guest makes all later MCP input undeliverable. Latch the
    /// diagnostic so teardown cannot turn one flood into one error per late
    /// reader-thread send.
    mcp_stdin_closed_logged: bool,
    /// One MCP line pulled from the channel but undeliverable behind the
    /// stdin watermark. Parked here with a consumption wake armed on the
    /// stdin; the next pump pass delivers it first. Parking happens only
    /// against a live stdin — once the stdin closes, pending lines are
    /// dropped loudly instead, because nothing would ever deliver them.
    mcp_held: Option<McpHeldLine>,
    /// Callback shared by tokenized guest-stdin armings. Each parked line
    /// carries its returned token, so repeated pump passes identify the same
    /// pending work instead of inferring identity from this `Arc`. Token
    /// resolution requests a repaint after consumption, close, or explicit
    /// supersession. Counterpart to the connection's `McpWake`; no timer
    /// polls this boundary.
    mcp_stdin_wake: StdinWake,
    /// A guest message taken from its output but not yet admitted: an open
    /// whose answer has no room in the guest's stdin. Nothing behind it is
    /// taken until it is (stint 1681).
    held_intake: Option<Value>,
    /// Set by the stdin's capacity wake once room may have freed for
    /// `held_intake`.
    intake_room_freed: Arc<std::sync::atomic::AtomicBool>,
    intake_wake: control_room::CapacityWake,
    /// Test hook: runs as intake holds an open, as if the guest read then.
    #[cfg(test)]
    on_intake_held_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    /// File-picker backend (stint 0508). Native rfd dialog in production, a
    /// scripted queue under `PLEXI_PICKER_SCRIPT` / harness override so agent
    /// tests can drive the full pick → grant → read/write flow headlessly.
    picker: Arc<dyn crate::host::services::PickerService>,
    picker_tx: std::sync::mpsc::Sender<(String, crate::host::services::FilePickOutcome)>,
    picker_rx: std::sync::mpsc::Receiver<(String, crate::host::services::FilePickOutcome)>,
    /// Picker-granted fs roots (stint 0508): canonicalized paths the user
    /// picked through `OpenFilePicker`. `workspace_path` accepts absolute
    /// paths under these roots in addition to the workspace jail. Grants are
    /// per-pane, live for the pane's lifetime (deliberately kept across
    /// hot-reload `relaunch`), and are never persisted.
    granted_fs_roots: Vec<PathBuf>,
    /// Commands the host has not drained, with what the drain commits.
    pending_commands: Vec<(crate::app::view_trait::ViewCommand, CommandProof)>,
    /// The admissions this guest's directed pipe connections hold.
    pipe_permits: connections::PipePermits,
    /// Stint 0426: `ui()`'s caller (`tiling.rs`/`render.rs`) removes a queued
    /// `PendingPaneClick` from `PlexiApp::pending_pane_clicks` *before*
    /// calling `ui()`, so this is the pane's only chance to consume it. `ui()`
    /// has early-return branches (not yet initialized, not yet `ready`, no
    /// committed tree) that never reach the tree-render call; a pointer
    /// sample landing on one of those frames is carried here to the next
    /// frame that renders. Node activations never come through here: they
    /// are delivered from `App::logic` by `activate_node`.
    pending_click_carry: Option<crate::host::pane::PendingPaneClick>,
    /// Line-buffered, traceback-aware classifier over this guest's stderr.
    /// Lives on the pane because a traceback spans several `drain_stderr`
    /// calls and its state must survive between them.
    stderr_classifier: GuestStderrClassifier,
    /// Last warn time per unrecognized guest message type. A 1 Hz poll must
    /// not fill the channel log — and the Logs plugin that tails it — with the
    /// same line.
    unhandled_warned_at: HashMap<String, std::time::Instant>,
    /// One info line the first time this pane serves
    /// `read_permission_decisions`. Later polls stay quiet at info.
    announced_permission_read: bool,
    /// Last launch-set decision traced at info per (principal, capability).
    launch_admissions: LaunchAdmissionMemo,
    /// Who this guest is, as admission verified it when it started (stint
    /// 1733). Replaced only by a relaunch's own permit, never re-read from
    /// disk. Bridge trust, tool identity and pane reuse read it.
    origin: crate::host::plugin_admission::GuestOrigin,
    /// Per-pane typed-pipe registry (stint 0742) tracking directed JSON pipes
    /// opened by or targeting this Python runtime.
    pipes: crate::host::typed_pipes::TypedPipeRegistry,
    /// Approved one-shot CLI operations this pane requested (stint 1175).
    /// Dropped with the pane, which kills every running program.
    cli_ops: crate::host::cli_ops::service::CliOpService,
    /// Host-established `(pane_id, context_id)` from `set_pipe_owner`. Used only
    /// to route approval prompts; no grant binds to it.
    pane_owner: Option<(u64, u64)>,
    /// In-pane consent for sensitive capabilities (stint 1489).
    consent: consent::PaneConsent,
    capability_guard: crate::broker::consent::ConsentGuard,
}

struct ListActionCheck {
    target: TargetedAction,
    response_file: Option<String>,
}

impl ListActionCheck {
    fn reply(&mut self, result: Result<(), String>) {
        if let Some(file) = self.response_file.take() {
            let response = match result {
                Ok(()) => json!({"ok": true}),
                Err(error) => json!({"error": error, "delivered": false}),
            };
            crate::rpc::write_json_response(&file, response);
        }
    }
}

impl Drop for ListActionCheck {
    fn drop(&mut self) {
        self.reply(Err("stale list action: the guest ended or relaunched".into()));
    }
}

#[derive(Debug, Clone)]
struct PythonUiTree {
    tree: UiTree,
    canvas_fits: HashMap<u32, super::wasm_render::CanvasFit>,
}

/// A decoded frame or bridge message handed from the decoder thread to the
/// paint thread (stint 0438). JSON + tree decode happen on the decoder thread;
/// the paint thread only picks up the ready result. Decode durations ride
/// along so the per-plugin perf log keeps reporting `json_ms` / `tree_ms`.
enum DecodedOutput {
    Tree {
        frame_id: Option<u64>,
        tree: Arc<PythonUiTree>,
        json_time: std::time::Duration,
        tree_time: std::time::Duration,
        bytes: usize,
    },
    Message {
        value: Value,
        json_time: std::time::Duration,
        bytes: usize,
    },
    /// An invalid update leaves the committed tree and scheduler intact.
    ViewRefused(String),
    MalformedOutput(String),
    RenderRefusal(String),
}

/// Where a decoder thread wakes the paint loop once a frame is ready. Installed
/// lazily on the first `ui()` call (egui's `Context` only exists then) and
/// shared across `relaunch` so a fresh decoder inherits it immediately.
type RepaintHook = Arc<Mutex<Option<(egui::Context, egui::ViewportId)>>>;

struct StateSaveWake(RepaintHook);

impl crate::app::ui_mailbox::UiWake for StateSaveWake {
    fn wake(&self, _source: &'static str) {
        let target = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some((ctx, viewport)) = target {
            let frame = ctx.input_for(viewport, |input| input.predicted_dt);
            let delay = Duration::try_from_secs_f32(frame).unwrap_or_default()
                + crate::app::ui_mailbox::IPC_WAKE_DELAY;
            ctx.request_repaint_after_for(delay, viewport);
        }
    }
}

/// The repaint the paint thread has already scheduled, published for the
/// decoder thread so a frame arrival does not request a second wake for a paint
/// that is already coming.
#[derive(Debug, Clone, Copy)]
struct ScheduledWake {
    at: std::time::Instant,
    /// The guest's frame interval while it drives its own cadence in
    /// continuous mode; `None` when the pending wake is not the frame cadence
    /// (scheduled-mode plugins, or a continuous plugin whose pipeline is full and
    /// whose next admission therefore depends on this very frame arriving).
    continuous_interval: Option<std::time::Duration>,
}

/// Shared with the decoder thread. `scheduled: None` means nothing is
/// scheduled at all, so a frame arrival has to wake the paint loop itself.
#[derive(Debug, Default)]
struct WakeScheduleState {
    scheduled: Option<ScheduledWake>,
    /// Frame-arrival wakes the decoder let ride an already-scheduled paint,
    /// drained into the periodic perf line so the saving is observable.
    suppressed: u64,
}

type WakeSchedule = Arc<Mutex<WakeScheduleState>>;

/// Whether a decoded frame needs its own immediate repaint wake, or can ride
/// the repaint the paint thread already scheduled.
///
/// Suppression only applies to a plugin driving a continuous cadence, where the
/// pending wake is by construction at most one frame interval away — so the
/// cost is a fraction of a frame of presentation latency, in exchange for not
/// forcing a second full-host repaint per guest frame. An input-driven
/// (scheduled-mode) plugin never suppresses: its frames are the *response* to
/// input, nothing else is scheduled to show them, and latency there is
/// perceptible.
///
/// The schedule is published from `ui()`, which eframe skips entirely while the
/// window is hidden, so an entry can go stale. A wake already overdue by more
/// than an interval is not evidence a paint is coming; fall back to waking.
fn decoder_wake_needed(scheduled: Option<ScheduledWake>, now: std::time::Instant) -> bool {
    match scheduled {
        None => true,
        Some(wake) => match wake.continuous_interval {
            None => true,
            Some(interval) => wake.at > now + interval || wake.at + interval < now,
        },
    }
}

/// Owns the off-paint-thread decoder: the thread handle, the ready-frame queue,
/// and the `stdout` handle it drains (kept so `Drop` can wake and join it).
struct PythonOutputDecoder {
    rx: Option<std::sync::mpsc::Receiver<DecodedOutput>>,
    thread: Option<JoinHandle<()>>,
    stdout: DrainableOutput,
    /// Decoded outputs not yet taken, plus a sender that may be waiting for
    /// room. `std::sync::mpsc::Receiver` has
    /// no length, and `needs_background_tick` must answer "is there work here"
    /// without consuming anything — an off-screen pane is asked every frame and
    /// a peek that took a message would drop it on the floor.
    queued: Arc<std::sync::atomic::AtomicUsize>,
}

const DECODE_QUEUE_CAPACITY: usize = 64;
const DECODE_DRAIN_BUDGET: usize = 32;

struct DecoderDrainPass {
    ctx: egui::Context,
    viewport: egui::ViewportId,
    number: u64,
    remaining: usize,
}

impl PythonOutputDecoder {
    fn spawn(
        runtime: &WasmPythonRuntime,
        plugin_id: String,
        repaint: RepaintHook,
        wake_schedule: WakeSchedule,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
        let stdout = runtime.stdout.clone();
        let stdin = runtime.stdin.clone();
        let thread_stdout = stdout.clone();
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread_queued = queued.clone();
        let thread = std::thread::Builder::new()
            .name(format!("plexi-python-decode-{plugin_id}"))
            .spawn(move || {
                decode_loop(
                    thread_stdout,
                    stdin,
                    plugin_id,
                    tx,
                    repaint,
                    thread_queued,
                    wake_schedule,
                );
            })
            .ok();
        Self {
            rx: Some(rx),
            thread,
            stdout,
            queued,
        }
    }

    /// Take one decoded output, keeping [`Self::queued`] in step with the
    /// channel. Every read of `rx` must go through here.
    fn try_recv(&self) -> Result<DecodedOutput, std::sync::mpsc::TryRecvError> {
        let output = self
            .rx
            .as_ref()
            .expect("decoder receiver is live")
            .try_recv();
        if output.is_ok() {
            self.queued
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        output
    }

    /// True when the guest has produced output the host has not read yet.
    fn has_queued_output(&self) -> bool {
        self.queued.load(std::sync::atomic::Ordering::Acquire) > 0
    }
}

impl Drop for PythonOutputDecoder {
    fn drop(&mut self) {
        drop(self.rx.take());
        self.stdout.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn wake_decoder_consumer(repaint: &RepaintHook) {
    if let Some((context, viewport)) = repaint.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        // A 1ns request wakes immediately without a second settling paint.
        context.request_repaint_after_for(Duration::from_nanos(1), *viewport);
    }
}

/// Read guest stdout, split JSON lines, decode trees (full or delta), and hand
/// ready frames to the paint thread. Deltas patch the previous decoded tree in
/// place; an unapplyable delta triggers a fail-loud `request_full_tree` resync
/// instead of painting a corrupt tree.
fn decode_loop(
    stdout: DrainableOutput,
    stdin: AppendableStdin,
    plugin_id: String,
    tx: std::sync::mpsc::SyncSender<DecodedOutput>,
    repaint: RepaintHook,
    queued: Arc<std::sync::atomic::AtomicUsize>,
    wake_schedule: WakeSchedule,
) {
    let mut partial: Vec<u8> = Vec::new();
    let mut last_tree: Option<Arc<PythonUiTree>> = None;
    let mut awaiting_full = false;
    let mut base_refused = false;
    while let Some(bytes) = stdout.wait_and_drain() {
        partial.extend(bytes);
        let mut produced = false;
        // Only a batch of pure frame output can ride an already-scheduled
        // paint. Anything else (a host command, a decode error) has no
        // cadence behind it and must wake the paint loop to be serviced.
        let mut cadence_only = true;
        let mut consumed = 0;
        for line in partial.split_inclusive(|byte| *byte == b'\n') {
            let Some(line) = line.strip_suffix(b"\n") else {
                break;
            };
            consumed += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            let bytes = line.len() + 1;
            let json_started = std::time::Instant::now();
            let decoded: Result<Value, String> = serde_json::from_slice(line)
                .map_err(|error| format!("malformed JSON in UI bridge output ({error})"));
            let json_time = json_started.elapsed();
            let output = match decoded {
                Err(detail) => {
                    // The guest may have advanced its delta base even though
                    // we could not read this update. Keep the painted tree and
                    // require a full base before accepting any further delta.
                    last_tree = None;
                    awaiting_full = false;
                    base_refused = true;
                    Some(DecodedOutput::MalformedOutput(detail))
                }
                Ok(value) => {
                    let message_type = value.get("type").and_then(Value::as_str);
                    match message_type {
                        Some("render_refusal") => Some(DecodedOutput::RenderRefusal(
                            render_refusal_reason(&value).to_owned(),
                        )),
                        Some("component_tree") => {
                            let output = decode_full_tree(&plugin_id, &value, json_time, bytes, &mut last_tree);
                            if matches!(output, Some(DecodedOutput::ViewRefused(_))) {
                                last_tree = None;
                                awaiting_full = false;
                                base_refused = true;
                            }
                            output
                        }
                        Some("tree_delta") if awaiting_full => None,
                        Some("tree_delta") => {
                            match decode_tree_delta(&plugin_id, &value, json_time, bytes, &last_tree) {
                                Ok(output) => {
                                    if let DecodedOutput::Tree { tree, .. } = &output {
                                        last_tree = Some(tree.clone());
                                    }
                                    Some(output)
                                }
                                Err(reason) => {
                                    awaiting_full = true;
                                    request_full_tree(&stdin, &plugin_id);
                                    (!base_refused).then_some(DecodedOutput::ViewRefused(reason))
                                }
                            }
                        }
                        _ => Some(DecodedOutput::Message {
                            value,
                            json_time,
                            bytes,
                        }),
                    }
                }
            };
            if let Some(output) = output {
                if matches!(output, DecodedOutput::Tree { .. }) {
                    awaiting_full = false;
                    base_refused = false;
                }
                if !is_frame_cadence_output(&output) {
                    cadence_only = false;
                }
                queued.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let sent = match tx.try_send(output) {
                    Ok(()) => true,
                    Err(std::sync::mpsc::TrySendError::Full(output)) => {
                        // The paint/logic loop must run before this batch can finish.
                        wake_decoder_consumer(&repaint);
                        tx.send(output).is_ok()
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
                };
                if !sent {
                    queued.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    return; // paint side dropped the pane
                }
                produced = true;
            }
        }
        partial.drain(..consumed);
        if produced {
            let wake_needed = {
                let mut state = wake_schedule.lock().unwrap_or_else(|e| e.into_inner());
                let needed = !cadence_only
                    || decoder_wake_needed(state.scheduled, std::time::Instant::now());
                if !needed {
                    state.suppressed = state.suppressed.saturating_add(1);
                }
                needed
            };
            if wake_needed {
                wake_decoder_consumer(&repaint);
            }
        }
    }
    // Wake for an exit with no final message as well as a reported exception.
    drop(tx);
    wake_decoder_consumer(&repaint);
}

fn render_refusal_reason(message: &Value) -> &str {
    message
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("The SDK sent a render refusal without a reason.")
}

fn request_full_tree(stdin: &AppendableStdin, plugin_id: &str) {
    if let Err(error) = stdin.push_json_line(&json!({"type": "request_full_tree"})) {
        log::error!("plugin::{plugin_id}: failed to request full-tree resync: {error}");
    }
}

/// Whether one decoded output belongs to the guest's frame cadence — the tree
/// itself, or the `frame_done` that closes it. Everything else (a host command,
/// a decode error) is out-of-band work with no scheduled paint behind it.
fn is_frame_cadence_output(output: &DecodedOutput) -> bool {
    match output {
        DecodedOutput::Tree { .. } => true,
        DecodedOutput::Message { value, .. } => {
            value.get("type").and_then(Value::as_str) == Some("frame_done")
        }
        DecodedOutput::ViewRefused(_)
        | DecodedOutput::MalformedOutput(_)
        | DecodedOutput::RenderRefusal(_) => false,
    }
}

fn report_ui_decode_error(plugin_id: &str, error: WasmPythonError) -> WasmPythonError {
    if let WasmPythonError::UnreadUiKeys { .. } = error {
        let message = error.to_string();
        let (line, _) = guest_text::bound_line(&message, guest_text::MAX_LINE_CHARS);
        log::info!(
            "plugin::{}: UI update refused: {line}",
            guest_text::escape_untrusted(plugin_id, false)
        );
        WasmPythonError::BridgeJson(message)
    } else {
        error
    }
}

fn decode_full_tree(
    plugin_id: &str,
    value: &Value,
    json_time: std::time::Duration,
    bytes: usize,
    last_tree: &mut Option<Arc<PythonUiTree>>,
) -> Option<DecodedOutput> {
    let Some(raw) = value.get("tree") else {
        return Some(DecodedOutput::ViewRefused(
            "component_tree message missing 'tree'".to_string(),
        ));
    };
    let tree_started = std::time::Instant::now();
    match decode_python_ui_tree_value(raw) {
        Ok(tree) => {
            let tree = Arc::new(tree);
            *last_tree = Some(tree.clone());
            Some(DecodedOutput::Tree {
                frame_id: value.get("frame_id").and_then(Value::as_u64),
                tree,
                json_time,
                tree_time: tree_started.elapsed(),
                bytes,
            })
        }
        Err(error) => {
            let reason = match report_ui_decode_error(plugin_id, error) {
                WasmPythonError::BridgeJson(reason) => reason,
                error => error.to_string(),
            };
            Some(DecodedOutput::ViewRefused(reason))
        }
    }
}

fn decode_tree_delta(
    plugin_id: &str,
    value: &Value,
    json_time: std::time::Duration,
    bytes: usize,
    last_tree: &Option<Arc<PythonUiTree>>,
) -> Result<DecodedOutput, String> {
    let base = last_tree
        .as_ref()
        .ok_or_else(|| "tree_delta received before any full tree".to_string())?;
    let changed = value
        .get("changed")
        .and_then(Value::as_array)
        .ok_or_else(|| "tree_delta missing 'changed' array".to_string())?;
    let tree_started = std::time::Instant::now();
    let added = value.get("added").and_then(Value::as_array);
    let removed = value.get("removed").and_then(Value::as_array);
    let tree = apply_tree_delta(base, changed, added, removed)
        .map_err(|error| report_ui_decode_error(plugin_id, error).to_string())?;
    Ok(DecodedOutput::Tree {
        frame_id: value.get("frame_id").and_then(Value::as_u64),
        tree: Arc::new(tree),
        json_time,
        tree_time: tree_started.elapsed(),
        bytes,
    })
}

/// Apply a `tree_delta` to the previous decoded tree, patching only the named
/// arena slots (and, for canvas nodes, the named command indices) in place. Any
/// out-of-range index or a `commands_changed` patch on a non-canvas node is a
/// desync — returned as an error so the caller resyncs rather than corrupting
/// the tree.
fn apply_tree_delta(
    base: &PythonUiTree,
    changed: &[Value],
    added: Option<&Vec<Value>>,
    removed: Option<&Vec<Value>>,
) -> Result<PythonUiTree, WasmPythonError> {
    let mut tree = base.tree.clone();
    let mut canvas_fits = base.canvas_fits.clone();
    for patch in changed {
        let id = required_u32(patch, "id")?;
        let slot = tree
            .nodes
            .iter_mut()
            .find(|node| node.id == id)
            .ok_or_else(|| {
                WasmPythonError::BridgeJson(format!(
                    "tree_delta id {id} out of range (arena has {} nodes)",
                    base.tree.nodes.len()
                ))
            })?;
        if let Some(commands_changed) = patch.get("commands_changed").and_then(Value::as_array) {
            let UiNodeData::Canvas(canvas) = &mut slot.data else {
                return Err(WasmPythonError::BridgeJson(format!(
                    "tree_delta commands_changed on non-canvas node {id}"
                )));
            };
            let mut updated = std::collections::HashSet::new();
            for entry in commands_changed {
                let pair = entry.as_array().ok_or_else(|| {
                    WasmPythonError::BridgeJson(
                        "commands_changed entry is not an [index, command] pair".to_string(),
                    )
                })?;
                let command_index = pair.first().and_then(Value::as_u64).ok_or_else(|| {
                    WasmPythonError::BridgeJson(
                        "commands_changed entry missing integer index".to_string(),
                    )
                })? as usize;
                if !updated.insert(command_index) || pair.len() != 2 {
                    return Err(WasmPythonError::BridgeJson("invalid or duplicate canvas update".into()));
                }
                let command_value = pair.get(1).ok_or_else(|| {
                    WasmPythonError::BridgeJson(
                        "commands_changed entry missing command payload".to_string(),
                    )
                })?;
                let command = canvas.commands.get_mut(command_index).ok_or_else(|| {
                    WasmPythonError::BridgeJson(format!(
                        "tree_delta command index {command_index} out of range on node {id}"
                    ))
                })?;
                *command = decode_canvas_command(command_value)?;
            }
            // The guest only emits commands_changed when every other field
            // (including `fit`) is unchanged, so canvas_fits stays valid.
        } else {
            let (node, fit) = decode_indexed_node(patch)?;
            match fit {
                Some(fit) => {
                    canvas_fits.insert(id, fit);
                }
                None => {
                    canvas_fits.remove(&id);
                }
            }
            *slot = node;
        }
    }
    let mut remove_ids = std::collections::HashSet::new();
    if let Some(removed) = removed {
        for raw_id in removed {
            let id = raw_id
                .as_u64()
                .filter(|id| *id <= u32::MAX as u64)
                .ok_or_else(|| {
                    WasmPythonError::BridgeJson(
                        "keyed tree_delta removal is not a u32 id".to_string(),
                    )
                })? as u32;
            if !remove_ids.insert(id) || !tree.nodes.iter().any(|node| node.id == id) {
                return Err(WasmPythonError::BridgeJson(
                    "keyed tree_delta removes an unknown or duplicate id".to_string(),
                ));
            }
        }
    }
    tree.nodes.retain(|node| !remove_ids.contains(&node.id));
    for id in &remove_ids {
        canvas_fits.remove(id);
    }
    if let Some(added) = added {
        for raw_node in added {
            let (node, fit) = decode_indexed_node(raw_node)?;
            if tree.nodes.iter().any(|existing| existing.id == node.id) {
                return Err(WasmPythonError::BridgeJson(format!(
                    "keyed tree_delta adds duplicate id {}",
                    node.id
                )));
            }
            if let Some(fit) = fit {
                canvas_fits.insert(node.id, fit);
            }
            tree.nodes.push(node);
        }
    }
    validate_python_ui_tree(&tree)?;
    Ok(PythonUiTree { tree, canvas_fits })
}

#[derive(Debug, Clone, Copy)]
struct PythonTimer {
    deadline: std::time::Instant,
    repeat_every: Option<std::time::Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonSchedulerMode {
    Scheduled,
    Continuous { interval: std::time::Duration },
}

// Admit one transaction before its presentation deadline so timer jitter and
// guest round-trip do not turn a slightly late wake into a skipped frame.
const CONTINUOUS_FRAME_HEADROOM: std::time::Duration = std::time::Duration::from_millis(5);

#[derive(Debug)]
struct PythonFrameScheduler {
    mode: PythonSchedulerMode,
    next_deadline: std::time::Instant,
    render_requested: bool,
    pending: VecDeque<(u64, std::time::Instant)>,
    next_frame_id: u64,
}

impl PythonFrameScheduler {
    fn new(now: std::time::Instant) -> Self {
        Self {
            mode: PythonSchedulerMode::Scheduled,
            next_deadline: now,
            render_requested: true,
            pending: VecDeque::new(),
            next_frame_id: 0,
        }
    }

    fn request_render_at(&mut self, deadline: std::time::Instant) {
        if matches!(self.mode, PythonSchedulerMode::Continuous { .. }) || self.render_requested {
            self.next_deadline = self.next_deadline.min(deadline);
        } else {
            self.next_deadline = deadline;
        }
        self.render_requested = true;
    }

    fn request_render_after(&mut self, now: std::time::Instant, delay: std::time::Duration) {
        self.request_render_at(now + delay);
    }

    fn set_mode(&mut self, mode: Option<&str>, fps: Option<u64>, now: std::time::Instant) {
        self.mode = match mode {
            Some("continuous") => PythonSchedulerMode::Continuous {
                interval: scheduler_repaint_after(mode, fps),
            },
            _ => PythonSchedulerMode::Scheduled,
        };
        if let PythonSchedulerMode::Continuous { interval } = self.mode {
            self.next_deadline = self.next_deadline.min(now + interval);
        }
    }

    fn poll_render(&mut self, now: std::time::Instant) -> Option<u64> {
        let render_needed =
            matches!(self.mode, PythonSchedulerMode::Continuous { .. }) || self.render_requested;
        if !render_needed
            || self.pending.len() >= self.pipeline_capacity()
            || self.admission_deadline() > now
        {
            return None;
        }
        self.next_frame_id = self.next_frame_id.saturating_add(1);
        let frame_id = self.next_frame_id;
        self.pending.push_back((frame_id, now));
        self.render_requested = false;
        if let PythonSchedulerMode::Continuous { interval } = self.mode {
            self.next_deadline = advance_fixed_deadline(self.next_deadline, interval, now);
        }
        Some(frame_id)
    }

    fn complete_frame(&mut self, completed_frame_id: u64) -> Option<std::time::Instant> {
        let position = self
            .pending
            .iter()
            .position(|(frame_id, _)| *frame_id == completed_frame_id)?;
        self.pending.remove(position).map(|(_, sent_at)| sent_at)
    }

    fn next_repaint_deadline(&self, now: std::time::Instant) -> Option<std::time::Instant> {
        let render_needed =
            matches!(self.mode, PythonSchedulerMode::Continuous { .. }) || self.render_requested;
        if !render_needed {
            return None;
        }
        let admission_deadline = self.admission_deadline();
        if matches!(self.mode, PythonSchedulerMode::Continuous { .. }) && admission_deadline > now {
            return Some(admission_deadline);
        }
        if self.pending.len() >= self.pipeline_capacity() {
            return None;
        }
        Some(admission_deadline.max(now))
    }

    /// The guest's frame interval while it drives a continuous cadence.
    fn continuous_interval(&self) -> Option<std::time::Duration> {
        match self.mode {
            PythonSchedulerMode::Continuous { interval } => Some(interval),
            PythonSchedulerMode::Scheduled => None,
        }
    }

    fn pipeline_capacity(&self) -> usize {
        match self.mode {
            PythonSchedulerMode::Continuous { .. } => 3,
            PythonSchedulerMode::Scheduled => 1,
        }
    }

    fn is_pending(&self, frame_id: u64) -> bool {
        self.pending
            .iter()
            .any(|(pending_id, _)| *pending_id == frame_id)
    }

    fn admission_deadline(&self) -> std::time::Instant {
        match self.mode {
            PythonSchedulerMode::Continuous { interval } => self
                .next_deadline
                .checked_sub(CONTINUOUS_FRAME_HEADROOM.min(interval / 2))
                .unwrap_or(self.next_deadline),
            PythonSchedulerMode::Scheduled => self.next_deadline,
        }
    }

    fn reset(&mut self, now: std::time::Instant) {
        *self = Self::new(now);
    }

    /// A dead guest must not keep the host painting: drop pending frames and
    /// stop requesting renders, so `poll_render` and `next_repaint_deadline`
    /// both go quiet.
    fn stop(&mut self) {
        self.mode = PythonSchedulerMode::Scheduled;
        self.render_requested = false;
        self.pending.clear();
    }
}

/// One scope's last valid snapshot and the revision read from disk. A scope
/// with a file error retains its valid values and refuses saves until reloaded.
#[derive(Debug, Clone, Default)]
struct ScopeState {
    values: serde_json::Map<String, Value>,
    revision: Option<Revision>,
    error: Option<String>,
    generation: u64,
    binding: String,
    resource: Option<PluginState>,
}

struct PendingStateSave {
    sequence: u64,
    scope: String,
    save_id: u64,
    predecessor_save_id: Option<u64>,
    base: ScopeState,
    outcome: Option<StateSaveOutcome>,
}

/// A pane has at most 16 unsettled receipts and at most 16 pinned predecessors
/// because each admitted save can pin one predecessor through ordered delivery.
const MAX_PENDING_STATE_SAVES: usize = 16;
/// Keep up to 256 settled, unpinned receipts for late children.
const MAX_RESOLVED_STATE_SAVE_RECEIPTS: usize = 256;

struct StateSaveReceipt {
    sequence: u64,
    pending_dependents: usize,
    scope: String,
    binding: String,
    observed: Option<Revision>,
    committed: Arc<OnceLock<Option<Revision>>>,
}

struct StateSaveCompletion {
    epoch: u128,
    sequence: u64,
    outcome: StateSaveOutcome,
}

enum StateSaveOutcome {
    Saved(Revision, serde_json::Map<String, Value>, usize),
    Conflict(String, Option<Box<ScopeState>>),
    WriteError(String),
}

impl StateSaveOutcome {
    fn saved_revision(&self) -> Option<Revision> {
        match self {
            Self::Saved(revision, ..) => Some(*revision),
            _ => None,
        }
    }

    fn failure_reason(&self) -> Option<&str> {
        match self {
            Self::Conflict(reason, _) | Self::WriteError(reason) => Some(reason),
            Self::Saved(..) => None,
        }
    }

    fn commit_after(
        resource: PluginState,
        observed: Revision,
        predecessor: Option<Arc<OnceLock<Option<Revision>>>>,
        payload: serde_json::Map<String, Value>,
    ) -> Self {
        let expected = match predecessor {
            None => observed,
            Some(predecessor) => match predecessor.get() {
                Some(Some(revision)) => *revision,
                // Matching predecessors share this directory's FIFO. A missing
                // result can only occur while a panicked worker is retiring.
                _ => {
                    let confirmed = resource
                        .read()
                        .map(|snapshot| Box::new(decode_python_state(&resource, snapshot)))
                        .map_err(|error| {
                            log::error!("plugin_state: read after failed predecessor: {error}")
                        })
                        .ok();
                    return Self::Conflict(
                        "An earlier state save failed. Review and retry.".into(),
                        confirmed,
                    );
                }
            },
        };
        Self::commit(resource, expected, payload)
    }

    fn commit(
        resource: PluginState,
        expected: Revision,
        payload: serde_json::Map<String, Value>,
    ) -> Self {
        let bytes = match plugin_state::encode(&payload) {
            Ok(bytes) => bytes,
            Err(error) => return Self::WriteError(error),
        };
        match resource.commit(expected, &bytes) {
            Ok(revision) => Self::Saved(revision, payload, bytes.len()),
            Err(CommitError::Failed(error)) => {
                Self::WriteError(state_file_error(
                    "Could not save state.",
                    &error,
                    &resource.display_path(),
                ))
            }
            Err(CommitError::Conflict(snapshot)) => Self::Conflict(
                plugin_state::CONFLICT_REASON.into(),
                Some(Box::new(decode_python_state(&resource, snapshot))),
            ),
        }
    }
}

fn decode_python_state(resource: &PluginState, snapshot: plugin_state::Snapshot) -> ScopeState {
    let mut state = ScopeState {
        revision: Some(snapshot.revision),
        ..ScopeState::default()
    };
    if let Some(bytes) = snapshot.bytes {
        match plugin_state::decode(&bytes) {
            Ok(values) => state.values = values,
            Err(error) => {
                log::error!("plugin_state: decode {}: {error}", resource.path.display());
                state.error = Some(format!("{error} ({})", resource.display_path()));
            }
        }
    }
    state
}

/// The state file as shown to the plugin and the user: relative to the
/// context root when inside it, else the bare file name. The host log keeps the
/// absolute address through the service's own diagnostic.
fn state_file_label(path: &Path, context_root: &Path) -> String {
    path.strip_prefix(context_root)
        .unwrap_or_else(|_| Path::new(path.file_name().unwrap_or_default()))
        .display()
        .to_string()
}

fn state_file_error(action: &str, error: &str, file: &str) -> String {
    log::error!("plugin_state: {file}: {error}");
    let os_error = error
        .rsplit_once(" (os error ")
        .and_then(|(_, code)| code.strip_suffix(')'))
        .and_then(|code| code.parse().ok());
    if let Some(code) = os_error {
        return format!("{action} {} ({file})", std::io::Error::from_raw_os_error(code));
    }
    if error.ends_with("is not a regular file") {
        return format!("{action} The state file is not a regular file ({file}).");
    }
    if error.contains("escapes its ") {
        return format!("{action} The state directory resolves outside its scope ({file}).");
    }
    format!("{action} ({file})")
}

fn read_python_state(plugin_id: &str, scope: StateScope, root: &Path) -> ScopeState {
    let resource = match PluginState::resolve(scope, plugin_id, root) {
        Ok(resource) => resource,
        Err(error) => {
            return ScopeState {
                error: Some(state_file_error(
                    "Could not read state.",
                    &error,
                    &state_file_label(
                        &crate::host::state_scope::state_file(scope, plugin_id, root)
                            .unwrap_or_default(),
                        root,
                    ),
                )),
                ..ScopeState::default()
            }
        }
    };
    let mut state = match resource.read() {
        Ok(snapshot) => {
            let byte_count = snapshot.bytes.as_ref().map(Vec::len);
            let state = decode_python_state(&resource, snapshot);
            if state.error.is_none() {
                let hit = byte_count.map(|count| (count, state.values.len()));
                log::info!(
                    "{}",
                    format_python_state_load_trace(plugin_id, scope, &resource.path, hit)
                );
            }
            state
        }
        Err(error) => ScopeState {
            error: Some(state_file_error(
                "Could not read state.",
                &error,
                &state_file_label(&resource.path, root),
            )),
            ..ScopeState::default()
        },
    };
    state.resource = Some(resource);
    state
}

fn format_python_state_load_trace(
    plugin_id: &str,
    scope: crate::host::state_scope::StateScope,
    path: &Path,
    hit: Option<(usize, usize)>,
) -> String {
    match hit {
        Some((bytes, keys)) => format!(
            "plugin::{plugin_id}: loaded state scope={} bytes={bytes} keys={keys} from {}",
            scope.as_str(),
            path.display()
        ),
        None => format!(
            "plugin::{plugin_id}: no state found for scope={} at {} (fallback=none)",
            scope.as_str(),
            path.display()
        ),
    }
}

fn format_python_state_persist_trace(
    plugin_id: &str,
    scope: crate::host::state_scope::StateScope,
    path: &Path,
    bytes: usize,
    replaced: bool,
) -> String {
    format!(
        "plugin::{plugin_id}: persisted state scope={} bytes={bytes} replaced={replaced} to {}",
        scope.as_str(),
        path.display()
    )
}

#[cfg(test)]
fn load_python_state(config: &PythonLaunchConfig) -> Result<serde_json::Map<String, Value>, String> {
    let scope = config.state_scopes[0];
    let state = read_python_state(&config.plugin_id, scope, &config.context_root);
    match state.error {
        Some(error) => Err(error),
        None => Ok(state.values),
    }
}

/// Load every declared scope's state file. A missing file is an empty map —
/// indistinguishable from first launch by design.
fn load_python_states(config: &PythonLaunchConfig) -> HashMap<StateScope, ScopeState> {
    config
        .state_scopes
        .iter()
        .map(|&scope| {
            let mut state = read_python_state(&config.plugin_id, scope, &config.context_root);
            if let Some(error) = &state.error {
                log::error!(
                    "plugin::{}: {error}; persists blocked until the file is fixed",
                    config.plugin_id
                );
            }
            state.binding = uuid::Uuid::new_v4().to_string();
            (scope, state)
        })
        .collect()
}

/// Move inbound MCP lines into guest stdin, bounded by the guest's own
/// consumption: delivery stops while [`AppendableStdin::buffered_bytes`] is
/// at or above [`MCP_STDIN_HIGH_WATER_BYTES`]. The one undeliverable line in
/// hand is parked in `held`; everything behind it waits in the bounded
/// channel → OS pipe → server, so a flooding server stalls in its own pipe
/// instead of accumulating in host memory (the defect behind the 3 GiB-RSS
/// host kill this replaces: the old drain moved every line into the unbounded
/// stdin queue as fast as frames ran).
///
/// Returns `true` only when a line was parked — MCP work actually pending
/// behind the watermark. The parked value carries the explicit token returned
/// by [`AppendableStdin::arm_low_water_wake`], and later passes check that token
/// rather than manufacturing a fresh arming. Consumption resolves it and
/// requests the next pass; close resolves it so that pass can perform teardown.
/// No timer polls this boundary. With nothing queued, nothing is armed and
/// nothing repaints: a full stdin with no MCP traffic leaves the host idle.
///
/// A closed stdin ([`LowWaterArm::Closed`]) can never be drained, so lines
/// bound for it are dropped instead of parked, all live connections are torn
/// down, and one latched error is logged for the pane — parking against a
/// stdin no read will ever touch would strand them forever.
struct McpHeldLine {
    server_id: String,
    line: crate::host::mcp_client::McpLine,
    arm_token: Option<LowWaterToken>,
}

/// What [`LivePythonPane::take_pending_commands`] commits before a command is
/// handed to the dispatcher.
enum CommandProof {
    /// The command is not protected.
    None,
    /// This use's own admission.
    Use(consent::Admitted),
    /// The admission its directed pipe connection holds.
    Pipe(u64),
}

fn pump_mcp_inbound(
    plugin_id: &str,
    rx: &std::sync::mpsc::Receiver<(String, crate::host::mcp_client::McpLine)>,
    stdin: &AppendableStdin,
    links: &mut connections::McpLinks,
    held: &mut Option<McpHeldLine>,
    wake: &StdinWake,
    closed_logged: &mut bool,
) -> bool {
    loop {
        let Some(mut pending) = held.take().or_else(|| {
            rx.try_recv().ok().map(|(server_id, line)| McpHeldLine {
                server_id,
                line,
                arm_token: None,
            })
        }) else {
            return false;
        };
        loop {
            let request = match pending.arm_token {
                Some(token) => LowWaterArmRequest::Existing(token),
                None => LowWaterArmRequest::Fresh {
                    threshold: MCP_STDIN_HIGH_WATER,
                    wake: Arc::clone(wake),
                },
            };
            match stdin.arm_low_water_wake(request) {
                LowWaterArm::Armed { token }
                | LowWaterArm::StillArmed { token }
                | LowWaterArm::Superseded { token, .. } => {
                    pending.arm_token = Some(token);
                    *held = Some(pending);
                    return true;
                }
                LowWaterArm::Stale { token } => {
                    debug_assert_eq!(pending.arm_token, Some(token));
                    pending.arm_token = None;
                }
                LowWaterArm::WrongInput { token } => {
                    log::error!(
                        "plugin::{plugin_id}: guest stdin rejected foreign low-water token {token:?}; closing stdin"
                    );
                    stdin.close();
                    drop_undeliverable_mcp_backlog(
                        plugin_id,
                        rx,
                        links,
                        Some((pending.server_id, pending.line)),
                        closed_logged,
                    );
                    return false;
                }
                LowWaterArm::Closed => {
                    drop_undeliverable_mcp_backlog(
                        plugin_id,
                        rx,
                        links,
                        Some((pending.server_id, pending.line)),
                        closed_logged,
                    );
                    return false;
                }
                LowWaterArm::BelowThreshold => break,
                LowWaterArm::IdentityExhausted => {
                    log::error!(
                        "plugin::{plugin_id}: guest stdin low-water identity space exhausted; closing stdin"
                    );
                    stdin.close();
                    drop_undeliverable_mcp_backlog(
                        plugin_id,
                        rx,
                        links,
                        Some((pending.server_id, pending.line)),
                        closed_logged,
                    );
                    return false;
                }
            }
        }
        match deliver_mcp_line(
            plugin_id,
            pending.server_id,
            pending.line,
            rx,
            stdin,
            links,
            closed_logged,
        ) {
            McpDelivery::Delivered => {}
            McpDelivery::GuestGone => return false,
        }
    }
}

/// Outcome of [`deliver_mcp_line`]: either the line reached guest stdin (or
/// was individually dropped with its own error), or the guest's stdin turned
/// out to be closed — nothing on this channel can ever deliver again and the
/// pump must stop.
enum McpDelivery {
    Delivered,
    GuestGone,
}

/// Deliver one MCP line into guest stdin. `BelowThreshold` from the arm is
/// only an observation made under the stdin lock — teardown can close the
/// stdin between that observation and this push, so the closed boundary is
/// enforced here too: [`WasmPythonError::StdinClosed`] routes into the same
/// full cleanup as [`LowWaterArm::Closed`] (backlog dropped, connections torn
/// down, one latched error), never a per-line error. Other push failures
/// (malformed JSON, hard cap) drop only this line, loudly.
fn deliver_mcp_line(
    plugin_id: &str,
    server_id: String,
    line: crate::host::mcp_client::McpLine,
    rx: &std::sync::mpsc::Receiver<(String, crate::host::mcp_client::McpLine)>,
    stdin: &AppendableStdin,
    links: &mut connections::McpLinks,
    closed_logged: &mut bool,
) -> McpDelivery {
    let mut line = line;
    let pushed = links
        .commit(&server_id)
        .map(|_live| stdin.push_json_line(&mcp_event(&server_id, &line)));
    let pushed = match pushed {
        Ok(pushed) => pushed,
        Err(connections::NotLive::Gone) => {
            log::debug!(
                "plugin::{plugin_id}: dropped a late line of closed MCP server {}",
                guest_text::shown(&server_id)
            );
            return McpDelivery::Delivered;
        }
        // Nothing more of this server's reaches the guest: close it, and say
        // why where its line would have been.
        Err(connections::NotLive::Withdrawn(refusal)) => {
            links.remove(&server_id);
            line = crate::host::mcp_client::McpLine::Closed(consent::refusal_text(
                plugin_id,
                crate::app::permissions::Capability::McpClient.as_str(),
                &refusal,
            ));
            stdin.push_json_line(&mcp_event(&server_id, &line))
        }
    };
    match pushed {
        Ok(()) => {
            if let crate::host::mcp_client::McpLine::Closed(reason) = &line {
                links.remove(&server_id);
                log::info!(
                    "plugin::{plugin_id}: mcp server {server_id} closed: {reason}",
                    server_id = guest_text::shown(&server_id)
                );
            }
            McpDelivery::Delivered
        }
        Err(WasmPythonError::StdinClosed) => {
            drop_undeliverable_mcp_backlog(
                plugin_id,
                rx,
                links,
                Some((server_id, line)),
                closed_logged,
            );
            McpDelivery::GuestGone
        }
        Err(error) => {
            log::error!("plugin::{plugin_id}: deliver MCP line to guest failed — dropped: {error}");
            McpDelivery::Delivered
        }
    }
}

fn mcp_event(server_id: &str, line: &crate::host::mcp_client::McpLine) -> Value {
    match line {
        crate::host::mcp_client::McpLine::Message(message_json) => json!({
            "type": "mcp_message",
            "server_id": server_id,
            "message": message_json,
        }),
        crate::host::mcp_client::McpLine::Closed(reason) => json!({
            "type": "mcp_closed",
            "server_id": server_id,
            "reason": reason,
        }),
    }
}

/// A closed guest stdin has no future read: the line in hand and the whole
/// channel backlog are undeliverable, and no live connection's output can
/// ever reach the guest again. Drop the backlog (keeping server-closure
/// bookkeeping), tear down every connection now rather than waiting for
/// terminal queue records that teardown may no longer service, and log one
/// latched pane-level error — latched, never per line, so a teardown racing
/// a flooding server cannot turn its output into log growth.
fn drop_undeliverable_mcp_backlog(
    plugin_id: &str,
    rx: &std::sync::mpsc::Receiver<(String, crate::host::mcp_client::McpLine)>,
    links: &mut connections::McpLinks,
    in_hand: Option<(String, crate::host::mcp_client::McpLine)>,
    closed_logged: &mut bool,
) {
    let mut dropped = 0usize;
    let mut next = in_hand.or_else(|| rx.try_recv().ok());
    while let Some((sid, l)) = next {
        dropped += 1;
        if let crate::host::mcp_client::McpLine::Closed(reason) = &l {
            links.remove(&sid);
            log::info!(
                "plugin::{plugin_id}: mcp server {sid} closed: {reason}",
                sid = guest_text::shown(&sid)
            );
        }
        next = rx.try_recv().ok();
    }
    links.clear();
    if !*closed_logged {
        *closed_logged = true;
        log::error!(
            "plugin::{plugin_id}: guest stdin closed — dropped {dropped} undeliverable MCP line(s)"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionBridgeKind {
    Read,
    Decide,
}

/// How long to suppress a repeat of the same unrecognized guest message type.
const UNHANDLED_WARN_REPEAT: std::time::Duration = std::time::Duration::from_secs(30);

fn bridge_message_type(message: &Value) -> Option<&str> {
    let raw = message.get("type").and_then(Value::as_str)?;
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn permission_bridge_kind(message_type: Option<&str>) -> Option<PermissionBridgeKind> {
    match message_type {
        Some("read_permission_decisions") => Some(PermissionBridgeKind::Read),
        Some("permission_decision") => Some(PermissionBridgeKind::Decide),
        _ => None,
    }
}

/// Embedded name of the bundled Permissions plugin (`plugins/permissions`).
const PERMISSIONS_UI_BUNDLE: &str = "permissions";

/// A pane's authority over the permission bridge (stint 1264). Derived from
/// the origin the host verified when the guest started, never from a plugin
/// id, manifest claim or the files as they are now. Interim: stint 1238
/// replaces it with a broker-admitted capability (`permissions.manage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionUiTrust {
    /// The bundled Permissions plugin, admitted as bundled at its profile root.
    BundledPermissionsUi,
    Untrusted,
}

/// Refusal notice for every plugin that is not the bundled Permissions copy.
const PERMISSION_BRIDGE_REFUSED_NOTICE: &str = "not permitted";

/// Reply to the bundled Permissions plugin in a process that is not the host
/// (stint 1291). Constant, like the refusal above.
const PERMISSION_BRIDGE_NOT_HOST_NOTICE: &str =
    "permission decisions are held by the Plexi host and are not available in this process";

/// The one trust predicate for `read_permission_decisions` and
/// `permission_decision` (stint 1733): the guest must carry the Permissions
/// id and have been admitted as the bundled copy at its designated profile
/// root. A byte-identical copy admitted by folder trust is a development
/// copy and gets no bridge. Admission checked the files (every file under the
/// plugin folder; not the SDK or stdlib, which ship with the host). Stint 1279
/// swaps this predicate for a binding to the bytes the guest runs.
fn permission_ui_trust(origin: &crate::host::plugin_admission::GuestOrigin) -> PermissionUiTrust {
    if is_permissions_ui(origin) {
        return PermissionUiTrust::BundledPermissionsUi;
    }
    PermissionUiTrust::Untrusted
}

/// The verified Permissions role of a running guest (stint 1279 A3b): the
/// one place the host asks "is this pane the Permissions plugin".
pub(crate) fn is_permissions_ui(origin: &crate::host::plugin_admission::GuestOrigin) -> bool {
    origin.owner() == PERMISSIONS_UI_BUNDLE && origin.is_bundled()
}

/// A refused bridge message: names only, never the payload. Both fields are
/// safe to log: `action` is a known verb or "unknown", and `ask_id` is
/// bounded with control characters removed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionBridgeRefusal {
    kind: PermissionBridgeKind,
    action: &'static str,
    ask_id: String,
    reason: PermissionBridgeRefusalReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionBridgeRefusalReason {
    /// Not the bundled Permissions copy.
    NotPermitted,
    /// The bundled copy, in a process that holds no permission state.
    NotHost,
}

impl PermissionBridgeRefusal {
    fn operation(&self) -> String {
        match self.kind {
            PermissionBridgeKind::Read => "read_permission_decisions".to_string(),
            PermissionBridgeKind::Decide => format!("permission_decision:{}", self.action),
        }
    }

    fn log_line(&self, plugin_id: &str, instance: Option<u64>) -> String {
        let instance = instance.map_or_else(|| "-".to_string(), |id| id.to_string());
        let why = match self.reason {
            PermissionBridgeRefusalReason::NotPermitted => {
                "only the bundled Permissions plugin may use the permission bridge"
            }
            PermissionBridgeRefusalReason::NotHost => {
                "this process is not the Plexi host and holds no permission state"
            }
        };
        format!(
            "plugin::{plugin_id}: refused {} instance={instance} id={}: {why}",
            self.operation(),
            self.ask_id
        )
    }

    /// Rate-limit key. One per message kind, so guest-chosen strings can
    /// neither defeat the limit nor grow the limiter map.
    fn warn_key(&self) -> &'static str {
        match (self.reason, self.kind) {
            (PermissionBridgeRefusalReason::NotPermitted, PermissionBridgeKind::Read) => {
                "permission_bridge_refused:read"
            }
            (PermissionBridgeRefusalReason::NotPermitted, PermissionBridgeKind::Decide) => {
                "permission_bridge_refused:decide"
            }
            (PermissionBridgeRefusalReason::NotHost, PermissionBridgeKind::Read) => {
                "permission_bridge_not_host:read"
            }
            (PermissionBridgeRefusalReason::NotHost, PermissionBridgeKind::Decide) => {
                "permission_bridge_not_host:decide"
            }
        }
    }
}

/// Longest ask id written to the log. Real ids are a prefix plus a UUID.
const LOGGED_ASK_ID_MAX: usize = 64;

fn loggable_action(action: &str) -> &'static str {
    match action.trim() {
        "revoke" => "revoke",
        "reset" => "reset",
        "allow" => "allow",
        _ => "unknown",
    }
}

fn loggable_ask_id(id: &str) -> String {
    id.chars()
        .filter(|c| !c.is_control())
        .take(LOGGED_ASK_ID_MAX)
        .collect()
}

/// Answer one permission bridge message. Returns the `permission_inventory`
/// reply for the guest and, when refused, what to log.
///
/// No guest message is a human decision. The bundled Permissions plugin calls
/// the broker as a non-human caller: `revoke` narrows and applies; `allow` and
/// `reset` widen, so the broker files a Needs you item that only a real click
/// in the host window can approve. Every other plugin is refused outright and
/// sees no inventory.
fn answer_permission_bridge(
    trust: PermissionUiTrust,
    kind: PermissionBridgeKind,
    message: &Value,
    monitor: &crate::broker::gate::PermissionMonitor,
    plugin_id: &str,
) -> (Value, Option<PermissionBridgeRefusal>) {
    let inventory =
        |entries: Vec<crate::broker::gate::PermissionEntry>, notice: &str, status: &str| {
            json!({
                "type": "permission_inventory",
                "entries": entries,
                "notice": notice,
                "status": status,
            })
        };
    let id = message.get("id").and_then(Value::as_str).unwrap_or("");
    let action = message.get("action").and_then(Value::as_str).unwrap_or("");
    if let Some((reply, refusal)) = refuse_unless_bundled(trust, kind, message) {
        return (reply, Some(refusal));
    }
    if kind == PermissionBridgeKind::Read {
        return (inventory(monitor.host_records().entries(), "", "list"), None);
    }
    let outcome = monitor.mutate_entry(
        id,
        action,
        &crate::broker::gate::PermissionCaller {
            owner: crate::broker::principal::RecordOwner::Host(format!("app:{plugin_id}")),
            // Reached only past `refuse_unless_bundled`: the bundled
            // Permissions view the person drives.
            revoke_scope: crate::broker::gate::RevokeScope::Any,
        },
    );
    log::info!(
        "plugin::{plugin_id}: permission {} id={}",
        loggable_action(action),
        loggable_ask_id(id)
    );
    let (notice, status) = match &outcome {
        crate::broker::gate::PermissionMutation::Applied { entry_id } => {
            (format!("{action} applied for {entry_id}"), "applied")
        }
        crate::broker::gate::PermissionMutation::NeedsYou { needs_you_id, .. } => (
            format!("Confirm {action} in Needs you ({needs_you_id})"),
            "needs_you",
        ),
        crate::broker::gate::PermissionMutation::Missing { entry_id } => {
            (format!("missing {entry_id}"), "missing")
        }
        crate::broker::gate::PermissionMutation::Rejected { error, .. } => {
            (error.clone(), "rejected")
        }
    };
    (inventory(monitor.host_records().entries(), &notice, status), None)
}

#[cfg(test)]
pub(crate) fn bundled_permission_bridge_for_test(
    monitor: &crate::broker::gate::PermissionMonitor,
    message: &Value,
) -> Value {
    let (reply, refusal) = answer_permission_bridge(
        PermissionUiTrust::BundledPermissionsUi,
        permission_bridge_kind(message["type"].as_str()).expect("Permissions bridge message"),
        message,
        monitor,
        "permissions",
    );
    assert!(refusal.is_none());
    reply
}

/// The refusal for every guest that is not the bundled Permissions copy:
/// one constant reply and a refusal record. Runs before any permission state is opened.
fn refuse_unless_bundled(
    trust: PermissionUiTrust,
    kind: PermissionBridgeKind,
    message: &Value,
) -> Option<(Value, PermissionBridgeRefusal)> {
    if trust == PermissionUiTrust::BundledPermissionsUi {
        return None;
    }
    Some((
        rejected_permission_inventory(PERMISSION_BRIDGE_REFUSED_NOTICE),
        bridge_refusal(kind, message, PermissionBridgeRefusalReason::NotPermitted),
    ))
}

fn rejected_permission_inventory(notice: &str) -> Value {
    json!({
        "type": "permission_inventory",
        "entries": [],
        "notice": notice,
        "status": "rejected",
    })
}

fn bridge_refusal(
    kind: PermissionBridgeKind,
    message: &Value,
    reason: PermissionBridgeRefusalReason,
) -> PermissionBridgeRefusal {
    let id = message.get("id").and_then(Value::as_str).unwrap_or("");
    let action = message.get("action").and_then(Value::as_str).unwrap_or("");
    PermissionBridgeRefusal {
        kind,
        action: loggable_action(action),
        ask_id: loggable_ask_id(id),
        reason,
    }
}

/// Serve one permission bridge message. The trust check runs first, so only
/// the bundled Permissions plugin causes the profile monitor to be opened; in
/// a process that is not the host it gets a constant reply and a refusal
/// record that the caller logs through its limiter (stint 1291).
fn serve_permission_bridge(
    trust: PermissionUiTrust,
    kind: PermissionBridgeKind,
    message: &Value,
    plugin_id: &str,
) -> (Value, Option<PermissionBridgeRefusal>) {
    if let Some((reply, refusal)) = refuse_unless_bundled(trust, kind, message) {
        return (reply, Some(refusal));
    }
    match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()) {
        Ok(monitor) => answer_permission_bridge(trust, kind, message, &monitor, plugin_id),
        Err(_) => (
            rejected_permission_inventory(PERMISSION_BRIDGE_NOT_HOST_NOTICE),
            Some(bridge_refusal(
                kind,
                message,
                PermissionBridgeRefusalReason::NotHost,
            )),
        ),
    }
}

fn guest_log_level(raw: Option<&str>) -> log::Level {
    match raw.map(str::trim) {
        Some("debug") => log::Level::Debug,
        Some("warn" | "warning") => log::Level::Warn,
        Some("error") => log::Level::Error,
        Some("trace") => log::Level::Trace,
        _ => log::Level::Info,
    }
}

fn unhandled_warn_is_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    match last {
        None => true,
        Some(at) => match now.checked_duration_since(at) {
            Some(elapsed) => elapsed >= UNHANDLED_WARN_REPEAT,
            None => true,
        },
    }
}

#[derive(Debug)]
pub(crate) enum OutboundEventError {
    Encode(String),
    Send(String),
}

impl LivePythonPane {
    /// Send an event to the CPython guest. Failure means the message was
    /// dropped: malformed JSON, closed stdin, or the guest-stdin hard cap.
    /// Log loudly so a dead or wedged plugin is diagnosable from plexi.log.
    fn send_to_runtime(&self, event: &Value) {
        if let Err(error) = self.runtime.send(event) {
            log::error!(
                "plugin::{}: send to CPython runtime failed: {error}",
                self.plugin_id
            );
        }
    }

    /// A live guest straight from a fixture config, for tests that exercise
    /// the runtime rather than admission. Compiled out of non-test builds.
    #[cfg(test)]
    pub(crate) fn launch_for_test(config: PythonLaunchConfig) -> Result<Self, WasmPythonError> {
        Self::launch_with_basis_for_test(
            config,
            crate::host::plugin_admission::Basis::TrustedFolder,
        )
    }

    /// [`Self::launch_for_test`] admitted on `basis`.
    #[cfg(test)]
    pub(crate) fn launch_with_basis_for_test(
        config: PythonLaunchConfig,
        basis: crate::host::plugin_admission::Basis,
    ) -> Result<Self, WasmPythonError> {
        let admitted = crate::host::plugin_admission::AdmittedPlugin::with_basis_for_test(
            &config.plugin_id,
            crate::app::registry::ManifestType::Python,
            &config.plugin_dir,
            &config.entry,
            basis,
        );
        Self::launch(admitted, config)
    }

    /// Start a live CPython guest. Only an [`AdmittedPlugin`] starts one, and
    /// the plugin id, root and entry come from it alone (stint 1398).
    pub(crate) fn launch(
        admitted: crate::host::plugin_admission::AdmittedPlugin<'_>,
        mut config: PythonLaunchConfig,
    ) -> Result<Self, WasmPythonError> {
        if admitted.kind() != crate::app::registry::ManifestType::Python {
            return Err(WasmPythonError::Entry(format!(
                "plugin '{}' was admitted as a WASM component, not a Python plugin",
                admitted.owner()
            )));
        }
        let start = admitted.commit();
        let origin = start.origin.clone();
        config.plugin_id = origin.owner().to_string();
        config.plugin_dir = origin.root().to_path_buf();
        config.entry = origin.entry().to_path_buf();
        let plugin_id = config.plugin_id.clone();
        let persisted_states = load_python_states(&config);
        let context_root = config.context_root.clone();
        let (http_tx, http_rx) = std::sync::mpsc::channel();
        let (ai_tx, ai_rx) = std::sync::mpsc::channel();
        let (mcp_tx, mcp_rx) = crate::host::mcp_client::inbound_channel();
        let (picker_tx, picker_rx) = std::sync::mpsc::channel();
        let runtime = WasmPythonRuntime::launch_with_stdout(
            &config,
            origin.image().dir(),
            DrainableOutput::live_stdout(),
        )?;
        drop(start);
        let repaint: RepaintHook = Arc::new(Mutex::new(None));
        let (state_save_tx, state_save_rx) = crate::app::ui_mailbox::UiMailbox::channel(
            Arc::new(StateSaveWake(Arc::clone(&repaint))),
            "plugin_state_save",
        );
        let wake_schedule: WakeSchedule = Arc::new(Mutex::new(WakeScheduleState::default()));
        let decoder = PythonOutputDecoder::spawn(
            &runtime,
            plugin_id.clone(),
            repaint.clone(),
            wake_schedule.clone(),
        );
        // Consumption wake for a parked MCP line: fires from the guest's
        // stdin `poll_read` when it drains below the watermark. Nonzero delay
        // for the same reason as `McpWake` — a literal zero-delay request
        // schedules an extra settling paint.
        let stdin_wake_repaint = Arc::clone(&repaint);
        let mcp_stdin_wake: StdinWake = Arc::new(move |_token| {
            if let Some((context, viewport)) = stdin_wake_repaint
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                context.request_repaint_after_for(std::time::Duration::from_nanos(1), *viewport);
            }
        });
        let intake_room_freed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let intake_wake: control_room::CapacityWake = {
            let freed = Arc::clone(&intake_room_freed);
            let repaint = Arc::clone(&repaint);
            Arc::new(move || {
                freed.store(true, std::sync::atomic::Ordering::Release);
                if let Some((context, viewport)) =
                    repaint.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                {
                    context
                        .request_repaint_after_for(std::time::Duration::from_nanos(1), *viewport);
                }
            })
        };
        Ok(Self {
            held_intake: None,
            intake_room_freed,
            intake_wake,
            #[cfg(test)]
            on_intake_held_for_test: None,
            presence: PanePresence::default(),
            runtime,
            config,
            plugin_id,
            title: None,
            tree: None,
            awaiting_reload_frame: false,
            tree_seq: 0,
            epoch: uuid::Uuid::new_v4().as_u128(),
            list_selections: ListSelections::default(),
            list_action_serial: 0,
            list_action_checks: HashMap::new(),
            focus_request: None,
            pending_trees: HashMap::new(),
            last_unexpected_tree_at: None,
            initialized: false,
            ready: false,
            frame_scheduler: PythonFrameScheduler::new(std::time::Instant::now()),
            decoder,
            decoder_drain: None,
            repaint,
            wake_schedule,
            wants_close: false,
            error: None,
            failures: Default::default(),
            exit_reported: false,
            dropped_after_fatal: None,
            pending_traceback_stderr: String::new(),
            timers: std::collections::HashMap::new(),
            pending_timer_events: Vec::new(),
            viewport_size: None,
            perf_started_at: std::time::Instant::now(),
            perf_frames: 0,
            perf_host_time: std::time::Duration::ZERO,
            perf_guest_frames: 0,
            perf_guest_roundtrip: std::time::Duration::ZERO,
            perf_json_decode: std::time::Duration::ZERO,
            perf_tree_decode: std::time::Duration::ZERO,
            perf_stdout_bytes: 0,
            perf_ui_render: std::time::Duration::ZERO,
            perf_canvas_render: std::time::Duration::ZERO,
            persisted_states,
            state_save_tx,
            state_save_rx,
            state_saves: VecDeque::new(),
            state_save_history: HashMap::new(),
            resolved_state_save_receipts: BTreeMap::new(),
            highest_state_save_id: None,
            next_state_save: 0,
            deferred_state_notices: HashSet::new(),
            context_root,
            http_tx,
            http_rx,
            #[cfg(test)]
            ai_broker: None,
            ai_tx,
            ai_rx,
            ai_inflight: 0,
            ai_refusal_traced_at: HashMap::new(),
            mcp_connections: connections::McpLinks::default(),
            mcp_registry: None,
            mcp_tx,
            mcp_rx,
            mcp_backpressured: false,
            mcp_stdin_closed_logged: false,
            mcp_held: None,
            mcp_stdin_wake,
            picker: crate::host::services::default_picker_service(),
            picker_tx,
            picker_rx,
            granted_fs_roots: Vec::new(),
            pending_commands: Vec::new(),
            pipe_permits: connections::PipePermits::default(),
            pending_click_carry: None,
            stderr_classifier: GuestStderrClassifier::new(),
            unhandled_warned_at: HashMap::new(),
            announced_permission_read: false,
            launch_admissions: LaunchAdmissionMemo::default(),
            origin,
            pipes: crate::host::typed_pipes::TypedPipeRegistry::new(
                crate::config::config_dir().join("pipes"),
            ),
            cli_ops: crate::host::cli_ops::service::CliOpService::default(),
            pane_owner: None,
            consent: consent::PaneConsent::for_profile(),
            capability_guard: Default::default(),
        })
    }

    /// Stamp the owning pane's host-established scope onto this instance's
    /// typed-pipe registry (stint 0742).
    pub fn set_pipe_owner(&mut self, owner: crate::host::scope::Scope) {
        if let crate::host::scope::Scope::Pane {
            pane_id,
            context_id,
        } = &owner
        {
            self.pane_owner = Some((*pane_id, *context_id));
            self.runtime.set_pane_id(*pane_id);
        }
        self.pipes.set_owner(owner);
    }

    /// Test hook: whether intake is waiting on an open without room.
    #[cfg(test)]
    pub(crate) fn has_held_intake_for_test(&self) -> bool {
        self.held_intake.is_some()
    }

    /// Test hook: end the guest as an exit would, leaving its pane open.
    #[cfg(test)]
    pub(crate) fn stop_guest_for_test(&self) {
        self.runtime.send(&json!({"type": "shutdown"})).unwrap();
    }

    /// Test hook: report this guest failed, as a fatal error would.
    #[cfg(test)]
    pub(crate) fn fail_for_test(&mut self, error: &str) {
        self.set_error(error.to_string(), "The Python runtime stopped.");
    }

    /// Test hook: whether the held intake's capacity wake has fired.
    #[cfg(test)]
    pub(crate) fn intake_room_freed_for_test(&self) -> bool {
        self.intake_room_freed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Test hook: run `hook` each time intake holds an open for room.
    #[cfg(test)]
    pub(crate) fn on_intake_held_for_test(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.on_intake_held_for_test = Some(hook);
    }

    /// Whether this guest can take host events now: it has
    /// been sent `init`, so an event queued now reaches its app after init;
    /// the host does not report it failed; and its stdin is open, which it
    /// stops being when the guest thread exits, however it exits.
    pub(crate) fn can_receive_host_events(&self) -> bool {
        self.initialized && self.error.is_none() && self.runtime.stdin.is_open()
    }

    /// Admit an open request the guest made: hold room for its answer, and
    /// for the close of the connection it may become when the opener close
    /// pool has it. Without room, the intake wake is armed.
    fn admit_open(
        &self,
        request_id: &str,
        pipe_id: &str,
    ) -> Result<crate::host::pane::OpenAdmission, control_room::NoRoom> {
        let (answer, close) = self.runtime.stdin.reserve_open(
            answer_room(request_id, pipe_id),
            close_room(pipe_id),
            &self.intake_wake,
        )?;
        Ok(crate::host::pane::OpenAdmission {
            answer: crate::host::pane::ControlSlot::Stdin(answer),
            close: close.map(crate::host::pane::ControlSlot::Stdin),
        })
    }

    pub(crate) fn reserve_control(
        &self,
        room: crate::host::pane::ControlRoom<'_>,
    ) -> Result<control_room::StdinSlot, crate::host::pane::NotAdmitted> {
        let (pool, bytes) = match room {
            crate::host::pane::ControlRoom::OpenerClose { pipe_id } => {
                (control_room::ControlPool::OpenerCloses, close_room(pipe_id))
            }
            crate::host::pane::ControlRoom::TargetClose { pipe_id } => {
                (control_room::ControlPool::TargetCloses, close_room(pipe_id))
            }
        };
        self.runtime.stdin.reserve(pool, bytes).map_err(|error| {
            log::info!(
                "plugin::{}: no room for a directed pipe {pool:?} event: {error:?}",
                self.plugin_id
            );
            match error {
                control_room::NoRoom::Closed => crate::host::pane::NotAdmitted::NotAnEndpoint,
                control_room::NoRoom::Full
                | control_room::NoRoom::PoolFull
                | control_room::NoRoom::Oversize => crate::host::pane::NotAdmitted::Full,
            }
        })
    }

    /// Enqueue a control event into the room `slot` holds for it.
    pub(crate) fn deliver_control(
        &mut self,
        slot: control_room::StdinSlot,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), String> {
        let line = control_line(event.clone())?;
        self.runtime
            .stdin
            .push_reserved(slot, &line)
            .map_err(|error| error.to_string())?;
        self.pipe_permits.told(&event);
        Ok(())
    }

    /// Enqueue a control event into free room, failing when there is none.
    pub(crate) fn deliver_unreserved_control(
        &mut self,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), String> {
        let line = control_line(event.clone())?;
        self.runtime
            .stdin
            .push(&line)
            .map_err(|error| error.to_string())?;
        self.pipe_permits.told(&event);
        Ok(())
    }

    /// Record directed pipe `pipe_id` in this instance's registry, a cache of
    /// the host's decision: called only once the host accepted the open
    /// (stint 1681). One connection per name per context, so the name keys it.
    pub fn register_directed_pipe(&mut self, pipe_id: &str) -> Result<(), String> {
        match self.pipes.open_json(
            pipe_id.to_string(),
            crate::host::typed_pipes::PipeDirection::Duplex,
        ) {
            Ok(()) | Err(crate::host::typed_pipes::PipeError::AlreadyOpen(_)) => {
                log::info!(
                    "plugin::{}: registered directed pipe '{pipe_id}' on Python runtime",
                    self.plugin_id,
                    pipe_id = guest_text::shown(pipe_id)
                );
                Ok(())
            }
            Err(error) => Err(format!(
                "registering directed pipe '{}' on plugin {}: {error}",
                guest_text::shown(pipe_id),
                self.plugin_id
            )),
        }
    }

    /// True when `pipe_id` is open on this Python instance's typed-pipe registry.
    #[cfg(test)]
    pub fn has_pipe_reader(&self, pipe_id: &str) -> bool {
        self.pipes.has_reader(pipe_id)
    }

    /// Close a host-retired directed pipe on this Python instance's registry.
    pub fn close_directed_pipe(&mut self, pipe_id: &str, generation: u64) {
        self.pipes.close_json(pipe_id);
        self.pipe_permits.closed(generation);
    }

    /// Refresh the live context root this pane resolves state paths against.
    /// Called by the host before every `ui` pass.
    pub fn set_context_root(&mut self, root: &Path) {
        if self.context_root != root {
            log::info!(
                "plugin::{}: context root changed {} -> {} — state scope resolution follows",
                self.plugin_id,
                self.context_root.display(),
                root.display()
            );
            self.context_root = root.to_path_buf();
            if self.config.state_scopes.contains(&StateScope::Context) {
                self.deferred_state_notices.remove(&StateScope::Context);
                self.refresh_state(StateScope::Context, "retarget");
            }
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        colors: &crate::ui::theme::Colors,
        pending_click: Option<crate::host::pane::PendingPaneClick>,
        pane_key: u64,
    ) {
        let host_frame_started = std::time::Instant::now();
        // Stint 0426: the caller already removed `pending_click` from
        // `PlexiApp::pending_pane_clicks` before this call — it is not
        // re-queued there. A fresh click for this frame wins over a carried
        // one from a prior frame that couldn't be delivered yet (a plugin is
        // never sent two independent clicks close enough together for both
        // to still be meaningful); the carried one is dropped in that case.
        let pending_click = pending_click
            .or_else(|| self.pending_click_carry.take())
            .filter(|_| !self.awaiting_reload_frame);
        if pending_click.is_some() {
            log::info!(
                "plugin::{}: pending pane click entering render (carried={})",
                self.plugin_id,
                self.pending_click_carry.is_none()
            );
        }
        self.bind_repaint(ui.ctx());
        if self.error.is_none() && !self.initialized {
            let size = ui.available_size();
            if valid_python_viewport(size.x, size.y) {
                self.ensure_initialized((size.x, size.y));
            } else if self.tree.is_none() {
                if pending_click.is_some() {
                    log::info!(
                        "plugin::{}: deferring pending pane click — viewport not yet valid",
                        self.plugin_id
                    );
                    self.pending_click_carry = pending_click;
                }
                ui.centered_and_justified(|ui| {
                    ui.add(egui::Spinner::new());
                });
                self.record_render_perf(host_frame_started.elapsed());
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(5));
                return;
            }
        }
        let size = ui.available_size();
        let viewport_changed = self.viewport_size.is_some_and(|(width, height)| {
            (width - size.x).abs() > 0.5 || (height - size.y).abs() > 0.5
        });
        if self.error.is_none()
            && self.runtime.stdin.is_open()
            && viewport_changed
            && valid_python_viewport(size.x, size.y)
        {
            self.viewport_size = Some((size.x, size.y));
            if let Err(error) = self
                .runtime
                .send(&json!({"type": "resize", "width": size.x, "height": size.y}))
            {
                self.set_error(error.to_string(), "Could not resize the Python view.");
            }
            self.frame_scheduler
                .request_render_at(std::time::Instant::now());
        }
        self.drain_runtime_in_pass(ui.ctx());
        let running = self.error.is_none() && self.runtime.stdin.is_open();
        if !running {
            self.stop_frame_scheduler();
            // No guest is left to service timers; firing them would send to a
            // dead runtime and misreport a clean exit as a failure.
            self.timers.clear();
            self.pending_timer_events.clear();
        }
        if running && !self.ready && self.tree.is_none() {
            if pending_click.is_some() {
                log::info!(
                    "plugin::{}: deferring pending pane click — pane not yet ready (subprocess startup or hot-reload relaunch)",
                    self.plugin_id
                );
                self.pending_click_carry = pending_click;
            }
            ui.centered_and_justified(|ui| {
                ui.add(egui::Spinner::new());
            });
            self.record_render_perf(host_frame_started.elapsed());
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(5));
            return;
        }
        if running {
            self.fire_due_timers();
        }
        let now = std::time::Instant::now();
        if let Some(frame_id) = self.frame_scheduler.poll_render(now) {
            let timer_ids = std::mem::take(&mut self.pending_timer_events);
            if let Err(error) = self.runtime.send(&python_render_event(frame_id, timer_ids)) {
                self.set_error(error.to_string(), "Could not request a Python render.");
                if pending_click.is_some() {
                    log::error!(
                        "plugin::{}: dropping pending pane click — render request send failed: {error}",
                        self.plugin_id
                    );
                }
            } else {
                self.drain_runtime_in_pass(ui.ctx());
            }
        }
        let interactive =
            self.error.is_none() && self.runtime.stdin.is_open() && !self.awaiting_reload_frame;
        let pending_click = pending_click.filter(|_| interactive);
        if let Some(tree) = self.tree.clone() {
            let render_started = std::time::Instant::now();
            let focus_node = interactive
                .then(|| self.take_focus_request(&tree.tree))
                .flatten();
            if self.awaiting_reload_frame {
                ui.disable();
            }
            let result = super::wasm_render::render_ui_tree_with_canvas_fits(
                ui,
                &tree.tree,
                colors,
                None,
                Some(&tree.canvas_fits),
                pending_click,
                focus_node,
                Some(crate::ui::focus::SurfaceKey::Pane(pane_key)),
                self.tree_seq,
                &self.list_selections,
                self.epoch,
            );
            self.perf_ui_render += render_started.elapsed();
            self.perf_canvas_render += result.canvas_time;
            if interactive {
                for action in result.actions {
                    log::info!(
                        "plugin::{}: emitted UI action at Python host boundary handler={action}",
                        self.plugin_id,
                        action = guest_text::shown(&action)
                    );
                    self.send_to_runtime(&json!({"type": "ui_action", "handler_id": action}));
                }
                for event in result.selection_changes {
                    self.send_to_runtime(&ui_value_change_message(event));
                }
                for action in result.named_actions {
                    match encode_ui_action(&action, "ui_action") {
                        Ok(event) => self.send_to_runtime(&event),
                        Err(error) => self.failures.record(
                            &self.plugin_id,
                            "UI action refused",
                            &error.to_string(),
                        ),
                    }
                }
                for action in result.targeted_actions {
                    self.request_list_action(action);
                }
                for (handler_id, value) in result.value_changes {
                    self.send_to_runtime(&json!({
                        "type": "text_submitted", "id": handler_id, "value": value
                    }));
                }
                for click in result.canvas_clicks {
                    self.send_to_runtime(&json!({
                        "type": "mouse",
                        "x": click.x,
                        "y": click.y,
                        "button": click.button,
                        "pressed": click.pressed,
                    }));
                }
            }
        } else {
            if pending_click.is_some() {
                log::info!(
                    "plugin::{}: deferring pending pane click — no committed tree yet",
                    self.plugin_id
                );
                self.pending_click_carry = pending_click;
            }
            if self.failures.latest.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.add(egui::Spinner::new());
                });
            }
        }
        self.record_render_perf(host_frame_started.elapsed());
        let now = std::time::Instant::now();
        let render_deadline = self.frame_scheduler.next_repaint_deadline(now);
        let timer_deadline = self.timers.values().map(|timer| timer.deadline).min();
        let next_wake = render_deadline.into_iter().chain(timer_deadline).min();
        if let Some(next_wake) = next_wake {
            let predicted_frame =
                std::time::Duration::from_secs_f32(ui.input(|input| input.predicted_dt));
            ui.ctx()
                .request_repaint_after(repaint_delay_until(next_wake, now, predicted_frame));
        }
        // Publish what the decoder can ride. The cadence tag only holds while
        // the frame scheduler itself has a deadline pending: with the pipeline
        // full, `next_repaint_deadline` yields nothing and the next admission
        // depends on a frame arriving, so the decoder must wake for it.
        let continuous_interval = render_deadline.and(self.frame_scheduler.continuous_interval());
        self.wake_schedule
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scheduled = next_wake.map(|at| ScheduledWake {
            at,
            continuous_interval,
        });
    }

    fn record_render_perf(&mut self, host_time: std::time::Duration) {
        self.perf_frames += 1;
        self.perf_host_time += host_time;
        let elapsed = self.perf_started_at.elapsed();
        if elapsed >= std::time::Duration::from_secs(2) {
            let fps = self.perf_frames as f64 / elapsed.as_secs_f64();
            let avg_host_ms =
                self.perf_host_time.as_secs_f64() * 1000.0 / self.perf_frames.max(1) as f64;
            let guest_fps = self.perf_guest_frames as f64 / elapsed.as_secs_f64();
            let avg_roundtrip_ms = self.perf_guest_roundtrip.as_secs_f64() * 1000.0
                / self.perf_guest_frames.max(1) as f64;
            let suppressed_wakes = std::mem::take(
                &mut self
                    .wake_schedule
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .suppressed,
            );
            // Debug, not info. The Logs plugin tails this same channel log and
            // re-renders whenever the tail changes, so an info sample every
            // window becomes a permanent row of this pane's own telemetry.
            log::debug!(
                "plugin::{}: CPython-WASM perf paint_fps={fps:.1} guest_fps={guest_fps:.1} avg_host_ms={avg_host_ms:.2} avg_roundtrip_ms={avg_roundtrip_ms:.2} json_ms={:.2} tree_ms={:.2} ui_ms={:.2} canvas_ms={:.2} stdout_kib={:.1} suppressed_wakes={suppressed_wakes}",
                self.plugin_id,
                self.perf_json_decode.as_secs_f64() * 1000.0,
                self.perf_tree_decode.as_secs_f64() * 1000.0,
                self.perf_ui_render.as_secs_f64() * 1000.0,
                self.perf_canvas_render.as_secs_f64() * 1000.0,
                self.perf_stdout_bytes as f64 / 1024.0,
            );
            self.perf_started_at = std::time::Instant::now();
            self.perf_frames = 0;
            self.perf_host_time = std::time::Duration::ZERO;
            self.perf_guest_frames = 0;
            self.perf_guest_roundtrip = std::time::Duration::ZERO;
            self.perf_json_decode = std::time::Duration::ZERO;
            self.perf_tree_decode = std::time::Duration::ZERO;
            self.perf_stdout_bytes = 0;
            self.perf_ui_render = std::time::Duration::ZERO;
            self.perf_canvas_render = std::time::Duration::ZERO;
        }
    }

    fn reset_perf_window(&mut self) {
        self.perf_started_at = std::time::Instant::now();
        self.perf_frames = 0;
        self.perf_host_time = std::time::Duration::ZERO;
        self.perf_guest_frames = 0;
        self.perf_guest_roundtrip = std::time::Duration::ZERO;
        self.perf_json_decode = std::time::Duration::ZERO;
        self.perf_tree_decode = std::time::Duration::ZERO;
        self.perf_stdout_bytes = 0;
        self.perf_ui_render = std::time::Duration::ZERO;
        self.perf_canvas_render = std::time::Duration::ZERO;
    }

    /// Logic-pass servicing of everything external that feeds this pane: MCP
    /// server lines, HTTP replies, file-pick outcomes, and decoded guest
    /// messages (which carry the plugin's own `mcp_send` / `mcp_connect`
    /// requests). `ui` drains too, but eframe never calls `App::ui` while the
    /// window is hidden (minimized or fully occluded) — every external drain
    /// must complete on logic-only passes alone (see the CLAUDE.md trap;
    /// regression guard: `mcp_reply_reaches_guest_while_window_hidden`).
    /// Before this ran from `logic`, an idle or occluded pane drained MCP data
    /// only when something else forced a paint: a real `npx` filesystem
    /// server's handshake sat undelivered for 88 s and was then killed by the
    /// bridge's own 90 s deadline, while polling `plexi pane state` — which
    /// forces paints — made the identical setup succeed in 3 s.
    pub fn service_external_io(&mut self, ctx: &egui::Context) {
        self.bind_repaint(ctx);
        // Logic services this even for an occluded window, an inactive
        // context, or a pane whose guest can no longer drain.
        self.launch_admissions.summarize_due(Instant::now());
        if self.error.is_some() {
            // A fatal pane never drains again (`ui` early-returns the same
            // way); draining here would spam the decoder-disconnected error
            // every pass.
            self.schedule_admission_summary();
            return;
        }
        self.drain_runtime_in_pass(ctx);
    }

    fn schedule_admission_summary(&self) {
        let Some(deadline) = self.launch_admissions.next_summary_deadline() else {
            return;
        };
        let repaint = self.repaint.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ctx, viewport)) = repaint.as_ref() {
            let predicted_frame =
                Duration::from_secs_f32(ctx.input_for(*viewport, |input| input.predicted_dt));
            ctx.request_repaint_after_for(
                repaint_delay_until(deadline, Instant::now(), predicted_frame),
                *viewport,
            );
        }
    }

    /// Write every pending launch-set admission count now. The quit path
    /// calls this before `exit_host`, whose `_exit` skips `Drop`.
    pub fn flush_admission_summaries(&self) {
        self.launch_admissions.flush(std::time::Instant::now());
    }

    fn bind_repaint(&self, ctx: &egui::Context) {
        let mut repaint = self.repaint.lock().unwrap_or_else(|e| e.into_inner());
        if repaint.is_none() {
            *repaint = Some((ctx.clone(), ctx.viewport_id()));
        }
    }

    /// Edge-latched diagnostics for the MCP inbound watermark: engage and
    /// release are each logged once, never per frame. Scheduling is not this
    /// function's job — the parked line carries a token resolved by guest
    /// consumption or close, while new server data fires the connection's
    /// `McpWake`. No timer exists on this path: with no MCP line pending,
    /// nothing is armed and an idle host stays idle regardless of stdin level.
    fn note_mcp_backpressure(&mut self, backlogged: bool) {
        if backlogged {
            if !self.mcp_backpressured {
                self.mcp_backpressured = true;
                log::warn!(
                    "plugin::{}: MCP inbound backpressure engaged — guest stdin has {} bytes unread; further server output waits in the bounded queue and the server's own pipe",
                    self.plugin_id,
                    self.runtime.stdin.buffered_bytes()
                );
            }
        } else if self.mcp_backpressured {
            self.mcp_backpressured = false;
            log::info!(
                "plugin::{}: MCP inbound backpressure released",
                self.plugin_id
            );
        }
    }

    fn drain_runtime(&mut self) {
        self.drain_runtime_with_budget(DECODE_DRAIN_BUDGET);
    }

    fn drain_runtime_in_pass(&mut self, ctx: &egui::Context) {
        // The repaint hook is only a wake route. An off-screen tick does not
        // advance the last egui pass and needs its own budget.
        let viewport = ctx.viewport_id();
        let pass = ctx.cumulative_pass_nr();
        let budget = self
            .decoder_drain
            .as_ref()
            .filter(|previous| {
                previous.ctx == *ctx && previous.viewport == viewport && previous.number == pass
            })
            .map_or(DECODE_DRAIN_BUDGET, |previous| previous.remaining);
        let remaining = self.drain_runtime_with_budget(budget);
        self.decoder_drain = Some(DecoderDrainPass {
            ctx: ctx.clone(),
            viewport,
            number: pass,
            remaining,
        });
    }

    fn drain_runtime_with_budget(&mut self, mut budget: usize) -> usize {
        self.drain_state_save_results();
        self.poll_consent();
        self.poll_cli_operations();
        while let Ok(completion) = self.ai_rx.try_recv() {
            self.deliver_ai_completion(completion);
        }
        while let Ok((request_id, response)) = self.http_rx.try_recv() {
            self.send_to_runtime(&json!({
                "type": "http_response", "request_id": request_id,
                "status": response.status, "body": response.body, "error": response.error,
                "truncated": response.truncated, "headers": response.response_headers,
            }));
        }
        let mcp_backlogged = pump_mcp_inbound(
            &self.plugin_id,
            &self.mcp_rx,
            &self.runtime.stdin,
            &mut self.mcp_connections,
            &mut self.mcp_held,
            &self.mcp_stdin_wake,
            &mut self.mcp_stdin_closed_logged,
        );
        self.note_mcp_backpressure(mcp_backlogged);
        while let Ok((request_id, outcome)) = self.picker_rx.try_recv() {
            match outcome {
                crate::host::services::FilePickOutcome::Picked(paths) => {
                    let granted = self.register_picked_grants(&paths);
                    if granted.is_empty() {
                        log::error!(
                            "plugin::{}: file pick {request_id}: no picked path could be granted; cancelling",
                            self.plugin_id, request_id = guest_text::shown(&request_id)
                        );
                        self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePickCancelled {
                            request_id,
                        });
                    } else {
                        let paths = granted
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect();
                        self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePicked {
                            request_id,
                            paths,
                        });
                    }
                }
                crate::host::services::FilePickOutcome::Cancelled => {
                    log::info!(
                        "plugin::{}: file pick {request_id} cancelled",
                        self.plugin_id,
                        request_id = guest_text::shown(&request_id)
                    );
                    self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePickCancelled {
                        request_id,
                    });
                }
            }
        }
        if let Some(held) = self.held_intake.take() {
            self.intake_room_freed
                .store(false, std::sync::atomic::Ordering::Release);
            self.handle_message(held);
        }
        let mut stdout_closed = false;
        while self.held_intake.is_none() && budget > 0 {
            budget -= 1;
            match self.decoder.try_recv() {
                Ok(DecodedOutput::Tree {
                    frame_id,
                    tree,
                    json_time,
                    tree_time,
                    bytes,
                }) => {
                    self.perf_json_decode += json_time;
                    self.perf_tree_decode += tree_time;
                    self.perf_stdout_bytes += bytes;
                    self.handle_decoded_tree(frame_id, tree);
                }
                Ok(DecodedOutput::Message {
                    value,
                    json_time,
                    bytes,
                }) => {
                    self.perf_json_decode += json_time;
                    self.perf_stdout_bytes += bytes;
                    self.handle_message(value);
                }
                Ok(DecodedOutput::ViewRefused(reason)) => {
                    if self.drop_after_fatal("UI update") {
                        continue;
                    }
                    self.failures.reloading = false;
                    self.failures
                        .record(&self.plugin_id, &reason, "The host refused a UI update.");
                }
                Ok(DecodedOutput::MalformedOutput(detail)) => {
                    if self.drop_after_fatal("UI update") {
                        continue;
                    }
                    self.failures.reloading = false;
                    self.failures.record(
                        &self.plugin_id,
                        "The plugin sent an unreadable update.",
                        &detail,
                    );
                }
                Ok(DecodedOutput::RenderRefusal(message)) => {
                    if self.drop_after_fatal("render_refusal") {
                        continue;
                    }
                    self.failures.reloading = false;
                    self.failures.record_with_message(
                        &self.plugin_id,
                        &message,
                        "The Python SDK refused a UI update.",
                        Some(&message),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    stdout_closed = true;
                    break;
                }
            }
        }
        if budget == 0 && self.held_intake.is_none() {
            // Even a disconnected sender may still have queued output, or
            // EOF to deliver to the pane, on the next pass.
            wake_decoder_consumer(&self.repaint);
        }
        let stderr = self.runtime.drain_stderr();
        let mut records = self.stderr_classifier.push(&stderr);
        if self.runtime.is_finished() {
            // Nothing more will terminate a half-line, so report it now
            // rather than losing the last line of a crash.
            records.extend(self.stderr_classifier.flush());
        }
        for record in records {
            self.log_guest_stderr(&record);
        }
        // The classifier above is for the host log; fatal-state detection
        // still runs off the raw stderr blob so a traceback that dies at
        // import surfaces through `self.error` (stint 0638).
        self.record_runtime_stderr(&stderr);
        if !self.pending_traceback_stderr.is_empty() {
            // The runtime may have exited after the last stderr push; that
            // finalizes a trailing partial line.
            self.refresh_guest_error();
        }
        if stdout_closed && self.error.is_none() && !self.exit_reported && !self.wants_close {
            self.exit_reported = true;
            self.failures.reloading = false;
            let reason = if self.tree.is_some() && !self.awaiting_reload_frame {
                "Plugin exited"
            } else {
                "Plugin exited before rendering a frame"
            };
            self.failures.record(
                &self.plugin_id,
                reason,
                "The Python runtime closed its output.",
            );
        }
        // Paint and background drains can admit requests after the logic
        // pass. Arm the deadline where the requests were consumed.
        self.schedule_admission_summary();
        budget
    }

    /// One host record per guest stderr line, each carrying the `plugin::<id>`
    /// prefix so the whole traceback is greppable by plugin (stint 0643).
    fn log_guest_stderr(&self, record: &GuestStderrRecord) {
        let line = guest_text::guest_line(
            &self.plugin_id,
            "stderr line",
            &record.line,
            guest_text::MAX_LINE_CHARS,
        );
        match record.kind {
            GuestStderrKind::BenignWasiStartup => log::debug!(
                "plugin::{} CPython WASM stderr (benign WASI startup noise): {}",
                self.plugin_id,
                line
            ),
            GuestStderrKind::TracebackException => log::error!(
                "plugin::{} CPython WASM stderr exception: {}",
                self.plugin_id,
                line
            ),
            GuestStderrKind::TracebackExceptionDetail => log::error!(
                "plugin::{} CPython WASM stderr exception (cont): {}",
                self.plugin_id,
                line
            ),
            GuestStderrKind::Payload
            | GuestStderrKind::TracebackHeader
            | GuestStderrKind::TracebackFrame
            | GuestStderrKind::TracebackChainSeparator => {
                log::error!("plugin::{} CPython WASM stderr: {}", self.plugin_id, line)
            }
        }
    }

    /// Poll runtime output from the host logic pass as well as from `ui()`.
    /// eframe suppresses `ui()` for an occluded host, but pane-state IPC must
    /// still observe a guest's fatal traceback before serving its response.
    pub(crate) fn poll_runtime_state(&mut self) {
        self.drain_runtime();
    }

    fn stop_frame_scheduler(&mut self) {
        self.frame_scheduler.stop();
        self.pending_trees.clear();
    }

    fn set_error(&mut self, error: String, detail: &str) {
        self.failures.record(&self.plugin_id, &error, detail);
        self.stop_with_error(error);
    }

    fn stop_with_error(&mut self, error: String) {
        self.error = Some(error);
        self.failures.reloading = false;
        self.stop_frame_scheduler();
        self.request_repaint();
    }

    fn handle_decoded_tree(&mut self, frame_id: Option<u64>, tree: Arc<PythonUiTree>) {
        if self.drop_after_fatal("tree") {
            return;
        }
        if let Some(frame_id) = frame_id.filter(|&id| self.frame_scheduler.is_pending(id)) {
            self.pending_trees.insert(frame_id, tree);
            return;
        }

        // Report the first drop after a quiet minute so a sustained burst
        // cannot fill the host log.
        let now = std::time::Instant::now();
        let after_quiet_minute = self
            .last_unexpected_tree_at
            .replace(now)
            .is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(60));
        if after_quiet_minute {
            log::info!(
                "plugin::{}: dropping CPython WASM tree for inactive frame {frame_id:?}",
                self.plugin_id
            );
        }
    }

    fn drop_after_fatal(&mut self, message_type: &str) -> bool {
        let Some(dropped) = self.dropped_after_fatal.as_mut() else {
            return false;
        };
        if *dropped == 0 {
            log::info!(
                "plugin::{}: dropping guest messages sent after its fatal_error (first: {})",
                self.plugin_id,
                guest_text::shown(message_type)
            );
        }
        *dropped = dropped.saturating_add(1);
        true
    }

    /// Handle one non-tree bridge message. Tree framing (`component_tree` /
    /// `tree_delta`) is resolved on the decoder thread and never reaches here.
    fn handle_message(&mut self, message: Value) {
        let message_type = bridge_message_type(&message);
        log::debug!(
            "plugin::{}: CPython WASM message type={}",
            self.plugin_id,
            guest_text::shown(message_type.unwrap_or("<missing>"))
        );
        if self.drop_after_fatal(message_type.unwrap_or("<missing>")) {
            return;
        }
        // Permission polls arrive every second from the Permissions plugin.
        // Handle them before the generic match so a miss cannot fall through
        // to the unhandled warning and leave the list blank.
        if let Some(kind) = permission_bridge_kind(message_type) {
            self.handle_permission_bridge(kind, &message);
            return;
        }
        match message_type {
            Some("ready") => {
                self.ready = true;
                self.frame_scheduler
                    .request_render_at(std::time::Instant::now());
                self.reset_perf_window();
                log::info!("plugin::{}: CPython WASM bridge ready", self.plugin_id);
            }
            Some("set_title") => {
                self.title = message.get("title").and_then(Value::as_str).map(|title| {
                    guest_text::guest_line(
                        &self.plugin_id,
                        "title",
                        title,
                        guest_text::MAX_TITLE_CHARS,
                    )
                })
            }
            // Refused and answered; `cancel_timer` needs no capability.
            Some("set_timer") if !self.timer_admitted(&message) => {}
            Some("set_timer") => {
                if let (Some(id), Some(after_ms)) = (
                    message.get("timer_id").and_then(Value::as_str),
                    message.get("after_ms").and_then(Value::as_u64),
                ) {
                    let interval = std::time::Duration::from_millis(after_ms.max(1));
                    self.timers.insert(
                        id.to_string(),
                        PythonTimer {
                            deadline: std::time::Instant::now() + interval,
                            repeat_every: message
                                .get("repeat")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                                .then_some(interval),
                        },
                    );
                }
            }
            Some("cancel_timer") => {
                if let Some(id) = message.get("timer_id").and_then(Value::as_str) {
                    self.timers.remove(id);
                }
            }
            Some("schedule_render") => {
                let delay = std::time::Duration::from_millis(
                    message
                        .get("after_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(16),
                );
                self.frame_scheduler
                    .request_render_after(std::time::Instant::now(), delay);
            }
            Some("set_scheduler_mode") => {
                self.frame_scheduler.set_mode(
                    message.get("mode").and_then(Value::as_str),
                    message.get("fps").and_then(Value::as_u64),
                    std::time::Instant::now(),
                );
            }
            Some("frame_done") => {
                self.perf_guest_frames += 1;
                let previous_tree_seq = self.tree_seq;
                let completed_frame = message.get("frame_id").and_then(Value::as_u64);
                let completed = completed_frame.and_then(|frame_id| {
                    commit_python_frame(
                        &mut self.frame_scheduler,
                        &mut self.pending_trees,
                        &mut self.tree,
                        &mut self.tree_seq,
                        frame_id,
                    )
                });
                if let Some(sent_at) = completed {
                    self.perf_guest_roundtrip += sent_at.elapsed();
                    if self.tree_seq != previous_tree_seq {
                        if self.awaiting_reload_frame {
                            self.awaiting_reload_frame = false;
                            self.list_selections = ListSelections::default();
                            self.failures.finish_reload();
                        } else if let Some(tree) = &self.tree {
                            self.list_selections.retain(&tree.tree);
                        }
                    }
                } else {
                    log::warn!(
                        "plugin::{}: CPython WASM completed unknown frame {:?}",
                        self.plugin_id,
                        completed_frame
                    );
                }
            }
            Some("list_action_tree") => self.complete_list_action(&message),
            Some("close_self") => self.wants_close = true,
            Some("save_plugin_state") => self.save_state(&message),
            Some("file_read") => self.handle_file_read(&message),
            Some("file_write") => self.handle_file_write(&message),
            Some("open_file_picker") => self.handle_open_file_picker(&message),
            Some("read_host_log") => self.handle_read_host_log(&message),
            Some("read_agent_tree") => self.handle_read_agent_tree(&message),
            Some("focus_agent_pane") if !follow_work_enabled() => log::info!(
                "plugin::{}: focus_agent_pane refused: the follow_work experiment is off",
                self.plugin_id
            ),
            Some("http_request") => self.handle_http_request(&message),
            Some("ai_query") => self.handle_ai_query(&message),
            Some("mcp_connect") => self.handle_mcp_connect(&message),
            Some("mcp_send") => self.handle_mcp_send(&message),
            Some("mcp_disconnect") => self.handle_mcp_disconnect(&message),
            Some("cli_operation") => self.handle_cli_operation(&message),
            Some("cli_operation_cancel") => self.handle_cli_operation_cancel(&message),
            Some("capability_request") => self.handle_capability_request(&message),
            Some("log") => {
                let level = guest_log_level(message.get("level").and_then(Value::as_str));
                let text = message
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let text = guest_text::guest_line(
                    &self.plugin_id,
                    "log message",
                    text,
                    guest_text::MAX_LINE_CHARS,
                );
                log::log!(level, "plugin::{}: {}", self.plugin_id, text);
            }
            Some("status_summary") => {}
            Some("fatal_error") => {
                match fatal_error::GuestError::decode(&self.plugin_id, &message) {
                    Ok(fatal) => {
                        let headline = fatal.headline();
                        self.failures.record_with_message(
                            &self.plugin_id,
                            &headline,
                            fatal.traceback(),
                            Some(fatal.pane_message()),
                        );
                        self.stop_with_error(headline);
                    }
                    Err(error) => self.set_error(error, "The Python SDK reported a fatal error."),
                }
                self.dropped_after_fatal = Some(0);
            }
            Some("plugin_error") => {
                if self.failures.latest.is_none() {
                    log::info!(
                        "plugin::{}: keeps running after its own error",
                        self.plugin_id
                    );
                }
                self.failures.reloading = false;
                match fatal_error::GuestError::decode(&self.plugin_id, &message) {
                    Ok(error) => self.failures.record_raised(
                        &self.plugin_id,
                        &error.headline(),
                        error.traceback(),
                        error.pane_message(),
                    ),
                    Err(error) => self.failures.record(
                        &self.plugin_id,
                        &error,
                        "The Python SDK reported an error.",
                    ),
                }
                self.request_repaint();
            }
            _ => match plugin_command_from_python_message(&self.plugin_id, &message) {
                Ok(Some(mut command)) => {
                    // An open is admitted before anything can refuse it: it
                    // holds room for its answer, or waits, with everything
                    // the guest sent after it, until the guest's stdin has
                    // that room (stint 1681).
                    if let crate::app::view_trait::ViewCommand::OpenDirectedPipe {
                        request_id,
                        pipe_id,
                        admission,
                        ..
                    } = &mut command
                    {
                        match self.admit_open(request_id, pipe_id) {
                            Ok(admitted) => *admission = Some(admitted),
                            Err(
                                why @ (control_room::NoRoom::Full | control_room::NoRoom::PoolFull),
                            ) => {
                                // `admit_open` armed the intake wake under
                                // the lock that found no room.
                                log::info!(
                                    "plugin::{}: open request '{}' waits: no room in the guest's stdin for its answer ({why:?})",
                                    self.plugin_id,
                                    guest_text::shown(request_id)
                                );
                                self.held_intake = Some(message);
                                #[cfg(test)]
                                if let Some(hook) = &self.on_intake_held_for_test {
                                    hook();
                                }
                                return;
                            }
                            Err(control_room::NoRoom::Closed) => {
                                log::info!(
                                    "plugin::{}: open request '{}' dropped: the guest has finished",
                                    self.plugin_id,
                                    guest_text::shown(request_id)
                                );
                                return;
                            }
                            Err(control_room::NoRoom::Oversize) => {
                                log::warn!(
                                    "plugin::{}: rejected CPython WASM message: open request '{}' names ids too long for any answer to fit",
                                    self.plugin_id,
                                    guest_text::shown(request_id)
                                );
                                return;
                            }
                        }
                    }
                    if let Some(capability) =
                        required_capability_for_python_plugin_command(&command)
                    {
                        self.consent_command(capability, &message, command);
                        return;
                    }
                    self.pending_commands.push((command, CommandProof::None));
                }
                Ok(None) => self.warn_unhandled_cpython_message(&message),
                Err(error) => log::warn!(
                    "plugin::{}: rejected CPython WASM message: {}",
                    self.plugin_id,
                    guest_text::guest_line(
                        &self.plugin_id,
                        "rejected message",
                        &error.to_string(),
                        guest_text::MAX_LINE_CHARS,
                    )
                ),
            },
        }
    }

    /// The principal is this pane's plugin and the host-stamped pane owner
    /// (`set_pipe_owner`), the same identity `cli_identity` uses. A consent
    /// capability (`consent.rs`) is admitted by `consent_gate` at each use and
    /// never here; an implicit one is decided live; the rest come from the
    /// launch snapshot.
    fn has_capability(&self, capability: &str) -> bool {
        if consent::is_consent_capability(capability) {
            return false;
        }
        if consent::is_implicit_capability(capability) {
            return self.implicit_decide(capability).is_ok();
        }
        launch_set_admits(
            &self.principal(),
            &self.config.capabilities,
            capability,
            &self.launch_admissions,
            std::time::Instant::now(),
        )
    }

    /// Decide one use of a capability that is implicit when declared, traced
    /// like a launch-set check: a plugin may re-arm a timer at any rate.
    fn implicit_decide(&self, capability: &str) -> Result<(), consent::Refusal> {
        let decided = consent::implicit(
            self.consent.monitor.as_ref(),
            &self.consent_request(capability, &Value::Null, ""),
        );
        trace_admission(
            &self.principal(),
            capability,
            decided.is_ok(),
            "python_implicit",
            &self.launch_admissions,
            std::time::Instant::now(),
        );
        decided
    }

    /// Whether this `set_timer` may arm. A refusal is answered.
    fn timer_admitted(&mut self, message: &Value) -> bool {
        let capability = crate::app::permissions::Capability::Timer.as_str();
        match self.implicit_decide(capability) {
            Ok(()) => true,
            Err(refusal) => {
                self.refuse_consent(capability, message, None, &refusal);
                false
            }
        }
    }

    fn principal(&self) -> crate::broker::principal::Principal {
        crate::broker::principal::Principal::plugin_in_pane(
            self.plugin_id.as_str(),
            self.pane_owner.map_or(0, |(pane, _)| pane),
        )
    }

    /// Gate one guest request for a consent capability through the broker.
    /// `Some` runs the effect now. `None` means the request waits on an ask
    /// (polled by `poll_consent`) or was refused and already answered.
    /// `command` is the parsed command it waits with.
    fn consent_gate(
        &mut self,
        capability: &str,
        message: &Value,
        command: &mut Option<crate::app::view_trait::ViewCommand>,
    ) -> Option<consent::Admitted> {
        let call_id = format!("pycap_{}", uuid::Uuid::new_v4().simple());
        let pending_id = if self.consent.behind(message, self.consent.waiting.len()) {
            if self.consent.asks() >= consent::MAX_PARKED {
                // An earlier request of this kind still waits for its answer.
                let refusal =
                    consent::refuse_backlog(&self.consent_request(capability, message, &call_id));
                log::info!("plugin::{}: {capability} refused in turn: {refusal:?}", self.plugin_id);
                self.consent.refuse_in_turn(capability, message);
                return None;
            }
            None
        } else {
            match self.consent_decide(capability, message, &call_id) {
                consent::Gate::Admitted(admitted) => return Some(admitted),
                consent::Gate::Waiting(pending_id) => Some(pending_id),
                consent::Gate::Refused(refusal) => {
                    self.refuse_consent(capability, message, command.take(), &refusal);
                    return None;
                }
            }
        };
        log::info!(
            "plugin::{}: {capability} waits for consent pending={}",
            self.plugin_id,
            pending_id.as_deref().unwrap_or("behind an earlier request")
        );
        self.consent.waiting.push(consent::Waiting {
            pending_id,
            prompt_seq: crate::broker::consent::next_consent_request_id(),
            capability: capability.to_string(),
            message: message.clone(),
            command: command.take(),
            call_id,
            refused: 0,
        });
        self.request_repaint();
        None
    }

    fn consent_decide(&self, capability: &str, message: &Value, call_id: &str) -> consent::Gate {
        consent::gate(
            self.consent.monitor.as_ref(),
            &self.consent_request(capability, message, call_id),
        )
    }

    fn consent_request<'a>(
        &'a self,
        capability: &'a str,
        message: &'a Value,
        call_id: &'a str,
    ) -> consent::Request<'a> {
        consent::Request {
            plugin_id: &self.plugin_id,
            package: self.origin.package(),
            owner: self.pane_owner,
            workspace_root: &self.config.workspace_root,
            declared: &self.config.declared_capabilities,
            allowed_hosts: &self.config.allowed_hosts,
            capability,
            message,
            call_id,
            waiting: self.consent.asks(),
        }
    }

    /// Store what "Always allow" stores for each consent capability this pane
    /// declares, so a test about something else starts with them allowed.
    #[cfg(test)]
    pub(crate) fn remember_declared_for_test(&self) {
        let monitor = self.consent.monitor.as_deref().expect("monitor");
        for capability in &self.config.declared_capabilities {
            if let Some(resource) = consent_grant_resource(capability, &self.config.allowed_hosts) {
                monitor
                    .remember_plugin_capability(
                        &self.plugin_id,
                        self.origin.package(),
                        &self.config.workspace_root,
                        capability,
                        resource,
                    )
                    .expect("remember");
            }
        }
    }

    /// The broker's decision on this pane's exact request, claiming nothing.
    #[cfg(test)]
    pub(crate) fn admit_for_test(
        &self,
        capability: &str,
        message: &Value,
    ) -> crate::broker::gate::Admission {
        let (pane_id, context_id) = self.pane_owner.expect("pane owner");
        consent::admit_request(
            self.consent.monitor.as_deref().expect("monitor"),
            &self.consent_request(capability, message, "pycap_matrix"),
            pane_id,
            context_id,
        )
    }

    /// Answer a refused consent request in the shape its message expects.
    fn refuse_consent(
        &mut self,
        capability: &str,
        message: &Value,
        command: Option<crate::app::view_trait::ViewCommand>,
        refusal: &consent::Refusal,
    ) {
        let text = consent::refusal_text(&self.plugin_id, capability, refusal);
        log::info!("plugin::{}: {capability} refused: {text}", self.plugin_id);
        // An open is a request; the guest is answered in the room it holds.
        if let Some(crate::app::view_trait::ViewCommand::OpenDirectedPipe {
            request_id,
            pipe_id,
            admission: Some(admission),
            ..
        }) = command
        {
            if let crate::host::pane::ControlSlot::Stdin(answer) = admission.answer {
                if let Err(error) = self.deliver_control(
                    answer,
                    plexi_protocol::PlexiEvent::DirectedPipeOpenRefused {
                        request_id,
                        pipe_id,
                        reason: plexi_protocol::PipeOpenRefusal::Denied,
                    },
                ) {
                    log::warn!(
                        "plugin::{}: refusal of a denied open undelivered: {error}",
                        self.plugin_id
                    );
                }
            }
            return;
        }
        let reply = match message.get("type").and_then(Value::as_str) {
            Some("http_request") => json!({
                "type": "http_response",
                "request_id": message.get("request_id").cloned().unwrap_or(Value::Null),
                "error": text,
                "refused": capability,
            }),
            Some("file_read") => json!({"type": "file_read_result", "error": text}),
            Some("file_write") => json!({"type": "file_write_result", "error": text}),
            Some("mcp_connect") => json!({
                "type": "mcp_connected",
                "request_id": message.get("request_id").cloned().unwrap_or(Value::Null),
                "server_id": message.get("server_id").cloned().unwrap_or(Value::Null),
                "error": text,
            }),
            Some("read_agent_tree") => {
                self.consent.agent_tree = None;
                json!({"type": "agent_tree_result", "error": text, "refused": capability})
            }
            Some("read_host_log") => json!({
                "type": "host_log_result",
                "error": text,
                "refused": capability,
                "path": crate::platform::logging::log_path().display().to_string(),
            }),
            Some("open_file_picker") => {
                self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePickCancelled {
                    request_id: message
                        .get("request_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
                return;
            }
            Some("ai_query") => {
                self.answer_ai_refusal(message, super::plugin_ai_query::Refusal::Consent, text);
                return;
            }
            _ => json!({"type": "capability_decision", "capability": capability, "granted": false}),
        };
        self.send_to_runtime(&reply);
    }

    /// Gate one guest request and run its effect if it is admitted now.
    fn consent_then_run(
        &mut self,
        capability: crate::app::permissions::Capability,
        message: &Value,
    ) {
        if let Some(admitted) = self.consent_gate(capability.as_str(), message, &mut None) {
            self.run_consented(capability.as_str(), message, None, admitted);
        }
    }

    /// Gate one protected command and queue it for the dispatcher if it is
    /// admitted now. A send is admitted with its connection, so its payload is
    /// no part of what is asked.
    fn consent_command(
        &mut self,
        capability: &str,
        message: &Value,
        command: crate::app::view_trait::ViewCommand,
    ) {
        use crate::app::view_trait::ViewCommand;
        let send;
        let message = match &command {
            ViewCommand::DeliverPipeMessage { generation, .. } => {
                if !self.pipe_permits.holds(*generation) {
                    log::warn!(
                        "plugin::{}: send on connection {generation} dropped: this guest does not hold it",
                        self.plugin_id
                    );
                    return;
                }
                send = json!({"type": "pipe_send", "generation": generation});
                if self.pipe_permits.is_admitted(*generation)
                    && !self.consent.behind(&send, self.consent.waiting.len())
                {
                    let proof = CommandProof::Pipe(*generation);
                    self.pending_commands.push((command, proof));
                    return;
                }
                &send
            }
            _ => message,
        };
        let mut command = Some(command);
        if let Some(admitted) = self.consent_gate(capability, message, &mut command) {
            self.run_consented(capability, message, command, admitted);
        }
    }

    /// Run an admitted consent request's effect. A grant withdrawn since the
    /// admission refuses it.
    fn run_consented(
        &mut self,
        capability: &str,
        message: &Value,
        command: Option<crate::app::view_trait::ViewCommand>,
        admitted: consent::Admitted,
    ) {
        let ran = match message.get("type").and_then(Value::as_str) {
            Some("http_request") => self.run_http_request(message, &admitted),
            Some("ai_query") => self.run_ai_query(message, &admitted),
            Some("file_read") => self.run_file_read(message, &admitted),
            Some("file_write") => self.run_file_write(message, &admitted),
            Some("open_file_picker") => self.run_open_file_picker(message, &admitted),
            Some("read_host_log") => self.run_read_host_log(message, &admitted).map(|()| {
                self.consent.log_follow = Some(consent::LogFollow::start(
                    &self.consent_request(capability, message, ""),
                    admitted,
                ));
            }),
            Some("mcp_connect") => self.run_mcp_connect(message, admitted),
            Some("read_agent_tree") => admitted.commit().map(drop).map(|()| {
                let watch = message.get("watch").and_then(Value::as_bool).unwrap_or(false);
                log::info!("plugin::{}: agent tree follow started watch={watch}", self.plugin_id);
                // The host offers the caller's own context's tree next pass.
                self.consent.agent_tree = Some(consent::AgentTreeFollow::start(admitted, watch));
            }),
            Some("capability_request") => admitted.commit().map(|_live| {
                self.send_to_runtime(
                    &json!({"type": "capability_decision", "capability": capability, "granted": true}),
                );
            }),
            _ => {
                self.queue_admitted_command(command, admitted);
                Ok(())
            }
        };
        if let Err(refusal) = ran {
            self.refuse_consent(capability, message, None, &refusal);
        }
    }

    /// Queue an admitted pane command for the dispatcher, which takes it only
    /// while its grant stands ([`Self::take_pending_commands`]).
    fn queue_admitted_command(
        &mut self,
        command: Option<crate::app::view_trait::ViewCommand>,
        admitted: consent::Admitted,
    ) {
        use crate::app::view_trait::ViewCommand;
        let Some(mut command) = command else {
            log::error!(
                "plugin::{}: an admitted command waited with no command",
                self.plugin_id
            );
            return;
        };
        sanitize_guest_notification(&self.plugin_id, &mut command);
        log::info!(
            "plugin::{}: queued admitted command {}",
            self.plugin_id,
            command.verb()
        );
        let proof = match &command {
            ViewCommand::DeliverPipeMessage { generation, .. } => {
                self.pipe_permits.admit(*generation, admitted);
                CommandProof::Pipe(*generation)
            }
            _ => CommandProof::Use(admitted),
        };
        self.pending_commands.push((command, proof));
    }

    /// Settle waiting asks the broker has decided. A denial refuses that
    /// request and never re-admits it; an allow only wakes the request, which
    /// is admitted again so the grant store decides. An ask that is required
    /// again keeps waiting under its new pending id.
    fn poll_consent(&mut self) {
        let Some(monitor) = self.consent.monitor.clone() else {
            return;
        };
        let mut index = 0;
        while index < self.consent.waiting.len() {
            let pending_id = self.consent.waiting[index].pending_id.clone();
            let waits = match &pending_id {
                // Filed behind an earlier request: decided once it is first.
                None => self
                    .consent
                    .behind(&self.consent.waiting[index].message, index),
                Some(id) => {
                    let records = monitor.records_for(&self.principal());
                    records.decision(id).is_none() && records.pending_id(id).is_some()
                }
            };
            if waits {
                index += 1;
                continue;
            }
            let mut entry = self.consent.waiting.remove(index);
            if entry.refused > 0 {
                for _ in 0..entry.refused {
                    self.refuse_consent(
                        &entry.capability,
                        &entry.message,
                        None,
                        &consent::Refusal::Backlog,
                    );
                }
                continue;
            }
            // The send before it was admitted, and the connection with it.
            if let Some(crate::app::view_trait::ViewCommand::DeliverPipeMessage {
                generation, ..
            }) = &entry.command
            {
                let generation = *generation;
                if pending_id.is_none() && self.pipe_permits.is_admitted(generation) {
                    self.pending_commands
                        .extend(entry.command.take().map(|c| (c, CommandProof::Pipe(generation))));
                    continue;
                }
            }
            if self
                .consent
                .last_error
                .as_ref()
                .is_some_and(|(id, _)| Some(id) == pending_id.as_ref())
            {
                self.consent.last_error = None;
            }
            let refused = pending_id.as_ref().is_some_and(|id| {
                match monitor.records_for(&self.principal()).decision(id) {
                    Some(
                        crate::broker::gate::ApprovalChoice::Deny
                        | crate::broker::gate::ApprovalChoice::DenyAlways,
                    )
                    // Gone with no decision: fail closed.
                    | None => true,
                    Some(_) => false,
                }
            });
            // The read before it started the follow that answers it.
            if pending_id.is_none()
                && entry.message.get("type").and_then(Value::as_str) == Some("read_host_log")
                && self.poll_followed_log(&entry.message)
            {
                continue;
            }
            if refused {
                let refusal = consent::refuse_denied(&self.consent_request(
                    &entry.capability,
                    &entry.message,
                    &entry.call_id,
                ));
                self.refuse_consent(
                    &entry.capability,
                    &entry.message,
                    entry.command.take(),
                    &refusal,
                );
                continue;
            }
            match self.consent_decide(&entry.capability, &entry.message, &entry.call_id) {
                consent::Gate::Admitted(admitted) => {
                    log::info!(
                        "plugin::{}: {} admitted after consent pending={}",
                        self.plugin_id,
                        entry.capability,
                        pending_id.as_deref().unwrap_or("none")
                    );
                    self.run_consented(
                        &entry.capability,
                        &entry.message,
                        entry.command.take(),
                        admitted,
                    );
                }
                consent::Gate::Waiting(next) => {
                    self.consent.waiting.insert(
                        index,
                        consent::Waiting {
                            pending_id: Some(next),
                            prompt_seq: crate::broker::consent::next_consent_request_id(),
                            ..entry
                        },
                    );
                    index += 1;
                }
                consent::Gate::Refused(refusal) => {
                    self.refuse_consent(
                        &entry.capability,
                        &entry.message,
                        entry.command.take(),
                        &refusal,
                    );
                }
            }
        }
        if self.consent.waiting.is_empty() {
            self.consent.last_error = None;
        }
    }

    /// Drop every consent request this pane waits on and retire its broker
    /// asks, so no later decision runs a request for a guest that is gone.
    fn retire_consent_asks(&mut self) {
        let waiting = std::mem::take(&mut self.consent.waiting);
        self.consent.last_error = None;
        self.consent.log_follow = None;
        if waiting.is_empty() {
            return;
        }
        let ids: Vec<String> = waiting
            .into_iter()
            .filter_map(|entry| entry.pending_id)
            .collect();
        log::info!(
            "plugin::{}: retired {} consent ask(s) with the replaced runtime",
            self.plugin_id,
            ids.len()
        );
        if let Some(monitor) = self.consent.monitor.as_deref() {
            monitor.records_for(&self.principal()).retire_pending(&ids);
        }
    }

    /// The ask this pane's prompt shows: its prompt sequence number and the
    /// broker pending row it renders.
    pub fn pending_capability_prompt(&self) -> Option<(u64, crate::broker::gate::PendingView)> {
        self.consent
            .prompt(&self.principal())
            .map(|(waiting, view)| (waiting.prompt_seq, view))
    }

    #[cfg(test)]
    pub fn has_pending_capability_prompt(&self) -> bool {
        self.consent.prompt(&self.principal()).is_some()
    }

    /// Settle the shown ask through the broker. Only `approve_pending`
    /// changes authority, and only for this pending id. A decision that
    /// cannot be saved keeps the prompt open with the error.
    fn decide_capability_prompt(
        &mut self,
        view: &crate::broker::gate::PendingView,
        choice: crate::broker::gate::ApprovalChoice,
        evidence: crate::broker::consent::DecisionEvidence,
    ) {
        let Some(monitor) = self.consent.monitor.clone() else {
            return;
        };
        let pending_id = view.pending_request_id.clone();
        let capability = view.tool.clone();
        match monitor.decide_pending(&evidence, &pending_id, choice) {
            Ok(()) => {
                self.consent.last_error = None;
                let granted = !matches!(
                    choice,
                    crate::broker::gate::ApprovalChoice::Deny
                        | crate::broker::gate::ApprovalChoice::DenyAlways
                );
                log::info!(
                    "plugin::{}: consent decision pending={pending_id} capability={capability} choice={choice:?}",
                    self.plugin_id
                );
                crate::host::event_log::emit_scoped(
                    crate::host::event_log::HostEvent::PermissionDecision {
                        plugin_id: self.plugin_id.clone(),
                        capability,
                        granted,
                        timestamp: crate::host::event_log::now_timestamp(),
                    },
                    Some(self.config.workspace_root.as_path()),
                );
            }
            Err(error) => {
                log::warn!(
                    "plugin::{}: consent decision pending={pending_id} choice={choice:?} not saved: {error}",
                    self.plugin_id
                );
                self.consent.last_error = Some((pending_id, error));
            }
        }
        self.request_repaint();
    }

    /// Ask the host to paint this pane soon (the prompt appeared or closed).
    fn request_repaint(&self) {
        if let Some((context, viewport)) = self
            .repaint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            context.request_repaint_of(*viewport);
        }
    }

    /// Return true when the person defers this review under the bell.
    pub fn draw_capability_modal(
        &mut self,
        ctx: &egui::Context,
        colors: &crate::ui::theme::Colors,
        synthetic_frame: bool,
        picked: &mut usize,
    ) -> bool {
        use crate::broker::ask::Lifetime;
        use crate::broker::gate::ApprovalChoice;
        use crate::ui::permission::{PermissionChoice, PermissionModal, Requester, RequesterKind};

        let Some((prompt_seq, view)) = self.pending_capability_prompt() else {
            return false;
        };
        let input = self.capability_guard
            .present(prompt_seq, ctx.cumulative_pass_nr(), synthetic_frame);
        let requester = Requester {
            kind: RequesterKind::Plugin,
            name: view.actor_id.clone(),
            place: view.workspace_root.display().to_string(),
        };
        let error = self.consent.last_error.as_ref()
            .filter(|(id, _)| *id == view.pending_request_id)
            .map(|(_, error)| error.as_str());
        let response = PermissionModal::new(
            &view.pending_request_id, &requester, None, &view.ask, input,
        )
        .capability(error)
        .show(ctx, colors, picked);
        let choice = match response {
            Some(PermissionChoice::Allow(Lifetime::Once)) => ApprovalChoice::Once,
            Some(PermissionChoice::Allow(Lifetime::Pane | Lifetime::Session)) => ApprovalChoice::Session,
            Some(PermissionChoice::Allow(Lifetime::Days30 | Lifetime::Standing)) => ApprovalChoice::Always,
            Some(PermissionChoice::Deny) => ApprovalChoice::Deny,
            Some(PermissionChoice::DenyAlways) => ApprovalChoice::DenyAlways,
            Some(PermissionChoice::Later) => return true,
            None => return false,
        };
        match self.capability_guard.witness(crate::broker::consent::ConsentDecision {
            displayed: prompt_seq,
            target: &view.pending_request_id,
            choice: &format!("{choice:?}"),
            synthetic: synthetic_frame,
        }) {
            Ok(evidence) => self.decide_capability_prompt(&view, choice, evidence),
            Err(error) => log::info!(
                "plugin::{}: consent decision refused: {error}",
                self.plugin_id
            ),
        }
        ctx.request_repaint();
        false
    }

    fn workspace_path(&self, raw: &str, for_write: bool) -> Result<PathBuf, String> {
        resolve_plugin_fs_path(
            &self.config.workspace_root,
            &self.granted_fs_roots,
            raw,
            for_write,
        )
    }

    /// Service one `open_file_picker` request (stint 0508). The dialog (or
    /// scripted queue) runs on a background thread; the outcome re-enters the
    /// pane through `picker_rx` in `drain_runtime`, where grants are
    /// registered before `FilePicked` reaches the plugin.
    fn handle_open_file_picker(&mut self, message: &Value) {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if request_id.is_empty() {
            log::error!(
                "plugin::{}: open_file_picker missing request_id; cancelling",
                self.plugin_id
            );
            self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePickCancelled {
                request_id,
            });
            return;
        }
        self.consent_then_run(crate::app::permissions::Capability::FsPick, message);
    }

    fn run_open_file_picker(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        use crate::host::services::FilePickRequest;
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let filter: Vec<String> = message
            .get("filter")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let multiple = message
            .get("multiple")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mode = match message.get("mode") {
            None | Some(Value::Null) => plexi_protocol::FilePickerMode::default(),
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(mode) => mode,
                Err(error) => {
                    log::error!(
                        "plugin::{}: open_file_picker {request_id}: invalid mode {value}: {error}; cancelling",
                        self.plugin_id, request_id = guest_text::shown(&request_id), value = guest_text::shown(&value.to_string())
                    );
                    self.queue_outbound_event(plexi_protocol::PlexiEvent::FilePickCancelled {
                        request_id,
                    });
                    return Ok(());
                }
            },
        };
        let _live = admitted.commit()?;
        log::info!(
            "plugin::{}: open_file_picker {request_id} mode={mode:?} multiple={multiple} filter={}",
            self.plugin_id,
            guest_text::shown_list(&filter),
            request_id = guest_text::shown(&request_id)
        );
        let picker = Arc::clone(&self.picker);
        let tx = self.picker_tx.clone();
        std::thread::spawn(move || {
            let outcome = picker.pick(&FilePickRequest {
                filter,
                multiple,
                mode,
            });
            if tx.send((request_id, outcome)).is_err() {
                log::debug!("CPython WASM picker outcome dropped after pane closed");
            }
        });
        Ok(())
    }

    /// Register picked paths as per-pane fs grants and return the canonical
    /// paths to deliver to the plugin. Paths that cannot be resolved (deleted
    /// between pick and delivery, unreachable parent) are skipped loudly.
    fn register_picked_grants(&mut self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut granted = Vec::new();
        for path in paths {
            match canonicalize_picked_path(path) {
                Ok(resolved) => {
                    log::info!(
                        "plugin::{}: fs grant registered for picked path {}",
                        self.plugin_id,
                        resolved.display()
                    );
                    self.granted_fs_roots.push(resolved.clone());
                    granted.push(resolved);
                }
                Err(error) => {
                    log::error!(
                        "plugin::{}: picked path {} not granted: {error}",
                        self.plugin_id,
                        path.display()
                    );
                }
            }
        }
        granted
    }

    fn handle_file_read(&mut self, message: &Value) {
        self.consent_then_run(crate::app::permissions::Capability::FsRead, message);
    }

    fn run_file_read(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let result = message
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing path".to_string())
            .and_then(|path| self.workspace_path(path, false))
            .and_then(|path| {
                std::fs::read(&path)
                    .map_err(|error| format!("read {}: {error}", path.display()))
                    .and_then(|bytes| {
                        if bytes.len() > crate::host::MAX_FILE_IO_BYTES {
                            Err(format!(
                                "read {}: file is {} bytes, over the {}-byte per-call file I/O limit",
                                path.display(),
                                bytes.len(),
                                crate::host::MAX_FILE_IO_BYTES
                            ))
                        } else {
                            Ok(bytes)
                        }
                    })
            });
        // Bytes are released only while the grant stands.
        let _live = admitted.commit()?;
        // Bytes cross the JSON bridge base64-encoded so the round trip is
        // binary-exact; the SDK runtime decodes `content_b64` back to bytes.
        let response = match result {
            Ok(bytes) => {
                log::info!(
                    "plugin::{}: file_read {} -> {} bytes",
                    self.plugin_id,
                    guest_text::shown(message.get("path").and_then(Value::as_str).unwrap_or("?")),
                    bytes.len()
                );
                json!({"type": "file_read_result", "content_b64": BASE64.encode(bytes)})
            }
            Err(error) => json!({"type": "file_read_result", "error": error}),
        };
        self.send_to_runtime(&response);
        Ok(())
    }

    fn handle_file_write(&mut self, message: &Value) {
        self.consent_then_run(crate::app::permissions::Capability::FsWrite, message);
    }

    fn run_file_write(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        // Held across the write, so a revoke cannot complete before it.
        let _live = admitted.commit()?;
        let result: Result<(), String> = message
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing path".to_string())
            .and_then(|path| self.workspace_path(path, true))
            .and_then(|path| {
                decode_file_write_content(message).and_then(|bytes| {
                    log::info!(
                        "plugin::{}: file_write {} ({} bytes, binary={})",
                        self.plugin_id,
                        guest_text::shown(&path.display().to_string()),
                        bytes.len(),
                        message.get("content_b64").is_some()
                    );
                    std::fs::write(&path, bytes)
                        .map_err(|error| format!("write {}: {error}", path.display()))
                })
            });
        let response = match result {
            Ok(()) => json!({"type": "file_write_result"}),
            Err(error) => json!({"type": "file_write_result", "error": error}),
        };
        self.send_to_runtime(&response);
        Ok(())
    }

    /// Serve a capability-gated `read_host_log` request (stint 0444). The host
    /// owns log-path resolution: it tails its own channel log
    /// (`crate::platform::logging::log_path()`), so the sandboxed plugin never
    /// names or opens the file and the WASI mounts stay limited to the SDK and
    /// plugin dir. The resolved path is echoed back so the plugin can show it in its
    /// empty/error state. Both success and failure surface distinctly — a log
    /// the plugin cannot reach must never render as a silent blank pane.
    fn handle_read_host_log(&mut self, message: &Value) {
        if !self.consent.behind(message, self.consent.waiting.len())
            && self.poll_followed_log(message)
        {
            return;
        }
        self.consent_then_run(crate::app::permissions::Capability::LogsRead, message);
    }

    /// Serve a capability-gated `read_agent_tree` request (stint 2200). The
    /// guest names no context: once admitted, the host offers this pane the
    /// tree of the context it lives in ([`Self::offer_agent_tree`]).
    fn handle_read_agent_tree(&mut self, message: &Value) {
        if !follow_work_enabled() {
            log::info!(
                "plugin::{}: read_agent_tree refused: follow_work is off",
                self.plugin_id
            );
            self.send_to_runtime(&json!({
                "type": "agent_tree_result",
                "error": crate::release::feature_unavailable_message(
                    crate::release::ReleaseFeature::FollowWork,
                ),
            }));
            return;
        }
        self.consent_then_run(crate::app::permissions::Capability::AgentsFollow, message);
    }

    pub(crate) fn agent_tree_due(&self) -> bool {
        self.consent.agent_tree.as_ref().is_some_and(|f| {
            f.checked
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(250))
        })
    }

    /// Whether this guest holds an agent tree read or watch.
    pub(crate) fn wants_agent_tree(&self) -> bool {
        self.consent.agent_tree.is_some()
    }

    /// Offer the agent tree of this pane's own context, as the host computed
    /// it. Sent only while the grant stands and only when it changed; a
    /// withdrawn grant ends the follow and tells the guest why.
    pub(crate) fn offer_agent_tree(&mut self, snapshot: &Value) {
        let Some(mut follow) = self.consent.agent_tree.take() else {
            return;
        };
        let capability = crate::app::permissions::Capability::AgentsFollow.as_str();
        let live = match follow.admitted.commit() {
            Ok(live) => live,
            Err(refusal) => {
                let text = consent::refusal_text(&self.plugin_id, capability, &refusal);
                log::info!(
                    "plugin::{}: agent tree follow ended: {text}",
                    self.plugin_id
                );
                self.send_to_runtime(
                    &json!({"type": "agent_tree_result", "error": text, "refused": capability}),
                );
                return;
            }
        };
        follow.checked = Some(std::time::Instant::now());
        let reply = agent_tree_reply(snapshot);
        if follow.last_sent.as_ref() != Some(&reply) {
            log::info!(
                "plugin::{}: agent tree sent rows={} watch={}",
                self.plugin_id,
                reply
                    .get("rows")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
                follow.watch
            );
            self.send_to_runtime(&reply);
            follow.last_sent = Some(reply);
        }
        drop(live);
        if follow.watch {
            self.consent.agent_tree = Some(follow);
        }
    }

    /// Answer a poll of the log this pane already follows, while its grant
    /// stands. False when the read must be admitted for itself.
    fn poll_followed_log(&mut self, message: &Value) -> bool {
        let capability = crate::app::permissions::Capability::LogsRead.as_str();
        let request = self.consent_request(capability, message, "");
        if !self
            .consent
            .log_follow
            .as_ref()
            .is_some_and(|follow| follow.answers(&request))
        {
            return false;
        }
        let Some(follow) = self.consent.log_follow.take() else {
            return false;
        };
        if let Err(refusal) = self.run_read_host_log(message, &follow.admitted) {
            log::info!("plugin::{}: host log follow ended: {refusal:?}", self.plugin_id);
            return false;
        }
        trace_admission(
            &self.principal(),
            capability,
            true,
            "python_log_follow",
            &self.launch_admissions,
            std::time::Instant::now(),
        );
        self.consent.log_follow = Some(follow);
        true
    }

    fn run_read_host_log(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let path = crate::platform::logging::log_path();
        let max_bytes = message
            .get("max_bytes")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_HOST_LOG_TAIL_BYTES);
        let result = read_host_log_tail(&path, max_bytes);
        // Text is released only while the grant stands.
        let _live = admitted.commit()?;
        let response = match result {
            Ok(content) => json!({
                "type": "host_log_result",
                "content": content,
                "path": path.display().to_string(),
            }),
            Err(error) => json!({
                "type": "host_log_result",
                "error": error,
                "path": path.display().to_string(),
            }),
        };
        self.send_to_runtime(&response);
        Ok(())
    }

    fn permission_entries() -> Vec<crate::broker::gate::PermissionEntry> {
        match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => monitor.host_records().entries(),
            Err(error) => {
                log::error!("permissions: no inventory in this process: {error}");
                Vec::new()
            }
        }
    }

    fn handle_permission_bridge(&mut self, kind: PermissionBridgeKind, message: &Value) {
        if kind == PermissionBridgeKind::Read
            && self.permission_ui() == PermissionUiTrust::BundledPermissionsUi
            && !self.announced_permission_read
        {
            self.announced_permission_read = true;
            log::info!(
                "plugin::{}: serving read_permission_decisions",
                self.plugin_id
            );
        }
        let (reply, refusal) =
            serve_permission_bridge(self.permission_ui(), kind, message, &self.plugin_id);
        if let Some(refusal) = refusal {
            self.warn_refused_permission_bridge(&refusal);
        }
        if let Err(error) = self.runtime.send(&reply) {
            log::error!(
                "plugin::{}: send permission_inventory: {error}",
                self.plugin_id
            );
        }
    }

    /// Warn once per refused operation per window; a 1 Hz poll stays at debug.
    fn warn_refused_permission_bridge(&mut self, refusal: &PermissionBridgeRefusal) {
        let key = refusal.warn_key();
        let now = std::time::Instant::now();
        let instance = self.pane_owner.map(|(pane_id, _)| pane_id);
        let line = refusal.log_line(&self.plugin_id, instance);
        if unhandled_warn_is_due(self.unhandled_warned_at.get(key).copied(), now) {
            self.unhandled_warned_at.insert(key.to_string(), now);
            log::warn!("{line}");
        } else {
            log::debug!("{line}");
        }
    }

    /// Warn once per message type per window. Repeats stay at debug so a
    /// guest that polls an unrecognized effect cannot flood the Logs tail.
    fn warn_unhandled_cpython_message(&mut self, message: &Value) {
        let key = bridge_message_type(message)
            .unwrap_or("<missing>")
            .to_string();
        let now = std::time::Instant::now();
        let due = unhandled_warn_is_due(self.unhandled_warned_at.get(&key).copied(), now);
        if !due {
            log::debug!(
                "plugin::{}: repeated unhandled CPython WASM message: {}",
                self.plugin_id,
                guest_text::bound_line(&message.to_string(), guest_text::MAX_LINE_CHARS).0
            );
            return;
        }
        self.unhandled_warned_at.insert(key, now);
        log::warn!(
            "plugin::{}: unhandled CPython WASM message: {}",
            self.plugin_id,
            guest_text::guest_line(
                &self.plugin_id,
                "unhandled message",
                &message.to_string(),
                guest_text::MAX_LINE_CHARS,
            )
        );
    }

    fn handle_http_request(&mut self, message: &Value) {
        self.consent_then_run(crate::app::permissions::Capability::NetHttp, message);
    }

    fn run_http_request(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_string();
        let url = message
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !crate::host::services::http_host_allowed(&url, &self.config.allowed_hosts) {
            self.send_to_runtime(&json!({"type": "http_response", "request_id": request_id, "error": "host is not in manifest allowed_hosts"}));
            return Ok(());
        }
        let headers = message
            .get("headers")
            .and_then(Value::as_object)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let body = message
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tx = self.http_tx.clone();
        let _live = admitted.commit()?;
        super::wasm_pane::spawn_http_fetch_worker(
            std::sync::Arc::new(crate::host::services::UreqNetService::new()),
            method,
            url,
            headers,
            body,
            move |response| {
                if tx.send((request_id, response)).is_err() {
                    log::debug!("CPython WASM HTTP response dropped after pane closed");
                }
            },
        );
        Ok(())
    }

    /// `ai_query` (stint 1450). A request that could not run whatever the
    /// person answers is refused before anyone is asked. Any other takes the
    /// `ai.query` consent gate: admitted it runs now, or it waits on the
    /// in-pane ask, or it is refused. Every refusal is an `ai_response` error.
    fn handle_ai_query(&mut self, message: &Value) {
        let capability = crate::app::permissions::Capability::AiQuery;
        let declared = manifest_declares(&self.config.declared_capabilities, capability.as_str());
        // An undeclared plugin is told that, and nothing else.
        if declared {
            if let Err((refusal, error)) = self.ai_query_request(message) {
                self.answer_ai_refusal(message, refusal, error);
                return;
            }
        }
        self.consent_then_run(capability, message);
    }

    /// The broker query `message` asks for, or why it could never run.
    fn ai_query_request(
        &self,
        message: &Value,
    ) -> Result<super::plugin_ai_query::PluginAiQuery, (super::plugin_ai_query::Refusal, String)>
    {
        use super::plugin_ai_query::Refusal;
        plugin_ai_blocked().map_err(|error| (Refusal::ExperimentOff, error))?;
        if self.error.is_some() || self.runtime.is_finished() {
            let error = "ai.query: the plugin is not running".to_string();
            return Err((Refusal::GuestGone, error));
        }
        if self.ai_inflight >= super::plugin_ai_query::MAX_CALLS_PER_PANE {
            let error = format!(
                "ai_busy: '{}' already has an AI call running in this pane; retry when it finishes",
                self.plugin_id
            );
            return Err((Refusal::Busy, error));
        }
        python_ai_query(&self.plugin_id, message).map_err(|error| (Refusal::InvalidRequest, error))
    }

    /// Send an admitted `ai_query` to the shared broker path off the UI
    /// thread. Config, spend and ledger are applied by the broker.
    fn run_ai_query(
        &mut self,
        message: &Value,
        admitted: &consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let query = match self.ai_query_request(message) {
            Ok(query) => query,
            Err((refusal, error)) => {
                self.answer_ai_refusal(message, refusal, error);
                return Ok(());
            }
        };
        let call = super::plugin_ai_query::CallId::next();
        let epoch = self.epoch;
        let request_id = ai_request_id(message).to_string();
        let plugin_id = self.plugin_id.clone();
        let wake = self.wake();
        let tx = self.ai_tx.clone();
        let deliver: super::plugin_ai_query::Deliver = Box::new(move |response| {
            let completion = AiCompletion {
                epoch,
                call,
                request_id,
                response,
            };
            if tx.send(completion).is_err() {
                log::info!(
                    "plugin::{plugin_id}: ai_query call {call} reply dropped: its pane closed"
                );
                return;
            }
            wake();
        });
        let broker = self.live_ai_broker();
        let _live = admitted.commit()?;
        // Streaming is out of scope for Python (stint 1450): deltas are dropped.
        match super::plugin_ai_query::spawn(
            broker,
            call,
            query,
            Box::new(|_| {}),
            deliver,
        ) {
            Ok(()) => self.ai_inflight += 1,
            Err(error) => {
                log::error!(
                    "plugin::{}: ai_query call {call}: worker thread spawn failed: {error}",
                    self.plugin_id
                );
                self.answer_ai_refusal(
                    message,
                    super::plugin_ai_query::Refusal::WorkerSpawn,
                    format!("ai.query: worker thread spawn failed: {error}"),
                );
            }
        }
        Ok(())
    }

    /// Deliver a finished call to the guest that asked. One that outlived its
    /// guest is dropped: it is in the ledger, but the new guest never asked.
    fn deliver_ai_completion(&mut self, completion: AiCompletion) {
        self.ai_inflight = self.ai_inflight.saturating_sub(1);
        if completion.epoch != self.epoch {
            log::info!(
                "plugin::{}: ai_query call {} reply dropped: the guest that asked is gone",
                self.plugin_id,
                completion.call
            );
            return;
        }
        self.send_ai_response(&completion.request_id, completion.response);
    }

    /// Info for the first refusal of `kind` in a window, debug for repeats, so
    /// a plugin that keeps asking cannot fill the log.
    fn ai_refusal_level(&mut self, kind: &'static str) -> log::Level {
        let now = std::time::Instant::now();
        if !unhandled_warn_is_due(self.ai_refusal_traced_at.get(kind).copied(), now) {
            return log::Level::Debug;
        }
        self.ai_refusal_traced_at.insert(kind, now);
        log::Level::Info
    }

    /// Answer an `ai_query` that makes no broker call, traced as a bounded
    /// refusal category under a fresh call id.
    fn answer_ai_refusal(
        &mut self,
        message: &Value,
        refusal: super::plugin_ai_query::Refusal,
        error: String,
    ) {
        let level = self.ai_refusal_level(refusal.category());
        super::plugin_ai_query::trace_refusal(
            level,
            &self.plugin_id,
            super::plugin_ai_query::CallId::next(),
            refusal,
        );
        self.send_ai_response(
            ai_request_id(message),
            crate::plexi_ai::broker::AiBrokerResponse::err(error),
        );
    }

    #[cfg(test)]
    fn set_ai_broker(&mut self, broker: Arc<dyn crate::plexi_ai::broker::AiBroker>) {
        self.ai_broker = Some(broker);
    }

    /// The broker for one call, from the config as it is now: an edited model
    /// or cap applies to the next call without reopening the pane.
    fn live_ai_broker(&self) -> Arc<dyn crate::plexi_ai::broker::AiBroker> {
        #[cfg(test)]
        if let Some(broker) = &self.ai_broker {
            return Arc::clone(broker);
        }
        Arc::new(crate::plexi_ai::broker::LiveAiBroker::from_current_config())
    }

    /// The reply is data in one JSON line: nothing in it is read by the host.
    fn send_ai_response(
        &self,
        request_id: &str,
        response: crate::plexi_ai::broker::AiBrokerResponse,
    ) {
        self.send_to_runtime(&json!({
            "type": "ai_response",
            "request_id": request_id,
            "content": response.content,
            "tokens_in": response.tokens_in,
            "tokens_out": response.tokens_out,
            "error": response.error,
        }));
    }

    /// Open a connection to a server the *user* configured. `server_id` is
    /// resolved against `mcp_servers.toml`; the plugin never supplies argv, so
    /// `mcp.client` cannot become arbitrary process execution (stint 0382).
    /// The person is asked before the registry is read.
    fn handle_mcp_connect(&mut self, message: &Value) {
        let capability = crate::app::permissions::Capability::McpClient;
        let server_id = message
            .get("server_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        log::info!(
            "plugin::{}: mcp_connect request_id={} server_id={}",
            self.plugin_id,
            guest_text::shown(
                message
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ),
            guest_text::shown(server_id)
        );
        let declared = manifest_declares(&self.config.declared_capabilities, capability.as_str());
        match self.mcp_connect_blocked(server_id) {
            // An undeclared plugin is told that, and nothing else.
            Some(error) if declared => self.fail_mcp_connect(message, &error),
            _ => self.consent_then_run(capability, message),
        }
    }

    /// Why a connect could not run whatever the person answers.
    fn mcp_connect_blocked(&self, server_id: &str) -> Option<String> {
        // Stint 0751: unsandboxed MCP server spawning is not part of stable
        // v1's security surface (0577 tracks the sandbox that will lift this
        // gate). Block before any registry lookup so a stable-tier host never
        // touches `mcp_servers.toml` or spawns a process for this request.
        if !crate::release::feature_enabled(crate::release::ReleaseFeature::McpClient) {
            log::info!(
                "plugin::{}: mcp_connect blocked server_id={} gate=McpClient",
                self.plugin_id,
                guest_text::shown(server_id)
            );
            return Some(crate::release::feature_unavailable_message(
                crate::release::ReleaseFeature::McpClient,
            ));
        }
        if server_id.is_empty() {
            return Some("mcp_connect requires a server_id".to_string());
        }
        if self.mcp_connections.get(server_id).is_some() {
            return Some(format!("already connected to MCP server '{server_id}'"));
        }
        self.consent
            .waiting
            .iter()
            .any(|waiting| {
                waiting.message.get("type").and_then(Value::as_str) == Some("mcp_connect")
                    && waiting.message.get("server_id").and_then(Value::as_str) == Some(server_id)
            })
            .then(|| {
                format!("a connection to MCP server '{server_id}' already waits to be allowed")
            })
    }

    fn fail_mcp_connect(&mut self, message: &Value, error: &str) {
        let server_id = message
            .get("server_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        log::warn!(
            "plugin::{}: mcp_connect failed server_id={}: {}",
            self.plugin_id,
            guest_text::shown(server_id),
            // Resolve errors quote the requested server id.
            guest_text::bound_line(error, guest_text::MAX_LINE_CHARS).0
        );
        self.send_to_runtime(&json!({
            "type": "mcp_connected",
            "request_id": message.get("request_id").and_then(Value::as_str).unwrap_or_default(),
            "server_id": server_id,
            "error": error,
        }));
    }

    /// Spawn the server an admitted connect names. The connection holds the
    /// admission for its life (`McpLinks`).
    fn run_mcp_connect(
        &mut self,
        message: &Value,
        admitted: consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let server_id = message
            .get("server_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(error) = self.mcp_connect_blocked(&server_id) {
            self.fail_mcp_connect(message, &error);
            return Ok(());
        }
        if self.mcp_registry.is_none() {
            match crate::host::mcp_client::McpServerRegistry::load(&crate::config::config_dir()) {
                Ok(registry) => self.mcp_registry = Some(registry),
                Err(e) => {
                    self.fail_mcp_connect(message, &e.to_string());
                    return Ok(());
                }
            }
        }
        let config = match self
            .mcp_registry
            .as_ref()
            .expect("registry loaded above or returned early")
            .resolve(&server_id)
        {
            Ok(config) => config.clone(),
            Err(e) => {
                self.fail_mcp_connect(message, &e.to_string());
                return Ok(());
            }
        };
        let cwd = self.config.workspace_root.clone();
        // Wake the host event loop when server data lands: MCP lines arrive on
        // the server's schedule, and without this an idle (or occluded) host
        // runs no pass at all — the line would sit in the channel until an
        // unrelated repaint. Same pattern as the output decoder's repaint hook.
        let repaint = Arc::clone(&self.repaint);
        let wake: crate::host::mcp_client::McpWake = Arc::new(move || {
            if let Some((context, viewport)) =
                repaint.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            {
                context.request_repaint_after_for(std::time::Duration::from_nanos(1), *viewport);
            }
        });
        let spawned = {
            let _live = admitted.commit()?;
            crate::host::mcp_client::McpConnection::spawn(
                &server_id,
                &config,
                &cwd,
                self.mcp_tx.clone(),
                wake,
            )
        };
        match spawned {
            Ok(connection) => {
                log::info!(
                    "plugin::{}: mcp connected server_id={server_id}",
                    self.plugin_id,
                    server_id = guest_text::shown(&server_id)
                );
                self.mcp_connections.insert(&server_id, connection, admitted);
                self.send_to_runtime(&json!({
                    "type": "mcp_connected",
                    "request_id": request_id,
                    "server_id": server_id,
                }));
            }
            Err(e) => self.fail_mcp_connect(
                message,
                &format!("spawn MCP server '{server_id}' ({}): {e}", config.command),
            ),
        }
        Ok(())
    }

    /// Forward one already-serialized JSON-RPC message to a live server. A send
    /// to an unopened server reports closed rather than vanishing — a request
    /// that never gets a reply is the worst possible failure mode for a plugin
    /// waiting on a response id.
    fn handle_mcp_send(&mut self, message: &Value) {
        let server_id = message
            .get("server_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let payload = match message.get("message") {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
            None => {
                log::warn!("plugin::{}: mcp_send missing 'message'", self.plugin_id);
                self.send_to_runtime(&json!({
                    "type": "mcp_closed",
                    "server_id": server_id,
                    "reason": "mcp_send requires a 'message' field",
                }));
                return;
            }
        };
        let Some(connection) = self.mcp_connections.get(&server_id) else {
            log::warn!(
                "plugin::{}: mcp_send to unopened server {server_id}",
                self.plugin_id,
                server_id = guest_text::shown(&server_id)
            );
            self.send_to_runtime(&json!({
                "type": "mcp_closed",
                "server_id": server_id,
                "reason": "not connected",
            }));
            return;
        };
        let sent = match self.mcp_connections.commit(&server_id) {
            Ok(_live) => {
                trace_admission(
                    &self.principal(),
                    crate::app::permissions::Capability::McpClient.as_str(),
                    true,
                    "python_connection",
                    &self.launch_admissions,
                    std::time::Instant::now(),
                );
                connection.send(&payload)
            }
            Err(connections::NotLive::Gone) => Err("not connected".to_string()),
            Err(connections::NotLive::Withdrawn(refusal)) => Err(consent::refusal_text(
                &self.plugin_id,
                crate::app::permissions::Capability::McpClient.as_str(),
                &refusal,
            )),
        };
        if let Err(e) = sent {
            log::warn!(
                "plugin::{}: mcp_send failed server={server_id}: {e}",
                self.plugin_id,
                server_id = guest_text::shown(&server_id)
            );
            self.mcp_connections.remove(&server_id);
            self.send_to_runtime(&json!({
                "type": "mcp_closed",
                "server_id": server_id,
                "reason": e,
            }));
        }
    }

    fn handle_mcp_disconnect(&mut self, message: &Value) {
        let server_id = message
            .get("server_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if self.mcp_connections.remove(&server_id).is_some() {
            log::info!(
                "plugin::{}: mcp disconnect server_id={server_id}",
                self.plugin_id,
                server_id = guest_text::shown(&server_id)
            );
            self.send_to_runtime(&json!({
                "type": "mcp_closed",
                "server_id": server_id,
                "reason": "disconnected by plugin",
            }));
        } else {
            log::info!(
                "plugin::{}: mcp disconnect of unopened server_id={server_id} ignored",
                self.plugin_id,
                server_id = guest_text::shown(&server_id)
            );
        }
    }

    fn cli_identity(&self) -> crate::host::cli_ops::service::PaneIdentity {
        let (pane_id, context_id) = self.pane_owner.unwrap_or((0, 0));
        crate::host::cli_ops::service::PaneIdentity {
            plugin_id: self.origin.owner().to_owned(),
            plugin_dir: self.origin.root().to_owned(),
            package: self.origin.package().to_owned(),
            workspace_root: self.config.workspace_root.clone(),
            pane_id,
            context_id,
            has_capability: self
                .has_capability(crate::app::permissions::Capability::CliOperations.as_str()),
        }
    }

    /// Wakes this pane from a worker thread.
    fn wake(&self) -> crate::host::cli_ops::exec::Wake {
        let repaint = Arc::clone(&self.repaint);
        Arc::new(move || {
            if let Some((context, viewport)) =
                repaint.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            {
                context.request_repaint_after_for(std::time::Duration::from_nanos(1), *viewport);
            }
        })
    }

    /// Run `f` with the host-owned service environment. The caller supplies
    /// nothing: executables, directories, limits and the monitor are the host's.
    fn with_cli_service<R>(
        &mut self,
        f: impl FnOnce(
            &mut crate::host::cli_ops::service::CliOpService,
            &crate::host::cli_ops::service::PaneIdentity,
            &crate::host::cli_ops::service::Env<'_>,
        ) -> R,
    ) -> R {
        let who = self.cli_identity();
        // Host only (stint 1291); elsewhere a diskless monitor that grants nothing.
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .unwrap_or_else(|error| {
                    log::error!("cli_ops: diskless permission monitor: {error}");
                    crate::broker::gate::PermissionMonitor::ephemeral()
                });
        let search_dirs = crate::host::cli_ops::search_dirs();
        let seal_base = crate::host::cli_ops::seal_base();
        let wake = self.wake();
        let enabled =
            crate::release::feature_enabled(crate::release::ReleaseFeature::CliOperations);
        let message = if enabled {
            String::new()
        } else {
            crate::release::feature_unavailable_message(
                crate::release::ReleaseFeature::CliOperations,
            )
        };
        let env = crate::host::cli_ops::service::Env {
            monitor: &monitor,
            search_dirs: &search_dirs,
            seal_base: &seal_base,
            wake: &wake,
            enabled,
            experiment_message: &message,
        };
        f(&mut self.cli_ops, &who, &env)
    }

    fn handle_cli_operation(&mut self, message: &Value) {
        let replies = self.with_cli_service(|service, who, env| service.submit(who, env, message));
        for reply in replies {
            self.send_to_runtime(&reply);
        }
    }

    fn handle_cli_operation_cancel(&mut self, message: &Value) {
        let request_id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let replies =
            self.with_cli_service(|service, who, env| service.cancel(who, env, &request_id));
        for reply in replies {
            self.send_to_runtime(&reply);
        }
    }

    /// Advance parked and running operations. Runs from `drain_runtime`, so it
    /// is serviced from `App::logic` and `background_tick` alike.
    fn poll_cli_operations(&mut self) {
        if !self.cli_ops.has_work() {
            return;
        }
        // The guest is the caller: once it exits, its asks have nobody
        // waiting and close as `requester_gone` (stint 1951).
        if self.runtime.is_finished() {
            log::info!(
                "cli_ops: plugin={} guest exited with operations outstanding",
                self.plugin_id
            );
            self.with_cli_service(|service, who, env| service.retire(who, env, "guest exited"));
            return;
        }
        let replies = self.with_cli_service(|service, who, env| service.poll(who, env));
        for reply in replies {
            self.send_to_runtime(&reply);
        }
    }

    fn handle_capability_request(&mut self, message: &Value) {
        let capability = message
            .get("capability")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if consent::is_consent_capability(capability) {
            let capability = capability.to_string();
            // Asking about AI that cannot run would be a half gate.
            if capability == crate::app::permissions::Capability::AiQuery.as_str() {
                if let Err(error) = plugin_ai_blocked() {
                    let level = self.ai_refusal_level("capability_request");
                    log::log!(level, "plugin::{}: {capability} refused: {error}", self.plugin_id);
                    self.send_to_runtime(
                        &json!({"type": "capability_decision", "capability": capability, "granted": false}),
                    );
                    return;
                }
            }
            if let Some(admitted) = self.consent_gate(&capability, message, &mut None) {
                self.run_consented(&capability, message, None, admitted);
            }
            return;
        }
        let granted = self.has_capability(capability);
        self.send_to_runtime(
            &json!({"type": "capability_decision", "capability": capability, "granted": granted}),
        );
    }

    /// The plugin's default state scope: the first declared entry. The scope
    /// list is validated non-empty at manifest parse; an empty list here can
    /// only come from a hand-built test config and falls back to global.
    fn default_scope(&self) -> crate::host::state_scope::StateScope {
        self.config
            .state_scopes
            .first()
            .copied()
            .unwrap_or(crate::host::state_scope::StateScope::Global)
    }

    fn scope_names(&self) -> Vec<&'static str> {
        self.config
            .state_scopes
            .iter()
            .map(|scope| scope.as_str())
            .collect()
    }

    fn states_json(&self) -> Value {
        let mut states = Value::Object(
            self.config
                .state_scopes
                .iter()
                .map(|scope| {
                    (
                        scope.as_str().to_string(),
                        Value::Object(
                            self.persisted_states
                                .get(scope)
                                .map(|state| state.values.clone())
                                .unwrap_or_default(),
                        ),
                    )
                })
                .collect(),
        );
        if self.permission_ui() == PermissionUiTrust::BundledPermissionsUi {
            let entries = Self::permission_entries();
            log::info!(
                "plugin::{}: seeded permission inventory count={}",
                self.plugin_id,
                entries.len()
            );
            if let Some(scope) = states
                .get_mut(self.default_scope().as_str())
                .and_then(Value::as_object_mut)
            {
                scope.insert(
                    "entries".to_string(),
                    serde_json::to_value(&entries).unwrap_or(json!([])),
                );
            }
        }
        states
    }

    /// Send the guest's `init` handshake exactly once. `size` is the pane's
    /// real available size when called from `ui`; `background_tick` (stint
    /// 0759) passes [`HEADLESS_INIT_VIEWPORT`] (or the last known size) for a
    /// pane that has never been painted, so the guest still boots and calls
    /// its own `init(size, args)` off-screen. The ordinary `viewport_changed`
    /// resize path in `ui` corrects the size the moment a real paint happens
    /// — it compares against `self.viewport_size` unconditionally, so a
    /// headless guess here is never mistaken for the real thing on the first
    /// visible frame. A send failure is recorded on `self.error`; the caller
    /// decides what to do with a pending click, if any.
    fn ensure_initialized(&mut self, size: (f32, f32)) {
        if self.initialized {
            return;
        }
        // Open and restore arm the watcher before the guest receives Init.
        // Read again to cover a commit between launch's read and registration.
        for scope in self.config.state_scopes.clone() {
            self.apply_external_state(scope);
        }
        self.initialized = true;
        self.viewport_size = Some(size);
        let state_generations: HashMap<_, _> = self
            .persisted_states
            .iter()
            .map(|(scope, state)| (scope.as_str(), state.generation))
            .collect();
        let state_bindings: HashMap<_, _> = self
            .persisted_states
            .iter()
            .map(|(scope, state)| (scope.as_str(), &state.binding))
            .collect();
        let state_revisions: HashMap<_, _> = self
            .persisted_states
            .iter()
            .map(|(scope, state)| {
                (
                    scope.as_str(),
                    state.revision.map(|revision| revision.to_string()),
                )
            })
            .collect();
        log::info!(
            "plugin::{}: sending Python init size={}x{}",
            self.plugin_id,
            size.0,
            size.1
        );
        if let Err(error) = self.runtime.send(&json!({
            "type": "init",
            "protocol": plexi_protocol::PROTOCOL_VERSION,
            "plugin_id": self.plugin_id,
            "workspace_root": self.config.workspace_root,
            "capabilities": self.config.capabilities,
            "feature_flags": ["keyed_tree_delta"],
            "states": self.states_json(),
            "state_scopes": self.scope_names(),
            "state_generations": state_generations,
            "state_bindings": state_bindings,
            "state_revisions": state_revisions,
            "theme": {},
            "args": self.config.launch_args,
            "command_handlers": self.origin.command_handlers(),
            "size": [size.0, size.1]
        })) {
            self.set_error(error.to_string(), "Could not initialize the Python runtime.");
        }
    }

    /// Tell the guest how its pane's visibility and focus changed since the
    /// last call. Events go out in transition order (`pane_shown`,
    /// `focus_gained`, `focus_lost`, `pane_hidden`) so a focused pane always
    /// loses focus before it is hidden. Held back until the guest has been sent
    /// `init`; the baseline stays unshown/unfocused until then, so the first
    /// delivery reports the full current state. Runs from `App::logic`.
    pub(crate) fn sync_presence(&mut self, pane_id: u64, target: PanePresence) {
        if !self.initialized || self.error.is_some() || self.runtime.is_finished() {
            return;
        }
        let from = self.presence;
        let target = PanePresence {
            visible: target.visible,
            focused: target.visible && target.focused,
        };
        let mut wire: Vec<&'static str> = Vec::new();
        if !from.visible && target.visible {
            wire.push("pane_shown");
        }
        if !from.focused && target.focused {
            wire.push("focus_gained");
        }
        if from.focused && !target.focused {
            wire.push("focus_lost");
        }
        if from.visible && !target.visible {
            wire.push("pane_hidden");
        }
        for kind in wire {
            if let Err(error) = self.runtime.send(&json!({ "type": kind })) {
                self.set_error(error.to_string(), &format!("Could not send {kind} to pane {pane_id}."));
                return;
            }
            log::info!(
                "plugin::{}: pane {pane_id} delivered {kind}",
                self.plugin_id
            );
        }
        self.presence = target;
    }

    /// Every declared scope's state file, resolved against the *current*
    /// context root. The watcher registration in `pane_ops::create` re-syncs
    /// against this each drain pass, so `plexi context set-root` follows.
    pub fn state_paths(&self) -> Vec<(crate::host::state_scope::StateScope, PathBuf)> {
        self.config
            .state_scopes
            .iter()
            .filter_map(|&scope| {
                match crate::host::state_scope::state_file(
                    scope,
                    &self.plugin_id,
                    &self.context_root,
                ) {
                    Ok(path) => Some((scope, path)),
                    Err(error) => {
                        log::error!(
                            "plugin::{}: cannot resolve state path for scope {}: {error}",
                            self.plugin_id,
                            scope.as_str()
                        );
                        None
                    }
                }
            })
            .collect()
    }

    /// Enough launch context to relaunch this exact plugin through the normal
    /// open path on a workspace restore (stint 0680). Deliberately omits
    /// granted capabilities — those live in the permission broker, read at
    /// restore time from the manifest, never persisted into the workspace.
    pub(crate) fn launch_spec(&self) -> crate::workspace::SavedViewLaunch {
        crate::workspace::SavedViewLaunch::Python {
            plugin_dir: self.config.plugin_dir.clone(),
            args: self.config.launch_args.clone(),
        }
    }

    fn send_state_changed(
        &self,
        scope: &str,
        source: &str,
        state: &ScopeState,
        save_id: Option<u64>,
        reason: Option<&str>,
    ) {
        if !self.initialized {
            return;
        }
        let mut event = json!({
            "type": "state_changed",
            "scope": scope,
            "binding": state.binding,
            "payload": state.values,
            "revision": state.revision.map(|revision| revision.to_string()),
            "error": reason.or(state.error.as_deref()),
            "source": source,
            "state_generation": state.generation,
        });
        if let Some(id) = save_id {
            event["save_id"] = json!(id);
        }
        if let Err(error) = self.runtime.send(&event) {
            log::error!(
                "plugin::{}: state_changed source={source} scope={scope} save_id={save_id:?} delivery failed: {error}",
                self.plugin_id
            );
        }
    }

    /// Re-read after a watcher notification or a context address change.
    fn refresh_state(&mut self, scope: StateScope, source: &str) {
        let mut fresh = read_python_state(&self.plugin_id, scope, &self.context_root);
        let cached = self.persisted_states.entry(scope).or_default();
        if source == "external" && fresh.revision == cached.revision && fresh.error == cached.error
        {
            return;
        }
        if let Some(error) = &fresh.error {
            log::error!(
                "plugin::{}: {error}; persists blocked until the file is fixed",
                self.plugin_id
            );
            if source != "retarget" {
                fresh.values = std::mem::take(&mut cached.values);
            }
        }
        fresh.generation = cached.generation + u64::from(self.initialized);
        fresh.binding = if source == "retarget" {
            uuid::Uuid::new_v4().to_string()
        } else {
            cached.binding.clone()
        };
        *cached = fresh;
        self.send_state_changed(
            scope.as_str(),
            source,
            &self.persisted_states[&scope],
            None,
            None,
        );
    }

    /// While a save is pending, a filesystem notice may be its own rename.
    /// Observe it after the ordered result so it cannot invalidate that save's
    /// dependent edit or replace a newer snapshot with an older completion.
    pub fn apply_external_state(&mut self, scope: StateScope) {
        let Some(state) = self.persisted_states.get(&scope) else {
            log::warn!(
                "plugin::{}: external state change for undeclared scope '{}' ignored",
                self.plugin_id,
                scope.as_str()
            );
            return;
        };
        if self
            .state_saves
            .iter()
            .any(|save| save.base.binding == state.binding)
        {
            self.deferred_state_notices.insert(scope);
        } else {
            self.refresh_state(scope, "external");
        }
    }

    fn save_state(&mut self, message: &Value) {
        let scope = message.get("scope").and_then(Value::as_str).unwrap_or("");
        let Some(save_id) = message.get("save_id").and_then(Value::as_u64) else {
            log::warn!(
                "plugin::{}: missing or invalid state save ID",
                self.plugin_id
            );
            return;
        };
        if self.highest_state_save_id.is_some_and(|id| save_id <= id) {
            log::warn!(
                "plugin::{}: non-increasing state save ID {save_id} ignored",
                self.plugin_id
            );
            return;
        }
        // Remember refusals too, so an ID cannot reopen a save after room frees up.
        self.highest_state_save_id = Some(save_id);
        if self.state_saves.len() == MAX_PENDING_STATE_SAVES {
            if self.initialized {
                self.send_to_runtime(&json!({
                    "type": "state_changed",
                    "scope": scope,
                    "source": "write_error",
                    "code": plexi_protocol::StateChangeCode::Busy,
                    "save_id": save_id,
                    "error": "The state save window is full. Retry the save.",
                    "payload": null,
                }));
            }
            return;
        }
        let binding = message.get("binding").and_then(Value::as_str).unwrap_or("");
        let observed = message
            .get("expected_revision")
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<Revision>().ok());
        let receipt = StateSaveReceipt {
            sequence: self.next_state_save,
            pending_dependents: 0,
            scope: scope.to_owned(),
            binding: binding.to_owned(),
            observed,
            committed: Arc::new(OnceLock::new()),
        };
        let base = StateScope::parse(scope)
            .ok()
            .and_then(|scope| self.persisted_states.get(&scope));
        let mut pending = PendingStateSave {
            sequence: self.next_state_save,
            scope: scope.to_owned(),
            save_id,
            predecessor_save_id: None,
            base: base.cloned().unwrap_or_default(),
            outcome: None,
        };
        self.next_state_save += 1;
        if let Err(outcome) = self.queue_state_save(message, base, &pending, &receipt) {
            let _ = receipt.committed.set(None);
            pending.outcome = Some(outcome);
        }
        if let Some(id) = message.get("predecessor_save_id").and_then(Value::as_u64) {
            if let Some(predecessor) = self.state_save_history.get_mut(&id) {
                pending.predecessor_save_id = Some(id);
                predecessor.pending_dependents += 1;
                self.resolved_state_save_receipts
                    .remove(&predecessor.sequence);
            }
        }
        self.state_save_history.insert(save_id, receipt);
        self.state_saves.push_back(pending);
        if self.state_saves.len() == MAX_PENDING_STATE_SAVES {
            log::info!("plugin::{}: state save window is full", self.plugin_id);
        }
        self.drain_state_save_results();
    }

    fn queue_state_save(
        &self,
        message: &Value,
        base: Option<&ScopeState>,
        pending: &PendingStateSave,
        receipt: &StateSaveReceipt,
    ) -> Result<(), StateSaveOutcome> {
        use StateSaveOutcome::{Conflict, WriteError};
        let base = base.ok_or_else(|| WriteError("The state scope is not declared.".into()))?;
        if receipt.binding != base.binding {
            return Err(Conflict(
                "The state binding changed. Review and retry.".into(),
                None,
            ));
        }
        let observed = receipt
            .observed
            .ok_or_else(|| WriteError("Missing or invalid expected state revision.".into()))?;
        let predecessor = match message.get("predecessor_save_id") {
            None | Some(Value::Null) => None,
            Some(id) => {
                let previous = id.as_u64()
                    .and_then(|id| self.state_save_history.get(&id))
                    .filter(|previous| previous.binding == receipt.binding
                        && previous.scope == receipt.scope && previous.observed == Some(observed))
                    .ok_or_else(|| Conflict(
                        "The preceding state save did not observe this binding and revision. Review and retry.".into(),
                        None,
                    ))?;
                Some(Arc::clone(&previous.committed))
            }
        };
        if predecessor.is_none() {
            if let Some(error) = &base.error {
                return Err(WriteError(error.clone()));
            }
        }
        let payload = message
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| WriteError("State values must be a JSON object.".into()))?;
        let resource = base
            .resource
            .clone()
            .ok_or_else(|| WriteError("The state file is unavailable.".into()))?;
        let mailbox = self.state_save_tx.clone();
        let plugin = self.plugin_id.clone();
        let scope = pending.scope.clone();
        let sequence = pending.sequence;
        let save_id = pending.save_id;
        // This is the host's connection identity. It is never read from a
        // guest-supplied message, and numeric IDs may restart on reload.
        let epoch = self.epoch;
        let committed = Arc::clone(&receipt.committed);
        plugin_state::enqueue_save(
            resource.directory().to_path_buf(),
            plugin_state::SaveJob::new(
                plugin.clone(),
                scope.clone(),
                move || StateSaveOutcome::commit_after(resource, observed, predecessor, payload),
                move |result| {
                    let outcome = result.unwrap_or_else(|reason| WriteError(reason.into()));
                    let _ = committed.set(outcome.saved_revision());
                    let completion = StateSaveCompletion { epoch, sequence, outcome };
                    if let Err(error) = mailbox.send(completion) {
                        if let Some(reason) = error.0.outcome.failure_reason() {
                            log::warn!("plugin::{plugin}: detached state save scope={scope} id={save_id}: {reason}");
                        }
                    }
                },
            ),
        )
        .map_err(WriteError)
    }

    fn record_state_save_completion(&mut self, completion: StateSaveCompletion) {
        if completion.epoch != self.epoch {
            return;
        }
        if let Some(save) = self
            .state_saves
            .iter_mut()
            .find(|save| save.sequence == completion.sequence)
        {
            save.outcome = Some(completion.outcome);
        }
    }

    fn drain_state_save_results(&mut self) {
        while let Ok(completion) = self.state_save_rx.try_recv() {
            self.record_state_save_completion(completion);
        }
        let mut delivered = false;
        while self
            .state_saves
            .front()
            .is_some_and(|save| save.outcome.is_some())
        {
            delivered = true;
            let Some(mut save) = self.state_saves.pop_front() else {
                break;
            };
            let Some(outcome) = save.outcome.take() else {
                break;
            };
            self.settle_state_save_receipt(&save);
            self.deliver_state_save_result(save, outcome);
        }
        if delivered {
            for scope in std::mem::take(&mut self.deferred_state_notices) {
                self.apply_external_state(scope);
            }
        }
    }

    fn settle_state_save_receipt(&mut self, save: &PendingStateSave) {
        if let Some(id) = save.predecessor_save_id {
            if let Some(predecessor) = self.state_save_history.get_mut(&id) {
                predecessor.pending_dependents -= 1;
                // Ordered delivery already settled the predecessor's own save.
                if predecessor.pending_dependents == 0 {
                    self.resolved_state_save_receipts
                        .insert(predecessor.sequence, id);
                }
            }
        }
        if self.state_save_history[&save.save_id].pending_dependents == 0 {
            self.resolved_state_save_receipts
                .insert(save.sequence, save.save_id);
        }
        while self.resolved_state_save_receipts.len() > MAX_RESOLVED_STATE_SAVE_RECEIPTS {
            if let Some((_, id)) = self.resolved_state_save_receipts.pop_first() {
                self.state_save_history.remove(&id);
            }
        }
    }

    fn deliver_state_save_result(&mut self, save: PendingStateSave, outcome: StateSaveOutcome) {
        let mut state = save.base;
        let cached = StateScope::parse(&save.scope)
            .ok()
            .and_then(|scope| self.persisted_states.get_mut(&scope))
            .filter(|cached| cached.binding == state.binding);
        if let Some(cached) = cached.as_ref() {
            state = (*cached).clone();
        }
        let (source, reason) = match outcome {
            StateSaveOutcome::Saved(revision, values, byte_count) => {
                if let Some(resource) = &state.resource {
                    log::info!(
                        "{}",
                        format_python_state_persist_trace(
                            &self.plugin_id,
                            resource.scope,
                            &resource.path,
                            byte_count,
                            state.revision != Some(Revision::Missing),
                        )
                    );
                }
                state.revision = Some(revision);
                state.values = values;
                state.error = None;
                state.generation += 1;
                ("saved", None)
            }
            StateSaveOutcome::Conflict(reason, observed) => {
                if let Some(observed) = observed {
                    if state.revision != observed.revision || state.error != observed.error {
                        state.generation += 1;
                        state.revision = observed.revision;
                        state.error = observed.error;
                        if state.error.is_none() {
                            state.values = observed.values;
                        }
                    }
                }
                ("conflict", Some(reason))
            }
            StateSaveOutcome::WriteError(reason) => ("write_error", Some(reason)),
        };
        if let Some(cached) = cached {
            *cached = state.clone();
        }
        log::info!(
            "plugin::{}: state save scope={} id={} result={source} reason={reason:?}",
            self.plugin_id,
            save.scope,
            save.save_id
        );
        self.send_state_changed(
            &save.scope,
            source,
            &state,
            Some(save.save_id),
            reason.as_deref(),
        );
    }

    #[cfg(test)]
    pub(crate) fn take_state_save_for_test(&mut self) -> Value {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        loop {
            if let Ok(DecodedOutput::Message { value, .. }) = self.decoder.try_recv() {
                if value["type"] == "save_plugin_state" {
                    return value;
                }
                self.handle_message(value);
            }
            assert!(
                Instant::now() < deadline,
                "Python guest did not emit a state save"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(test)]
    pub(crate) fn submit_state_save_for_test(&mut self, save: Value) {
        self.handle_message(save);
    }

    #[cfg(test)]
    fn save_synced_state(&mut self, scope: Option<&Value>, payload: Option<&Value>) {
        let scope = scope
            .and_then(Value::as_str)
            .unwrap_or(self.default_scope().as_str());
        let base = StateScope::parse(scope)
            .ok()
            .and_then(|scope| self.persisted_states.get(&scope));
        self.save_state(&json!({
            "scope": scope, "binding": base.map(|base| &base.binding),
            "expected_revision": base.and_then(|base| base.revision).map(|rev| rev.to_string()),
            "save_id": self.next_state_save, "payload": payload,
        }));
        while !self.state_saves.is_empty() {
            let completion = self.state_save_rx.recv().unwrap();
            self.record_state_save_completion(completion);
            self.drain_state_save_results();
        }
    }

    fn fire_due_timers(&mut self) {
        let now = std::time::Instant::now();
        let due: Vec<String> = self
            .timers
            .iter()
            .filter(|(_, timer)| timer.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            let repeats = if let Some(timer) = self.timers.get_mut(&id) {
                if let Some(interval) = timer.repeat_every {
                    timer.deadline = advance_fixed_deadline(timer.deadline, interval, now);
                    true
                } else {
                    false
                }
            } else {
                continue;
            };
            if !repeats {
                self.timers.remove(&id);
            }
            self.pending_timer_events.push(id);
            self.frame_scheduler.request_render_at(now);
        }
    }

    pub fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        self.send_key_events(python_key_events(input.events()))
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
        let Ok(tree) = self.committed_tree() else { return false };
        if !self.runtime.stdin.is_open() {
            return false;
        }
        let Some(routed) = route_keys(&tree.tree, &self.list_selections, focused, pane, self.epoch, input, ctx)
        else { return false };
        for event in routed {
            match event {
                ListKeyInput::Guest(events) => {
                    self.send_key_events(python_key_events(&events));
                }
                ListKeyInput::Selection(event) => self.send_to_runtime(&ui_value_change_message(event)),
                ListKeyInput::Action(action) => {
                    self.request_list_action(action);
                }
            }
        }
        true
    }

    fn request_list_action(&mut self, target: TargetedAction) {
        if let Err(error) = self.check_list_action(target, None) {
            self.failures
                .record(&self.plugin_id, "UI action refused", &error);
        }
    }

    fn check_list_action(
        &mut self, target: TargetedAction, response_file: Option<&str>,
    ) -> Result<(), String> {
        self.list_action_serial += 1;
        let serial = self.list_action_serial;
        self.runtime.send(&json!({"type": "check_list_action", "serial": serial}))
            .map_err(|error| format!("requesting the list action view failed: {error}"))?;
        self.list_action_checks.insert(serial, ListActionCheck {
            target, response_file: response_file.map(str::to_owned),
        });
        Ok(())
    }

    fn complete_list_action(&mut self, message: &Value) {
        let Some(serial) = message.get("serial").and_then(Value::as_u64) else { return };
        let Some(mut check) = self.list_action_checks.remove(&serial) else { return };
        let event = message.get("tree").filter(|tree| !tree.is_null())
            .ok_or_else(|| "the guest could not provide the list action view".to_owned())
            .and_then(|tree| decode_python_ui_tree_value(tree)
                .map_err(|error| report_ui_decode_error(&self.plugin_id, error).to_string()))
            .and_then(|tree| check.target.resolve(&tree.tree, self.epoch).map_err(|error| error.to_string()))
            .and_then(|event| encode_ui_action(&event, "ui_action").map_err(|error| error.to_string()));
        if let Err(error) = self.runtime.send(&json!({
            "type": "list_action_resolved", "serial": serial, "action": event.as_ref().ok(),
        })) {
            check.reply(Err(error.to_string()));
            self.set_error(error.to_string(), "Could not return the list action result.");
            return;
        }
        let result = event.map(|_| ()).map_err(|error| guest_text::shown(&error));
        if let Err(error) = &result {
            log::info!("plugin UI action refused: {error}");
        }
        check.reply(result);
    }

    /// The sole exception to the normal host-owned Escape rule: the Escape
    /// that caused a declarative TextInput to release focus is delivered back
    /// to its guest so it can leave its local form/search state too.
    pub fn handle_text_input_escape(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        self.send_key_events(python_text_input_escape_events(input.events()))
    }

    fn send_key_events(&mut self, events: Vec<Value>) -> crate::app::view_trait::KeyDisposition {
        if events.is_empty()
            || self.error.is_some()
            || self.runtime.is_finished()
            || self.awaiting_reload_frame
        {
            crate::app::view_trait::KeyDisposition::Passthrough
        } else {
            for event in &events {
                log::info!(
                    "plugin::{}: received key at Python host boundary key={} pressed={}",
                    self.plugin_id,
                    event["key"].as_str().unwrap_or("<missing>"),
                    event["pressed"].as_bool().unwrap_or(false),
                );
            }
            if let Err(error) = self.runtime.send(&json!({
                "type": "key_events",
                "events": events,
            })) {
                self.set_error(error.to_string(), "Could not send keys to the Python runtime.");
            }
            crate::app::view_trait::KeyDisposition::Consumed
        }
    }

    pub fn wants_close(&self) -> bool {
        self.wants_close
    }

    pub fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        let _ = self.try_queue_outbound_event(event);
    }

    pub(crate) fn try_queue_outbound_event(
        &mut self,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), OutboundEventError> {
        cache_python_theme_for_relaunch(&mut self.config, &event);
        match encode_python_host_event(event) {
            Ok(value) => {
                if let Err(error) = self.runtime.send(&value) {
                    // A guest that has exited closed its stdin: that is its
                    // lifecycle (`exited`), not a failure of the guest.
                    if matches!(error, WasmPythonError::StdinClosed) {
                        log::info!(
                            "plugin::{}: host event dropped: the guest has exited",
                            self.plugin_id
                        );
                    } else {
                        self.set_error(error.to_string(), "Could not send a host event to the Python runtime.");
                    }
                    return Err(OutboundEventError::Send(error.to_string()));
                }
            }
            Err(error) => {
                self.set_error(error.to_string(), "Could not encode a host event for the Python runtime.");
                return Err(OutboundEventError::Encode(error.to_string()));
            }
        }
        Ok(())
    }

    pub(crate) fn tool_event_sender(&self) -> crate::host::wasm_python::AppendableStdin {
        self.runtime.stdin.clone()
    }
    pub fn take_pending_commands(&mut self) -> Vec<crate::app::view_trait::ViewCommand> {
        use crate::app::view_trait::ViewCommand;
        let mut commands = Vec::new();
        for (command, proof) in std::mem::take(&mut self.pending_commands) {
            match proof {
                CommandProof::None => {}
                CommandProof::Use(admitted) => {
                    if let Err(refusal) = admitted.commit().map(drop) {
                        let capability = admitted.capability().to_string();
                        self.refuse_consent(&capability, &Value::Null, Some(command), &refusal);
                        continue;
                    }
                    if let ViewCommand::OpenDirectedPipe {
                        request_id,
                        pipe_id,
                        ..
                    } = &command
                    {
                        self.pipe_permits.opening(request_id, pipe_id, admitted);
                    }
                }
                CommandProof::Pipe(generation) => {
                    match self.pipe_permits.commit(generation) {
                        Ok(()) => trace_admission(
                            &self.principal(),
                            crate::app::permissions::Capability::PipeOpen.as_str(),
                            true,
                            "python_connection",
                            &self.launch_admissions,
                            std::time::Instant::now(),
                        ),
                        Err(connections::NotLive::Gone) => {
                            log::info!(
                                "plugin::{}: send on connection {generation} dropped: the connection has closed",
                                self.plugin_id
                            );
                            continue;
                        }
                        Err(connections::NotLive::Withdrawn(refusal)) => {
                            let capability = crate::app::permissions::Capability::PipeOpen;
                            self.refuse_consent(capability.as_str(), &Value::Null, None, &refusal);
                            continue;
                        }
                    }
                }
            }
            commands.push(command);
        }
        commands
    }

    /// Service the guest while the pane is not rendering (stint 0688).
    ///
    /// `ui` used to be the only caller of `drain_runtime`, so a pane in an
    /// inactive context or under an occluded window read nothing back from its
    /// subprocess. That is invisible for anything the guest only says while
    /// being painted, and fatal for anything it says on its own: an assistant
    /// `ToolCall` is written straight into the guest's stdin and answered
    /// straight back out, with no render involved on either side, so every tool
    /// call to a pane that was not painting sat in the decoder channel until
    /// the broker's 30s timeout fired.
    ///
    /// Stint 0759: this now also drives the guest handshake and the
    /// render-admission cycle `ui` used to own exclusively — the initial
    /// `init` send (`ensure_initialized`), then `fire_due_timers`, then
    /// `poll_render`, then the send/drain that flushes `pending_timer_events`
    /// — because a pane that never gets a `ui()` pass at all (opened under a
    /// hidden window, or in a context that never becomes active) otherwise
    /// never even tells the guest its size: the guest's own `init(size,
    /// args)` never runs, `ready` never arrives, and `self.tree` never
    /// leaves `None`. A due `SetTimer` has the same dependency once past
    /// that point. Both used to require a real `ui.available_size()`; a
    /// pane serviced only here gets [`HEADLESS_INIT_VIEWPORT`] instead, and
    /// the ordinary resize path corrects it the moment a real paint happens.
    /// The old restriction against calling `fire_due_timers` here (unbounded
    /// `pending_timer_events` growth) no longer applies: this method now
    /// performs the same send that flushes that queue, so nothing
    /// accumulates. Mirrors `ui`'s finished/error handling so a pane that
    /// exits while parked still stops its scheduler and clears its timers.
    pub fn background_tick(&mut self) {
        let before = self.pending_commands.len();
        if self.error.is_none() && !self.initialized {
            let size = self.viewport_size.unwrap_or(HEADLESS_INIT_VIEWPORT);
            self.ensure_initialized(size);
        }
        self.drain_runtime();
        if self.error.is_none() {
            if !self.runtime.stdin.is_open() {
                self.stop_frame_scheduler();
                // No guest is left to service timers; firing them would
                // send to a dead runtime and misreport a clean exit.
                self.timers.clear();
                self.pending_timer_events.clear();
            } else if self.ready {
                self.fire_due_timers();
                let now = std::time::Instant::now();
                if let Some(frame_id) = self.frame_scheduler.poll_render(now) {
                    let timer_ids = std::mem::take(&mut self.pending_timer_events);
                    match self.runtime.send(&python_render_event(frame_id, timer_ids)) {
                        Ok(()) => self.drain_runtime(),
                        Err(error) => {
                            self.set_error(error.to_string(), "Could not request a background Python render.");
                        }
                    }
                }
            }
        }
        let produced = self.pending_commands.len().saturating_sub(before);
        if produced > 0 {
            log::info!(
                "plugin::{}: serviced {produced} command(s) off screen — pane is not rendering",
                self.plugin_id
            );
        }
    }

    /// Whether [`Self::background_tick`] can currently make progress. Cheap and
    /// non-consuming — the host asks this of every off-screen pane every frame.
    ///
    /// Keep polling through startup and for future timer/render deadlines.
    /// Checking only already-due timers lets an idle hidden host go to sleep
    /// before the deadline, with nothing left to wake it when the timer is due.
    pub fn needs_background_tick(&self) -> bool {
        // Held intake waits for its capacity wake, not for every frame.
        let intake_ready = match self.held_intake {
            Some(_) => self
                .intake_room_freed
                .load(std::sync::atomic::Ordering::Acquire),
            None => self.decoder.has_queued_output(),
        };
        intake_ready
            || self.cli_ops.has_work()
            || self.ai_inflight > 0
            || !self.pending_commands.is_empty()
            || (self.error.is_none()
                && !self.exit_reported
                && !self.wants_close
                && !self.runtime.stdin.is_open())
            || (self.error.is_none()
                && !self.runtime.is_finished()
                && (!self.initialized
                    || !self.ready
                    || self.tree.is_none()
                    || self.awaiting_reload_frame
                    || !self.timers.is_empty()
                    || !self.pending_timer_events.is_empty()
                    || self
                        .frame_scheduler
                        .next_repaint_deadline(std::time::Instant::now())
                        .is_some()))
    }
    pub fn display_name(&self) -> String {
        self.title.clone().unwrap_or_else(|| self.plugin_id.clone())
    }

    pub(crate) fn semantic_state(&self) -> crate::host::pane::SemanticPaneState {
        python_semantic_state(
            self.tree.as_deref(),
            self.epoch,
            &self.list_selections,
        )
    }

    /// Resolve `reference` on the committed tree, after draining what the
    /// guest has already sent so the newest committed frame is the one used.
    pub(crate) fn resolve_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
    ) -> Result<u32, String> {
        let tree = self.committed_tree()?;
        crate::host::node_ref::resolve(&tree.tree, self.epoch, reference)
    }

    fn committed_tree(&mut self) -> Result<Arc<PythonUiTree>, String> {
        self.drain_runtime();
        if let Some(error) = &self.error {
            return Err(format!(
                "plugin {} is in an error state: {error}",
                self.plugin_id
            ));
        }
        if self.awaiting_reload_frame {
            return Err(format!(
                "plugin {} is waiting for its first reloaded view",
                self.plugin_id
            ));
        }
        self.tree.clone().ok_or_else(|| {
            format!(
                "plugin {} has no committed tree (starting or hot reloading); re-read pane state",
                self.plugin_id
            )
        })
    }

    /// Check and deliver a node activation in one step against the committed
    /// tree pane state is served from. An action is written to the guest as
    /// the same `ui_action` message a pointer click sends.
    pub(crate) fn activate_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
        response_file: Option<&str>,
    ) -> Result<Option<crate::host::node_ref::Activation>, crate::host::node_ref::ActivationFailure> {
        use crate::host::node_ref::Activation;
        let tree = self.committed_tree()?;
        let activation = crate::host::node_ref::resolve_activation(
            &tree.tree, self.epoch, reference, &self.list_selections,
        )?;
        match &activation {
            Activation::Action(action) => {
                // A failed send wrote nothing to the guest: a refusal.
                self.runtime
                    .send(&json!({"type": "ui_action", "handler_id": action}))
                    .map_err(|error| {
                        format!(
                            "plugin {}: sending ui_action to the guest failed: {error}",
                            self.plugin_id
                        )
                    })?;
                log::info!(
                    "plugin::{}: emitted UI action at Python host boundary handler={action} (node activation)",
                    self.plugin_id,
                    action = guest_text::shown(action)
                );
            }
            Activation::SelectListItem(click) => {
                self.list_selections.select_by_ref(click, |event| {
                    self.runtime
                        .send(&ui_value_change_message(event))
                        .map_err(|error| {
                            format!(
                                "plugin {}: sending list selection to the guest failed: {error}",
                                self.plugin_id
                            )
                        })
                })?;
            }
            Activation::Fold(click) => {
                self.list_selections.fold_by_ref(click, &tree.tree, |event| {
                    self.runtime
                        .send(&ui_value_change_message(event))
                        .map_err(|error| {
                            format!(
                                "plugin {}: sending list selection to the guest failed: {error}",
                                self.plugin_id
                            )
                        })
                })?;
            }
            Activation::Focus(_) => self.focus_request = Some(*reference),
            Activation::TargetedAction(action) => {
                self.check_list_action(action.clone(), response_file)?;
                return Ok(None);
            }
        }
        Ok(Some(activation))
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
                    self.plugin_id
                );
                None
            }
        }
    }
    pub(crate) fn lifecycle(&self) -> (&'static str, Option<&str>) {
        python_lifecycle(
            self.error.as_deref(),
            self.runtime.is_finished(),
            self.tree.is_some() && !self.awaiting_reload_frame,
        )
    }

    fn record_runtime_stderr(&mut self, stderr: &str) {
        if self.pending_traceback_stderr.is_empty()
            && !stderr.contains("Traceback (most recent call last):")
        {
            return;
        }
        self.pending_traceback_stderr.push_str(stderr);
        self.refresh_guest_error();
    }

    fn refresh_guest_error(&mut self) {
        let Some(raw_exception) =
            pending_traceback_exception(&self.pending_traceback_stderr, self.runtime.is_finished())
        else {
            return;
        };
        // Every stderr chunk re-reads the same exception, so the cut is traced
        // once, when the failed state is entered, not per chunk.
        let (exception, cut_from) =
            guest_text::bound_line(raw_exception, guest_text::MAX_LINE_CHARS);
        if self.error.as_deref() != Some(exception.as_str()) {
            if let Some(from) = cut_from {
                guest_text::trace_truncation(
                    &self.plugin_id,
                    "exception line",
                    from,
                    guest_text::MAX_LINE_CHARS,
                );
            }
            self.failures.record_with_message(
                &self.plugin_id,
                &exception,
                "The Python runtime wrote an exception to stderr.",
                Some(raw_exception),
            );
            self.stop_with_error(exception);
        }
    }

    pub fn has_rendered_tree(&self) -> bool {
        self.tree.is_some()
    }
    #[cfg(test)]
    pub(crate) fn first_frame_phase(&self) -> PythonFramePhase {
        if self.ready {
            PythonFramePhase::Rendering
        } else if self.runtime.has_started() {
            PythonFramePhase::Initializing
        } else {
            PythonFramePhase::Booting
        }
    }
    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    #[cfg(test)]
    pub(crate) fn view_refusal(&self) -> Option<&str> {
        self.failures.latest.as_ref().map(|failure| failure.text.as_str())
    }
    /// Queue `command` as if the current guest had sent it and it passed
    /// admission, without draining it.
    #[cfg(test)]
    pub fn queue_guest_command_for_test(&mut self, command: crate::app::view_trait::ViewCommand) {
        self.pending_commands.push((command, CommandProof::None));
    }
    #[cfg(test)]
    pub fn record_runtime_stderr_for_test(&mut self, stderr: &str) {
        self.record_runtime_stderr(stderr);
    }
    /// Frame-arrival wakes this pane's decoder let ride an already-scheduled
    /// paint (stint 0549). Also reported in the periodic perf line.
    #[cfg(test)]
    pub fn suppressed_wakes(&self) -> u64 {
        self.wake_schedule
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suppressed
    }
    /// Who this guest is, as admission verified it when it started.
    pub(crate) fn origin(&self) -> &crate::host::plugin_admission::GuestOrigin {
        &self.origin
    }

    /// This pane's authority over the permission bridge, from its origin.
    fn permission_ui(&self) -> PermissionUiTrust {
        permission_ui_trust(&self.origin)
    }

    /// [`Self::relaunch`] with a permit for this pane's own tree, for tests
    /// of the runtime. Compiled out of non-test builds.
    #[cfg(test)]
    pub(crate) fn relaunch_for_test(&mut self) -> Result<(), WasmPythonError> {
        self.relaunch_with_basis_for_test(self.origin.basis())
    }

    /// [`Self::relaunch_for_test`] whose new guest starts on `basis`.
    #[cfg(test)]
    pub(crate) fn relaunch_with_basis_for_test(
        &mut self,
        basis: crate::host::plugin_admission::Basis,
    ) -> Result<(), WasmPythonError> {
        let admitted = crate::host::plugin_admission::AdmittedPlugin::with_basis_for_test(
            &self.plugin_id,
            crate::app::registry::ManifestType::Python,
            &self.config.plugin_dir,
            &self.config.entry,
            basis,
        )
        .with_package_for_test(self.origin.package());
        let declarations = self.config.clone();
        self.relaunch(admitted, declarations)
    }

    /// Restart this pane's guest from its files. The permit must name this
    /// pane's own plugin and root; the entry comes from it, so an edited
    /// manifest entry runs the file that was just resolved. `declared` is the
    /// launch config planned from the same manifest the permit's image holds:
    /// the new guest gets its capabilities and hosts, never the old guest's
    /// (stint 1279 A3). Launch-time fields (folders, args, theme) stay.
    pub(crate) fn relaunch(
        &mut self,
        admitted: crate::host::plugin_admission::AdmittedPlugin<'_>,
        declared: PythonLaunchConfig,
    ) -> Result<(), WasmPythonError> {
        if declared.state_scopes != self.config.state_scopes {
            return Err(WasmPythonError::Entry(format!(
                "plugin '{}' changed its [state] scopes; close the pane and open it again",
                self.plugin_id
            )));
        }
        if admitted.kind() != crate::app::registry::ManifestType::Python
            || admitted.owner() != self.origin.owner()
            || admitted.root() != self.origin.root()
        {
            return Err(WasmPythonError::Entry(format!(
                "reload of '{}' was admitted for another plugin ({} at {})",
                self.plugin_id,
                admitted.owner(),
                admitted.entry().display()
            )));
        }
        let start = admitted.commit();
        let origin = start.origin.clone();
        // Applied only once the new guest runs: a failed start keeps the old
        // guest with its own declarations.
        let mut config = self.config.clone();
        config.module_name = origin
            .entry()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("main")
            .to_string();
        config.entry = origin.entry().to_path_buf();
        config.declared_capabilities = declared.declared_capabilities;
        config.capabilities = declared.capabilities;
        config.allowed_hosts = declared.allowed_hosts;
        // Drop the old decoder (closes its stdout, joins the thread) before the
        // old runtime is replaced, then bind a fresh decoder to the new
        // runtime's stdout. The shared repaint hook carries over so the new
        // decoder can wake the paint loop immediately; the published wake
        // schedule is cleared with the frame scheduler it describes, so the
        // fresh decoder wakes for the relaunched plugin's first frames.
        let mut runtime = WasmPythonRuntime::launch_with_stdout(
            &config,
            origin.image().dir(),
            DrainableOutput::live_stdout(),
        )?;
        self.config = config;
        if let Some((pane_id, _)) = self.pane_owner {
            runtime.set_pane_id(pane_id);
        }
        drop(start);
        *self.wake_schedule.lock().unwrap_or_else(|e| e.into_inner()) =
            WakeScheduleState::default();
        self.decoder = PythonOutputDecoder::spawn(
            &runtime,
            self.plugin_id.clone(),
            self.repaint.clone(),
            self.wake_schedule.clone(),
        );
        let old_runtime = std::mem::replace(&mut self.runtime, runtime);
        drop(old_runtime);
        // The restarted guest knows none of these request ids: kill what is
        // running and forget what is waiting for approval.
        // Every entry that leaves the service retires its ask, so an empty
        // service owns no open ask.
        if self.cli_ops.has_work() {
            self.with_cli_service(|service, who, env| {
                service.retire(who, env, "runtime relaunched")
            });
        }
        self.retire_consent_asks();
        // The old guest's pipe registrations end with it; the host retires
        // the pipes themselves and tells their peers (stint 1681).
        self.pipes.close_all();
        self.pipe_permits.clear();
        // A pick the old guest opened answers nobody: a fresh channel drops
        // its outcome, and the paths it picked are not the new guest's.
        (self.picker_tx, self.picker_rx) = std::sync::mpsc::channel();
        self.granted_fs_roots.clear();
        // Commands the old guest queued but the host has not drained would be
        // stamped as the new guest's at drain time; they have no requester
        // left, so they are dropped here, where the guest is replaced.
        if self.held_intake.take().is_some() {
            log::info!(
                "plugin::{}: relaunch dropped the old guest's open request waiting for room",
                self.plugin_id
            );
        }
        let dropped = std::mem::take(&mut self.pending_commands);
        if !dropped.is_empty() {
            let verbs: Vec<&str> = dropped.iter().map(|(c, _)| c.verb()).collect();
            log::info!(
                "plugin::{}: relaunch dropped {} command(s) the old guest queued: {verbs:?}",
                self.plugin_id,
                dropped.len()
            );
        }
        // An MCP connection's admission ends with the guest that got it, so
        // the connection does too: the new guest connects for itself. A fresh
        // channel drops what the old servers had sent.
        for server_id in self.mcp_connections.close_all() {
            log::info!(
                "plugin::{}: relaunch closed the old guest's MCP connection {}",
                self.plugin_id,
                guest_text::shown(&server_id)
            );
        }
        self.mcp_held = None;
        (self.mcp_tx, self.mcp_rx) = crate::host::mcp_client::inbound_channel();
        self.awaiting_reload_frame = true;
        self.pending_trees.clear();
        self.last_unexpected_tree_at = None;
        self.initialized = false;
        self.state_saves.clear();
        self.state_save_history.clear();
        self.resolved_state_save_receipts.clear();
        self.highest_state_save_id = None;
        (self.state_save_tx, self.state_save_rx) = crate::app::ui_mailbox::UiMailbox::channel(
            Arc::new(StateSaveWake(Arc::clone(&self.repaint))),
            "plugin_state_save",
        );
        self.deferred_state_notices.clear();
        self.presence = PanePresence::default();
        self.ready = false;
        self.frame_scheduler.reset(std::time::Instant::now());
        self.error = None;
        self.failures.begin_reload();
        self.exit_reported = false;
        self.dropped_after_fatal = None;
        self.pending_traceback_stderr.clear();
        self.wants_close = false;
        self.timers.clear();
        self.pending_timer_events.clear();
        self.viewport_size = None;
        // A fresh runtime is a fresh stderr stream: carrying the old guest's
        // half-line or traceback state into it would misclassify the new
        // guest's first lines.
        self.stderr_classifier = GuestStderrClassifier::new();
        self.unhandled_warned_at.clear();
        self.announced_permission_read = false;
        self.launch_admissions = LaunchAdmissionMemo::default();
        // The new guest is who its own permit says it is.
        self.origin = origin;
        // A new guest gets a new epoch: every ref read from the old tree is
        // stale from here on, and a pending focus request with it.
        self.epoch = uuid::Uuid::new_v4().as_u128();
        // The kept view paints with its own selections until the first new frame.
        self.list_action_checks.clear();
        self.focus_request = None;
        if let Some(dropped) = self.pending_click_carry.take() {
            // A pointer sample aimed at the old guest's layout: the layout is
            // gone after relaunch, so it is dropped loudly, never replayed.
            log::error!(
                "plugin::{}: dropping pending pane click across hot-reload relaunch (pos={:?})",
                self.plugin_id,
                dropped.pos
            );
        }
        log::info!(
            "plugin::{}: relaunched CPython WASM runtime",
            self.plugin_id
        );
        Ok(())
    }
}

fn encode_python_host_event(
    event: plexi_protocol::PlexiEvent,
) -> Result<Value, serde_json::Error> {
    serde_json::to_value(event)
}

/// One control event as the stdin line the guest reads.
fn control_line(event: plexi_protocol::PlexiEvent) -> Result<Vec<u8>, String> {
    let mut line = serde_json::to_vec(&encode_python_host_event(event).map_err(|e| e.to_string())?)
        .map_err(|error| error.to_string())?;
    line.push(b'\n');
    Ok(line)
}

fn control_line_len(event: plexi_protocol::PlexiEvent) -> usize {
    control_line(event).map_or(usize::MAX, |line| line.len())
}

/// Room for the answer to open request `request_id` for `pipe_id`: the
/// longest `DirectedPipeOpened` or `DirectedPipeOpenRefused` it can get.
fn answer_room(request_id: &str, pipe_id: &str) -> usize {
    let opened = control_line_len(plexi_protocol::PlexiEvent::DirectedPipeOpened {
        request_id: request_id.to_string(),
        pipe_id: pipe_id.to_string(),
        generation: u64::MAX,
    });
    plexi_protocol::PipeOpenRefusal::ALL
        .into_iter()
        .map(|reason| {
            control_line_len(plexi_protocol::PlexiEvent::DirectedPipeOpenRefused {
                request_id: request_id.to_string(),
                pipe_id: pipe_id.to_string(),
                reason,
            })
        })
        .fold(opened, usize::max)
}

/// Test hook: the room an open request holds when admitted with close room.
#[cfg(test)]
pub(crate) fn open_room_for_test(request_id: &str, pipe_id: &str) -> usize {
    answer_room(request_id, pipe_id) + close_room(pipe_id)
}

/// Room for the longest `PipeClosed` of a connection named `pipe_id`.
fn close_room(pipe_id: &str) -> usize {
    plexi_protocol::PipeCloseReason::ALL
        .into_iter()
        .map(|reason| {
            control_line_len(plexi_protocol::PlexiEvent::PipeClosed {
                pipe_id: pipe_id.to_string(),
                generation: u64::MAX,
                reason,
            })
        })
        .max()
        .unwrap_or(usize::MAX)
}

fn python_semantic_state(
    tree: Option<&PythonUiTree>,
    epoch: u128,
    list_selections: &ListSelections,
) -> crate::host::pane::SemanticPaneState {
    let Some(tree) = tree else {
        return crate::host::pane::SemanticPaneState::empty("python-wasm");
    };
    let mut state =
        crate::host::pane::SemanticPaneState::from_wasm_tree(&tree.tree, epoch, list_selections);
    state.runtime_kind = "python-wasm".to_string();
    state.expose_canvas_commands(&tree.tree);
    for node in &mut state.nodes {
        let Ok(id) = node.id.parse::<u32>() else {
            continue;
        };
        if node.role == "canvas" {
            let fit = tree.canvas_fits.get(&id).copied().unwrap_or_default();
            let fit = match fit {
                super::wasm_render::CanvasFit::Fill => "fill",
                super::wasm_render::CanvasFit::Contain => "contain",
            };
            node.value = Some(format!(
                "{} fit={fit}",
                node.value.as_deref().unwrap_or("canvas")
            ));
        }
    }
    state
}

/// Stint 0417: CPython-in-WASI prints `Could not find platform dependent
/// libraries <exec_prefix>` to stderr on every guest boot even when the
/// runtime starts and runs fine — WASI has no real filesystem layout for
/// CPython's `sysconfig` probe to find. Logging that line at ERROR trains
/// agents and humans to ignore real guest tracebacks in the same stream, so
/// it is demoted to DEBUG per line.
const BENIGN_WASI_STARTUP_SUBSTRINGS: &[&str] = &["Could not find platform dependent libraries"];
const TRACEBACK_HEADER: &str = "Traceback (most recent call last):";
/// The two sentences CPython prints between a chained pair of tracebacks.
/// Each is followed by a fresh `Traceback` header, so they close the block
/// they follow rather than continuing it.
const TRACEBACK_CHAIN_SEPARATORS: &[&str] = &[
    "During handling of the above exception, another exception occurred:",
    "The above exception was the direct cause of the following exception:",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestStderrKind {
    BenignWasiStartup,
    Payload,
    TracebackHeader,
    TracebackFrame,
    TracebackChainSeparator,
    /// The line carrying the exception type and message — what a reader is
    /// actually looking for, and the only kind that gets the `exception:`
    /// marker in the log.
    TracebackException,
    /// Continuation lines of a multi-line exception message. Attributed to
    /// the exception but deliberately not marked as one: an exception has
    /// exactly one `exception:` line, however many lines its message spans.
    TracebackExceptionDetail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GuestStderrRecord {
    kind: GuestStderrKind,
    line: String,
}

/// Longest unterminated stderr fragment held back waiting for its newline.
const MAX_BUFFERED_STDERR_LINE: usize = 64 * 1024;

/// Where the stderr stream currently sits inside a CPython traceback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TracebackState {
    Outside,
    /// Inside the indented frame block that follows a `Traceback` header.
    Frames,
    /// Past the exception line, consuming the rest of its message.
    ExceptionMessage,
}

/// Classifies a guest's stderr into one host log record per line.
///
/// Streaming and stateful on purpose. `drain_stderr` hands back whatever bytes
/// happen to have arrived, so a single traceback routinely spans several
/// drains and a drain can even split a line mid-way. Any rule that reads a
/// drain as a self-contained block — "the exception is the last line I can
/// see" — therefore marks whichever frame line ended the *chunk*, and the real
/// exception arrives later unmarked. Roles are decided from each line's own
/// shape against carried-over state instead: a frame line is indented, an
/// exception line is not, which is what structurally distinguishes them.
struct GuestStderrClassifier {
    /// Bytes after the last newline, held until the rest of the line arrives.
    partial: String,
    state: TracebackState,
}

impl GuestStderrClassifier {
    fn new() -> Self {
        Self {
            partial: String::new(),
            state: TracebackState::Outside,
        }
    }

    /// Classify every complete line in `chunk`, holding back a trailing
    /// unterminated one for the next drain.
    fn push(&mut self, chunk: &str) -> Vec<GuestStderrRecord> {
        self.partial.push_str(chunk);
        let mut records = Vec::new();
        while let Some(newline) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=newline).collect();
            if let Some(record) = self.classify(line.trim_end()) {
                records.push(record);
            }
        }
        // A guest writing without newlines must not buffer forever: flush the
        // oversized fragment as its own record rather than holding the log
        // hostage to a line that never terminates.
        if self.partial.len() > MAX_BUFFERED_STDERR_LINE {
            records.extend(self.flush());
        }
        records
    }

    /// Emit the buffered unterminated line. Called once the guest is gone, so
    /// a crash whose last line lacks a trailing newline is still reported.
    fn flush(&mut self) -> Option<GuestStderrRecord> {
        let line = std::mem::take(&mut self.partial);
        self.classify(line.trim_end())
    }

    fn classify(&mut self, line: &str) -> Option<GuestStderrRecord> {
        if line.trim().is_empty() {
            // A blank line closes a traceback block — CPython separates a
            // chained traceback from the next with one. It carries nothing a
            // reader needs, so it steers state and is never logged.
            if self.state == TracebackState::ExceptionMessage {
                self.state = TracebackState::Outside;
            }
            return None;
        }
        let trimmed = line.trim();
        let indented = line.starts_with([' ', '\t']);
        let kind = if BENIGN_WASI_STARTUP_SUBSTRINGS
            .iter()
            .any(|needle| trimmed.contains(needle))
        {
            GuestStderrKind::BenignWasiStartup
        } else if trimmed == TRACEBACK_HEADER {
            self.state = TracebackState::Frames;
            GuestStderrKind::TracebackHeader
        } else if TRACEBACK_CHAIN_SEPARATORS.contains(&trimmed) {
            self.state = TracebackState::Outside;
            GuestStderrKind::TracebackChainSeparator
        } else {
            match self.state {
                // The frame block ends at the first line that is not indented,
                // and in CPython's format that line is the exception. Shape,
                // not position: `File "x.py", line 1, in f` and the source and
                // caret lines under it are indented, `RuntimeError: boom` is
                // not — which also lands a bare `KeyboardInterrupt` correctly.
                TracebackState::Frames if !indented => {
                    self.state = TracebackState::ExceptionMessage;
                    GuestStderrKind::TracebackException
                }
                TracebackState::Frames => GuestStderrKind::TracebackFrame,
                TracebackState::ExceptionMessage => GuestStderrKind::TracebackExceptionDetail,
                // A compile-time `SyntaxError` has no `Traceback` header at
                // all: it opens straight into an indented `File` line. Keying
                // on the frame shape picks that up, and picks a traceback up
                // mid-stream if its header was already consumed.
                TracebackState::Outside if indented && is_traceback_frame_line(trimmed) => {
                    self.state = TracebackState::Frames;
                    GuestStderrKind::TracebackFrame
                }
                TracebackState::Outside => GuestStderrKind::Payload,
            }
        };
        Some(GuestStderrRecord {
            kind,
            line: trimmed.to_string(),
        })
    }
}

/// `File "<path>", line <n>[, in <name>]` — the one shape every CPython
/// traceback frame opens with, quoted path or angle-bracketed frozen module.
fn is_traceback_frame_line(trimmed: &str) -> bool {
    trimmed.starts_with("File ") && trimmed.contains(", line ")
}

/// Liveness has exactly one authoritative source: the runtime thread. A
/// committed tree only refines a live guest into starting vs running — it must
/// never decide dead vs alive, or a guest that dies after its first frame
/// keeps reporting `running` from its stale tree.
fn python_lifecycle(
    error: Option<&str>,
    runtime_finished: bool,
    has_frame: bool,
) -> (&'static str, Option<&str>) {
    match (error, runtime_finished, has_frame) {
        (Some(error), _, _) => ("failed", Some(error)),
        (None, true, _) => ("exited", None),
        (None, false, true) => ("running", None),
        (None, false, false) => ("starting", None),
    }
}

/// Extract the useful final exception line from accumulated traceback stderr.
/// The full stderr remains in the host log; this compact line is what the
/// failed pane and pane-state callers should lead with. While the guest is
/// alive only complete lines count — `DrainableOutput` may split a line across
/// drains; once the runtime has exited the buffer is final as-is.
fn pending_traceback_exception(buffer: &str, runtime_finished: bool) -> Option<&str> {
    let complete = if runtime_finished {
        buffer
    } else {
        &buffer[..=buffer.rfind('\n')?]
    };
    traceback_exception_line(complete)
}

/// The last exception-record line following a traceback header wins: chained
/// tracebacks ("During handling of the above exception, ...") put the
/// authoritative exception at the end.
fn traceback_exception_line(stderr: &str) -> Option<&str> {
    let mut after_header = false;
    let mut exception = None;
    for line in stderr.lines() {
        if line.starts_with("Traceback (most recent call last):") {
            after_header = true;
        } else if after_header && is_exception_record_line(line) {
            exception = Some(line.trim_end());
        }
    }
    exception
}

/// A Python exception record prints unindented as `Name: message` or a bare
/// `Name`, where `Name` is a (dotted) identifier. Frame lines are indented,
/// and chaining prose ("During handling of the above exception, ...") has
/// spaces before any colon, so neither can match.
fn is_exception_record_line(line: &str) -> bool {
    if line.starts_with(char::is_whitespace) {
        return false;
    }
    let head = line.split(':').next().unwrap_or_default();
    let mut chars = head.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

fn python_key_name(key: egui::Key) -> String {
    super::wasm_pane::canonical_key_name(key)
}

fn python_key_name_for_event(key: egui::Key, modifiers: egui::Modifiers) -> String {
    if key == egui::Key::Num8
        && modifiers.shift
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.command
    {
        "*".to_string()
    } else {
        python_key_name(key)
    }
}

fn python_key_events(events: &[egui::Event]) -> Vec<Value> {
    let has_key_asterisk = events.iter().any(|ev| {
        matches!(
            ev,
            egui::Event::Key { key, modifiers, .. }
                if python_key_name_for_event(*key, *modifiers) == "*"
        )
    });
    let mut out = Vec::new();
    for event in events {
        match event {
            egui::Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } => {
                // Command chords are host input, never guest input. This matches
                // the WASM runtime and remains a defense-in-depth guard if host
                // routing order changes. Bare Escape is also reserved for the host
                // CloseView binding; forwarding it would let `handle_key` claim it.
                if modifiers.command || *key == egui::Key::Escape {
                    continue;
                }
                out.push(json!({
                    "key": python_key_name_for_event(*key, *modifiers),
                    "pressed": pressed,
                    "modifiers": {
                        "ctrl": modifiers.ctrl,
                        "shift": modifiers.shift,
                        "alt": modifiers.alt,
                        "meta": modifiers.mac_cmd || modifiers.command,
                    }
                }));
            }
            egui::Event::Text(t) if t == "*" && !has_key_asterisk => {
                for pressed in [true, false] {
                    out.push(json!({
                        "key": "*",
                        "pressed": pressed,
                        "modifiers": {
                            "ctrl": false,
                            "shift": false,
                            "alt": false,
                            "meta": false,
                        }
                    }));
                }
            }
            _ => {}
        }
    }
    out
}

/// Encode only a physical, unmodified Escape press for the TextInput
/// focus-loss handoff. Keeping this separate from [`python_key_events`] makes
/// the host CloseView reservation the normal bridge contract.
fn python_text_input_escape_events(events: &[egui::Event]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| {
            let egui::Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } = event
            else {
                return None;
            };
            (*key == egui::Key::Escape && *pressed && modifiers.is_none()).then(|| {
                json!({
                    "key": "escape",
                    "pressed": true,
                    "modifiers": {"ctrl": false, "shift": false, "alt": false, "meta": false}
                })
            })
        })
        .collect()
}

fn scheduler_repaint_after(mode: Option<&str>, fps: Option<u64>) -> std::time::Duration {
    match mode {
        Some("continuous") => {
            let fps = fps.unwrap_or(60).clamp(1, 240);
            std::time::Duration::from_nanos(1_000_000_000 / fps)
        }
        _ => std::time::Duration::from_millis(16),
    }
}

/// Stint 0759: the size `LivePythonPane::background_tick` hands the guest's
/// `init` handshake when the pane has never been painted (no real
/// `ui.available_size()` exists yet) and no prior viewport size is cached.
/// Arbitrary but valid per [`valid_python_viewport`] — the guest needs *a*
/// size to lay out its first view, and the ordinary resize path corrects it
/// the instant the pane is actually painted.
const HEADLESS_INIT_VIEWPORT: (f32, f32) = (800.0, 600.0);

fn valid_python_viewport(width: f32, height: f32) -> bool {
    width.is_finite() && height.is_finite() && width > 1.0 && height > 1.0
}

fn advance_fixed_deadline(
    deadline: std::time::Instant,
    interval: std::time::Duration,
    now: std::time::Instant,
) -> std::time::Instant {
    let mut next = deadline + interval;
    if next <= now {
        let missed = now.duration_since(next).as_nanos() / interval.as_nanos() + 1;
        let missed = u32::try_from(missed).unwrap_or(u32::MAX);
        next = next
            .checked_add(interval * missed)
            .unwrap_or(now + interval);
    }
    next
}

fn python_render_event(frame_id: u64, timer_ids: Vec<String>) -> Value {
    json!({
        "type": "render",
        "frame_id": frame_id,
        "timer_ids": timer_ids,
    })
}

fn commit_python_frame(
    scheduler: &mut PythonFrameScheduler,
    pending_trees: &mut HashMap<u64, Arc<PythonUiTree>>,
    visible_tree: &mut Option<Arc<PythonUiTree>>,
    visible_tree_seq: &mut u64,
    frame_id: u64,
) -> Option<std::time::Instant> {
    let sent_at = scheduler.complete_frame(frame_id)?;
    if let Some(tree) = pending_trees.remove(&frame_id) {
        *visible_tree = Some(tree);
        *visible_tree_seq += 1;
    }
    Some(sent_at)
}

#[cfg(test)]
use super::wasm_pane::resolve_jailed_path;
use super::wasm_pane::{canonicalize_picked_path, resolve_plugin_fs_path};

/// Extract the payload of a `file_write` message: binary via `content_b64`
/// (base64, the binary-safe bridge encoding) or text via `content`. Exactly one
/// must be present; both silent-empty fallbacks and oversize payloads are
/// rejected with named errors.
fn decode_file_write_content(message: &Value) -> Result<Vec<u8>, String> {
    let bytes = match (
        message.get("content_b64").and_then(Value::as_str),
        message.get("content").and_then(Value::as_str),
    ) {
        (Some(_), Some(_)) => {
            return Err("file_write carries both content and content_b64; send exactly one".into())
        }
        (Some(b64), None) => BASE64
            .decode(b64)
            .map_err(|error| format!("file_write content_b64 is not valid base64: {error}"))?,
        (None, Some(text)) => text.as_bytes().to_vec(),
        (None, None) => {
            return Err("file_write missing content (text) or content_b64 (binary)".into())
        }
    };
    if bytes.len() > crate::host::MAX_FILE_IO_BYTES {
        return Err(format!(
            "file_write payload is {} bytes, over the {}-byte per-call file I/O limit",
            bytes.len(),
            crate::host::MAX_FILE_IO_BYTES
        ));
    }
    Ok(bytes)
}

fn follow_work_enabled() -> bool {
    crate::release::feature_enabled(crate::release::ReleaseFeature::FollowWork)
}

/// The fields of an agent tree row a guest may see (stint 2200). Anything
/// else the host's snapshot carries stays in the host.
const AGENT_TREE_ROW_FIELDS: [&str; 14] = [
    "pane_id",
    "parent_pane_id",
    "role",
    "title",
    "state",
    "rollup",
    "live",
    "turn",
    "work_ref",
    "owner",
    "summary",
    "artifact",
    "question",
    "attention",
];

/// The `agent_tree_result` for a host snapshot
/// (`PlexiApp::agent_tree_snapshot`): declared row fields only, and a row
/// without a pane id is dropped.
fn agent_tree_reply(snapshot: &Value) -> Value {
    if snapshot.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = snapshot
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the agent tree is not available");
        return json!({"type": "agent_tree_result", "error": error});
    }
    let rows: Vec<Value> = snapshot
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|row| row.get("pane_id").and_then(Value::as_u64).is_some())
        .map(|row| {
            AGENT_TREE_ROW_FIELDS
                .iter()
                .filter_map(|key| row.get(*key).map(|value| (key.to_string(), value.clone())))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
        .collect();
    json!({
        "type": "agent_tree_result",
        "context_id": snapshot.get("context_id").cloned().unwrap_or(Value::Null),
        "rows": rows,
    })
}

/// Default tail window for a `read_host_log` request: the last 256 KiB. Bounded
/// so a multi-megabyte channel log never crosses the JSON bridge whole; the
/// logs view renders far fewer lines than this holds.
const DEFAULT_HOST_LOG_TAIL_BYTES: usize = 256 * 1024;

/// Read the tail of the host channel log for the capability-gated
/// `read_host_log` effect (stint 0444). Seeks to the last `max_bytes` and drops
/// the partial leading line so the plugin only ever parses whole records. Returns
/// a typed error string (never an empty success) when the log cannot be reached
/// so the plugin can render the failure instead of a blank pane.
fn read_host_log_tail(path: &Path, max_bytes: usize) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("stat {}: {error}", path.display()))?
        .len();
    let max = max_bytes as u64;
    let trimmed_partial = len > max;
    if trimmed_partial {
        file.seek(SeekFrom::End(-(max as i64)))
            .map_err(|error| format!("seek {}: {error}", path.display()))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if trimmed_partial {
        if let Some(newline) = text.find('\n') {
            text.drain(..=newline);
        }
    }
    Ok(text)
}

/// Manifest capability a Python guest must declare before the host executes
/// this bridge command. `None` = ungated. Python grants are manifest membership
/// (`LivePythonPane::has_capability`), not WIT session prompts (#2641).
fn required_capability_for_python_plugin_command(
    command: &crate::app::view_trait::ViewCommand,
) -> Option<&'static str> {
    use crate::app::permissions::Capability;
    use crate::app::view_trait::ViewCommand;
    match command {
        ViewCommand::SpawnView { .. } => Some(Capability::SpawnView.as_str()),
        ViewCommand::SpawnPane { .. } => Some(Capability::PanesSpawn.as_str()),
        ViewCommand::ForwardPaneRequest {
            request: plexi_protocol::HostRequest::FocusPane { .. },
            ..
        } => Some(Capability::PanesControl.as_str()),
        ViewCommand::FocusAgentPane { .. } => Some(Capability::AgentsFollow.as_str()),
        ViewCommand::ShowNotification { .. } => Some(consent::NOTIFY),
        // Dispatch refuses both anyway: the bridge names no sending pane (stint 1277).
        ViewCommand::InsertPathToken { .. } | ViewCommand::RequestCommandPreview { .. } => {
            Some(Capability::TerminalBindings.as_str())
        }
        // Pipes reach other panes: both directed-pipe effects need `pipe.open`.
        ViewCommand::OpenDirectedPipe { .. } | ViewCommand::DeliverPipeMessage { .. } => {
            Some(Capability::PipeOpen.as_str())
        }
        _ => None,
    }
}

/// Manifest-membership grant check shared by `LivePythonPane::has_capability`
/// and its tests.
fn manifest_declares(capabilities: &[String], capability: &str) -> bool {
    capabilities.iter().any(|item| item == capability)
}

/// Runtime capability check against the launch snapshot, traced with the
/// requesting principal.
/// How often a run of demoted repeats reports its count while it continues.
const ADMISSION_REPEAT_SUMMARY_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// One (principal, capability) whose identical allows are being demoted.
struct AdmissionRun {
    /// The exact line last traced at info: every printed field.
    line: String,
    /// Identical repeats logged at debug since that info line.
    suppressed: u64,
    last_info: std::time::Instant,
}

impl AdmissionRun {
    fn summarize(&mut self, now: std::time::Instant) {
        if self.suppressed > 0 {
            crate::broker::gate::trace_gate(format!(
                "admission: repeated {} times since the last trace: {}",
                self.suppressed, self.line
            ));
        }
        self.suppressed = 0;
        self.last_info = now;
    }
}

/// Launch-set admissions traced for one pane runtime (stint 1386). A plugin
/// that re-checks the same capability on every poll (the Logs view, once a
/// second) would otherwise write one identical `admission:` line per poll,
/// and that line is the only record of a launch-set admission. So only an
/// identical allow of a non-sensitive capability drops to debug, and the
/// count of what was dropped is traced at info when the run ends (the line
/// changes, the pane closes or relaunches) and at most once a minute while it
/// continues.
#[derive(Default)]
struct LaunchAdmissionMemo(std::cell::RefCell<HashMap<(String, String), AdmissionRun>>);

impl LaunchAdmissionMemo {
    fn next_summary_deadline(&self) -> Option<Instant> {
        self.0
            .borrow()
            .values()
            .filter(|run| run.suppressed > 0)
            .map(|run| run.last_info + ADMISSION_REPEAT_SUMMARY_EVERY)
            .min()
    }

    /// Write the count of every run whose minute is up. Called from the
    /// runtime's servicing tick, so a plugin that stops polling still has its
    /// repeats counted.
    fn summarize_due(&self, now: std::time::Instant) {
        for run in self.0.borrow_mut().values_mut() {
            if run.suppressed > 0
                && now.saturating_duration_since(run.last_info) >= ADMISSION_REPEAT_SUMMARY_EVERY
            {
                run.summarize(now);
            }
        }
    }

    /// Write every pending count now. The quit path calls this explicitly:
    /// `exit_host` ends in `_exit`, which skips `Drop`.
    fn flush(&self, now: std::time::Instant) {
        for run in self.0.borrow_mut().values_mut() {
            run.summarize(now);
        }
    }
}

impl Drop for LaunchAdmissionMemo {
    fn drop(&mut self) {
        self.flush(std::time::Instant::now());
    }
}

/// Why no Python plugin can call AI now: the `plugin_ai` experiment is off.
fn plugin_ai_blocked() -> Result<(), String> {
    let feature = crate::release::ReleaseFeature::PluginAi;
    if crate::release::feature_enabled(feature) {
        return Ok(());
    }
    // The caller traces it, at most once a window.
    Err(crate::release::feature_unavailable_text(feature))
}

/// A finished `ai_query` worker call, bound to the guest that asked.
struct AiCompletion {
    /// `LivePythonPane::epoch` when the call was dispatched.
    epoch: u128,
    call: super::plugin_ai_query::CallId,
    /// The guest's own id for the call; reply data only.
    request_id: String,
    response: crate::plexi_ai::broker::AiBrokerResponse,
}

/// The guest's own id for an `ai_query`; reply data only.
fn ai_request_id(message: &Value) -> &str {
    message
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// An `ai_query` message parsed for the broker. `messages` is a list of
/// `{role, content}` string pairs; the call runs on `[agents.default]`.
fn python_ai_query(
    plugin_id: &str,
    message: &Value,
) -> Result<super::plugin_ai_query::PluginAiQuery, String> {
    let field = |key: &str| message.get(key).and_then(Value::as_str).unwrap_or_default();
    let Some(items) = message.get("messages").and_then(Value::as_array) else {
        return Err("ai.query: messages must be a list of {role, content}".to_string());
    };
    let messages = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let text = |key: &str| item.get(key).and_then(Value::as_str).map(str::to_string);
            match (text("role"), text("content")) {
                (Some(role), Some(content)) => Ok(plexi_protocol::AiMessage { role, content }),
                _ => Err(format!(
                    "ai.query: messages[{index}] needs string role and content"
                )),
            }
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(super::plugin_ai_query::PluginAiQuery {
        plugin_id: plugin_id.to_string(),
        system: field("system").to_string(),
        messages,
    })
}

/// Launch-set admission.
fn launch_set_admits(
    principal: &crate::broker::principal::Principal,
    launch_set: &[String],
    capability: &str,
    memo: &LaunchAdmissionMemo,
    now: std::time::Instant,
) -> bool {
    let admitted = manifest_declares(launch_set, capability);
    trace_admission(principal, capability, admitted, "python_launch_set", memo, now);
    admitted
}

/// Trace one admission decided without a new broker record. Denials,
/// sensitive capabilities and every changed line trace at info; an identical
/// repeat of a non-sensitive allow at debug.
fn trace_admission(
    principal: &crate::broker::principal::Principal,
    capability: &str,
    admitted: bool,
    mechanism: &str,
    memo: &LaunchAdmissionMemo,
    now: std::time::Instant,
) {
    let trace = crate::broker::principal::AdmissionTrace {
        principal,
        effect: capability,
        resource_class: "capability",
        decision: if admitted { "allow" } else { "deny" },
        mechanism,
        call_id: "",
        outcome_ref: "",
    };
    let line = trace.line();
    // An unknown capability name counts as sensitive: never demoted.
    let demotable = admitted
        && crate::app::permissions::Capability::try_from(capability)
            .is_ok_and(|capability| !capability.is_sensitive());
    let mut runs = memo.0.borrow_mut();
    let key = (principal.to_string(), capability.to_string());
    // Only a demotable allow may hold an entry, so the map is bounded by the
    // non-sensitive capabilities in the launch set, whatever names a guest
    // asks about.
    if !demotable {
        if let Some(mut run) = runs.remove(&key) {
            run.summarize(now);
        }
        trace.emit();
        return;
    }
    match runs.get_mut(&key) {
        Some(run) if run.line == line => {
            run.suppressed += 1;
            if now.saturating_duration_since(run.last_info) >= ADMISSION_REPEAT_SUMMARY_EVERY {
                run.summarize(now);
            } else {
                trace.emit_repeat();
            }
        }
        previous => {
            if let Some(run) = previous {
                run.summarize(now);
            }
            trace.emit();
            runs.insert(
                key,
                AdmissionRun {
                    line,
                    suppressed: 0,
                    last_info: now,
                },
            );
        }
    }
}

/// A plugin's notification title and body reach the notification card, the
/// event log and `plexi.log`: made safe where they arrive (stint 1344). The id
/// is a key the host echoes back to the plugin, so it stays as sent and is
/// escaped only where it is logged.
fn sanitize_guest_notification(plugin_id: &str, command: &mut crate::app::view_trait::ViewCommand) {
    if let crate::app::view_trait::ViewCommand::ShowNotification { title, body, .. } = command {
        *title = guest_text::guest_line(
            plugin_id,
            "notification title",
            title,
            guest_text::MAX_TITLE_CHARS,
        );
        *body = guest_text::guest_paragraph(
            plugin_id,
            "notification body",
            body,
            guest_text::MAX_LINE_CHARS,
        );
    }
}

fn plugin_command_from_python_message(
    plugin_id: &str,
    message: &Value,
) -> Result<Option<crate::app::view_trait::ViewCommand>, String> {
    use crate::app::view_trait::ViewCommand;
    let text = |key: &str| {
        message
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let Some(message_type) = message.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    if message_type == "show_notification" {
        const UNSUPPORTED: &[&str] = &[
            "kind",
            "options",
            "input_prompt",
            "required",
            "scope",
            "image_inline",
            "image_pipe_id",
            "timeout_secs",
            "on_dismiss",
        ];
        let rich_fields: Vec<&str> = UNSUPPORTED
            .iter()
            .copied()
            .filter(|field| {
                message
                    .as_object()
                    .is_some_and(|object| object.contains_key(*field))
            })
            .collect();
        if !rich_fields.is_empty() {
            return Err(format!(
                "show_notification supports title and body only; unsupported field(s): {}",
                rich_fields.join(", ")
            ));
        }
    }
    // Typed parse: a send names the connection generation and an open carries
    // its request id; the older name-only shapes are rejected (stint 1681).
    match message_type {
        "pipe_send" | "pipe_open_directed" => {
            let request = serde_json::from_value::<plexi_protocol::HostRequest>(message.clone())
                .map_err(|error| {
                    format!(
                        "{message_type} needs a connection generation (pipe_send) or a request id (pipe_open_directed): {error}"
                    )
                })?;
            return match request {
                plexi_protocol::HostRequest::PipeSend {
                    generation,
                    payload,
                } => Ok(Some(ViewCommand::DeliverPipeMessage {
                    sender_pane_id: 0,
                    generation,
                    payload,
                    emitter: None,
                })),
                plexi_protocol::HostRequest::PipeOpenDirected {
                    request_id,
                    pipe_id,
                    target_pane_id,
                } => Ok(Some(ViewCommand::OpenDirectedPipe {
                    sender_pane_id: 0,
                    request_id,
                    pipe_id,
                    target_pane_id,
                    emitter: None,
                    admission: None,
                })),
                other => Err(format!("{message_type} parsed as {other:?}")),
            };
        }
        _ => {}
    }
    let command = (|| match message_type {
        "expose_tools" => serde_json::from_value(message.get("tools")?.clone())
            .ok()
            .map(|tools| ViewCommand::ExposeTools {
                tools,
                emitter: None,
            }),
        "tool_result" => Some(ViewCommand::ToolResult {
            emitter: None,
            call_id: text("call_id"),
            output_json: message
                .get("output_json")
                .and_then(Value::as_str)
                .map(str::to_string),
            error: message
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string),
            error_code: message
                .get("error_code")
                .and_then(Value::as_str)
                .map(str::to_string),
        }),
        "declare_event_streams" => {
            let streams = message
                .get("streams")?
                .as_array()?
                .iter()
                .map(|stream| {
                    let schema_json = stream.get("schema_json")?.as_str()?;
                    Some(plexi_protocol::EventStreamDecl {
                        name: stream.get("name")?.as_str()?.to_string(),
                        schema: serde_json::from_str(schema_json).ok()?,
                        description: stream
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(ViewCommand::PluginEventRequest {
                request: plexi_protocol::HostRequest::DeclareEventStreams { streams },
                pane_id: None,
            })
        }
        "emit_event" => {
            let actor =
                serde_json::from_value(message.get("actor").cloned().unwrap_or(Value::Null))
                    .ok()?;
            let suggested_trigger = message
                .get("suggested_trigger")
                .filter(|value| !value.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .ok()?;
            let payload = message
                .get("payload_json")
                .and_then(Value::as_str)
                .map(serde_json::from_str)
                .transpose()
                .ok()?;
            Some(ViewCommand::PluginEventRequest {
                request: plexi_protocol::HostRequest::EmitEvent {
                    event: text("event"),
                    actor,
                    actor_id: message
                        .get("actor_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    caused_by: message
                        .get("caused_by")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    summary: text("summary"),
                    resource_id: text("resource_id"),
                    resource_scope: message
                        .get("resource_scope")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    revision_after: text("revision_after"),
                    payload,
                    state_ref: message
                        .get("state_ref")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    revision_before: message
                        .get("revision_before")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    rollback_token: message
                        .get("rollback_token")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    changed_resources: message
                        .get("changed_resources")
                        .and_then(Value::as_array)
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                    suggested_trigger,
                },
                pane_id: None,
            })
        }
        "subscribe_event_streams" => Some(ViewCommand::PluginEventRequest {
            request: plexi_protocol::HostRequest::SubscribePluginEvents {
                request_id: text("request_id"),
                plugin_id: text("plugin_id"),
                event_names: message
                    .get("event_names")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                payload_mode: serde_json::from_value(message.get("payload_mode")?.clone()).ok()?,
                trigger_mode: serde_json::from_value(message.get("trigger_mode")?.clone()).ok()?,
                resource_id: message
                    .get("resource_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            pane_id: None,
        }),
        "unsubscribe_event_streams" => Some(ViewCommand::PluginEventRequest {
            request: plexi_protocol::HostRequest::UnsubscribePluginEvents {
                request_id: text("request_id"),
                subscription_id: text("subscription_id"),
            },
            pane_id: None,
        }),
        "spawn_view" => Some(ViewCommand::SpawnView {
            type_id: text("plugin_id"),
            layout: message
                .get("layout")
                .and_then(Value::as_str)
                .map(str::to_string),
            args: Vec::new(),
            emitter: None,
        }),
        "spawn_pane" => Some(ViewCommand::SpawnPane {
            type_id: text("plugin_id"),
            layout: text("layout"),
            args: Vec::new(),
            from_pane_id: None,
            request_id: None,
            target_context: None,
            emitter: None,
        }),
        "focus_pane" => Some(ViewCommand::ForwardPaneRequest {
            request: plexi_protocol::HostRequest::FocusPane {
                pane_id: message
                    .get("pane_id")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
            },
            origin: crate::broker::caller::RequestOrigin::PluginGuest(
                crate::broker::principal::PluginInstance::new(plugin_id, None),
            ),
        }),
        "run_update" => Some(ViewCommand::DeliverRunUpdate {
            originator_type_id: text("originator_type_id"),
            event: plexi_protocol::PlexiEvent::Resume,
        }),
        "show_notification" => Some(ViewCommand::ShowNotification {
            notify_id: text("notify_id"),
            sender_pane_id: 0,
            source_context_id: 0,
            title: text("title"),
            body: text("body"),
            kind: plexi_protocol::NotifyKind::Message,
            options: Vec::new(),
            input_prompt: None,
            required: false,
            // The bridge message carries no scope, so it takes the shared
            // default rather than an invented one.
            scope: plexi_protocol::NotifyScope::default(),
            image_inline: None,
            image_pipe_id: None,
            timeout_secs: None,
            on_dismiss: None,
        }),
        "insert_path_token" => Some(ViewCommand::InsertPathToken {
            sender_pane_id: 0,
            terminal_pane_id: message
                .get("terminal_pane_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            path: text("path"),
            mode: plexi_protocol::PathTokenMode::Append,
        }),
        "command_preview" => Some(ViewCommand::RequestCommandPreview {
            sender_pane_id: 0,
            request_id: text("request_id"),
            terminal_pane_id: message
                .get("terminal_pane_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            command: text("command"),
        }),
        "focus_agent_pane" => Some(ViewCommand::FocusAgentPane {
            sender_pane_id: 0,
            pane_id: message
                .get("pane_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        }),
        "query_context_state" => Some(ViewCommand::QueryContextState {
            sender_pane_id: 0,
            context_id: message
                .get("context_id")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        }),
        _ => None,
    })();
    Ok(command)
}

#[cfg(test)]
fn unbundled_python_sdk() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sdk/python")
}
#[cfg(not(test))]
fn unbundled_python_sdk() -> PathBuf {
    std::env::var_os("PLEXI_SDK_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::config_dir().join("sdk"))
}

pub fn resolve_default_cpython_bundle() -> Result<PathBuf, WasmPythonError> {
    if let Some(resources) =
        crate::distribution::resources().map_err(WasmPythonError::RuntimeStart)?
    {
        return resolve_cpython_bundle(resources.join("wasm-bundles"), BuildKind::Packaged);
    }
    let cache_dir = std::env::var_os(CPYTHON_BUNDLE_CACHE_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(shared_wasm_bundle_dir);
    // Development caches are fetched explicitly by the build/test scripts.
    // Runtime execution must never invoke a script from a build checkout.
    resolve_cpython_bundle(cache_dir, BuildKind::Source)
}

fn shared_wasm_bundle_dir() -> PathBuf {
    crate::config::shared_dir_on_disk().join("wasm-bundles")
}

pub fn resolve_cpython_bundle(
    cache_dir: PathBuf,
    kind: BuildKind,
) -> Result<PathBuf, WasmPythonError> {
    let path = cache_dir.join(CPYTHON_BUNDLE_FILE);
    log::info!(
        "python_compat: resolving CPython WASI bundle version={} cache_dir={} path={}",
        CPYTHON_BUNDLE_VERSION,
        cache_dir.display(),
        path.display()
    );
    if !path.is_file() {
        return Err(WasmPythonError::MissingBundle {
            path,
            fix: kind.bundle_fix(),
        });
    }
    if CPYTHON_BUNDLE_SHA256.len() != 64 {
        return Err(WasmPythonError::BundleHashUnpinned {
            version: CPYTHON_BUNDLE_VERSION,
            fix: kind.bundle_fix(),
        });
    }
    let bytes = std::fs::read(&path).map_err(|source| WasmPythonError::ReadBundle {
        path: path.clone(),
        source,
    })?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    if actual != CPYTHON_BUNDLE_SHA256 {
        return Err(WasmPythonError::BundleHashMismatch {
            path,
            expected: CPYTHON_BUNDLE_SHA256,
            actual,
            fix: kind.bundle_fix(),
        });
    }
    Ok(path)
}

#[cfg(test)]
pub fn resolve_cpython_shim_component(cache_dir: PathBuf) -> Result<PathBuf, WasmPythonError> {
    resolve_cpython_shim_component_path(cache_dir.join(CPYTHON_SHIM_COMPONENT_FILE))
}

#[cfg(test)]
fn resolve_cpython_shim_component_path(path: PathBuf) -> Result<PathBuf, WasmPythonError> {
    log::info!(
        "python_compat: resolving CPython lifecycle shim component path={}",
        path.display()
    );
    if !path.is_file() {
        return Err(WasmPythonError::MissingShimComponent {
            path,
            command: BUILD_CPYTHON_SHIM_COMMAND,
        });
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum CpythonBundleAbi {
    RawWasiModule,
    LifecycleComponent,
}

#[cfg(test)]
pub fn inspect_cpython_bundle_abi(path: &Path) -> Result<CpythonBundleAbi, WasmPythonError> {
    log::info!(
        "python_compat: inspecting CPython WASI bundle abi version={} wasi_sdk={} path={}",
        CPYTHON_BUNDLE_VERSION,
        CPYTHON_WASI_SDK_VERSION,
        path.display()
    );
    if probe_lifecycle_component(path, "CPython bundle ABI probe").is_ok() {
        return Ok(CpythonBundleAbi::LifecycleComponent);
    }
    if is_core_wasm_module(path) {
        return Ok(CpythonBundleAbi::RawWasiModule);
    }
    Err(WasmPythonError::RawModuleAbiMismatch {
        path: path.to_path_buf(),
        reason: "artifact is neither a raw WASM module nor a lifecycle component accepted by Plexi"
            .to_string(),
    })
}

#[cfg(test)]
fn validate_cpython_bundle_abi(path: &Path) -> Result<(), WasmPythonError> {
    match inspect_cpython_bundle_abi(path)? {
        CpythonBundleAbi::LifecycleComponent => Ok(()),
        CpythonBundleAbi::RawWasiModule => Err(WasmPythonError::RawModuleAbiMismatch {
            path: path.to_path_buf(),
            reason: "upstream CPython artifact is a WASI command/runtime, not a component exporting plexi:plugin/lifecycle init/update/view; Plexi needs a shim component that embeds CPython and exports lifecycle".to_string(),
        }),
    }
}

#[cfg(test)]
pub fn probe_cpython_shim_component(path: &Path) -> Result<(), WasmPythonError> {
    probe_lifecycle_component(path, "Python Shim POC")
}

#[cfg(test)]
fn probe_lifecycle_component(path: &Path, expected_view_text: &str) -> Result<(), WasmPythonError> {
    let grants = WasmView::inspect_required_grants(path)
        .map_err(|source| classify_component_load_error(path, source))?;
    let mut app = WasmView::load_with_grants_for_test(
        "python-shim-probe",
        path,
        StateStore::ephemeral(),
        grants_with_state(grants),
    )
    .map_err(|source| classify_component_load_error(path, source))?;
    let snapshot = StateSnapshot {
        entries: Vec::new(),
    };
    let effects = app.init(&snapshot, (320.0, 240.0), &[]).map_err(|source| {
        WasmPythonError::ShimLifecycleCallFailure {
            path: path.to_path_buf(),
            function: "init",
            message: source.to_string(),
        }
    })?;
    if effects.is_empty() {
        return Err(WasmPythonError::ShimLifecycleCallFailure {
            path: path.to_path_buf(),
            function: "init",
            message: "shim init returned no effects".to_string(),
        });
    }
    let tree = app
        .view()
        .map_err(|source| WasmPythonError::ShimLifecycleCallFailure {
            path: path.to_path_buf(),
            function: "view",
            message: source.to_string(),
        })?;
    if !tree.visible_text().contains(expected_view_text) {
        return Err(WasmPythonError::ShimLifecycleCallFailure {
            path: path.to_path_buf(),
            function: "view",
            message: format!("view did not contain '{expected_view_text}'"),
        });
    }
    Ok(())
}

#[cfg(test)]
fn classify_component_load_error(path: &Path, source: wasmtime::Error) -> WasmPythonError {
    if is_core_wasm_module(path) {
        return WasmPythonError::RawModuleAbiMismatch {
            path: path.to_path_buf(),
            reason:
                "artifact is a raw WASM module; expected a component exporting plexi:plugin/lifecycle"
                    .to_string(),
        };
    }
    WasmPythonError::ShimComponentLoadFailure {
        path: path.to_path_buf(),
        message: source.to_string(),
    }
}

#[cfg(test)]
fn is_core_wasm_module(path: &Path) -> bool {
    super::wasm_engine::create_engine()
        .and_then(|engine| wasmtime::Module::from_file(&engine, path))
        .is_ok()
}

#[cfg(test)]
fn grants_with_state(mut grants: Grants) -> Grants {
    grants.state = true;
    grants
}

#[derive(Debug, Clone)]
#[cfg(test)]
pub enum PythonBridgeEffect {
    Host(Effect),
    SetState(Vec<(String, Vec<u8>)>),
}

#[cfg(test)]
pub fn init_bridge_arg(snapshot: &StateSnapshot, size: (f32, f32), args: &[String]) -> Value {
    json!({
        "state": encode_state(snapshot),
        "size": [size.0, size.1],
        "args": args,
    })
}

#[cfg(test)]
pub fn update_bridge_arg(
    snapshot: &StateSnapshot,
    event: &InputEvent,
) -> Result<Value, WasmPythonError> {
    Ok(json!({
        "state": encode_state(snapshot),
        "event": encode_input_event(event)?,
    }))
}

#[cfg(test)]
pub fn view_bridge_arg(snapshot: &StateSnapshot) -> Value {
    json!({ "state": encode_state(snapshot) })
}

#[cfg(test)]
pub fn encode_state(snapshot: &StateSnapshot) -> Value {
    let mut out = serde_json::Map::new();
    for (key, bytes) in &snapshot.entries {
        let encoded = if serde_json::from_slice::<Value>(bytes).is_ok() {
            BASE64.encode(bytes)
        } else {
            format!("b64:{}", BASE64.encode(bytes))
        };
        out.insert(key.clone(), Value::String(encoded));
    }
    Value::Object(out)
}

fn ui_value_change_message(event: UiValueChangeEvent) -> Value {
    json!({"type": "text_submitted", "id": event.handler_id, "value": event.value})
}

fn encode_ui_action(event: &UiActionEvent, kind: &str) -> Result<Value, WasmPythonError> {
    let args = admission::action_args(event).map_err(WasmPythonError::BridgeJson)?;
    let mut value = serde_json::to_value(plexi_protocol::PlexiEvent::UiAction {
        handler_id: event.handler_id.clone(),
        node_key: event.node_key.clone(),
        action_id: event.action_id.clone(),
        item_key: event.item_key.clone(),
        args,
    }).map_err(|error| WasmPythonError::BridgeJson(error.to_string()))?;
    value["type"] = json!(kind);
    Ok(value)
}

#[cfg(test)]
pub fn encode_input_event(event: &InputEvent) -> Result<Value, WasmPythonError> {
    let value = match event {
        InputEvent::Key(KeyEvent {
            key,
            modifiers,
            pressed,
        }) => json!({
            "type": "KeyEvent",
            "key": key,
            "modifiers": {
                "ctrl": modifiers.ctrl,
                "shift": modifiers.shift,
                "alt": modifiers.alt,
                "meta": modifiers.meta,
            },
            "pressed": pressed,
        }),
        InputEvent::UiAction(action) => encode_ui_action(action, "UiAction")?,
        InputEvent::UiValueChange(UiValueChangeEvent { handler_id, value }) => {
            json!({ "type": "UiValueChange", "handler_id": handler_id, "value": value })
        }
        InputEvent::Resize(size) => {
            json!({ "type": "Resize", "width": size.width, "height": size.height })
        }
        InputEvent::TimerFired(id) => json!({ "type": "TimerFired", "id": id }),
        InputEvent::HttpResponse(response) => json!({
            "type": "HttpResponse",
            "status": response.status,
            "headers": response.headers,
            "body": response.body,
        }),
        InputEvent::CapabilityGranted(name) => {
            json!({ "type": "CapabilityGranted", "name": name })
        }
        InputEvent::CapabilityDenied(name) => json!({ "type": "CapabilityDenied", "name": name }),
        other => {
            return Err(WasmPythonError::BridgeJson(format!(
                "input event not yet supported by Python bridge: {other:?}"
            )));
        }
    };
    Ok(value)
}

#[cfg(test)]
pub fn decode_effects(json_text: &str) -> Result<Vec<PythonBridgeEffect>, WasmPythonError> {
    let values = serde_json::from_str::<Vec<Value>>(json_text)
        .map_err(|e| WasmPythonError::BridgeJson(e.to_string()))?;
    values.into_iter().map(decode_effect).collect()
}

#[cfg(test)]
fn decode_effect(value: Value) -> Result<PythonBridgeEffect, WasmPythonError> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| WasmPythonError::BridgeJson("effect missing string 'type'".to_string()))?;
    match kind {
        "SetState" | "PersistState" => decode_set_state(value).map(PythonBridgeEffect::SetState),
        "SetTitle" => Ok(PythonBridgeEffect::Host(Effect::SetTitle(required_string(
            &value, "title",
        )?))),
        "SetStatus" => Ok(PythonBridgeEffect::Host(Effect::SetStatus(
            required_string(&value, "text")?,
        ))),
        "CloseSelf" => Ok(PythonBridgeEffect::Host(Effect::CloseSelf)),
        "RequestCapability" => Ok(PythonBridgeEffect::Host(Effect::RequestCapability(
            required_string(&value, "name")?,
        ))),
        "SetTimer" => Ok(PythonBridgeEffect::Host(Effect::SetTimer(TimerEffect {
            id: required_u32(&value, "id")?,
            delay_ms: required_u32(&value, "delay_ms")?,
            repeat: value
                .get("repeat")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }))),
        "CancelTimer" => Ok(PythonBridgeEffect::Host(Effect::CancelTimer(required_u32(
            &value, "id",
        )?))),
        "GetSystemStats" => Ok(PythonBridgeEffect::Host(Effect::GetSystemStats)),
        // v3.7 tool protocol. The SDK names these `ExposeTools`/`ToolResult`
        // after the wire commands; the WIT effect variants are
        // `declare-tools`/`tool-result`. Schemas cross the bridge as JSON
        // objects and are re-serialized into the WIT string fields.
        "ExposeTools" => Ok(PythonBridgeEffect::Host(Effect::DeclareTools(
            DeclareToolsEffect {
                tools: value
                    .get("tools")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        WasmPythonError::BridgeJson("ExposeTools missing array 'tools'".to_string())
                    })?
                    .iter()
                    .map(decode_tool_decl)
                    .collect::<Result<Vec<_>, _>>()?,
            },
        ))),
        "ToolResult" => Ok(PythonBridgeEffect::Host(Effect::ToolResult(
            ToolResultEffect {
                call_id: required_string(&value, "call_id")?,
                output_json: value
                    .get("output_json")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                error: value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
        ))),
        "FileRead" => Ok(PythonBridgeEffect::Host(Effect::FileRead(FileReadEffect {
            path: required_string(&value, "path")?,
        }))),
        "FileWrite" => Ok(PythonBridgeEffect::Host(Effect::FileWrite(
            FileWriteEffect {
                path: required_string(&value, "path")?,
                content: bytes_field(&value, "content")?,
            },
        ))),
        "HttpFetch" => Ok(PythonBridgeEffect::Host(Effect::HttpFetch(
            HttpFetchEffect {
                url: required_string(&value, "url")?,
                method: value
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string(),
                headers: headers_field(&value, "headers")?,
                body: optional_bytes_field(&value, "body")?,
            },
        ))),
        other => Err(WasmPythonError::BridgeJson(format!(
            "Unknown effect type: {other}"
        ))),
    }
}

#[cfg(test)]
fn decode_set_state(value: Value) -> Result<Vec<(String, Vec<u8>)>, WasmPythonError> {
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            WasmPythonError::BridgeJson("SetState.data must be an object".to_string())
        })?;
    data.iter()
        .map(|(key, value)| {
            serde_json::to_vec(value)
                .map(|bytes| (key.clone(), bytes))
                .map_err(|e| WasmPythonError::BridgeJson(e.to_string()))
        })
        .collect()
}

#[cfg(test)]
pub fn decode_ui_tree(json_text: &str) -> Result<UiTree, WasmPythonError> {
    let value = serde_json::from_str::<Value>(json_text)
        .map_err(|e| WasmPythonError::BridgeJson(e.to_string()))?;
    decode_python_ui_tree_value(&value).map(|decoded| decoded.tree)
}

fn decode_python_ui_tree_value(value: &Value) -> Result<PythonUiTree, WasmPythonError> {
    let root = required_u32(value, "root")?;
    let raw_nodes = value
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| WasmPythonError::BridgeJson("ui tree missing nodes array".to_string()))?;
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    let mut canvas_fits = HashMap::new();
    for raw_node in raw_nodes {
        let (node, fit) = decode_indexed_node(raw_node)?;
        if let Some(fit) = fit {
            canvas_fits.insert(node.id, fit);
        }
        nodes.push(node);
    }
    let tree = UiTree { root, nodes };
    validate_python_ui_tree(&tree)?;
    Ok(PythonUiTree { tree, canvas_fits })
}

/// A decoded tree is only renderable when its arena ids and every edge resolve.
/// Treat violations as bridge desyncs so the decoder asks the guest for a full
/// frame instead of letting the renderer silently skip missing nodes.
fn validate_python_ui_tree(tree: &UiTree) -> Result<(), WasmPythonError> {
    admission::admit(tree).map_err(WasmPythonError::BridgeJson)
}

#[cfg(test)]
#[derive(Debug)]
struct NativePythonLifecycleOutput {
    init_json: String,
    update_json: String,
    view_json: String,
}

#[cfg(test)]
fn run_native_python_lifecycle_probe(
    sdk_dir: &Path,
    plugin_dir: &Path,
    module_name: &str,
    init_arg: &Value,
    update_arg: &Value,
    view_arg: &Value,
) -> Result<NativePythonLifecycleOutput, WasmPythonError> {
    let script = r#"
import json
import sys

sdk_dir, plugin_dir, module_name, init_arg, update_arg, view_arg = sys.argv[1:]
sys.path.insert(0, sdk_dir)
sys.path.insert(0, plugin_dir)

import plexi_sdk._v3_state as v3_state
from plexi_sdk._adapter import call_lifecycle, load_plugin

v3_state._host_log = lambda level, msg: None

load_plugin(module_name)
print(json.dumps({
    "init": call_lifecycle("init", init_arg),
    "update": call_lifecycle("update", update_arg),
    "view": call_lifecycle("view", view_arg),
}))
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(sdk_dir)
        .arg(plugin_dir)
        .arg(module_name)
        .arg(init_arg.to_string())
        .arg(update_arg.to_string())
        .arg(view_arg.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| WasmPythonError::ReadBundle {
            path: PathBuf::from("python3"),
            source,
        })?;
    if !output.status.success() {
        return Err(WasmPythonError::BridgeJson(format!(
            "native Python bridge probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let value = serde_json::from_slice::<Value>(&output.stdout)
        .map_err(|e| WasmPythonError::BridgeJson(e.to_string()))?;
    Ok(NativePythonLifecycleOutput {
        init_json: required_string(&value, "init")?,
        update_json: required_string(&value, "update")?,
        view_json: required_string(&value, "view")?,
    })
}

/// All lookups go through this reader, including optional fields that are absent.
struct UiFields<'a> {
    value: &'a Value,
    read: std::cell::RefCell<Vec<&'static str>>,
    error: std::cell::RefCell<Option<WasmPythonError>>,
}

impl<'a> UiFields<'a> {
    fn new(value: &'a Value) -> Self {
        Self {
            value,
            read: Default::default(),
            error: Default::default(),
        }
    }

    fn get(&self, field: &'static str) -> Option<&'a Value> {
        self.read.borrow_mut().push(field);
        self.value.get(field)
    }

    // Continue reading sibling fields after a validation error. finish()
    // rejects the whole node before any of these placeholders can escape.
    fn checked<T>(&self, result: Result<T, WasmPythonError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.error.borrow_mut().get_or_insert(error);
                None
            }
        }
    }

    fn node_type(&self) -> Result<&'a str, WasmPythonError> {
        self.get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| WasmPythonError::BridgeJson("ui node missing string 'type'".to_string()))
    }

    fn u32(&self, field: &'static str) -> u32 {
        self.checked(field_u32(self.get(field), field))
            .unwrap_or_default()
    }

    fn optional_f32(&self, field: &'static str) -> Option<f32> {
        self.checked(field_f32(self.get(field), field)).flatten()
    }

    fn f32_or(&self, field: &'static str, default: f32) -> f32 {
        self.optional_f32(field).unwrap_or(default)
    }

    fn optional<T>(
        &self,
        field: &'static str,
        decode: impl FnOnce(&'a Value) -> Result<T, WasmPythonError>,
    ) -> Option<T> {
        self.get(field)
            .filter(|value| !value.is_null())
            .and_then(|value| self.checked(decode(value)))
    }

    fn optional_str(&self, field: &'static str) -> Option<&'a str> {
        self.optional(field, |value| {
            value.as_str().ok_or_else(|| {
                WasmPythonError::BridgeJson(format!("field '{field}' must be a string"))
            })
        })
    }

    fn str_or(&self, field: &'static str, default: &'a str) -> &'a str {
        self.optional_str(field).unwrap_or(default)
    }

    fn optional_text(&self, field: &'static str) -> Option<String> {
        self.optional_str(field).map(str::to_owned)
    }

    fn bool_or(&self, field: &'static str, default: bool) -> bool {
        self.optional(field, |value| {
            value.as_bool().ok_or_else(|| {
                WasmPythonError::BridgeJson(format!("field '{field}' must be a boolean"))
            })
        })
        .unwrap_or(default)
    }

    fn array_or_empty<T>(
        &self,
        field: &'static str,
        decode: impl FnOnce(&[Value]) -> Result<Vec<T>, WasmPythonError>,
    ) -> Vec<T> {
        self.optional(field, |value| {
            let items = value.as_array().ok_or_else(|| {
                WasmPythonError::BridgeJson(format!("field '{field}' must be an array"))
            })?;
            decode(items)
        })
        .unwrap_or_default()
    }

    fn u32_list_or_empty(&self, field: &'static str) -> Vec<u32> {
        self.array_or_empty(field, |items| decode_u32_list(items, field))
    }

    fn string_list_or_empty(&self, field: &'static str) -> Vec<String> {
        self.array_or_empty(field, |items| {
            items
                .iter()
                .map(|item| {
                    item.as_str().map(str::to_owned).ok_or_else(|| {
                        WasmPythonError::BridgeJson(format!("field '{field}' contains a non-string"))
                    })
                })
                .collect()
        })
    }

    fn finish(&self, kind: &str) -> Result<(), WasmPythonError> {
        let read = self.read.borrow();
        let keys: Vec<_> = self
            .value
            .as_object()
            .into_iter()
            .flat_map(|object| object.keys())
            .filter(|key| !read.contains(&key.as_str()))
            .cloned()
            .collect();
        if keys.is_empty() {
            self.error.borrow_mut().take().map_or(Ok(()), Err)
        } else {
            Err(WasmPythonError::UnreadUiKeys {
                kind: kind.to_owned(),
                keys,
            })
        }
    }
}

#[derive(Debug)]
struct DecodedNodeData {
    data: UiNodeData,
    text_role: Option<super::wasm_render::TextRole>,
    canvas_fit: Option<super::wasm_render::CanvasFit>,
    is_card: bool,
}

fn decode_indexed_node(
    value: &Value,
) -> Result<(IndexedNode, Option<super::wasm_render::CanvasFit>), WasmPythonError> {
    let data = value
        .get("data")
        .ok_or_else(|| WasmPythonError::BridgeJson("indexed node missing data".to_string()))?;
    let raw_key = required_string(value, "key")?;
    let decoded = decode_node_data(data)?;
    let prefix = super::wasm_render::CARD_NODE_KEY_PREFIX;
    let key = if decoded.is_card && !raw_key.starts_with(prefix) {
        format!("{prefix}{raw_key}")
    } else if let Some(role) = decoded.text_role {
        role.key(&raw_key)
    } else {
        raw_key
    };
    let node = IndexedNode {
        id: required_u32(value, "id")?,
        key,
        data: decoded.data,
    };
    Ok((node, decoded.canvas_fit))
}

fn decode_text_role(
    color: &Value,
) -> Result<Option<super::wasm_render::TextRole>, WasmPythonError> {
    use super::wasm_render::TextRole;
    match color {
        Value::String(raw) if !raw.is_empty() && !raw.starts_with('#') => {
            TextRole::parse(raw).map(Some).ok_or_else(|| {
                WasmPythonError::BridgeJson(format!(
                    "unknown text color '{raw}': expected semantic role or #rrggbb"
                ))
            })
        }
        _ => Ok(None),
    }
}

fn optional_ui_text(value: Option<&Value>, key: &str) -> Result<Option<String>, WasmPythonError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(_) => field_string(value, key).map(Some),
    }
}

fn decode_ui_actions(value: Option<&Value>, owner: &str) -> Result<Vec<Action>, WasmPythonError> {
    let actions = value
        .and_then(Value::as_array)
        .ok_or_else(|| WasmPythonError::BridgeJson(format!("{owner} requires an actions array")))?;
    actions.iter().map(decode_ui_action).collect()
}

fn decode_ui_action(action: &Value) -> Result<Action, WasmPythonError> {
    Ok(Action {
        id: required_string(action, "id")?,
        label: required_string(action, "label")?,
        unavailable_reason: optional_ui_text(
            action.get("unavailable_reason"),
            "unavailable_reason",
        )?,
        selected_list: optional_ui_text(action.get("selected_list"), "selected_list")?,
        selected_only: match action.get("selected_only") {
            None => false,
            Some(Value::Bool(value)) => *value,
            _ => {
                return Err(WasmPythonError::BridgeJson(
                    "Action selected_only must be a boolean".into(),
                ))
            }
        },
    })
}

fn decode_view_root(value: &UiFields) -> ViewRoot {
    ViewRoot {
        title: value.optional_text("title"),
        subtitle: value.optional_text("subtitle"),
        body: value.u32_list_or_empty("body"),
        detail: value.u32_list_or_empty("detail"),
        actions: value.array_or_empty("actions", |items| {
            items.iter().map(decode_ui_action).collect()
        }),
        on_find: value.optional_text("on_find"),
    }
}

fn decode_list_badges(item: &Value) -> Result<Vec<ListBadge>, WasmPythonError> {
    let Some(badges) = item.get("badges").filter(|badges| !badges.is_null()) else {
        return Ok(Vec::new());
    };
    let badges = badges
        .as_array()
        .ok_or_else(|| WasmPythonError::BridgeJson("ListItem badges must be an array".into()))?;
    badges
        .iter()
        .map(|badge| {
            Ok(ListBadge {
                text: required_string(badge, "text")?,
                color: decode_badge_color(&required_string(badge, "color")?)?,
            })
        })
        .collect()
}

fn decode_folded(value: &Value, owner: &str) -> Result<bool, WasmPythonError> {
    match value.get("folded") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(folded)) => Ok(*folded),
        _ => Err(WasmPythonError::BridgeJson(format!(
            "{owner} folded must be a boolean"
        ))),
    }
}

fn decode_select_list(value: &UiFields) -> SelectList {
    let items = value.array_or_empty("items", |items| {
        items.iter().map(decode_select_list_item).collect()
    });
    let groups = value.array_or_empty("groups", |groups| {
        groups.iter().map(decode_select_list_group).collect()
    });
    let initial_selection = value.optional_text("initial_selection");
    let on_selection_change = value.optional_text("on_selection_change");
    let shortcuts = value
        .optional("shortcuts", |shortcuts| {
            serde_json::from_value(shortcuts.clone()).map_err(|_| {
                WasmPythonError::BridgeJson(
                    "SelectList shortcuts must contain key and action ID pairs".into(),
                )
            })
        })
        .unwrap_or_default();
    SelectList {
        items,
        groups,
        initial_selection,
        on_selection_change,
        shortcuts,
    }
}

fn decode_select_list_item(item: &Value) -> Result<ListItem, WasmPythonError> {
    Ok(ListItem {
        key: required_string(item, "key")?,
        label: required_string(item, "label")?,
        detail: optional_ui_text(item.get("detail"), "detail")?,
        actions: decode_ui_actions(item.get("actions"), "ListItem")?,
        status: optional_ui_text(item.get("status"), "status")?
            .map(|color| decode_badge_color(&color))
            .transpose()?,
        badges: decode_list_badges(item)?,
        parent: optional_ui_text(item.get("parent"), "parent")?,
        group: optional_ui_text(item.get("group"), "group")?,
        folded: decode_folded(item, "ListItem")?,
    })
}

fn decode_select_list_group(group: &Value) -> Result<ListGroup, WasmPythonError> {
    Ok(ListGroup {
        key: required_string(group, "key")?,
        label: required_string(group, "label")?,
        folded: decode_folded(group, "ListGroup")?,
    })
}

fn decode_text_tone(
    tone: Option<&str>,
) -> Option<super::wasm_view::bindings::plexi::platform::types::TextTone> {
    use super::wasm_view::bindings::plexi::platform::types::TextTone;
    Some(match tone? {
        "body" => TextTone::Body,
        "muted" => TextTone::Muted,
        "accent" => TextTone::Accent,
        "success" => TextTone::Success,
        "warning" => TextTone::Warning,
        "danger" => TextTone::Danger,
        _ => return None,
    })
}

fn decode_node_data(value: &Value) -> Result<DecodedNodeData, WasmPythonError> {
    decode_node_fields(&UiFields::new(value))
}

fn decode_node_fields(value: &UiFields<'_>) -> Result<DecodedNodeData, WasmPythonError> {
    let kind = value.node_type()?;
    let mut text_role = None;
    let mut canvas_fit = None;
    let data = match kind {
        "Empty" => UiNodeData::Empty,
        "view_root" => UiNodeData::ViewRoot(decode_view_root(value)),
        "select_list" => UiNodeData::SelectList(decode_select_list(value)),
        "text" => {
            use super::wasm_render::TextRole;
            let tone = value.optional_str("tone");
            let (color, role, tone) = value
                .optional("color", |color| {
                    let role = decode_text_role(color)?;
                    let literal = if role.is_none() && color.as_str() != Some("") {
                        Some(decode_color(color)?)
                    } else {
                        None
                    };
                    // A nonempty string color overrides the tone.
                    let tone = match color.as_str() {
                        Some(raw) if !raw.is_empty() => None,
                        _ => decode_text_tone(tone),
                    };
                    Ok((literal, role, tone))
                })
                .unwrap_or_else(|| {
                    let role = (tone == Some("hint")).then_some(TextRole::Muted);
                    (None, role, decode_text_tone(tone))
                });
            text_role = role;
            UiNodeData::Text(TextNode {
                text: value.str_or("text", "").to_owned(),
                tone,
                size: value.optional_f32("size"),
                bold: value.bool_or("bold", false),
                color,
                truncate: value.bool_or("truncate", false),
                align: value
                    .checked(decode_alignment(value.str_or("align", "start")))
                    .unwrap_or(Alignment::Start),
                monospace: value.bool_or("monospace", false),
            })
        }
        "box" => UiNodeData::Box(BoxNode {
            child: value.u32("child"),
            fill: value.optional("fill", decode_paint),
            hover: value.optional("hover", decode_paint),
            stroke: value
                .optional("stroke", decode_paint)
                .map(|paint| BoxStroke { paint, width: value.f32_or("stroke_width", 1.0) }),
            radius: value.f32_or("radius", 0.0),
            padding_x: value.f32_or("padding_x", 0.0),
            padding_y: value.f32_or("padding_y", 0.0),
            width: value.optional_f32("width"),
            height: value.optional_f32("height"),
            grow: value.bool_or("grow", false),
            on_press: value.optional_text("on_press"),
            label: value.optional_text("label"),
            selected: value.optional("selected", |selected| {
                selected.as_bool().ok_or_else(|| {
                    WasmPythonError::BridgeJson("box selected must be a boolean".into())
                })
            }),
            disabled: value.bool_or("disabled", false),
        }),
        "surface_header" => UiNodeData::SurfaceHeader(SurfaceHeaderNode {
            title: value.str_or("title", "").to_owned(),
            subtitle: value.str_or("subtitle", "").to_owned(),
        }),
        "footer_keys" => UiNodeData::FooterKeys(FooterKeysNode {
            entries: value.array_or_empty("entries", |entries| {
                entries.iter().map(decode_footer_key_entry).collect()
            }),
            divider: value.bool_or("divider", true),
        }),
        "pinned" => UiNodeData::Pinned(PinnedNode {
            edge: value
                .checked(decode_pinned_edge(value.str_or("edge", "bottom")))
                .unwrap_or(PinnedEdge::Bottom),
            child: value.u32("child"),
        }),
        "markdown" => UiNodeData::Markdown(MarkdownNode {
            text: value.str_or("text", "").to_owned(),
        }),
        "spinner" => UiNodeData::Spinner(SpinnerNode {
            label: value.str_or("label", "").to_owned(),
        }),
        "column" => UiNodeData::Column(ColumnNode {
            children: value.u32_list_or_empty("children"),
            // Default inter-child spacing when the plugin declares none. Absence
            // means "use the good default"; an explicit `gap: 0.0` still wins
            // and packs children flush (stint 0445).
            gap: value.f32_or("gap", crate::ui::style::SPACE_MD),
            align: value
                .checked(decode_alignment(value.str_or("align", "start")))
                .unwrap_or(Alignment::Start),
            justify: value
                .checked(decode_justify(value.str_or("justify", "start")))
                .unwrap_or(Justify::Start),
            grow: value.bool_or("grow", false),
        }),
        "table" => UiNodeData::Table(TableNode {
            columns: value.string_list_or_empty("columns"),
            rows: value.array_or_empty("rows", decode_table_rows),
        }),
        "table_row" => UiNodeData::TableRow(TableRowNode {
            cells: value.string_list_or_empty("cells"),
            selected: value.bool_or("selected", false),
            on_select: row_action(value),
        }),
        "list_item" => UiNodeData::ListItem(ListItemNode {
            child: value.u32("child"),
            selected: value.bool_or("selected", false),
            on_select: row_action(value),
        }),
        "button" => UiNodeData::Button(ButtonNode {
            label: value.str_or("label", "").to_owned(),
            on_click: value.str_or("on_click", "").to_owned(),
            style: value
                .checked(decode_button_style(value.str_or("style", "secondary")))
                .unwrap_or(ButtonStyle::Secondary),
            disabled: value.bool_or("disabled", false),
            selected: value.bool_or("selected", false),
        }),
        "TextInput" => UiNodeData::TextInput(TextInputNode {
            value: value.str_or("value", "").to_owned(),
            placeholder: value.str_or("placeholder", "").to_owned(),
            on_change: value.str_or("on_change", "").to_owned(),
            on_submit: value.str_or("on_submit", "").to_owned(),
            password: value.bool_or("password", false),
            autofocus: value.bool_or("autofocus", false),
            multiline: value.bool_or("multiline", false),
            on_cancel: value.optional_text("on_cancel"),
        }),
        "row" => UiNodeData::Row(RowNode {
            children: value.u32_list_or_empty("children"),
            // Rows sit tighter than columns by default; absence uses the token,
            // an explicit `gap: 0.0` still packs children flush (stint 0445).
            gap: value.f32_or("gap", crate::ui::style::SPACE_SM),
            // `align` is the cross axis. A row that does not say centers its
            // children vertically, which is what every row did before the
            // renderer read the field.
            align: value
                .checked(decode_alignment(value.str_or("align", "center")))
                .unwrap_or(Alignment::Center),
            justify: value
                .checked(decode_justify(value.str_or("justify", "start")))
                .unwrap_or(Justify::Start),
            grow: value.bool_or("grow", false),
        }),
        "divider" => UiNodeData::Divider,
        "spacer" => UiNodeData::Space(SpaceNode {
            size: value.f32_or("size", 0.0),
            grow: value.bool_or("grow", false),
        }),
        "progress-bar" => UiNodeData::ProgressBar(ProgressBarNode {
            value: value.f32_or("value", 0.0),
            max: value.f32_or("max", 1.0),
            color: None,
            label: value.optional_text("label"),
        }),
        "badge" => UiNodeData::Badge(
            super::wasm_view::bindings::plexi::platform::types::BadgeNode {
                text: value.str_or("text", "").to_owned(),
                color: value
                    .checked(decode_badge_color(value.str_or("color", "neutral")))
                    .unwrap_or(BadgeColor::Neutral),
            },
        ),
        "list_view" => UiNodeData::ListView(ListNode {
            items: value.u32_list_or_empty("items"),
        }),
        "scroll" => UiNodeData::Scroll(ScrollNode {
            child: value.u32("child"),
            horizontal: value.bool_or("horizontal", false),
        }),
        "padding" => UiNodeData::Padding(PaddingNode {
            child: value.u32("child"),
            top: value.f32_or("top", 0.0),
            right: value.f32_or("right", 0.0),
            bottom: value.f32_or("bottom", 0.0),
            left: value.f32_or("left", 0.0),
        }),
        "card" => {
            let pad = value.f32_or("padding", crate::ui::style::SPACE_MD);
            UiNodeData::Padding(PaddingNode {
                child: value.u32("child"),
                top: pad,
                right: pad,
                bottom: pad,
                left: pad,
            })
        }
        "canvas" => {
            use super::wasm_render::CanvasFit;
            canvas_fit = value.checked(
                match value.str_or("fit", "fill") {
                    "fill" => Ok(CanvasFit::Fill),
                    "contain" => Ok(CanvasFit::Contain),
                    other => Err(WasmPythonError::BridgeJson(format!(
                        "canvas fit must be 'fill' or 'contain', got {other:?}"
                    ))),
                },
            );
            UiNodeData::Canvas(CanvasNode {
                width: value.f32_or("width", 640.0),
                height: value.f32_or("height", 360.0),
                grow: value.bool_or("grow", true),
                commands: value.array_or_empty("commands", |commands| {
                    commands.iter().map(decode_canvas_command).collect()
                }),
            })
        }
        other => {
            return Err(WasmPythonError::BridgeJson(format!(
                "unsupported CPython-WASM UINode type: {other}"
            )))
        }
    };
    value.finish(kind)?;
    Ok(DecodedNodeData {
        data,
        text_role,
        canvas_fit,
        is_card: kind == "card",
    })
}

fn decode_canvas_command(value: &Value) -> Result<CanvasCommand, WasmPythonError> {
    let kind = value.get("type").and_then(Value::as_str).ok_or_else(|| {
        WasmPythonError::BridgeJson("canvas command missing string 'type'".to_string())
    })?;
    match kind {
        "rect" | "Rect" => Ok(CanvasCommand::Rect(CanvasRect {
            x: optional_f32(value, "x")?.unwrap_or(0.0),
            y: optional_f32(value, "y")?.unwrap_or(0.0),
            width: optional_f32(value, "width")?
                .or(optional_f32(value, "w")?)
                .unwrap_or(0.0),
            height: optional_f32(value, "height")?
                .or(optional_f32(value, "h")?)
                .unwrap_or(0.0),
            fill: decode_color_field(value, "fill")?,
            radius: optional_f32(value, "radius")?.unwrap_or(0.0),
        })),
        "circle" | "Circle" => Ok(CanvasCommand::Circle(CanvasCircle {
            x: optional_f32(value, "cx")?
                .or(optional_f32(value, "x")?)
                .unwrap_or(0.0),
            y: optional_f32(value, "cy")?
                .or(optional_f32(value, "y")?)
                .unwrap_or(0.0),
            radius: optional_f32(value, "radius")?
                .or(optional_f32(value, "r")?)
                .unwrap_or(0.0),
            fill: decode_color_field(value, "fill")?,
        })),
        "line" | "Line" => Ok(CanvasCommand::Line(CanvasLine {
            x1: optional_f32(value, "x1")?.unwrap_or(0.0),
            y1: optional_f32(value, "y1")?.unwrap_or(0.0),
            x2: optional_f32(value, "x2")?.unwrap_or(0.0),
            y2: optional_f32(value, "y2")?.unwrap_or(0.0),
            width: optional_f32(value, "width")?.unwrap_or(1.0),
            color: decode_color_field(value, "color")?,
        })),
        "text" | "Text" => Ok(CanvasCommand::Text(CanvasText {
            x: optional_f32(value, "x")?.unwrap_or(0.0),
            y: optional_f32(value, "y")?.unwrap_or(0.0),
            text: required_string(value, "text")?,
            size: optional_f32(value, "size")?.unwrap_or(14.0),
            color: decode_color_field(value, "color")?,
            bold: value.get("bold").and_then(Value::as_bool).unwrap_or(false),
            align: decode_alignment(
                value
                    .get("align")
                    .and_then(Value::as_str)
                    .unwrap_or("start"),
            )?,
            monospace: value.get("monospace").and_then(Value::as_bool).unwrap_or(false),
        })),
        "polyline" => Ok(CanvasCommand::Polyline(CanvasPolyline {
            points: decode_canvas_points(value)?,
            width: optional_f32(value, "width")?.unwrap_or(1.0),
            color: decode_color_field(value, "color")?,
        })),
        "area" => Ok(CanvasCommand::Area(CanvasArea {
            points: decode_canvas_points(value)?,
            baseline: optional_f32(value, "baseline")?.unwrap_or(0.0),
            top: decode_color_field(value, "top")?,
            bottom: decode_color_field(value, "bottom")?,
        })),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown canvas command type: {other}"
        ))),
    }
}

fn decode_canvas_points(value: &Value) -> Result<Vec<CanvasPoint>, WasmPythonError> {
    serde_json::from_value::<Vec<(f32, f32)>>(value.get("points").cloned().unwrap_or_default())
        .map(|points| points.into_iter().map(|(x, y)| CanvasPoint { x, y }).collect())
        .map_err(|e| {
            WasmPythonError::BridgeJson(format!("canvas points must be [x, y] pairs: {e}"))
        })
}

/// A paint is a hex color, a theme role, or a role at an opacity: `accent/12`.
fn decode_paint(value: &Value) -> Result<Paint, WasmPythonError> {
    let Some(name) = value.as_str().filter(|name| !name.starts_with('#')) else {
        return decode_color(value).map(Paint::Literal);
    };
    let unknown = || {
        WasmPythonError::BridgeJson(format!(
            "unknown paint {name:?}: expected #rrggbb, a theme role, or role/percent"
        ))
    };
    let (role, percent) = match name.split_once('/') {
        Some((role, percent)) => (role, percent.parse::<u8>().map_err(|_| unknown())?),
        None => (name, 100),
    };
    if percent > 100 {
        return Err(unknown());
    }
    let role = match role {
        "bg" => PaintRole::Bg,
        "bg_darkest" => PaintRole::BgDarkest,
        "surface" => PaintRole::Surface,
        "highlight" => PaintRole::Highlight,
        "border" => PaintRole::Border,
        "fg" => PaintRole::Fg,
        "muted" | "neutral" => PaintRole::Muted,
        "accent" => PaintRole::Accent,
        "success" | "green" => PaintRole::Success,
        "warning" | "yellow" => PaintRole::Warning,
        "danger" | "red" => PaintRole::Danger,
        _ => return Err(unknown()),
    };
    Ok(Paint::Role(RolePaint { role, percent }))
}

fn decode_color_field(value: &Value, field: &str) -> Result<Color, WasmPythonError> {
    let Some(raw) = value.get(field) else {
        return Err(WasmPythonError::BridgeJson(format!(
            "missing color field '{field}'"
        )));
    };
    decode_color(raw)
}

fn decode_color(value: &Value) -> Result<Color, WasmPythonError> {
    if let Some(hex) = value.as_str() {
        return decode_hex_color(hex);
    }
    let r = required_u8(value, "r")?;
    let g = required_u8(value, "g")?;
    let b = required_u8(value, "b")?;
    let a = value
        .get("a")
        .map(|_| required_u8(value, "a"))
        .transpose()?
        .unwrap_or(255);
    Ok(Color { r, g, b, a })
}

fn decode_hex_color(hex: &str) -> Result<Color, WasmPythonError> {
    let value = hex.strip_prefix('#').unwrap_or(hex);
    let parse = |s: &str| {
        u8::from_str_radix(s, 16)
            .map_err(|e| WasmPythonError::BridgeJson(format!("invalid color '{hex}': {e}")))
    };
    match (value.is_ascii(), value.len()) {
        (true, 6) => Ok(Color {
            r: parse(&value[0..2])?,
            g: parse(&value[2..4])?,
            b: parse(&value[4..6])?,
            a: 255,
        }),
        (true, 8) => Ok(Color {
            r: parse(&value[0..2])?,
            g: parse(&value[2..4])?,
            b: parse(&value[4..6])?,
            a: parse(&value[6..8])?,
        }),
        _ => Err(WasmPythonError::BridgeJson(format!(
            "invalid color '{hex}': expected #rrggbb or #rrggbbaa"
        ))),
    }
}

/// Decode one SDK `AiTool` payload into the WIT `tool-decl` record.
///
/// The Python side carries `input_schema`/`output_schema` as JSON objects while
/// WIT carries them as strings, so both are re-serialized here.
#[cfg(test)]
fn decode_tool_decl(value: &Value) -> Result<ToolDecl, WasmPythonError> {
    let schema = |field: &str| -> Result<String, WasmPythonError> {
        let schema = value.get(field).ok_or_else(|| {
            WasmPythonError::BridgeJson(format!("tool missing object field '{field}'"))
        })?;
        if !schema.is_object() {
            return Err(WasmPythonError::BridgeJson(format!(
                "tool field '{field}' must be a JSON object"
            )));
        }
        serde_json::to_string(schema).map_err(|e| WasmPythonError::BridgeJson(e.to_string()))
    };
    Ok(ToolDecl {
        name: required_string(value, "name")?,
        description: required_string(value, "description")?,
        input_schema_json: schema("input_schema")?,
        output_schema_json: schema("output_schema")?,
        timeout_ms: value.get("timeout_ms").and_then(Value::as_u64),
        read_only: value
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn required_string(value: &Value, field: &str) -> Result<String, WasmPythonError> {
    field_string(value.get(field), field)
}

fn field_string(value: Option<&Value>, field: &str) -> Result<String, WasmPythonError> {
    value
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| WasmPythonError::BridgeJson(format!("missing string field '{field}'")))
}

fn required_u32(value: &Value, field: &str) -> Result<u32, WasmPythonError> {
    field_u32(value.get(field), field)
}

fn field_u32(value: Option<&Value>, field: &str) -> Result<u32, WasmPythonError> {
    let n = value
        .and_then(Value::as_u64)
        .ok_or_else(|| WasmPythonError::BridgeJson(format!("missing u32 field '{field}'")))?;
    u32::try_from(n)
        .map_err(|_| WasmPythonError::BridgeJson(format!("field '{field}' out of u32 range")))
}

fn required_u8(value: &Value, field: &str) -> Result<u8, WasmPythonError> {
    let n = value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| WasmPythonError::BridgeJson(format!("missing u8 field '{field}'")))?;
    u8::try_from(n)
        .map_err(|_| WasmPythonError::BridgeJson(format!("field '{field}' out of u8 range")))
}

fn optional_f32(value: &Value, field: &str) -> Result<Option<f32>, WasmPythonError> {
    field_f32(value.get(field), field)
}

fn field_f32(value: Option<&Value>, field: &str) -> Result<Option<f32>, WasmPythonError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|n| n as f32)
            .ok_or_else(|| WasmPythonError::BridgeJson(format!("field '{field}' must be a number")))
            .map(Some),
    }
}

#[cfg(test)]
fn bytes_field(value: &Value, field: &str) -> Result<Vec<u8>, WasmPythonError> {
    match value.get(field) {
        Some(Value::String(s)) => Ok(s.as_bytes().to_vec()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let n = item.as_u64().ok_or_else(|| {
                    WasmPythonError::BridgeJson(format!(
                        "field '{field}' byte array contains non-u64"
                    ))
                })?;
                u8::try_from(n).map_err(|_| {
                    WasmPythonError::BridgeJson(format!("field '{field}' byte out of range"))
                })
            })
            .collect(),
        _ => Err(WasmPythonError::BridgeJson(format!(
            "missing bytes field '{field}'"
        ))),
    }
}

#[cfg(test)]
fn optional_bytes_field(value: &Value, field: &str) -> Result<Option<Vec<u8>>, WasmPythonError> {
    if matches!(value.get(field), None | Some(Value::Null)) {
        return Ok(None);
    }
    bytes_field(value, field).map(Some)
}

#[cfg(test)]
fn headers_field(value: &Value, field: &str) -> Result<Vec<(String, String)>, WasmPythonError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => Ok(map
            .iter()
            .map(|(key, value)| {
                value
                    .as_str()
                    .map(|text| (key.clone(), text.to_string()))
                    .ok_or_else(|| {
                        WasmPythonError::BridgeJson(format!(
                            "field '{field}' object values must be strings"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let pair = item.as_array().ok_or_else(|| {
                    WasmPythonError::BridgeJson(format!(
                        "field '{field}' header entry must be an array"
                    ))
                })?;
                if pair.len() != 2 {
                    return Err(WasmPythonError::BridgeJson(format!(
                        "field '{field}' header entry must have two items"
                    )));
                }
                let key = pair[0].as_str().ok_or_else(|| {
                    WasmPythonError::BridgeJson(format!(
                        "field '{field}' header name must be a string"
                    ))
                })?;
                let val = pair[1].as_str().ok_or_else(|| {
                    WasmPythonError::BridgeJson(format!(
                        "field '{field}' header value must be a string"
                    ))
                })?;
                Ok((key.to_string(), val.to_string()))
            })
            .collect(),
        _ => Err(WasmPythonError::BridgeJson(format!(
            "field '{field}' must be an object or array"
        ))),
    }
}

/// A table's `rows` are `TableRow` node ids. Cell arrays are the pre-0.4
/// `DataTable` blob and are refused by field name.
fn decode_table_rows(rows: &[Value]) -> Result<Vec<u32>, WasmPythonError> {
    if rows.iter().any(Value::is_array) {
        return Err(WasmPythonError::BridgeJson(
            "Table field 'rows' holds cell arrays, the pre-0.4 DataTable shape: rows are now \
             TableRow node ids; update plexi_sdk"
                .into(),
        ));
    }
    decode_u32_list(rows, "rows")
}

/// A row's complete action, as the SDK wrote it. Empty means none.
fn row_action(value: &UiFields<'_>) -> Option<String> {
    value
        .optional_str("on_select")
        .filter(|action| !action.is_empty())
        .map(str::to_owned)
}

fn decode_u32_list(items: &[Value], field: &str) -> Result<Vec<u32>, WasmPythonError> {
    items
        .iter()
        .map(|item| {
            let n = item.as_u64().ok_or_else(|| {
                WasmPythonError::BridgeJson(format!("field '{field}' contains non-u64"))
            })?;
            u32::try_from(n)
                .map_err(|_| WasmPythonError::BridgeJson(format!("field '{field}' out of range")))
        })
        .collect()
}

fn decode_alignment(value: &str) -> Result<Alignment, WasmPythonError> {
    match value {
        "start" | "left" | "left_top" | "left_center" | "left_bottom" => Ok(Alignment::Start),
        "center" | "center_top" | "center_center" | "center_bottom" => Ok(Alignment::Center),
        "end" | "right" | "right_top" | "right_center" | "right_bottom" => Ok(Alignment::End),
        "stretch" => Ok(Alignment::Stretch),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown alignment: {other}"
        ))),
    }
}

/// A row's or column's `justify`: main-axis placement. Absent is `start`,
/// which places children as rows and columns always have.
fn decode_justify(value: &str) -> Result<Justify, WasmPythonError> {
    const ACCEPTED: &str = "start, center, end, space-between";
    match value {
        "start" => Ok(Justify::Start),
        "center" => Ok(Justify::Center),
        "end" => Ok(Justify::End),
        "space-between" => Ok(Justify::SpaceBetween),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown justify {other:?}; accepted: {ACCEPTED}"
        ))),
    }
}

fn decode_button_style(value: &str) -> Result<ButtonStyle, WasmPythonError> {
    match value {
        "primary" => Ok(ButtonStyle::Primary),
        "secondary" => Ok(ButtonStyle::Secondary),
        "danger" => Ok(ButtonStyle::Danger),
        "ghost" => Ok(ButtonStyle::Ghost),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown button style: {other}"
        ))),
    }
}

fn decode_footer_key_entry(value: &Value) -> Result<FooterKeyEntry, WasmPythonError> {
    let keys = value
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| WasmPythonError::BridgeJson("missing array field 'keys'".to_string()))?
        .iter()
        .map(|k| {
            k.as_str().map(str::to_string).ok_or_else(|| {
                WasmPythonError::BridgeJson("footer key entry 'keys' must be strings".to_string())
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FooterKeyEntry {
        keys,
        description: value
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn decode_pinned_edge(value: &str) -> Result<PinnedEdge, WasmPythonError> {
    match value {
        "bottom" => Ok(PinnedEdge::Bottom),
        "top" => Ok(PinnedEdge::Top),
        "left" => Ok(PinnedEdge::Left),
        "right" => Ok(PinnedEdge::Right),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown pinned edge: {other}"
        ))),
    }
}

/// Decodes a badge color role. Accepts the canonical set (accent, success,
/// warning, danger, neutral) plus the theme's status-role aliases
/// (red/green/yellow — see `sdk/python/plexi_sdk/_theme.py`). There is
/// intentionally no "blue" role; `accent` is the accent/blue-ish role.
fn decode_badge_color(value: &str) -> Result<BadgeColor, WasmPythonError> {
    match value {
        "accent" => Ok(BadgeColor::Accent),
        "success" | "green" => Ok(BadgeColor::Success),
        "warning" | "yellow" => Ok(BadgeColor::Warning),
        "danger" | "red" => Ok(BadgeColor::Danger),
        "neutral" => Ok(BadgeColor::Neutral),
        other => Err(WasmPythonError::BridgeJson(format!(
            "unknown badge color: {other}"
        ))),
    }
}

#[cfg(test)]
#[path = "wasm_python/wire_contract_tests.rs"]
mod wire_contract_tests;

#[path = "wasm_python/fatal_error.rs"]
mod fatal_error;

#[path = "wasm_python/consent.rs"]
mod consent;
pub(crate) use consent::{decided_at_use, is_consent_capability};

#[path = "wasm_python/connections.rs"]
mod connections;

#[path = "wasm_python/control_room.rs"]
pub(crate) mod control_room;

/// Whether a Python plugin is asked for `capability` at each use, and the
/// resource its remembered grant binds (the `net.http` host scope from the
/// manifest's `allowed_hosts`). `None` for a launch-set capability.
#[cfg(test)]
pub(crate) fn consent_grant_resource(
    capability: &str,
    allowed_hosts: &[String],
) -> Option<Option<String>> {
    consent::is_consent_capability(capability).then(|| {
        (capability == crate::app::permissions::Capability::NetHttp.as_str())
            .then(|| consent::host_scope(allowed_hosts))
    })
}

#[cfg(test)]
#[path = "wasm_python/fatal_error_tests.rs"]
mod fatal_error_tests;

#[cfg(test)]
#[path = "wasm_python/consent_tests.rs"]
mod consent_tests;

#[cfg(test)]
#[path = "wasm_python/ai_query_tests.rs"]
mod ai_query_tests;

#[cfg(test)]
#[path = "wasm_python/image_tests.rs"]
mod image_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1386: admission lines from `launch_set_admits`, as (level, line).
    fn admission_lines(logs: &crate::testing::test_log::LogCapture) -> Vec<(log::Level, String)> {
        logs.records()
            .into_iter()
            .filter(|(_, line)| line.starts_with("admission:"))
            .collect()
    }

    fn info_count(logs: &crate::testing::test_log::LogCapture) -> usize {
        admission_lines(logs)
            .iter()
            .filter(|(level, _)| *level == log::Level::Info)
            .count()
    }

    /// A poll that re-allows the same non-sensitive capability writes one
    /// info line; a changed decision, effect or principal writes again.
    #[test]
    fn identical_launch_set_allows_trace_at_info_once() {
        use crate::broker::principal::Principal;
        let logs = crate::testing::test_log::capture();
        let memo = LaunchAdmissionMemo::default();
        let now = std::time::Instant::now();
        let pane = Principal::plugin_in_pane("logs", 913_001);
        let granted = vec!["logs.read".to_string(), "fs.read".to_string()];
        for _ in 0..5 {
            assert!(launch_set_admits(&pane, &granted, "logs.read", &memo, now));
        }
        assert_eq!(info_count(&logs), 1, "five identical polls, one info line");
        assert!(launch_set_admits(&pane, &granted, "fs.read", &memo, now));
        assert_eq!(info_count(&logs), 2, "a different effect is traced");
        let other = Principal::plugin_in_pane("logs", 913_002);
        assert!(launch_set_admits(&other, &granted, "logs.read", &memo, now));
        assert_eq!(info_count(&logs), 3, "a new principal instance is traced");
    }

    /// Denials are never demoted, whatever the capability. A guard: it
    /// passes on alpha too, where nothing is demoted.
    #[test]
    fn launch_set_denials_trace_at_info_every_time() {
        use crate::broker::principal::Principal;
        let logs = crate::testing::test_log::capture();
        let memo = LaunchAdmissionMemo::default();
        let now = std::time::Instant::now();
        let pane = Principal::plugin_in_pane("logs", 913_003);
        for _ in 0..5 {
            assert!(!launch_set_admits(&pane, &[], "logs.read", &memo, now));
        }
        assert_eq!(info_count(&logs), 5);
    }

    /// Sensitive capabilities (the set withheld at launch) keep an info line
    /// on every admission. A guard: it passes on alpha too.
    #[test]
    fn sensitive_launch_set_allows_trace_at_info_every_time() {
        use crate::broker::principal::Principal;
        let logs = crate::testing::test_log::capture();
        let memo = LaunchAdmissionMemo::default();
        let now = std::time::Instant::now();
        let pane = Principal::plugin_in_pane("net", 913_004);
        let granted = vec!["net.http".to_string()];
        for _ in 0..5 {
            assert!(launch_set_admits(&pane, &granted, "net.http", &memo, now));
        }
        assert_eq!(info_count(&logs), 5);
    }

    /// A guest naming a stream of made-up capabilities must not grow the memo:
    /// only a demotable allow keeps an entry.
    #[test]
    fn unknown_or_denied_capabilities_leave_the_memo_empty() {
        use crate::broker::principal::Principal;
        let _logs = crate::testing::test_log::capture();
        let memo = LaunchAdmissionMemo::default();
        let now = std::time::Instant::now();
        let pane = Principal::plugin_in_pane("probe", 913_006);
        let granted: Vec<String> = (0..50).map(|i| format!("made.up.{i}")).collect();
        for name in &granted {
            launch_set_admits(&pane, &granted, name, &memo, now);
            launch_set_admits(&pane, &[], name, &memo, now);
        }
        assert!(!launch_set_admits(&pane, &[], "logs.read", &memo, now));
        assert_eq!(
            memo.0.borrow().len(),
            0,
            "no entry for unknown or denied names"
        );
    }

    #[test]
    fn admission_summary_wakes_an_idle_pane() {
        assert_admission_summary_wake(false);
    }

    #[test]
    fn admission_summary_wakes_a_fatal_pane() {
        assert_admission_summary_wake(true);
    }

    fn admission_test_pane(dir: &Path) -> LivePythonPane {
        std::fs::create_dir_all(dir).expect("create fixture app directory");
        std::fs::write(dir.join("main.py"), "def init(size, args): return []\n")
            .expect("write fixture app");
        let mut config = state_test_config(dir, "test.admission-summary");
        config.capabilities = vec!["logs.read".to_string()];
        LivePythonPane::launch_for_test(config).expect("launch fixture pane")
    }

    fn record_admission_repeats(pane: &LivePythonPane, at: Instant) {
        for _ in 0..3 {
            assert!(launch_set_admits(
                &pane.principal(),
                &pane.config.capabilities,
                "logs.read",
                &pane.launch_admissions,
                at,
            ));
        }
    }

    fn assert_admission_summary_wake(fatal: bool) {
        let dir = tempdir().expect("profile directory");
        let _profile = crate::config::set_test_profile_dir(dir.path().join("profile"));
        let _shared = crate::config::set_test_shared_dir(dir.path().join("shared"));
        let mut pane = admission_test_pane(&dir.path().join("app"));
        // Finish startup before observing the idle wake so decoder activity
        // cannot supply the pass that should come from the admission deadline.
        pane.ensure_initialized(HEADLESS_INIT_VIEWPORT);
        let startup_deadline =
            Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(30));
        while !pane.ready {
            pane.drain_runtime();
            assert!(
                pane.error.is_none(),
                "guest startup failed: {:?}",
                pane.error
            );
            assert!(
                Instant::now() < startup_deadline,
                "guest never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        if fatal {
            pane.fail_for_test("fatal admission test guest");
        }

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            predicted_dt: 0.0,
            ..Default::default()
        };
        for _ in 0..3 {
            let _ = ctx.run_ui(input.clone(), |_| {});
        }

        let logs = crate::testing::test_log::capture();
        let remaining = Duration::from_secs(1);
        let deadline = Instant::now() + remaining;
        record_admission_repeats(&pane, deadline - ADMISSION_REPEAT_SUMMARY_EVERY);
        let service = |pane: &mut LivePythonPane| {
            ctx.run_ui(input.clone(), |ui| pane.service_external_io(ui.ctx()))
                .viewport_output[&egui::ViewportId::ROOT]
                .repaint_delay
        };
        let delay = service(&mut pane);
        assert!(summary_lines(&logs).is_empty(), "summary written early");
        assert!(
            !delay.is_zero() && delay <= remaining,
            "expected a delayed wake within {remaining:?}, got {delay:?}"
        );
        std::thread::sleep(delay);
        let next_delay = service(&mut pane);
        assert_eq!(
            summary_lines(&logs),
            [format!(
                "admission: repeated 2 times since the last trace: {}",
                admission_lines(&logs)[0].1
            )]
        );
        assert_eq!(next_delay, Duration::MAX, "an empty memo needs no wake");
    }

    #[test]
    fn admission_summary_flushes_on_host_stop() {
        assert_admission_summary_flushes_on_quit(
            "host::wasm_python::tests::admission_summary_flushes_on_host_stop",
            false,
        );
    }

    #[test]
    fn admission_summary_flushes_on_backend_exit() {
        assert_admission_summary_flushes_on_quit(
            "host::wasm_python::tests::admission_summary_flushes_on_backend_exit",
            true,
        );
    }

    /// Both quit routes end the child without dropping the pane. Inspect
    /// the actual log file after exit to require each route to flush it.
    fn assert_admission_summary_flushes_on_quit(test: &str, backend_exit: bool) {
        const CHILD_PROFILE: &str = "PLEXI_TEST_ADMISSION_QUIT_PROFILE";
        use crate::app::quit::ExitReason;
        use crate::host::pane::ViewRuntime;

        if let Some(profile) = std::env::var_os(CHILD_PROFILE).map(PathBuf::from) {
            {
                let _profile = crate::config::set_test_profile_dir(profile.clone());
                crate::platform::logging::init(log::LevelFilter::Info, 7, true);
            }
            let mut h = crate::testing::HostHarness::from_profile_dir(&profile);
            let pane_id = h.add_test_pane();
            let mut pane = admission_test_pane(&profile.join("app"));
            pane.set_pipe_owner(crate::host::scope::Scope::Pane {
                pane_id,
                context_id: h.app.windows[0].context_id,
            });
            record_admission_repeats(&pane, Instant::now());
            h.app.windows[0]
                .panes
                .get_mut(&pane_id)
                .unwrap()
                .as_view_mut()
                .unwrap()
                .runtime = ViewRuntime::Python(Box::new(pane));

            if backend_exit {
                eframe::App::on_exit(&mut h.app);
            } else {
                h.app.request_quit(ExitReason::HostStop);
                for _ in 0..2 {
                    h.app.service_quit(&eframe::Frame::_new_kittest());
                }
            }
            panic!("quit returned without exiting");
        }

        let dir = tempdir().expect("child profile");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(CHILD_PROFILE, dir.path())
            .spawn()
            .expect("start child test");
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(20));
        let status = loop {
            if let Some(status) = child.try_wait().expect("read child status") {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().expect("kill hung child");
                child.wait().expect("reap hung child");
                panic!("quit timed out");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let log = std::fs::read_to_string(dir.path().join("plexi.log")).expect("read child log");
        assert!(status.success(), "quit exited with {status}\n{log}");
        assert_eq!(
            log.matches("admission: repeated 2 times since the last trace:")
                .count(),
            1,
            "quit must flush the pending count exactly once\n{log}",
        );
    }

    fn summary_lines(logs: &crate::testing::test_log::LogCapture) -> Vec<String> {
        admission_lines(logs)
            .into_iter()
            .filter(|(level, line)| *level == log::Level::Info && line.contains(" repeated "))
            .map(|(_, line)| line)
            .collect()
    }

    /// The demoted repeats are counted at info when the run changes, once a
    /// minute while it continues, and when the pane's memo is dropped.
    #[test]
    fn demoted_repeats_are_summarized_with_their_count() {
        use crate::broker::principal::Principal;
        let logs = crate::testing::test_log::capture();
        let summaries = |logs: &crate::testing::test_log::LogCapture| -> Vec<String> {
            admission_lines(logs)
                .into_iter()
                .filter(|(level, line)| *level == log::Level::Info && line.contains(" repeated "))
                .map(|(_, line)| line)
                .collect()
        };
        let pane = Principal::plugin_in_pane("logs", 913_005);
        let granted = vec!["logs.read".to_string()];
        let t0 = std::time::Instant::now();
        let memo = LaunchAdmissionMemo::default();
        for _ in 0..4 {
            launch_set_admits(&pane, &granted, "logs.read", &memo, t0);
        }
        assert!(!launch_set_admits(&pane, &[], "logs.read", &memo, t0));
        assert_eq!(summaries(&logs).len(), 1, "a changed decision ends the run");
        assert!(summaries(&logs)[0].starts_with("admission: repeated 3 times"));
        for k in 1..=3u64 {
            let at = t0 + std::time::Duration::from_secs(k);
            launch_set_admits(&pane, &granted, "logs.read", &memo, at);
        }
        let later = t0 + std::time::Duration::from_secs(70);
        launch_set_admits(&pane, &granted, "logs.read", &memo, later);
        assert_eq!(
            summaries(&logs).len(),
            2,
            "a continuing run reports once a minute"
        );
        assert!(summaries(&logs)[1].starts_with("admission: repeated 3 times"));
        launch_set_admits(&pane, &granted, "logs.read", &memo, later);
        drop(memo);
        assert_eq!(
            summaries(&logs).len(),
            3,
            "closing the pane reports the rest"
        );
        assert!(summaries(&logs)[2].starts_with("admission: repeated 1 times"));
    }

    use crate::host::wasm_view::bindings::plexi::platform::types::HttpResponse;
    use crate::host::wasm_view::Modifiers;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};
    use tempfile::tempdir;
    use wasmtime::{Linker, Store};
    use wasmtime_wasi::p1::{self, WasiP1Ctx};
    use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
    use wasmtime_wasi::{DirPerms, FilePerms, WasiCtxBuilder};

    struct NoopWake;
    impl Wake for NoopWake {
        fn wake(self: Arc<Self>) {}
    }

    fn fresh_low_water_arm(
        stdin: &AppendableStdin,
        threshold: LowWaterThreshold,
        wake: StdinWake,
    ) -> LowWaterArm {
        stdin.arm_low_water_wake(LowWaterArmRequest::Fresh { threshold, wake })
    }

    fn state_test_config(workspace_root: &Path, plugin_id: &str) -> PythonLaunchConfig {
        PythonLaunchConfig {
            plugin_id: plugin_id.to_string(),
            plugin_dir: workspace_root.to_path_buf(),
            entry: workspace_root.join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: workspace_root.to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            // These tests exercise root-scoped addressing (same root -> same
            // file, different root -> different file), which is exactly
            // `StateScope::Context`'s contract — `Global` would ignore the
            // root entirely and defeat the premise of every test here.
            state_scopes: vec![crate::host::state_scope::StateScope::Context],
            context_root: workspace_root.to_path_buf(),
        }
    }

    /// Test-only convenience: resolve the state path this fixture's single
    /// declared scope (`Context`, see `state_test_config`) addresses. Real
    /// callers use `state_scope::state_file` directly
    /// once they have resolved which scope they mean; tests here only ever
    /// care about "the one scope this config declares".
    fn python_state_path_for_config(config: &PythonLaunchConfig) -> PathBuf {
        let scope = config
            .state_scopes
            .first()
            .copied()
            .unwrap_or(crate::host::state_scope::StateScope::Global);
        crate::host::state_scope::state_file(scope, &config.plugin_id, &config.context_root)
            .expect("resolve state path")
    }

    #[test]
    fn python_bridge_protected_commands_require_capabilities() {
        let required = |message: Value| {
            plugin_command_from_python_message("test-plugin", &message)
                .ok()
                .flatten()
                .and_then(|command| required_capability_for_python_plugin_command(&command))
        };
        assert_eq!(
            required(serde_json::json!({"type": "spawn_view", "plugin_id": "x"})),
            Some("spawn.plugin")
        );
        assert_eq!(
            required(
                serde_json::json!({"type": "spawn_pane", "plugin_id": "x", "layout": "split_h"})
            ),
            Some("panes.spawn")
        );
        assert_eq!(
            required(serde_json::json!({"type": "focus_pane", "pane_id": 1})),
            Some("panes.control")
        );
        assert_eq!(
            required(serde_json::json!({"type": "show_notification", "title": "t", "body": "b"})),
            Some("notify")
        );
        // Stint 1453: pipes reach other panes, so both pipe effects
        // need the documented `pipe.open` grant.
        assert_eq!(
            required(serde_json::json!({"type": "pipe_send", "generation": 1, "payload": {}})),
            Some("pipe.open")
        );
        assert_eq!(
            required(
                serde_json::json!({"type": "pipe_open_directed", "request_id": "r", "pipe_id": "p", "target_pane_id": 7})
            ),
            Some("pipe.open")
        );
    }

    #[test]
    fn python_bridge_gate_is_manifest_membership() {
        assert!(!manifest_declares(&[], "spawn.plugin"));
        assert!(manifest_declares(
            &["spawn.plugin".to_string()],
            "spawn.plugin"
        ));
        assert!(!manifest_declares(&["spawn.plugin".to_string()], "notify"));
    }

    #[test]
    fn python_bridge_notification_contract_rejects_rich_fields() {
        let supported = plugin_command_from_python_message("test-plugin", &serde_json::json!({
            "type": "show_notification", "title": "Saved", "body": "Done"
        }))
        .expect("message-only notification is supported")
        .expect("message decodes");
        assert!(
            matches!(supported, crate::app::view_trait::ViewCommand::ShowNotification {
            kind: plexi_protocol::NotifyKind::Message, options, image_inline: None, ..
        } if options.is_empty())
        );
        let error = match plugin_command_from_python_message("test-plugin", &serde_json::json!({
            "type": "show_notification", "title": "Ask", "body": "Continue?",
            "kind": "choice", "options": [{"label": "yes"}]
        })) {
            Err(error) => error,
            Ok(_) => panic!("the bridge must not silently discard rich fields"),
        };
        assert!(error.contains("supports title and body only"));
        assert!(error.contains("kind"));
        assert!(error.contains("options"));
    }

    #[test]
    fn python_init_payload_carries_scoped_states_not_a_flat_state() {
        let workspace = tempdir().expect("workspace");
        let config = state_test_config(workspace.path(), "test.scoped-init");

        let payload = python_init_payload(&config, Some(json!({"count": 41})), (480.0, 320.0))
            .expect("single-scope seed");

        // `state_test_config` declares exactly one scope: Context.
        assert_eq!(payload["states"], json!({ "context": { "count": 41 } }));
        assert_eq!(payload["state_scopes"], json!(["context"]));
        assert!(
            payload.get("state").is_none(),
            "init must not carry a flat `state` key: {payload}"
        );
    }

    #[test]
    fn python_init_payload_carries_the_active_host_theme() {
        let workspace = tempdir().expect("workspace");
        let mut config = state_test_config(workspace.path(), "test.theme-init");
        config.theme = std::collections::HashMap::from([
            ("fg".to_string(), "#123456".to_string()),
            ("bg".to_string(), "#abcdef".to_string()),
        ]);

        let payload = python_init_payload(&config, Some(json!({})), (480.0, 320.0))
            .expect("single-scope seed");

        assert_eq!(payload["theme"], json!(config.theme));
        assert!(payload["theme"]
            .as_object()
            .is_some_and(|theme| !theme.is_empty()));
    }

    /// Stint 1681 (review round 3): headless init names the PGAP version, so
    /// an SDK that speaks another refuses at startup.
    #[test]
    fn python_init_payload_names_the_protocol_version() {
        let workspace = tempdir().expect("workspace");
        let config = state_test_config(workspace.path(), "test.protocol-init");

        let payload = python_init_payload(&config, Some(json!({})), (480.0, 320.0))
            .expect("single-scope seed");

        assert_eq!(payload["protocol"], plexi_protocol::PROTOCOL_VERSION);
    }

    #[test]
    fn theme_event_updates_the_cached_python_relaunch_theme() {
        let workspace = tempdir().expect("workspace");
        let mut config = state_test_config(workspace.path(), "test.theme-relaunch");
        let colors = std::collections::HashMap::from([("fg".to_string(), "#123456".to_string())]);

        cache_python_theme_for_relaunch(
            &mut config,
            &plexi_protocol::PlexiEvent::Theme {
                colors: colors.clone(),
            },
        );

        assert_eq!(config.theme, colors);
    }

    /// Stint 0678 audit evidence (Q4/Q5): state is addressed by
    /// `workspace_root`, so the same plugin id launched under a different root
    /// reads a different file and sees nothing. Nothing merges the two, and
    /// nothing warns — this is the "write to a path nobody reads" shape.
    #[test]
    fn audit_0678_state_written_under_one_root_is_invisible_under_another() {
        let profile = tempdir().expect("profile");
        let _profile = crate::config::set_test_profile_dir(profile.path().join("profile"));
        let root_a = tempdir().expect("root a");
        let root_b = tempdir().expect("root b");
        let under_a = state_test_config(root_a.path(), "todo");
        let under_b = state_test_config(root_b.path(), "todo");

        let path_a = python_state_path_for_config(&under_a);
        std::fs::create_dir_all(path_a.parent().expect("state parent")).expect("mkdir");
        crate::platform::fs::atomic_write(&path_a, br#"{"items":["buy milk"]}"#)
            .expect("persist under A");

        assert_eq!(
            load_python_state(&under_a).expect("load under A")["items"],
            json!(["buy milk"])
        );
        assert!(
            load_python_state(&under_b)
                .expect("load under B")
                .is_empty(),
            "a launch rooted elsewhere sees an empty store, not the items"
        );
        assert!(
            !python_state_path_for_config(&under_b).exists(),
            "reading under root B does not create or migrate anything"
        );
    }

    /// Stint 0678 audit evidence that needs a *live* plugin: a real CPython-WASM
    /// pane launched through the production path, so the copy of the root that
    /// actually owns the state path — `PythonLaunchConfig::workspace_root` —
    /// is the one under test.
    ///
    /// **Assertion discipline.** Two earlier audit tests in this set passed
    /// whether or not the defect existed. Both had the same shape: they
    /// asserted an *implementation site's current value* — a private helper
    /// returning `None`, a struct field that had not changed — instead of an
    /// invariant. A fix is free to add a new code path and leave that site
    /// exactly as it was, so such a test cannot tell a fixed system from a
    /// broken one, and its green tick is worth nothing to the doc that cites
    /// it.
    ///
    /// Every test here therefore asserts the **pair a fix must reconcile**:
    /// the stale value *and* its disagreement with the live source of truth it
    /// is supposed to equal. A fix must change one half or the other, so the
    /// pair cannot survive one. `assert_state_address_lost` is the sanctioned
    /// form for the address shape, and refuses to pass unless bytes genuinely
    /// exist to be stranded — an empty fixture cannot fake a loss.
    mod audit_0678 {
        use super::*;

        /// Fails unless a plugin's persisted bytes are genuinely stranded:
        /// `live` must hold real bytes, and `reachable` — the address the
        /// system can still resolve after the operation under test — must be
        /// a different, empty location. Fixing the defect makes the two agree,
        /// which fails this assertion by design.
        fn assert_state_address_lost(live: &Path, reachable: &Path, what: &str) {
            assert!(
                live.is_file(),
                "audit precondition failed for {what}: no bytes at {} to lose",
                live.display()
            );
            assert_ne!(
                reachable, live,
                "{what}: the system still resolves the address the bytes are at — \
                 the defect this test documents no longer reproduces"
            );
            assert!(
                !reachable.is_file(),
                "{what}: the address the system resolves holds bytes of its own at {}",
                reachable.display()
            );
        }

        /// A minimal but real Python plugin: a manifest the registry accepts and a
        /// `.py` entry, which is all `LivePythonPane::launch` needs to start a
        /// runtime. The guest never has to render for the addressing questions
        /// this module asks. Declares `context` scope explicitly — every test
        /// in this module is about context-root-relative addressing, which
        /// only `context` scope resolves against; the manifest-omitted
        /// default is `global` (home-dir-relative, root-independent) and
        /// would make every address assertion here vacuous.
        fn write_python_plugin(parent: &Path, plugin_id: &str) -> PathBuf {
            let plugin_dir = parent.join(plugin_id);
            std::fs::create_dir_all(&plugin_dir).expect("plugin dir");
            std::fs::write(
                plugin_dir.join("manifest.toml"),
                format!(
                    "schema_version = 2\n\n[runtime]\npython_compat = true\nkind = \"python\"\nentry = \"main.py\"\n\n[state]\nscopes = [\"context\"]\n\n[plugin]\nid = \"{plugin_id}\"\nname = \"{plugin_id}\"\nversion = \"0.0.1\"\n\n[[contributes.views]]\nid = \"{plugin_id}.main\"\ndefault = true\n"
                ),
            )
            .expect("write manifest");
            std::fs::write(
                plugin_dir.join("main.py"),
                "def init(size, args): return []\ndef update(event): return []\n\
                 def view(): return None\n",
            )
            .expect("write entry");
            plugin_dir
        }

        /// The address the *running* instance writes to, read off its own
        /// `PythonLaunchConfig` rather than reconstructed from a pane field.
        fn live_state_address(harness: &crate::testing::HostHarness, pane_id: u64) -> PathBuf {
            let win = &harness.app.windows[harness.app.active_window];
            let pane = win
                .panes
                .get(&pane_id)
                .and_then(crate::host::pane::Pane::as_view)
                .expect("the launched pane is a view pane");
            match &pane.runtime {
                crate::host::pane::ViewRuntime::Python(live) => {
                    python_state_path_for_config(&live.config)
                }
                other => panic!("expected a CPython-WASM runtime, got {}", other.type_id()),
            }
        }

        fn seed_items(address: &Path, items: &serde_json::Value) {
            std::fs::create_dir_all(address.parent().expect("state parent")).expect("mkdir");
            crate::platform::fs::atomic_write(
                address,
                &serde_json::to_vec_pretty(&serde_json::json!({ "items": items }))
                    .expect("serialize"),
            )
            .expect("the plugin persists an item");
        }

        /// Q5, positive regression — stint 0680's fix + stint 0686's full
        /// `HostHarness` save→restore round trip. A saved workspace records an
        /// view pane under its real manifest id with launch context, and booting
        /// a fresh `HostHarness::from_profile_dir` against that profile
        /// reconstructs the workspace via `restore_workspace` so the restored
        /// pane resolves the exact state file address the live pane wrote.
        #[test]
        fn saved_view_pane_can_re_address_its_own_state() {
            let profile = tempdir().expect("profile dir");
            let root = tempdir().expect("workspace root");

            let mut harness = crate::testing::HostHarness::from_profile_dir(profile.path());
            let context_id = harness.app.router.get(0).context_id;
            harness
                .app
                .set_context_root(root.path().to_path_buf(), Some(context_id));
            let plugin_dir = write_python_plugin(root.path(), "state-fixture");
            harness
                .app
                .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());

            let pane_id = harness
                .app
                .launch_view_by_path_with_layout_no_review_modal(
                    &plugin_dir.to_string_lossy(),
                    None,
                    Some(root.path().to_path_buf()),
                    &[],
                )
                .expect("launch the plugin")
                .expect("a Python launch returns a pane id");

            let live_address = live_state_address(&harness, pane_id);
            seed_items(&live_address, &serde_json::json!(["buy milk"]));

            harness.app.save_workspace_now();
            let saved = crate::workspace::WorkspaceFile::load_from(profile.path())
                .expect("saved workspace");
            let record = saved
                .windows
                .iter()
                .flat_map(|window| &window.panes)
                .find(|pane| pane.id == pane_id)
                .expect("the view pane is in the saved workspace")
                .clone();

            let manifest_id = harness.app.windows[harness.app.active_window]
                .panes
                .get(&pane_id)
                .and_then(crate::host::pane::Pane::as_view)
                .expect("view pane")
                .manifest_id
                .clone();

            assert_eq!(
                record.plugin_id.as_deref(),
                Some(manifest_id.as_str()),
                "the saved record must name the real plugin, not the runtime kind"
            );
            assert_eq!(
                record.runtime_kind.as_deref(),
                Some("python-wasm"),
                "the runtime kind is tracked as a separate field, not the identity"
            );
            let launch = record
                .launch
                .clone()
                .expect("a Python view pane records launch context");
            let crate::workspace::SavedViewLaunch::Python {
                plugin_dir: recorded_dir,
                args,
            } = &launch
            else {
                panic!("expected a Python launch spec, got {launch:?}");
            };
            // The launch records the resolved (canonical) plugin root.
            assert_eq!(
                recorded_dir,
                &crate::platform::path::canonical_or_self(&plugin_dir),
                "launch context must name the real plugin_dir"
            );
            assert!(args.is_empty());

            // Drop the first harness and boot a fresh HostHarness from the same
            // profile directory, exercising the full WorkspaceFile::load_from →
            // restore_workspace → install_restored_workspace path.
            drop(harness);
            let restored_harness = crate::testing::HostHarness::from_profile_dir(profile.path());
            let restored_pane = restored_harness.app.windows[restored_harness.app.active_window]
                .panes
                .get(&pane_id)
                .and_then(crate::host::pane::Pane::as_view)
                .expect("restored harness must contain the saved view pane");
            assert_eq!(restored_pane.manifest_id, manifest_id);
            assert!(matches!(
                restored_pane.runtime,
                crate::host::pane::ViewRuntime::Python(_)
            ));
            let restored_address = live_state_address(&restored_harness, pane_id);
            assert_eq!(
                restored_address, live_address,
                "the restored pane in a fresh HostHarness must resolve the exact state address the live pane wrote"
            );
        }

        /// Q3 — `set-root` after launch. The context's root moves; the running
        /// plugin's address does not, because it was captured into
        /// `PythonLaunchConfig` at launch and nothing revisits it. Asserted as
        /// a pair: the address is *unchanged*, and it *disagrees* with the
        /// root the context now has. Any addressing fix — call-time resolution
        /// against the live root, or a scope that drops the root entirely —
        /// breaks one half or the other.
        #[test]
        fn audit_0678_set_context_root_leaves_a_running_plugin_at_the_old_address() {
            let mut harness = crate::testing::HostHarness::new();
            let root_a = tempdir().expect("root a");
            let root_b = tempdir().expect("root b");
            let context_id = harness.app.router.get(0).context_id;
            harness
                .app
                .set_context_root(root_a.path().to_path_buf(), Some(context_id));

            // The launch root is the context root — what `resolve_new_pane_cwd`
            // yields for a plugin the registry has no workspace root for.
            let plugin_dir = write_python_plugin(root_a.path(), "state-fixture");
            harness
                .app
                .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
            let pane_id = harness
                .app
                .launch_view_by_path_with_layout_no_review_modal(
                    &plugin_dir.to_string_lossy(),
                    None,
                    Some(root_a.path().to_path_buf()),
                    &[],
                )
                .expect("launch the plugin")
                .expect("a Python launch returns a pane id");
            let at_launch = live_state_address(&harness, pane_id);
            assert_eq!(
                at_launch,
                python_state_path_for_config(&state_test_config(root_a.path(), "state-fixture")),
                "precondition: the running plugin is addressed under the context root"
            );
            seed_items(&at_launch, &serde_json::json!(["buy milk"]));

            harness
                .app
                .set_context_root(root_b.path().to_path_buf(), Some(context_id));

            assert_eq!(
                live_state_address(&harness, pane_id),
                at_launch,
                "the running plugin still writes its launch-time address"
            );
            assert_state_address_lost(
                &at_launch,
                &python_state_path_for_config(&state_test_config(root_b.path(), "state-fixture")),
                "set_context_root while the plugin is running",
            );
        }

        // Q5, third shape — this documented a read that resolved to an implicit
        // second candidate (a channel-neutral global path) when the workspace
        // address had nothing yet, so a launch could be silently seeded from
        // bytes a later write would never touch. Stints 0651/0652 replaced
        // that implicit fallback with explicit `[state] scopes`: the state
        // module's design principle is "fail loud, no silent fallback" (see
        // `state_scope::parse_scopes`) — a plugin that wants both a global and a
        // context copy declares both scopes and the host never guesses which
        // one it meant. There is no implicit second candidate left to
        // reproduce this shape against.
    }

    #[test]
    fn python_state_load_failures_identify_the_file_and_reason() {
        let workspace = tempdir().expect("workspace");
        let config = state_test_config(workspace.path(), "todo");
        let canonical = python_state_path_for_config(&config);
        std::fs::create_dir_all(canonical.parent().expect("canonical parent")).expect("mkdir");
        let assert_load_error = |reason: &str| {
            let error = load_python_state(&config).unwrap_err();
            // Guest-visible text names the state file relative to the context
            // root, never the host absolute path; the host log carries that.
            let relative = canonical.strip_prefix(workspace.path()).expect("inside root");
            assert!(error.contains(&*relative.to_string_lossy()), "{error}");
            assert!(!error.contains(&*workspace.path().to_string_lossy()), "{error}");
            assert!(error.contains(reason), "{error}");
        };

        std::fs::create_dir(&canonical).expect("unreadable state path");
        assert_load_error("not a regular file");
        std::fs::remove_dir(&canonical).expect("remove state dir");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing-target", &canonical)
                .expect("dangling canonical symlink");
            assert_load_error("not a regular file");
            std::fs::remove_file(&canonical).expect("remove dangling symlink");
        }

        std::fs::write(&canonical, b"{not-json").expect("invalid json");
        assert_load_error("parse state JSON");

        std::fs::write(&canonical, b"[1,2,3]").expect("non-object json");
        assert_load_error("not a JSON object");
    }

    #[test]
    fn python_state_atomic_write_replaces_complete_file_without_temp_leak() {
        let workspace = tempdir().expect("workspace");
        let path = workspace.path().join("todo.json");
        std::fs::write(&path, br#"{"version":"old"}"#).expect("seed");

        crate::platform::fs::atomic_write(&path, br#"{"version":"new"}"#).expect("atomic replace");

        assert_eq!(
            std::fs::read(&path).expect("state"),
            br#"{"version":"new"}"#
        );
        let entries: Vec<_> = std::fs::read_dir(workspace.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries, [std::ffi::OsString::from("todo.json")]);
    }

    // ── Guest stdin bounds (stint 0382 fix round) ─────────────────────────

    /// The enforced boundary behind the MCP flood fix: `AppendableStdin`
    /// refuses to buffer past the hard cap, all-or-nothing, and guest
    /// consumption frees capacity. With this in place no code path can turn
    /// "push into guest stdin" into unbounded host memory.
    #[test]
    fn appendable_stdin_hard_cap_is_all_or_nothing_and_frees_on_consume() {
        let stdin = AppendableStdin::default();
        let chunk = vec![b'a'; STDIN_BUFFER_HARD_CAP_BYTES - 1];
        stdin.push(&chunk).expect("push under the cap");
        let err = stdin.push(&[b'b', b'c']).expect_err("cap breach must fail");
        assert!(
            matches!(err, WasmPythonError::StdinBufferFull { .. }),
            "{err}"
        );
        assert_eq!(
            stdin.buffered_bytes(),
            STDIN_BUFFER_HARD_CAP_BYTES - 1,
            "a failed push must buffer nothing"
        );

        // Guest-side consumption frees capacity for new pushes.
        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut storage = vec![0u8; 4096];
        let mut read_buf = ReadBuf::new(&mut storage);
        let mut reader = stdin.clone();
        let polled = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
        assert!(matches!(polled, Poll::Ready(Ok(()))), "{polled:?}");
        assert_eq!(
            stdin.buffered_bytes(),
            STDIN_BUFFER_HARD_CAP_BYTES - 1 - 4096
        );
        stdin
            .push(&vec![b'x'; 4096])
            .expect("freed capacity must accept new bytes");
    }

    /// End-to-end flood containment minus the guest: a real server process
    /// flooding ~200 KiB lines (the measured host-kill shape — RSS grew to
    /// 3 GiB and the host died at 125 s) against a guest that never reads
    /// stdin. The pump must stall at the watermark, report backlog, and leave
    /// everything past it in the bounded channel / OS pipe — host-side
    /// buffering stays within watermark + one line, orders of magnitude under
    /// the old unbounded growth.
    #[cfg(unix)]
    #[test]
    fn mcp_pump_stalls_at_high_water_when_guest_never_reads() {
        use crate::host::mcp_client::{inbound_channel, McpConnection, McpServerConfig};

        let dir = tempdir().expect("tempdir");
        let script = dir.path().join("flood.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\npad=$(head -c 200000 /dev/zero | tr '\\0' 'x')\nwhile :; do printf '{\"pad\":\"%s\"}\\n' \"$pad\"; done\n",
        )
        .expect("write flood script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod flood script");
        }

        let (tx, rx) = inbound_channel();
        let config = McpServerConfig {
            command: script.display().to_string(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            cwd: None,
        };
        let conn = McpConnection::spawn("flood", &config, dir.path(), tx, Arc::new(|| {}))
            .expect("spawn flood server");
        let mut connections = connections::McpLinks::unchecked([("flood".to_string(), conn)]);

        // A guest that never consumes stdin — the worst case the old code
        // turned into unbounded heap growth.
        let stdin = AppendableStdin::default();
        let mut held = None;
        let mut closed_logged = false;
        let wake: StdinWake = Arc::new(|_| {});
        let started = std::time::Instant::now();
        let mut backlogged = false;
        while started.elapsed() < std::time::Duration::from_secs(2) {
            backlogged = pump_mcp_inbound(
                "flood-test",
                &rx,
                &stdin,
                &mut connections,
                &mut held,
                &wake,
                &mut closed_logged,
            );
            if backlogged && stdin.buffered_bytes() >= MCP_STDIN_HIGH_WATER_BYTES {
                // Keep pumping a little longer to prove it stays stalled.
                for _ in 0..20 {
                    backlogged = pump_mcp_inbound(
                        "flood-test",
                        &rx,
                        &stdin,
                        &mut connections,
                                &mut held,
                        &wake,
                        &mut closed_logged,
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert!(backlogged, "a flooding server must report backlog");
        let buffered = stdin.buffered_bytes();
        assert!(
            buffered >= MCP_STDIN_HIGH_WATER_BYTES,
            "pump must fill up to the watermark, buffered {buffered}"
        );
        // Watermark is checked before each pull, so overshoot is at most one
        // line (~200 KiB payload plus JSON framing).
        assert!(
            buffered < MCP_STDIN_HIGH_WATER_BYTES + 300_000,
            "pump must stall at the watermark, buffered {buffered}"
        );
    }

    /// Regression guard for the third-round defect: backlog used to be
    /// reported whenever guest stdin sat above the watermark, with no check
    /// that any MCP line was actually queued — `note_mcp_backpressure` then
    /// scheduled 25 ms repaints forever, a permanent 40 Hz loop on an idle
    /// host whose guest had merely stopped reading (the stdin level can stay
    /// high indefinitely on non-MCP traffic alone). Backlog must mean MCP
    /// work pending: a full stdin with an empty channel is not backlog, and
    /// no consumption wake may be armed.
    #[test]
    fn mcp_pump_reports_no_backlog_without_queued_lines() {
        let (_tx, rx) = crate::host::mcp_client::inbound_channel();
        let stdin = AppendableStdin::default();
        stdin
            .push(&vec![b'x'; MCP_STDIN_HIGH_WATER_BYTES + 1])
            .expect("fill past the watermark with non-MCP traffic");
        let mut connections = connections::McpLinks::unchecked([]);
        let mut held = None;
        let mut closed_logged = false;
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let wake: StdinWake = Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        let backlogged = pump_mcp_inbound(
            "idle-test",
            &rx,
            &stdin,
            &mut connections,
            &mut held,
            &wake,
            &mut closed_logged,
        );
        assert!(
            !backlogged,
            "stdin level alone is not MCP backlog — nothing is queued, so there is no work to wake for"
        );
        assert!(held.is_none());

        // Nothing was armed either: the guest draining later must not fire a
        // wake and drag the host into a pass with no MCP work.
        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut storage = vec![0u8; MCP_STDIN_HIGH_WATER_BYTES + 1];
        let mut read_buf = ReadBuf::new(&mut storage);
        let mut reader = stdin.clone();
        let polled = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
        assert!(matches!(polled, Poll::Ready(Ok(()))), "{polled:?}");
        assert_eq!(stdin.buffered_bytes(), 0);
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no wake may fire when none was armed"
        );
    }

    /// The parked-line lifecycle: host passes while the guest sits above the
    /// watermark park the line and fire nothing (no timer, no repaint storm),
    /// the armed wake fires exactly once when the guest genuinely drains
    /// below the watermark, the next pump pass delivers the parked line, and
    /// once the channel is dry the pump reports no backlog and the disarmed
    /// wake stays silent through further guest reads.
    #[test]
    fn mcp_holdback_wake_fires_once_on_guest_consumption() {
        let (tx, rx) = crate::host::mcp_client::inbound_channel();
        let stdin = AppendableStdin::default();
        stdin
            .push(&vec![b'x'; MCP_STDIN_HIGH_WATER_BYTES])
            .expect("fill to the watermark");
        tx.send((
            "srv".to_string(),
            crate::host::mcp_client::McpLine::Message(r#"{"jsonrpc":"2.0"}"#.to_string()),
        ))
        .expect("queue one MCP line");
        let mut connections = connections::McpLinks::unchecked([]);
        let mut held = None;
        let mut closed_logged = false;
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let wake: StdinWake = Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        // Two passes with no guest progress: parked both times, zero wakes —
        // the host schedules nothing on its own and carries one logical
        // arming token instead of manufacturing another.
        let mut parked_token = None;
        for _ in 0..2 {
            let backlogged = pump_mcp_inbound(
                "hold-test",
                &rx,
                &stdin,
                &mut connections,
                &mut held,
                &wake,
                &mut closed_logged,
            );
            assert!(backlogged, "a queued line behind the watermark is backlog");
            assert!(
                held.is_some(),
                "the undeliverable line is parked, not dropped"
            );
            let token = held
                .as_ref()
                .and_then(|pending| pending.arm_token)
                .expect("parked line carries its arming identity");
            if let Some(previous) = parked_token {
                assert_eq!(token, previous, "repeated passes preserve logical identity");
            }
            parked_token = Some(token);
            assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        // The guest drains below the watermark: exactly one wake.
        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut storage = vec![0u8; MCP_STDIN_HIGH_WATER_BYTES];
        let mut read_buf = ReadBuf::new(&mut storage);
        let mut reader = stdin.clone();
        let polled = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
        assert!(matches!(polled, Poll::Ready(Ok(()))), "{polled:?}");
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The woken pass delivers the parked line and reports drained.
        let backlogged = pump_mcp_inbound(
            "hold-test",
            &rx,
            &stdin,
            &mut connections,
            &mut held,
            &wake,
            &mut closed_logged,
        );
        assert!(!backlogged, "channel dry and nothing parked — no backlog");
        assert!(held.is_none());
        assert!(
            stdin.buffered_bytes() > 0,
            "the parked line must reach guest stdin"
        );

        // Disarmed: further guest reads fire nothing.
        let mut storage = vec![0u8; MCP_STDIN_HIGH_WATER_BYTES];
        let mut read_buf = ReadBuf::new(&mut storage);
        let polled = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
        assert!(matches!(polled, Poll::Ready(Ok(()))), "{polled:?}");
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn mcp_held_line_is_dropped_by_a_relaunch() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\ndef update(event): return []\ndef view(): return None\n",
        )
        .expect("write plugin");
        let mut pane = LivePythonPane::launch_for_test(state_test_config(
            app.path(),
            "test.mcp-relaunch-held-line",
        ))
        .expect("launch pane");

        // Replace the live runtime with a controlled old stdin. Dropping the
        // real runtime first preserves its normal shutdown/join contract.
        let old_stdin = AppendableStdin::default();
        let old_runtime = std::mem::replace(
            &mut pane.runtime,
            WasmPythonRuntime {
                plugin_id: pane.plugin_id.clone(),
                pane_id: None,
                stdin: old_stdin.clone(),
                stdout: DrainableOutput::default(),
                stderr: DrainableOutput::default(),
                thread: None,
                abort: Arc::new(GuestAbort::default()),
                partial_stdout: Vec::new(),
                started: Arc::new(AtomicBool::new(true)),
            },
        );
        drop(old_runtime);

        old_stdin.push(b"x").expect("seed old stdin watermark");
        let old_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let old_wake_counter = Arc::clone(&old_wakes);
        let old_token = match fresh_low_water_arm(
            &old_stdin,
            LowWaterThreshold::new(1).expect("nonzero test threshold"),
            Arc::new(move |_| {
                old_wake_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        ) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("old stdin must arm, got {outcome:?}"),
        };
        pane.mcp_held = Some(McpHeldLine {
            server_id: "srv".to_string(),
            line: crate::host::mcp_client::McpLine::Message(r#"{"id":1}"#.to_string()),
            arm_token: Some(old_token),
        });

        pane.relaunch_for_test().expect("relaunch pane");

        assert_eq!(
            old_wakes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "dropping the old runtime must resolve its accepted waiter"
        );
        assert!(
            pane.mcp_held.is_none(),
            "the old guest's line must not reach the new one"
        );
        pane.mcp_connections = connections::McpLinks::unchecked([]);
        let backlogged = pump_mcp_inbound(
            &pane.plugin_id,
            &pane.mcp_rx,
            &pane.runtime.stdin,
            &mut pane.mcp_connections,
            &mut pane.mcp_held,
            &pane.mcp_stdin_wake,
            &mut pane.mcp_stdin_closed_logged,
        );
        assert!(!backlogged, "nothing is left to deliver");
        assert!(
            !pane
                .runtime
                .stdin
                .queued_for_test()
                .windows(b"mcp_message".len())
                .any(|bytes| bytes == b"mcp_message"),
            "no line of the old guest's server was delivered"
        );
        assert!(
            !pane.mcp_stdin_closed_logged,
            "controlled replacement must not look like a wrong-input violation"
        );
    }

    /// Regression guard for the fourth-round defect: `close()` racing ahead
    /// of the arm. Arming used to ignore `closed`, so an arm that lost the
    /// race installed a wake no future read could ever fire — the parked
    /// line was stranded forever, a silent permanent hang. A closed stdin
    /// must report [`LowWaterArm::Closed`] instead of arming, and the pump
    /// must drop the undeliverable line loudly rather than park it.
    #[test]
    fn mcp_pump_drops_lines_when_stdin_closes_before_arm() {
        let (tx, rx) = crate::host::mcp_client::inbound_channel();
        let dir = tempdir().expect("tempdir");
        let config = crate::host::mcp_client::McpServerConfig {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            env: std::collections::BTreeMap::new(),
            cwd: None,
        };
        let connection = crate::host::mcp_client::McpConnection::spawn(
            "srv",
            &config,
            dir.path(),
            tx.clone(),
            Arc::new(|| {}),
        )
        .expect("spawn quiet server");
        let stdin = AppendableStdin::default();
        stdin
            .push(&vec![b'x'; MCP_STDIN_HIGH_WATER_BYTES])
            .expect("fill to the watermark");
        tx.send((
            "srv".to_string(),
            crate::host::mcp_client::McpLine::Message(r#"{"jsonrpc":"2.0"}"#.to_string()),
        ))
        .expect("queue one MCP line");
        let mut connections = connections::McpLinks::unchecked([("srv".to_string(), connection)]);
        let mut held = None;
        let mut closed_logged = false;
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let wake: StdinWake = Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        // Close BEFORE the pump gets a chance to arm — the reviewer's race.
        stdin.close();

        let backlogged = pump_mcp_inbound(
            "close-race",
            &rx,
            &stdin,
            &mut connections,
            &mut held,
            &wake,
            &mut closed_logged,
        );
        assert!(
            !backlogged,
            "a closed stdin has no deliverable future — parking here strands the line forever"
        );
        assert!(
            held.is_none(),
            "nothing may be parked against a closed stdin"
        );
        assert!(
            connections.is_empty(),
            "closed guest stdin must tear down every connection immediately"
        );
        assert!(closed_logged, "the closed-input diagnostic is latched");
        // Nothing was armed and nothing may ever fire: the guest is gone, so
        // a wake here would wait on a read that will never happen.
        assert!(matches!(
            fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::new(|_| {}),),
            LowWaterArm::Closed
        ));
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// `BelowThreshold` is only an observation while the arm lock is held.
    /// Teardown may close stdin before the caller appends, so `push` must
    /// enforce the closed boundary too instead of accepting stranded bytes.
    #[test]
    fn appendable_stdin_rejects_push_after_close() {
        let stdin = AppendableStdin::default();
        assert!(matches!(
            fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::new(|_| {}),),
            LowWaterArm::BelowThreshold
        ));

        stdin.close();

        let error = stdin
            .push(b"undeliverable")
            .expect_err("closed stdin must reject bytes");
        assert!(matches!(error, WasmPythonError::StdinClosed), "{error}");
        assert_eq!(stdin.buffered_bytes(), 0);
    }

    /// Regression guard for the sixth-round defect 1 — the interleaving the
    /// per-check tests missed: arm observes `BelowThreshold`, teardown closes
    /// stdin, THEN the push runs and rejects. That reject used to fall into
    /// the generic per-line error branch: connections stayed live (a quiet
    /// server was never torn down) and the diagnostic was never latched, so
    /// later input kept logging per line. The closed-push reject must run the
    /// same full cleanup as the closed-arm outcome: backlog dropped,
    /// connections cleared, one latched error.
    #[cfg(unix)]
    #[test]
    fn mcp_delivery_tears_down_when_stdin_closes_between_arm_and_push() {
        let (tx, rx) = crate::host::mcp_client::inbound_channel();
        let dir = tempdir().expect("tempdir");
        let config = crate::host::mcp_client::McpServerConfig {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            env: std::collections::BTreeMap::new(),
            cwd: None,
        };
        let connection = crate::host::mcp_client::McpConnection::spawn(
            "srv",
            &config,
            dir.path(),
            tx.clone(),
            Arc::new(|| {}),
        )
        .expect("spawn quiet server");
        let mut connections = connections::McpLinks::unchecked([("srv".to_string(), connection)]);
        let mut closed_logged = false;
        let stdin = AppendableStdin::default();

        // The real interleaving, step by step: the pump's arm observes an
        // open, below-watermark stdin...
        assert!(matches!(
            fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::new(|_| {}),),
            LowWaterArm::BelowThreshold
        ));
        // ...teardown closes it before the pump's push runs...
        stdin.close();
        // ...and a second line is already queued behind the one in hand.
        tx.send((
            "srv".to_string(),
            crate::host::mcp_client::McpLine::Message(r#"{"id":2}"#.to_string()),
        ))
        .expect("queue trailing line");

        let outcome = deliver_mcp_line(
            "close-mid-delivery",
            "srv".to_string(),
            crate::host::mcp_client::McpLine::Message(r#"{"id":1}"#.to_string()),
            &rx,
            &stdin,
            &mut connections,
            &mut closed_logged,
        );
        assert!(
            matches!(outcome, McpDelivery::GuestGone),
            "a closed-stdin reject means nothing on this channel can ever deliver"
        );
        assert!(
            connections.is_empty(),
            "the quiet server must be torn down, not left live"
        );
        assert!(closed_logged, "the diagnostic must latch on this path too");
        // The queued message backlog is equally undeliverable and must be
        // drained. Tearing down the server can race a late `Closed`
        // notification from its reader thread into the channel — that is
        // fine (the next pass drops it under the latch) — but no Message
        // line may survive.
        while let Ok((_, l)) = rx.try_recv() {
            assert!(
                matches!(l, crate::host::mcp_client::McpLine::Closed(_)),
                "queued message lines must be drained, found {l:?}"
            );
        }

        // Later input must not add per-line errors: the latch stays set and
        // cleanup stays idempotent.
        drop_undeliverable_mcp_backlog(
            "close-mid-delivery",
            &rx,
            &mut connections,
            Some((
                "srv".to_string(),
                crate::host::mcp_client::McpLine::Message(r#"{"id":3}"#.to_string()),
            )),
            &mut closed_logged,
        );
        assert!(closed_logged);
        assert!(connections.is_empty());
    }

    /// Regression guard for the sixth-round defect 2 — the arm-then-arm
    /// interleaving: arming while a *different* wake is armed used to
    /// silently replace it, contradicting the documented every-armed-wake-
    /// fires guarantee; a discarded waiter is exactly how parked work gets
    /// stranded. Supersession resolves the replaced token immediately, while
    /// checking the same token (the pump's per-pass pattern) stays silent.
    #[test]
    fn stdin_low_water_supersession_never_strands_a_waiter() {
        let stdin = AppendableStdin::default();
        stdin
            .push(&vec![b'x'; MCP_STDIN_HIGH_WATER_BYTES])
            .expect("fill to the watermark");

        let a_fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a_counter = Arc::clone(&a_fired);
        let wake_a: StdinWake = Arc::new(move |_| {
            a_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let b_fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let b_counter = Arc::clone(&b_fired);
        let wake_b: StdinWake = Arc::new(move |_| {
            b_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        // Arm A, then identify the SAME logical arming by its token: no fire.
        let token_a = match fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::clone(&wake_a)) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("fresh arm must install A, got {outcome:?}"),
        };
        assert_eq!(
            stdin.arm_low_water_wake(LowWaterArmRequest::Existing(token_a)),
            LowWaterArm::StillArmed { token: token_a }
        );
        assert_eq!(a_fired.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Fresh work supersedes A even though callback identity is irrelevant.
        let token_b = match fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::clone(&wake_b)) {
            LowWaterArm::Superseded { token, superseded } => {
                assert_eq!(superseded, token_a);
                token
            }
            outcome => panic!("fresh B must supersede A, got {outcome:?}"),
        };
        assert_eq!(
            a_fired.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a superseded waiter must fire, never be silently dropped"
        );
        assert_eq!(b_fired.load(std::sync::atomic::Ordering::SeqCst), 0);

        // The consumption edge fires the current occupant exactly once.
        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut storage = vec![0u8; MCP_STDIN_HIGH_WATER_BYTES];
        let mut read_buf = ReadBuf::new(&mut storage);
        let mut reader = stdin.clone();
        let polled = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
        assert!(matches!(polled, Poll::Ready(Ok(()))), "{polled:?}");
        assert_eq!(b_fired.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(a_fired.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            stdin.arm_low_water_wake(LowWaterArmRequest::Existing(token_b)),
            LowWaterArm::Stale { token: token_b }
        );
    }

    /// Logical arming identity cannot come from the callback allocation: two
    /// pending operations may deliberately share one callback. Each accepted
    /// operation must still be resolved exactly once.
    #[test]
    fn stdin_low_water_distinct_armings_can_share_callback_allocation() {
        let stdin = AppendableStdin::default();
        stdin
            .push(&vec![b'x'; MCP_STDIN_HIGH_WATER_BYTES])
            .expect("fill to the watermark");

        let fired = Arc::new(Mutex::new(Vec::new()));
        let fired_tokens = Arc::clone(&fired);
        let wake: StdinWake = Arc::new(move |token| {
            fired_tokens
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(token);
        });

        let token_a = match fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::clone(&wake)) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("fresh arm must install A, got {outcome:?}"),
        };
        let token_b = match fresh_low_water_arm(&stdin, MCP_STDIN_HIGH_WATER, Arc::clone(&wake)) {
            LowWaterArm::Superseded { token, superseded } => {
                assert_eq!(superseded, token_a);
                token
            }
            outcome => panic!("fresh B must supersede A, got {outcome:?}"),
        };
        assert_eq!(
            *fired.lock().unwrap_or_else(|e| e.into_inner()),
            vec![token_a]
        );

        stdin.close();
        assert_eq!(
            *fired.lock().unwrap_or_else(|e| e.into_inner()),
            vec![token_a, token_b],
            "close must resolve the remaining accepted arming"
        );
    }

    #[test]
    fn stdin_low_water_rejects_zero_threshold_instead_of_stranding_a_waiter() {
        let stdin = AppendableStdin::default();
        assert!(LowWaterThreshold::new(0).is_none());
        let state = stdin
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let InputLifecycle::Open(open) = &state.lifecycle else {
            panic!("new stdin must be open");
        };
        assert!(open.low_water.is_none(), "no zero-threshold arm can exist");
        assert!(state.low_water_owner.is_none(), "no arming was accepted");
    }

    #[test]
    fn stdin_low_water_token_reports_the_wrong_input_without_claiming_resolution() {
        let stdin_a = AppendableStdin::default();
        stdin_a.push(b"x").expect("seed stdin A");
        let token = match fresh_low_water_arm(
            &stdin_a,
            LowWaterThreshold::new(1).expect("nonzero test threshold"),
            Arc::new(|_| {}),
        ) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("expected stdin A to arm, got {outcome:?}"),
        };

        let stdin_b = AppendableStdin::default();
        stdin_b.push(b"x").expect("seed stdin B");
        let token_b = match fresh_low_water_arm(
            &stdin_b,
            LowWaterThreshold::new(1).expect("nonzero test threshold"),
            Arc::new(|_| {}),
        ) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("expected stdin B to arm, got {outcome:?}"),
        };
        let outcome = stdin_b.arm_low_water_wake(LowWaterArmRequest::Existing(token));

        assert_eq!(
            outcome,
            LowWaterArm::WrongInput { token },
            "a foreign token remains owned by stdin A"
        );
        assert_eq!(
            stdin_a.arm_low_water_wake(LowWaterArmRequest::Existing(token)),
            LowWaterArm::StillArmed { token },
            "probing stdin B must not resolve stdin A's token"
        );
        assert_eq!(
            stdin_b.arm_low_water_wake(LowWaterArmRequest::Existing(token_b)),
            LowWaterArm::StillArmed { token: token_b },
            "probing with a foreign token must not disturb stdin B's waiter"
        );
        stdin_a.close();
        stdin_b.close();
    }

    /// Bounded transition-model check for the whole low-water boundary. The
    /// same callback allocation is reused for every fresh arming; only the
    /// returned token distinguishes logical work. Every action sequence is
    /// checked against a small independent model, then closed to prove no
    /// accepted token is stranded or resolved more than once.
    #[test]
    fn appendable_stdin_low_water_matches_transition_model() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Action {
            ArmFresh,
            CheckLatest,
            CheckForeign,
            Push,
            Drain,
            Close,
        }

        const ACTIONS: [Action; 6] = [
            Action::ArmFresh,
            Action::CheckLatest,
            Action::CheckForeign,
            Action::Push,
            Action::Drain,
            Action::Close,
        ];
        const THRESHOLD: LowWaterThreshold = LowWaterThreshold::new(2).unwrap();
        const STEPS: usize = 5;

        let sequence_count = ACTIONS.len().pow(STEPS as u32);
        let mut coverage = [false; 9];
        for encoded in 0..sequence_count {
            let mut value = encoded;
            let mut sequence = [Action::ArmFresh; STEPS];
            for action in &mut sequence {
                *action = ACTIONS[value % ACTIONS.len()];
                value /= ACTIONS.len();
            }
            for pair in sequence.windows(2) {
                coverage[0] |= pair == [Action::ArmFresh, Action::Close];
                coverage[1] |= pair == [Action::Close, Action::ArmFresh];
                coverage[2] |= pair == [Action::ArmFresh, Action::ArmFresh];
                coverage[3] |= pair == [Action::Close, Action::Drain];
                coverage[4] |= pair == [Action::Drain, Action::Close];
                coverage[5] |= pair == [Action::Close, Action::Close];
            }
            for triple in sequence.windows(3) {
                coverage[6] |= triple == [Action::ArmFresh, Action::Drain, Action::Push];
                coverage[7] |= triple == [Action::ArmFresh, Action::Push, Action::Drain];
                coverage[8] |= triple == [Action::ArmFresh, Action::Close, Action::Push];
            }

            let foreign_stdin = AppendableStdin::default();
            foreign_stdin
                .push(&[b'f'; THRESHOLD.get()])
                .expect("seed foreign watermark");
            let foreign_fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let foreign_counter = Arc::clone(&foreign_fired);
            let foreign_token = match fresh_low_water_arm(
                &foreign_stdin,
                THRESHOLD,
                Arc::new(move |_| {
                    foreign_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            ) {
                LowWaterArm::Armed { token } => token,
                outcome => panic!("foreign stdin must arm, got {outcome:?}"),
            };

            let stdin = AppendableStdin::default();
            stdin
                .push(&[b'x'; THRESHOLD.get()])
                .expect("seed watermark");
            let fired = Arc::new(Mutex::new(Vec::<LowWaterToken>::new()));
            let callback_fired = Arc::clone(&fired);
            let shared_wake: StdinWake = Arc::new(move |token| {
                callback_fired
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(token);
            });

            let mut open = true;
            let mut buffered = THRESHOLD.get();
            let mut current = None;
            let mut latest = None;
            let mut accepted = Vec::new();

            for action in sequence {
                match action {
                    Action::ArmFresh => {
                        let outcome =
                            fresh_low_water_arm(&stdin, THRESHOLD, Arc::clone(&shared_wake));
                        if !open {
                            assert_eq!(outcome, LowWaterArm::Closed, "{sequence:?}");
                        } else if buffered < THRESHOLD.get() {
                            assert_eq!(outcome, LowWaterArm::BelowThreshold, "{sequence:?}");
                        } else if let Some(previous) = current {
                            let LowWaterArm::Superseded { token, superseded } = outcome else {
                                panic!("{sequence:?}: expected supersession, got {outcome:?}");
                            };
                            assert_eq!(superseded, previous, "{sequence:?}");
                            accepted.push(token);
                            latest = Some(token);
                            current = Some(token);
                        } else {
                            let LowWaterArm::Armed { token } = outcome else {
                                panic!("{sequence:?}: expected fresh arm, got {outcome:?}");
                            };
                            accepted.push(token);
                            latest = Some(token);
                            current = Some(token);
                        }
                    }
                    Action::CheckLatest => {
                        if let Some(token) = latest {
                            let outcome =
                                stdin.arm_low_water_wake(LowWaterArmRequest::Existing(token));
                            let expected = if !open {
                                LowWaterArm::Closed
                            } else if current == Some(token) {
                                LowWaterArm::StillArmed { token }
                            } else {
                                LowWaterArm::Stale { token }
                            };
                            assert_eq!(outcome, expected, "{sequence:?}");
                        }
                    }
                    Action::CheckForeign => {
                        assert_eq!(
                            stdin.arm_low_water_wake(LowWaterArmRequest::Existing(foreign_token)),
                            LowWaterArm::WrongInput {
                                token: foreign_token,
                            },
                            "{sequence:?}"
                        );
                        assert_eq!(
                            foreign_stdin
                                .arm_low_water_wake(LowWaterArmRequest::Existing(foreign_token,)),
                            LowWaterArm::StillArmed {
                                token: foreign_token,
                            },
                            "{sequence:?}: wrong-input probe must not resolve the owner"
                        );
                    }
                    Action::Push => {
                        let outcome = stdin.push(b"p");
                        if open {
                            outcome.expect("open push");
                            buffered += 1;
                        } else {
                            assert!(matches!(outcome, Err(WasmPythonError::StdinClosed)));
                        }
                    }
                    Action::Drain => {
                        let waker = Waker::from(Arc::new(NoopWake));
                        let mut cx = Context::from_waker(&waker);
                        let mut storage = [0u8; 16];
                        let mut read_buf = ReadBuf::new(&mut storage);
                        let mut reader = stdin.clone();
                        let outcome = Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf);
                        if buffered > 0 {
                            assert!(matches!(outcome, Poll::Ready(Ok(()))), "{sequence:?}");
                            buffered = buffered.saturating_sub(read_buf.filled().len());
                            if buffered < THRESHOLD.get() {
                                current = None;
                            }
                        } else if open {
                            assert!(matches!(outcome, Poll::Pending), "{sequence:?}");
                        } else {
                            assert!(matches!(outcome, Poll::Ready(Ok(()))), "{sequence:?}");
                        }
                    }
                    Action::Close => {
                        stdin.close();
                        open = false;
                        current = None;
                    }
                }

                let observed = fired.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for token in &observed {
                    assert!(
                        accepted.contains(token),
                        "{sequence:?}: unknown token fired"
                    );
                    assert_eq!(
                        observed
                            .iter()
                            .filter(|candidate| *candidate == token)
                            .count(),
                        1,
                        "{sequence:?}: token {token:?} resolved more than once"
                    );
                }
            }

            stdin.close();
            foreign_stdin.close();
            assert_eq!(
                foreign_fired.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{sequence:?}: foreign token must remain owned until its stdin resolves it"
            );
            let observed = fired.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for token in accepted {
                assert_eq!(
                    observed
                        .iter()
                        .filter(|candidate| **candidate == token)
                        .count(),
                    1,
                    "{sequence:?}: accepted token {token:?} was stranded or double-resolved"
                );
            }
        }

        assert!(
            coverage.into_iter().all(|covered| covered),
            "the enumerated model must include every named ordering"
        );
    }

    /// The callback may still be running after the waiter has been extracted.
    /// A producer push racing that callback must neither block on the stdin
    /// mutex nor resurrect the resolved token.
    #[test]
    fn appendable_stdin_push_racing_low_water_fire_keeps_token_resolved() {
        let stdin = AppendableStdin::default();
        stdin.push(b"xx").expect("seed watermark");
        let callback_entered = Arc::new(std::sync::Barrier::new(2));
        let callback_release = Arc::new(std::sync::Barrier::new(2));
        let entered = Arc::clone(&callback_entered);
        let release = Arc::clone(&callback_release);
        let wake: StdinWake = Arc::new(move |_| {
            entered.wait();
            release.wait();
        });
        let token = match fresh_low_water_arm(
            &stdin,
            LowWaterThreshold::new(2).expect("nonzero test threshold"),
            wake,
        ) {
            LowWaterArm::Armed { token } => token,
            outcome => panic!("expected fresh arm, got {outcome:?}"),
        };

        let mut reader = stdin.clone();
        let read = std::thread::spawn(move || {
            let waker = Waker::from(Arc::new(NoopWake));
            let mut cx = Context::from_waker(&waker);
            let mut storage = [0u8; 1];
            let mut read_buf = ReadBuf::new(&mut storage);
            Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf)
        });

        callback_entered.wait();
        stdin
            .push(b"p")
            .expect("callback runs outside the stdin mutex");
        assert_eq!(
            stdin.arm_low_water_wake(LowWaterArmRequest::Existing(token)),
            LowWaterArm::Stale { token }
        );
        callback_release.wait();
        assert!(matches!(
            read.join().expect("join reader"),
            Poll::Ready(Ok(()))
        ));
    }

    // ── resolve_plugin_fs_path (stint 0508: workspace jail + picker grants) ──

    /// Relative paths keep the exact pre-grant jail behavior.
    #[test]
    fn resolve_plugin_fs_path_keeps_relative_workspace_jail() {
        let workspace = tempdir().expect("workspace");
        std::fs::write(workspace.path().join("note.txt"), "hi").expect("seed");

        let resolved = resolve_plugin_fs_path(workspace.path(), &[], "note.txt", false)
            .expect("workspace-relative read resolves");
        assert_eq!(
            resolved,
            workspace.path().canonicalize().unwrap().join("note.txt")
        );
        let escape = resolve_plugin_fs_path(workspace.path(), &[], "../outside.txt", false);
        assert!(escape.is_err(), "parent-dir escape must stay rejected");
    }

    /// Absolute paths are rejected outright when no grant covers them — even
    /// paths inside the workspace itself must go through the relative jail.
    #[test]
    fn resolve_plugin_fs_path_rejects_absolute_paths_without_grants() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "secret").expect("seed");

        let denied =
            resolve_plugin_fs_path(workspace.path(), &[], &secret.to_string_lossy(), false);
        assert!(denied.is_err(), "ungranted absolute path must be rejected");

        let workspace_file = workspace.path().join("inside.txt");
        std::fs::write(&workspace_file, "inside").expect("seed inside");
        let denied = resolve_plugin_fs_path(
            workspace.path(),
            &[],
            &workspace_file.to_string_lossy(),
            false,
        );
        assert!(
            denied.is_err(),
            "absolute form of a workspace file must still go through the relative jail"
        );
    }

    /// A file grant covers exactly that file; a sibling in the same directory
    /// stays rejected.
    #[test]
    fn resolve_plugin_fs_path_accepts_granted_file_only() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let picked = outside.path().join("picked.txt");
        let sibling = outside.path().join("sibling.txt");
        std::fs::write(&picked, "picked").expect("seed picked");
        std::fs::write(&sibling, "sibling").expect("seed sibling");
        let grants = vec![canonicalize_picked_path(&picked).expect("grant")];

        let allowed =
            resolve_plugin_fs_path(workspace.path(), &grants, &picked.to_string_lossy(), false)
                .expect("granted file readable");
        assert_eq!(allowed, picked.canonicalize().unwrap());
        let denied =
            resolve_plugin_fs_path(workspace.path(), &grants, &sibling.to_string_lossy(), false);
        assert!(denied.is_err(), "sibling of granted file must be rejected");
    }

    /// A folder grant covers the subtree, including new write targets, while
    /// paths outside the folder stay rejected.
    #[test]
    fn resolve_plugin_fs_path_folder_grant_covers_subtree() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let folder = outside.path().join("project");
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("inner.txt"), "inner").expect("seed");
        let grants = vec![canonicalize_picked_path(&folder).expect("grant")];

        let read = resolve_plugin_fs_path(
            workspace.path(),
            &grants,
            &folder.join("inner.txt").to_string_lossy(),
            false,
        );
        assert!(read.is_ok(), "file under granted folder readable: {read:?}");
        let write = resolve_plugin_fs_path(
            workspace.path(),
            &grants,
            &folder.join("new.txt").to_string_lossy(),
            true,
        );
        assert!(
            write.is_ok(),
            "new file under granted folder writable: {write:?}"
        );
        let denied = resolve_plugin_fs_path(
            workspace.path(),
            &grants,
            &outside.path().join("evil.txt").to_string_lossy(),
            true,
        );
        assert!(
            denied.is_err(),
            "outside the granted folder must be rejected"
        );
    }

    /// A save-as grant targets a file that does not exist yet: the write
    /// resolves through the canonicalized parent, and reading it back after
    /// the write succeeds through the same grant.
    #[test]
    fn resolve_plugin_fs_path_save_grant_round_trips_new_file() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let target = outside.path().join("exported.txt");
        let grants = vec![canonicalize_picked_path(&target).expect("grant")];

        let write =
            resolve_plugin_fs_path(workspace.path(), &grants, &target.to_string_lossy(), true)
                .expect("save-as target writable before it exists");
        std::fs::write(&write, "exported").expect("write");
        let read =
            resolve_plugin_fs_path(workspace.path(), &grants, &target.to_string_lossy(), false)
                .expect("granted save-as target readable after write");
        assert_eq!(std::fs::read_to_string(read).unwrap(), "exported");
    }

    /// A symlink under a granted folder that points outside the grant is
    /// rejected: canonicalization resolves the target before the scope check.
    #[test]
    fn resolve_plugin_fs_path_symlink_cannot_escape_grant() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let folder = outside.path().join("granted");
        std::fs::create_dir(&folder).expect("mkdir");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "secret").expect("seed");
        std::os::unix::fs::symlink(&secret, folder.join("link.txt")).expect("symlink");
        let grants = vec![canonicalize_picked_path(&folder).expect("grant")];

        let denied = resolve_plugin_fs_path(
            workspace.path(),
            &grants,
            &folder.join("link.txt").to_string_lossy(),
            false,
        );
        assert!(
            denied.is_err(),
            "symlink escaping the granted folder must be rejected: {denied:?}"
        );
    }

    /// Feed stderr through one classifier the way the pane does — one call
    /// per `drain_stderr` — then flush the trailing partial line.
    fn classify_stderr(chunks: &[&str]) -> Vec<GuestStderrRecord> {
        let mut classifier = GuestStderrClassifier::new();
        let mut records: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| classifier.push(chunk))
            .collect();
        records.extend(classifier.flush());
        records
    }

    fn exception_lines(records: &[GuestStderrRecord]) -> Vec<&str> {
        records
            .iter()
            .filter(|record| record.kind == GuestStderrKind::TracebackException)
            .map(|record| record.line.as_str())
            .collect()
    }

    /// Stint 0417: the benign CPython WASI startup line classifies as noise so
    /// it doesn't drown real guest tracebacks — but only that line, and never
    /// at the cost of the traceback it is concatenated in front of.
    #[test]
    fn guest_stderr_isolates_benign_wasi_startup_noise_from_the_payload() {
        let records = classify_stderr(&[
            "  Could not find platform dependent libraries <exec_prefix>  \n\
             Could not find platform dependent libraries <exec_prefix>\n\
             \n\
             Traceback (most recent call last):\n\
             \x20 File \"logs.py\", line 10, in <module>\n\
             NameError: x\n",
        ]);
        assert_eq!(
            records
                .iter()
                .filter(|record| record.kind == GuestStderrKind::BenignWasiStartup)
                .count(),
            2
        );
        assert_eq!(exception_lines(&records), vec!["NameError: x"]);
        // Every record is one physical line: a continuation with no host
        // prefix is exactly what stint 0643 exists to prevent.
        assert!(records.iter().all(|record| !record.line.contains('\n')));
    }

    /// Stint 0643 regression. The marker must land on the exception, not on
    /// whichever frame line happened to end a drain. Real repro shape: a
    /// `RuntimeError` under the `runpy` bootstrap frames, arriving in the two
    /// chunks the pane actually saw — the header and first frame in one
    /// drain, the rest in the next.
    #[test]
    fn guest_stderr_marks_the_exception_not_the_first_frame_across_drains() {
        let records = classify_stderr(&[
            "Traceback (most recent call last):\n\
             \x20 File \"<frozen runpy>\", line 198, in _run_module_as_main\n",
            "  File \"<frozen runpy>\", line 88, in _run_code\n\
             \x20 File \"/app/main.py\", line 7, in <module>\n\
             \x20   raise RuntimeError(\"PR2530_TRACEBACK_SENTINEL\")\n\
             RuntimeError: PR2530_TRACEBACK_SENTINEL\n",
        ]);
        assert_eq!(
            exception_lines(&records),
            vec!["RuntimeError: PR2530_TRACEBACK_SENTINEL"]
        );
        assert!(records
            .iter()
            .filter(|record| record.line.starts_with("File "))
            .all(|record| record.kind == GuestStderrKind::TracebackFrame));
    }

    /// A chained traceback has two exceptions and must mark both — and must
    /// not mark the sentence between them.
    #[test]
    fn guest_stderr_marks_both_halves_of_a_chained_traceback() {
        let records = classify_stderr(&["Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 3, in <module>\n\
             \x20   1 / 0\n\
             ZeroDivisionError: division by zero\n\
             \n\
             During handling of the above exception, another exception occurred:\n\
             \n\
             Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 5, in <module>\n\
             \x20   raise RuntimeError(\"PR2530_TRACEBACK_SENTINEL\")\n\
             RuntimeError: PR2530_TRACEBACK_SENTINEL\n"]);
        assert_eq!(
            exception_lines(&records),
            vec![
                "ZeroDivisionError: division by zero",
                "RuntimeError: PR2530_TRACEBACK_SENTINEL",
            ]
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.kind == GuestStderrKind::TracebackChainSeparator)
                .map(|record| record.line.as_str())
                .collect::<Vec<_>>(),
            vec!["During handling of the above exception, another exception occurred:"]
        );
    }

    /// `raise ... from ...` uses the other separator sentence.
    #[test]
    fn guest_stderr_marks_both_halves_of_a_direct_cause_chain() {
        let records = classify_stderr(&["Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 3, in <module>\n\
             KeyError: 'token'\n\
             \n\
             The above exception was the direct cause of the following exception:\n\
             \n\
             Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 5, in <module>\n\
             RuntimeError: config load failed\n"]);
        assert_eq!(
            exception_lines(&records),
            vec!["KeyError: 'token'", "RuntimeError: config load failed"]
        );
    }

    /// A multi-line exception message is one exception: the first line is the
    /// exception, the rest are its detail, and no detail line steals the mark.
    #[test]
    fn guest_stderr_keeps_a_multi_line_exception_message_as_one_exception() {
        let records = classify_stderr(&["Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 9, in <module>\n\
             ValueError: manifest is invalid:\n\
             missing key: name\n\
             missing key: version\n"]);
        assert_eq!(
            exception_lines(&records),
            vec!["ValueError: manifest is invalid:"]
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.kind == GuestStderrKind::TracebackExceptionDetail)
                .map(|record| record.line.as_str())
                .collect::<Vec<_>>(),
            vec!["missing key: name", "missing key: version"]
        );
    }

    /// A compile-time `SyntaxError` prints no `Traceback` header at all, and
    /// its caret line is part of the frame, not the exception.
    #[test]
    fn guest_stderr_marks_a_headerless_syntax_error_block() {
        let records = classify_stderr(&["  File \"/app/main.py\", line 2\n\
             \x20   def broken(:\n\
             \x20              ^\n\
             SyntaxError: invalid syntax\n"]);
        assert_eq!(
            exception_lines(&records),
            vec!["SyntaxError: invalid syntax"]
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.kind == GuestStderrKind::TracebackFrame)
                .count(),
            3
        );
    }

    /// A bare `KeyboardInterrupt` has no `: message` and is still the
    /// exception — the frame block ended at it.
    #[test]
    fn guest_stderr_marks_a_bare_keyboard_interrupt() {
        let records = classify_stderr(&["Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 12, in <module>\n\
             \x20   sleep(60)\n\
             KeyboardInterrupt\n"]);
        assert_eq!(exception_lines(&records), vec!["KeyboardInterrupt"]);
    }

    /// `drain_stderr` splits on byte boundaries, not line boundaries: a line
    /// cut in half must be rejoined before it is classified, never logged as
    /// two fragments.
    #[test]
    fn guest_stderr_rejoins_a_line_split_mid_drain() {
        let records = classify_stderr(&[
            "Traceback (most recent call last):\n  File \"/app/main.py\", line 7, in <mod",
            "ule>\nRuntimeError: PR2530_TRAC",
            "EBACK_SENTINEL",
        ]);
        assert_eq!(
            exception_lines(&records),
            vec!["RuntimeError: PR2530_TRACEBACK_SENTINEL"]
        );
        assert_eq!(records.len(), 3);
    }

    /// A guest that never writes a newline must still reach the log.
    #[test]
    fn guest_stderr_flushes_an_unterminated_line_past_the_buffer_cap() {
        let mut classifier = GuestStderrClassifier::new();
        assert!(classifier
            .push(&"x".repeat(MAX_BUFFERED_STDERR_LINE))
            .is_empty());
        let records = classifier.push("y");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, GuestStderrKind::Payload);
        assert_eq!(records[0].line.len(), MAX_BUFFERED_STDERR_LINE + 1);
    }

    /// Ordinary guest stderr with no traceback in it stays ordinary.
    #[test]
    fn guest_stderr_leaves_plain_output_unmarked() {
        let records = classify_stderr(&["warning one\nwarning two\n"]);
        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| record.kind == GuestStderrKind::Payload));
    }

    #[test]
    fn traceback_exception_line_uses_the_final_exception() {
        assert_eq!(
            traceback_exception_line(
                "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\nImportError: fixture import failure\n"
            ),
            Some("ImportError: fixture import failure")
        );
    }

    #[test]
    fn traceback_exception_line_waits_for_an_unindented_exception() {
        assert_eq!(
            traceback_exception_line(
                "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\n"
            ),
            None
        );
    }

    #[test]
    fn traceback_exception_line_prefers_the_last_chained_exception() {
        assert_eq!(
            traceback_exception_line(
                "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\nValueError: original\n\nDuring handling of the above exception, another exception occurred:\n\nTraceback (most recent call last):\n  File \"main.py\", line 3, in <module>\nTypeError: chained failure\n"
            ),
            Some("TypeError: chained failure")
        );
    }

    #[test]
    fn traceback_exception_line_accepts_a_bare_exception_name() {
        assert_eq!(
            traceback_exception_line(
                "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\nKeyboardInterrupt\n"
            ),
            Some("KeyboardInterrupt")
        );
    }

    #[test]
    fn pending_traceback_exception_ignores_a_partial_line_while_the_guest_lives() {
        let buffer = "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\nImportErr";
        assert_eq!(pending_traceback_exception(buffer, false), None);
        assert_eq!(pending_traceback_exception(buffer, true), Some("ImportErr"));
        let completed = format!("{buffer}or: fixture import failure\n");
        assert_eq!(
            pending_traceback_exception(&completed, false),
            Some("ImportError: fixture import failure")
        );
    }

    #[test]
    fn python_lifecycle_reads_liveness_from_the_runtime_not_the_tree() {
        // The bug: a guest that dies after its first frame must not keep
        // reporting `running` off its stale tree.
        assert_eq!(python_lifecycle(None, true, true), ("exited", None));
        assert_eq!(python_lifecycle(None, true, false), ("exited", None));
        assert_eq!(python_lifecycle(None, false, true), ("running", None));
        assert_eq!(python_lifecycle(None, false, false), ("starting", None));
        assert_eq!(
            python_lifecycle(Some("ImportError: nope"), true, true),
            ("failed", Some("ImportError: nope"))
        );
    }

    #[test]
    fn python_keys_use_sdk_lowercase_names() {
        assert_eq!(python_key_name(egui::Key::ArrowDown), "down");
        assert_eq!(python_key_name(egui::Key::Escape), "escape");
        assert_eq!(python_key_name(egui::Key::Enter), "enter");
    }

    #[test]
    fn python_key_name_maps_digit_keys_to_plain_digits() {
        assert_eq!(python_key_name(egui::Key::Num0), "0");
        assert_eq!(python_key_name(egui::Key::Num1), "1");
        assert_eq!(python_key_name(egui::Key::Num2), "2");
        assert_eq!(python_key_name(egui::Key::Num3), "3");
        assert_eq!(python_key_name(egui::Key::Num4), "4");
        assert_eq!(python_key_name(egui::Key::Num5), "5");
        assert_eq!(python_key_name(egui::Key::Num6), "6");
        assert_eq!(python_key_name(egui::Key::Num7), "7");
        assert_eq!(python_key_name(egui::Key::Num8), "8");
        assert_eq!(python_key_name(egui::Key::Num9), "9");
    }

    #[test]
    fn python_key_name_maps_plus_and_punctuation_to_literal_glyphs() {
        assert_eq!(python_key_name(egui::Key::Plus), "+");
        assert_eq!(python_key_name(egui::Key::Slash), "/");
        assert_eq!(python_key_name(egui::Key::Minus), "-");
        assert_eq!(python_key_name(egui::Key::Equals), "=");
        assert_eq!(python_key_name(egui::Key::Backslash), "\\");
        assert_eq!(python_key_name(egui::Key::Semicolon), ";");
        assert_eq!(python_key_name(egui::Key::Colon), ":");
        assert_eq!(python_key_name(egui::Key::Quote), "'");
        assert_eq!(python_key_name(egui::Key::Backtick), "`");
        assert_eq!(python_key_name(egui::Key::Comma), ",");
        assert_eq!(python_key_name(egui::Key::Period), ".");
        assert_eq!(python_key_name(egui::Key::OpenBracket), "[");
        assert_eq!(python_key_name(egui::Key::CloseBracket), "]");
    }

    #[test]
    fn authoring_key_table_round_trips_through_python_and_wasm_translators() {
        let cases: &[(&str, &str)] = &[
            ("enter", "enter"),
            ("return", "enter"),
            ("backspace", "backspace"),
            ("delete", "delete"),
            ("space", "space"),
            ("tab", "tab"),
            ("up", "up"),
            ("down", "down"),
            ("left", "left"),
            ("right", "right"),
            ("home", "home"),
            ("end", "end"),
            ("pageup", "pageup"),
            ("pagedown", "pagedown"),
            ("insert", "insert"),
            ("+", "+"),
            ("plus", "+"),
            ("-", "-"),
            ("minus", "-"),
            ("*", "*"),
            ("asterisk", "*"),
            ("/", "/"),
            ("slash", "/"),
            ("=", "="),
            ("equals", "="),
            ("0", "0"),
            ("5", "5"),
            ("9", "9"),
            ("a", "a"),
            ("z", "z"),
            ("f1", "f1"),
            ("f12", "f12"),
        ];
        for &(input, expected) in cases {
            let raw = crate::app::key_str_to_egui_raw_input(input)
                .unwrap_or_else(|| panic!("key_str_to_egui_raw_input({input:?}) must succeed"));
            let py_events = python_key_events(&raw.events);
            assert_eq!(
                py_events.len(),
                2,
                "python_key_events for {input:?} must emit press + release"
            );
            assert_eq!(py_events[0]["key"], expected, "python press for {input:?}");
            assert_eq!(py_events[0]["pressed"], true);
            assert_eq!(
                py_events[1]["key"], expected,
                "python release for {input:?}"
            );
            assert_eq!(py_events[1]["pressed"], false);

            let wasm_events: Vec<_> = raw
                .events
                .iter()
                .filter_map(crate::host::wasm_pane::translate_key_event)
                .collect();
            assert_eq!(
                wasm_events.len(),
                2,
                "translate_key_event for {input:?} must emit press + release"
            );
            assert_eq!(wasm_events[0].key, expected, "wasm press for {input:?}");
            assert!(wasm_events[0].pressed);
            assert_eq!(wasm_events[1].key, expected, "wasm release for {input:?}");
            assert!(!wasm_events[1].pressed);
        }
    }

    #[test]
    fn python_key_tap_keeps_press_and_release_in_one_bridge_batch() {
        let raw = crate::app::key_str_to_egui_raw_input("right").expect("right key");

        let events = python_key_events(&raw.events);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["key"], "right");
        assert_eq!(events[0]["pressed"], true);
        assert_eq!(events[1]["key"], "right");
        assert_eq!(events[1]["pressed"], false);
    }

    /// Bare Escape drives CloseView, and every command chord belongs to the host.
    /// Python and component-WASM plugins must enforce the same boundary.
    #[test]
    fn python_key_events_reserves_all_command_chords_for_the_host() {
        let bare_escape = [egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        assert!(
            python_key_events(&bare_escape).is_empty(),
            "bare Escape must not reach the guest — it drives host CloseView"
        );

        let cmd_escape = [egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }];
        assert!(
            python_key_events(&cmd_escape).is_empty(),
            "command chords belong exclusively to the host"
        );

        let cmd_d = [egui::Event::Key {
            key: egui::Key::D,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }];
        assert!(
            python_key_events(&cmd_d).is_empty(),
            "Cmd+D must never arrive at a Python plugin as bare delete input"
        );
    }

    #[test]
    fn text_input_escape_bridge_encodes_only_bare_escape_press() {
        let bare_escape = [egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        assert_eq!(
            python_text_input_escape_events(&bare_escape),
            vec![json!({
                "key": "escape",
                "pressed": true,
                "modifiers": {"ctrl": false, "shift": false, "alt": false, "meta": false}
            })]
        );

        let cmd_escape = [egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }];
        assert!(python_text_input_escape_events(&cmd_escape).is_empty());
    }

    #[test]
    fn python_host_event_wire_delivers_cross_runtime_plugin_events() {
        let wire = encode_python_host_event(plexi_protocol::PlexiEvent::PluginEvent {
            subscription_id: "sub-1".to_string(),
            plugin_id: "wasm-counter".to_string(),
            event: "count.changed".to_string(),
            event_id: 7,
            resource_id: "counter-1".to_string(),
            trigger_mode: plexi_protocol::TriggerMode::Conversation,
            summary: Some("Count changed".to_string()),
            payload: Some(json!({"count": 2})),
            state_ref: None,
            created_at: "2026-07-13T00:00:00Z".to_string(),
        })
        .unwrap();

        assert_eq!(wire["type"], "plugin_event");
        assert_eq!(wire["plugin_id"], "wasm-counter");
        assert_eq!(wire["event"], "count.changed");
        assert_eq!(wire["payload"]["count"], 2);
    }

    #[test]
    fn python_event_effects_use_shared_host_requests() {
        let subscribe = plugin_command_from_python_message("test-plugin", &json!({
            "type": "subscribe_event_streams",
            "request_id": "subscribe-1",
            "plugin_id": "wasm-counter",
            "event_names": ["count.changed"],
            "payload_mode": "full",
            "trigger_mode": "conversation",
            "resource_id": null,
        }))
        .expect("subscribe decoding")
        .expect("subscribe command");
        assert!(matches!(
            subscribe,
            crate::app::view_trait::ViewCommand::PluginEventRequest {
                request: plexi_protocol::HostRequest::SubscribePluginEvents {
                    request_id,
                    plugin_id,
                    event_names,
                    ..
                },
                ..
            } if request_id == "subscribe-1"
                && plugin_id == "wasm-counter"
                && event_names == vec!["count.changed".to_string()]
        ));

        let emit = plugin_command_from_python_message("test-plugin", &json!({
            "type": "emit_event",
            "event": "note.saved",
            "actor": "plugin",
            "summary": "Saved note",
            "resource_id": "note-1",
            "revision_after": "rev-2",
            "payload_json": "{\"title\":\"Hello\"}",
            "changed_resources": ["note-1"],
        }))
        .expect("emit decoding")
        .expect("emit command");
        assert!(matches!(
            emit,
            crate::app::view_trait::ViewCommand::PluginEventRequest {
                request: plexi_protocol::HostRequest::EmitEvent {
                    event,
                    payload: Some(payload),
                    ..
                },
                ..
            } if event == "note.saved" && payload["title"] == "Hello"
        ));
    }

    #[test]
    fn unsupported_sdk_node_is_rejected_explicitly() {
        let error = decode_node_data(&json!({"type": "Accordion"})).unwrap_err();
        assert!(error
            .to_string()
            .contains("unsupported CPython-WASM UINode type: Accordion"));
    }

    #[test]
    fn sdk_node_rejects_an_unread_key() {
        let error = decode_node_data(&json!({
            "type": "TextInput",
            "multline": true,
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("TextInput"), "{error}");
        assert!(error.contains("multline"), "{error}");
    }

    #[test]
    fn raw_button_defaults_to_no_click_action() {
        let node =
            decode_node_data(&json!({"type": "button", "label": "Disabled", "disabled": true}))
                .expect("a disabled button can omit its action");
        let UiNodeData::Button(button) = node.data else {
            panic!("expected button");
        };
        assert!(button.disabled);
        assert!(button.on_click.is_empty());
    }

    #[test]
    fn raw_column_defaults_to_empty_children() {
        let node = decode_node_data(&json!({"type": "column"})).expect("an empty column is valid");
        let UiNodeData::Column(column) = node.data else {
            panic!("expected column");
        };
        assert!(column.children.is_empty());
    }

    #[test]
    fn sdk_node_rejects_non_ascii_hex_colors_without_panicking() {
        for color in ["#aé000", "#aé00000"] {
            let error = decode_node_data(&json!({"type": "text", "text": "Color", "color": color}))
                .unwrap_err();
            assert!(error.to_string().contains("invalid color"), "{error}");
        }
    }

    #[test]
    fn unread_ui_keys_are_logged_for_full_and_delta_updates() {
        let logs = crate::testing::test_log::capture();
        let node = json!({"id": 0, "key": "0", "data": {"type": "markdown", "txet": "Hello"}});
        let mut admitted = None;
        let result = decode_full_tree(
            "typo-probe",
            &json!({"tree": {"root": 0, "nodes": [node.clone()]}}),
            Default::default(),
            0,
            &mut admitted,
        );
        assert!(
            matches!(result, Some(DecodedOutput::ViewRefused(reason)) if reason.contains("markdown") && reason.contains("txet"))
        );
        assert!(admitted.is_none());

        let base = decode_python_ui_tree_value(&json!({
            "root": 0, "nodes": [{"id": 0, "key": "0", "data": {"type": "TextInput"}}],
        }))
        .expect("valid base");
        let result = decode_tree_delta(
            "typo-probe",
            &json!({"changed": [node]}),
            Default::default(),
            0,
            &Some(Arc::new(base)),
        );
        assert!(
            matches!(result, Err(reason) if reason.contains("markdown") && reason.contains("txet"))
        );
        assert_eq!(
            logs.records()
                .iter()
                .filter(|(level, message)| {
                    *level == log::Level::Info
                        && ["typo-probe", "markdown", "txet"]
                            .iter()
                            .all(|part| message.contains(part))
                })
                .count(),
            2,
        );
    }

    // Stint 0445: good-by-default inter-child spacing. When a plugin declares no
    // `gap`, the decoder fills in the design-token default; an explicit value
    // (including `0.0`, meaning "pack flush") always wins over the default.
    #[test]
    fn container_gap_defaults_when_unset_and_explicit_value_wins() {
        let col_default =
            decode_node_data(&json!({"type": "column", "children": []})).expect("decode column");
        let UiNodeData::Column(c) = col_default.data else {
            panic!("expected column");
        };
        assert_eq!(
            c.gap,
            crate::ui::style::SPACE_MD,
            "an unset column gap must fall back to the SPACE_MD token"
        );

        let row_default =
            decode_node_data(&json!({"type": "row", "children": []})).expect("decode row");
        let UiNodeData::Row(r) = row_default.data else {
            panic!("expected row");
        };
        assert_eq!(
            r.gap,
            crate::ui::style::SPACE_SM,
            "an unset row gap must fall back to the SPACE_SM token"
        );
        assert_eq!(
            r.align,
            Alignment::Center,
            "an unset row align must center children vertically"
        );

        let col_zero = decode_node_data(&json!({"type": "column", "children": [], "gap": 0.0}))
            .expect("decode column");
        let UiNodeData::Column(c) = col_zero.data else {
            panic!("expected column");
        };
        assert_eq!(c.gap, 0.0, "an explicit gap=0 must pack children flush");

        let row_explicit = decode_node_data(&json!({"type": "row", "children": [], "gap": 20.0}))
            .expect("decode row");
        let UiNodeData::Row(r) = row_explicit.data else {
            panic!("expected row");
        };
        assert_eq!(r.gap, 20.0, "an explicit row gap must be honored verbatim");
    }

    #[test]
    fn manifest_http_hosts_allow_exact_and_subdomains_only() {
        use crate::host::services::http_host_allowed;
        let hosts = vec!["api.example.com".to_string()];
        assert!(http_host_allowed("https://api.example.com/v1", &hosts));
        assert!(http_host_allowed("https://x.api.example.com/v1", &hosts));
        assert!(!http_host_allowed(
            "https://api.example.com.evil.test",
            &hosts
        ));
        assert!(!http_host_allowed("file:///tmp/secret", &hosts));
    }

    #[test]
    fn continuous_scheduler_preserves_sixty_fps_budget() {
        let interval = scheduler_repaint_after(Some("continuous"), Some(60));
        assert!(interval <= std::time::Duration::from_nanos(16_666_667));
        assert!(interval >= std::time::Duration::from_nanos(16_666_666));
    }

    #[test]
    fn python_runtime_waits_for_nonzero_viewport_before_init() {
        assert!(!valid_python_viewport(0.0, 100.0));
        assert!(!valid_python_viewport(640.0, 0.0));
        assert!(valid_python_viewport(640.0, 360.0));
    }

    #[test]
    fn fixed_deadline_skips_missed_intervals_without_round_trip_drift() {
        let start = std::time::Instant::now();
        let interval = std::time::Duration::from_millis(100);

        let next = advance_fixed_deadline(start, interval, start + interval * 3 + interval / 2);

        assert_eq!(next.duration_since(start), interval * 4);
    }

    #[test]
    fn scheduled_mode_allows_only_one_render_transaction() {
        let now = std::time::Instant::now();
        let mut scheduler = PythonFrameScheduler::new(now);

        let frame_id = scheduler.poll_render(now).expect("first frame");

        assert!(scheduler.poll_render(now).is_none());
        assert_eq!(scheduler.complete_frame(frame_id), Some(now));
    }

    #[test]
    fn scheduled_mode_uses_new_deadline_after_returning_to_idle() {
        let now = std::time::Instant::now();
        let delay = std::time::Duration::from_millis(100);
        let mut scheduler = PythonFrameScheduler::new(now);
        let frame_id = scheduler.poll_render(now).expect("first frame");
        scheduler.complete_frame(frame_id).expect("complete frame");

        scheduler.request_render_after(now, delay);

        assert_eq!(scheduler.next_repaint_deadline(now), Some(now + delay));
    }

    #[test]
    fn component_tree_becomes_visible_only_at_matching_frame_commit() {
        let now = std::time::Instant::now();
        let mut scheduler = PythonFrameScheduler::new(now);
        let frame_id = scheduler.poll_render(now).expect("first frame");
        let pending_tree = decode_python_ui_tree_value(
            &serde_json::from_str(
                r#"{"root":0,"nodes":[{"id":0,"key":"0","data":{"type":"text","text":"new"}}]}"#,
            )
            .expect("valid JSON"),
        )
        .expect("pending tree");
        let mut pending = HashMap::from([(frame_id, Arc::new(pending_tree))]);
        let mut visible = None;
        let mut visible_seq = 0;

        assert!(visible.is_none());
        assert!(commit_python_frame(
            &mut scheduler,
            &mut pending,
            &mut visible,
            &mut visible_seq,
            frame_id,
        )
        .is_some());
        assert!(pending.is_empty());
        assert!(visible.is_some());
        assert_eq!(
            visible_seq, 1,
            "committing a tree bumps the generation the renderer reconciles against"
        );
    }

    #[test]
    fn continuous_scheduler_stops_repainting_when_guest_misses_deadline() {
        let now = std::time::Instant::now();
        let interval = scheduler_repaint_after(Some("continuous"), Some(60));
        let mut scheduler = PythonFrameScheduler::new(now);
        scheduler.set_mode(Some("continuous"), Some(60), now);
        scheduler.poll_render(now).expect("first frame");
        scheduler.poll_render(now + interval).expect("second frame");
        scheduler
            .poll_render(now + interval * 2)
            .expect("third frame");

        assert!(scheduler
            .next_repaint_deadline(now + interval * 3)
            .is_none());
    }

    #[test]
    fn continuous_scheduler_coalesces_guest_wake_into_next_host_deadline() {
        let now = std::time::Instant::now();
        let mut scheduler = PythonFrameScheduler::new(now);
        scheduler.set_mode(Some("continuous"), Some(60), now);
        scheduler.poll_render(now).expect("first frame");

        assert!(scheduler.next_repaint_deadline(now).is_some());
    }

    #[test]
    fn continuous_scheduler_admits_one_frame_before_the_presentation_deadline() {
        let now = std::time::Instant::now();
        let interval = scheduler_repaint_after(Some("continuous"), Some(60));
        let mut scheduler = PythonFrameScheduler::new(now);
        scheduler.set_mode(Some("continuous"), Some(60), now);
        let first = scheduler.poll_render(now).expect("first frame");
        scheduler
            .complete_frame(first)
            .expect("complete first frame");

        let wake_at = now + interval - CONTINUOUS_FRAME_HEADROOM;
        assert_eq!(scheduler.next_repaint_deadline(now), Some(wake_at));
        scheduler.poll_render(wake_at).expect("second frame");
        assert!(scheduler.poll_render(now + interval).is_none());
    }

    #[test]
    fn continuous_scheduler_sends_one_transaction_per_host_tick() {
        let start = std::time::Instant::now();
        let interval = scheduler_repaint_after(Some("continuous"), Some(60));
        let mut scheduler = PythonFrameScheduler::new(start);
        scheduler.set_mode(Some("continuous"), Some(60), start);
        let mut frame_id = scheduler.poll_render(start).expect("first frame");

        for tick in 1..=120 {
            let now = start + interval * tick;
            assert_eq!(scheduler.complete_frame(frame_id), Some(now - interval));
            frame_id = scheduler.poll_render(now).expect("next frame");
            assert_eq!(
                scheduler.next_repaint_deadline(now),
                Some(now + interval - CONTINUOUS_FRAME_HEADROOM)
            );
        }
    }

    #[test]
    fn python_timer_without_capability_is_not_armed() {
        let app = tempdir().expect("plugin dir");
        let _profile = crate::config::set_test_profile_dir(app.path().join("profile"));
        let _shared = crate::config::set_test_shared_dir(app.path().join("shared"));
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\n",
        )
        .expect("write plugin");
        let logs = crate::testing::test_log::capture();
        let mut pane = LivePythonPane::launch_for_test(state_test_config(app.path(), "test.timer"))
            .expect("launch pane");
        pane.handle_message(json!({"type": "set_timer", "timer_id": "tick", "after_ms": 1}));
        assert!(pane.timers.is_empty(), "undeclared timer must not be armed");
        assert!(logs.records().iter().any(|(level, line)| {
            *level == log::Level::Info
                && line == "plugin::test.timer: timer refused: missing capability timer"
        }));
    }

    #[test]
    fn python_timer_with_capability_fires_and_can_be_cancelled() {
        let app = tempdir().expect("plugin dir");
        let _profile = crate::config::set_test_profile_dir(app.path().join("profile"));
        let _shared = crate::config::set_test_shared_dir(app.path().join("shared"));
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\n",
        )
        .expect("write plugin");
        let _monitor = timer_monitor();
        let mut config = state_test_config(app.path(), "test.timer");
        config.declared_capabilities = vec!["timer".to_string()];
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        pane.handle_message(
            json!({"type": "set_timer", "timer_id": "tick", "after_ms": 1, "repeat": true}),
        );
        pane.timers.get_mut("tick").expect("armed timer").deadline = std::time::Instant::now();
        pane.fire_due_timers();
        assert_eq!(pane.pending_timer_events, vec!["tick"]);
        assert!(
            pane.timers.contains_key("tick"),
            "repeating timer stays armed"
        );
        pane.handle_message(json!({"type": "cancel_timer", "timer_id": "tick"}));
        assert!(pane.timers.is_empty());
    }

    #[test]
    fn python_timer_cancel_needs_no_capability() {
        let app = tempdir().expect("plugin dir");
        let _profile = crate::config::set_test_profile_dir(app.path().join("profile"));
        let _shared = crate::config::set_test_shared_dir(app.path().join("shared"));
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\n",
        )
        .expect("write plugin");
        let _monitor = timer_monitor();
        let mut config = state_test_config(app.path(), "test.timer");
        config.declared_capabilities = vec!["timer".to_string()];
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        pane.handle_message(json!({"type": "set_timer", "timer_id": "tick", "after_ms": 1}));
        assert!(pane.timers.contains_key("tick"), "armed");
        pane.config.declared_capabilities.clear();
        pane.handle_message(json!({"type": "cancel_timer", "timer_id": "tick"}));
        assert!(pane.timers.is_empty());
    }

    /// The profile's monitor, opened before a pane as the launch gate does.
    fn timer_monitor() -> Arc<crate::broker::gate::PermissionMonitor> {
        // The monitor is cached by the canonical path, so the folder exists first.
        std::fs::create_dir_all(crate::config::config_dir()).expect("profile dir");
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            .expect("tests run as the host")
    }

    #[test]
    fn render_transaction_carries_due_timer_events() {
        let event = python_render_event(7, vec!["drop".to_string()]);

        assert_eq!(event["frame_id"], 7);
        assert_eq!(event["timer_ids"], json!(["drop"]));
    }

    #[test]
    fn external_io_installs_a_wake_target_before_any_paint() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\n",
        )
        .expect("write plugin");
        let mut pane =
            LivePythonPane::launch_for_test(state_test_config(app.path(), "test.hidden-wake"))
                .expect("launch pane");
        pane.service_external_io(&egui::Context::default());
        assert!(
            pane.repaint.lock().expect("repaint lock").is_some(),
            "guest replies must have a host wake target before the pane ever paints"
        );
    }

    #[test]
    fn appendable_stdin_waits_then_delivers_appended_json_line() {
        let mut input = AppendableStdin::default();
        let waker = Waker::from(Arc::new(NoopWake));
        let mut context = Context::from_waker(&waker);
        let mut bytes = [0_u8; 64];
        let mut read = ReadBuf::new(&mut bytes);
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut read)
            .is_pending());

        input
            .push_json_line(&json!({"type": "render"}))
            .expect("append JSON");
        let mut read = ReadBuf::new(&mut bytes);
        assert!(Pin::new(&mut input)
            .poll_read(&mut context, &mut read)
            .is_ready());
        assert_eq!(read.filled(), b"{\"type\":\"render\"}\n");
    }

    #[test]
    fn drainable_output_preserves_stream_across_drains() {
        let output = DrainableOutput::default();
        let mut writer = output.clone();
        let waker = Waker::from(Arc::new(NoopWake));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut writer)
            .poll_write(&mut context, b"one\n")
            .is_ready());
        assert_eq!(output.drain(), b"one\n");
        assert!(Pin::new(&mut writer)
            .poll_write(&mut context, b"two\n")
            .is_ready());
        assert_eq!(output.drain(), b"two\n");
    }

    #[test]
    fn drainable_output_blocks_until_guest_writes_then_wakes_decoder() {
        let output = DrainableOutput::default();
        let mut writer = output.clone();
        let reader = output.clone();
        let handle = std::thread::spawn(move || reader.wait_and_drain());
        // Give the reader time to park on the condvar, then write.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let waker = Waker::from(Arc::new(NoopWake));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut writer)
            .poll_write(&mut context, b"frame_done\n")
            .is_ready());
        assert_eq!(
            handle.join().expect("reader thread"),
            Some(b"frame_done\n".to_vec())
        );
    }

    #[test]
    fn drainable_output_close_unblocks_decoder_with_none() {
        let output = DrainableOutput::default();
        let reader = output.clone();
        let handle = std::thread::spawn(move || reader.wait_and_drain());
        std::thread::sleep(std::time::Duration::from_millis(20));
        output.close();
        assert_eq!(handle.join().expect("reader thread"), None);
    }

    #[test]
    fn state_persist_resolves_against_live_context_root_and_rejects_undeclared_scope() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\ndef update(event): return []\ndef view():\n    from plexi_sdk.ui import Text\n    return Text('x')\n",
        )
        .expect("write plugin");
        let root_a = tempdir().expect("root a");
        let root_b = tempdir().expect("root b");
        let config = PythonLaunchConfig {
            plugin_id: "test.state-scope".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: vec![
                crate::host::state_scope::StateScope::Global,
                crate::host::state_scope::StateScope::Context,
            ],
            context_root: root_a.path().to_path_buf(),
        };
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");

        // Context-scoped persist lands inside the launching context root and
        // ensures the plugin_states gitignore so the state cannot be committed.
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 1})));
        let file_a = root_a
            .path()
            .join(".plexi/plugin_states/test.state-scope.json");
        let persisted: Value =
            serde_json::from_slice(&std::fs::read(&file_a).expect("state file under root A"))
                .expect("valid JSON");
        assert_eq!(persisted, json!({"k": 1}));
        let ignore_a =
            std::fs::read_to_string(root_a.path().join(".plexi/.gitignore")).expect("gitignore");
        assert!(
            ignore_a.lines().any(|line| line.trim() == "plugin_states/"),
            "context-scope persist must ensure the plugin_states ignore: {ignore_a:?}"
        );

        // Resolution follows a context root change at runtime — the next
        // persist lands under the NEW root, not the launch-captured one.
        pane.set_context_root(root_b.path());
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 2})));
        let file_b = root_b
            .path()
            .join(".plexi/plugin_states/test.state-scope.json");
        let persisted_b: Value =
            serde_json::from_slice(&std::fs::read(&file_b).expect("state file under root B"))
                .expect("valid JSON");
        assert_eq!(persisted_b, json!({"k": 2}));
        let stale_a: Value =
            serde_json::from_slice(&std::fs::read(&file_a).expect("root A file untouched"))
                .expect("valid JSON");
        assert_eq!(
            stale_a,
            json!({"k": 1}),
            "old root's file must not be rewritten"
        );

        // A scope the plugin did not declare is an error at persist time, never
        // a silent fallback to another scope's file.
        let undeclared_root = tempdir().expect("undeclared root");
        let global_only = PythonLaunchConfig {
            plugin_id: "test.global-only".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: undeclared_root.path().to_path_buf(),
        };
        let mut global_pane =
            LivePythonPane::launch_for_test(global_only).expect("launch global-only");
        global_pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 3})));
        assert!(
            !undeclared_root
                .path()
                .join(".plexi/plugin_states/test.global-only.json")
                .exists(),
            "an undeclared scope must not persist anything"
        );
    }

    /// Shared scaffolding for the file-backed state tests (stint 0644):
    /// a trivial plugin + a context-scoped launch config against a fresh root.
    fn file_state_config(
        plugin_dir: &Path,
        plugin_id: &str,
        context_root: &Path,
    ) -> PythonLaunchConfig {
        std::fs::write(
            plugin_dir.join("main.py"),
            "def init(size, args): return []\ndef update(event): return []\ndef view():\n    from plexi_sdk.ui import Text\n    return Text('x')\n",
        )
        .expect("write plugin");
        PythonLaunchConfig {
            plugin_id: plugin_id.to_string(),
            plugin_dir: plugin_dir.to_path_buf(),
            entry: plugin_dir.join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: plugin_dir.to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            state_scopes: vec![crate::host::state_scope::StateScope::Context],
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            context_root: context_root.to_path_buf(),
        }
    }

    fn context_state_file(root: &Path, plugin_id: &str, ext: &str) -> PathBuf {
        root.join(".plexi/plugin_states")
            .join(format!("{plugin_id}.{ext}"))
    }

    #[test]
    fn persist_does_not_clobber_a_file_changed_since_load() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let file = context_state_file(root.path(), "test.no-clobber", "json");
        std::fs::create_dir_all(file.parent().unwrap()).expect("state dir");
        std::fs::write(&file, serde_json::to_vec_pretty(&json!({"a": 1})).unwrap())
            .expect("seed state");

        let config = file_state_config(app.path(), "test.no-clobber", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");

        // External writer lands after load.
        std::fs::write(
            &file,
            serde_json::to_vec_pretty(&json!({"external": "winner", "padding": 12345})).unwrap(),
        )
        .expect("external write");

        pane.save_synced_state(
            Some(&json!("context")),
            Some(&json!({"app": "would-clobber"})),
        );

        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(
            on_disk,
            json!({"external": "winner", "padding": 12345}),
            "disk wins: the plugin's persist must be dropped, not overwrite the external write"
        );
        let scope_state = pane
            .persisted_states
            .get(&crate::host::state_scope::StateScope::Context)
            .expect("scope state");
        assert_eq!(
            Value::Object(scope_state.values.clone()),
            json!({"external": "winner", "padding": 12345}),
            "the on-disk values must replace (not merge into) the in-memory scope"
        );

        // A follow-up persist now syncs cleanly (identity was re-cached).
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"app": "retry"})));
        let retried: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(retried, json!({"app": "retry"}));
    }

    #[test]
    fn persist_does_not_recreate_state_deleted_since_load() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let file = context_state_file(root.path(), "test.deleted-state", "json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, br#"{"before":1}"#).unwrap();
        let config = file_state_config(app.path(), "test.deleted-state", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");

        std::fs::remove_file(&file).unwrap();
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"stale": true})));

        assert!(
            !file.exists(),
            "a stale save must not recreate a deleted file"
        );
        assert_eq!(pane.states_json(), json!({"context": {}}));
    }

    #[test]
    fn background_state_retarget_rejects_a_save_from_the_old_root() {
        let app = tempdir().unwrap();
        let old_root = tempdir().unwrap();
        let new_root = tempdir().unwrap();
        let config = file_state_config(app.path(), "test.state-retarget", old_root.path());
        let original = br#"{"value":"same in both roots"}"#;
        let old_file = context_state_file(old_root.path(), &config.plugin_id, "json");
        let new_file = context_state_file(new_root.path(), &config.plugin_id, "json");
        for file in [&old_file, &new_file] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, original).unwrap();
        }
        std::fs::write(
            &config.entry,
            "from plexi_sdk.effects import PersistState, SetTitle\n\
             from plexi_sdk.events import StateChanged\n\
             from plexi_sdk.ui import Text\n\
             def init(size, args): return [PersistState({'value': 'stale'})]\n\
             def update(event):\n\
             \x20   if isinstance(event, StateChanged):\n\
             \x20       return [SetTitle(event.source + ':' + event.values['value'])]\n\
             def view(): return Text('state')\n",
        )
        .unwrap();
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();
        pane.background_tick();
        let save = pane.take_state_save_for_test();
        pane.set_context_root(new_root.path());
        pane.submit_state_save_for_test(save);

        assert_eq!(std::fs::read(&old_file).unwrap(), original);
        assert_eq!(std::fs::read(&new_file).unwrap(), original);
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
        while pane.title.as_deref() != Some("conflict:same in both roots")
            && std::time::Instant::now() < deadline
        {
            assert!(pane.error.is_none(), "{:?}", pane.error);
            pane.background_tick();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(pane.title.as_deref(), Some("conflict:same in both roots"));
    }

    /// Stint 0681: two live panes of one plugin share one state file. The pane
    /// that persists second must not erase the first pane's item — it is
    /// dropped, reloaded from disk, and notified (disk wins).
    #[test]
    fn second_pane_persist_does_not_erase_the_first_panes_items() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let scope = crate::host::state_scope::StateScope::Context;
        let config = || file_state_config(app.path(), "test.two-panes", root.path());
        let mut first = LivePythonPane::launch_for_test(config()).expect("launch first");
        let mut second = LivePythonPane::launch_for_test(config()).expect("launch second");

        first.save_synced_state(
            Some(&json!("context")),
            Some(&json!({"items": ["buy milk"]})),
        );
        // The second pane still holds its empty launch-time map and persists.
        second.save_synced_state(Some(&json!("context")), Some(&json!({"draft": "typing"})));

        let file = context_state_file(root.path(), "test.two-panes", "json");
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(
            on_disk,
            json!({"items": ["buy milk"]}),
            "the first pane's item must survive the second pane's persist"
        );
        let reloaded = second.persisted_states.get(&scope).expect("scope state");
        assert_eq!(
            Value::Object(reloaded.values.clone()),
            json!({"items": ["buy milk"]}),
            "the second pane must be reloaded from disk"
        );

        // Reloaded, the second pane can now persist on top of what it saw.
        second.save_synced_state(
            Some(&json!("context")),
            Some(&json!({"items": ["buy milk", "eggs"]})),
        );
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(on_disk, json!({"items": ["buy milk", "eggs"]}));
    }

    /// Stint 0681: foreign-write detection is by content, not `(mtime, len)`.
    /// A same-length write that restores the old mtime is the case a stat
    /// identity cannot see.
    #[test]
    fn same_length_foreign_write_inside_the_mtime_window_is_detected() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let file = context_state_file(root.path(), "test.same-len", "json");
        std::fs::create_dir_all(file.parent().unwrap()).expect("state dir");
        std::fs::write(&file, br#"{"a":"1111"}"#).expect("seed state");
        let config = file_state_config(app.path(), "test.same-len", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");

        let mtime = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .expect("mtime");
        std::fs::write(&file, br#"{"a":"2222"}"#).expect("same-length foreign write");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|f| f.set_modified(mtime))
            .expect("restore mtime");

        pane.save_synced_state(Some(&json!("context")), Some(&json!({"app": "clobber"})));
        assert_eq!(
            std::fs::read(&file).expect("read state"),
            br#"{"a":"2222"}"#,
            "a same-length write with an unchanged mtime must still win over the persist"
        );
    }

    #[test]
    fn persist_is_atomic_and_leaves_no_partial_file() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let config = file_state_config(app.path(), "test.atomic", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 1})));

        let file = context_state_file(root.path(), "test.atomic", "json");
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(on_disk, json!({"k": 1}));
        let residue: Vec<String> = std::fs::read_dir(file.parent().unwrap())
            .expect("read state dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(residue.is_empty(), "temp residue left behind: {residue:?}");
    }

    #[test]
    fn malformed_state_file_surfaces_error_and_does_not_reset() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let file = context_state_file(root.path(), "test.malformed", "json");
        std::fs::create_dir_all(file.parent().unwrap()).expect("state dir");
        std::fs::write(&file, b"{not json at all").expect("seed corrupt state");

        let config = file_state_config(app.path(), "test.malformed", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        let scope = crate::host::state_scope::StateScope::Context;
        assert!(
            pane.persisted_states
                .get(&scope)
                .and_then(|s| s.error.as_ref())
                .is_some(),
            "a corrupt state file must surface as a scope error"
        );

        // Persists are refused while the error stands — the corrupt file is
        // never silently replaced with `{}` or the plugin's payload.
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 1})));
        assert_eq!(
            std::fs::read(&file).expect("read state"),
            b"{not json at all",
            "a corrupt state file must not be overwritten"
        );

        // Fixing the file externally and re-reading clears the error.
        std::fs::write(
            &file,
            serde_json::to_vec_pretty(&json!({"fixed": true})).unwrap(),
        )
        .expect("fix state file");
        pane.apply_external_state(scope);
        let scope_state = pane.persisted_states.get(&scope).expect("scope state");
        assert!(
            scope_state.error.is_none(),
            "successful re-read clears the error"
        );
        assert_eq!(
            Value::Object(scope_state.values.clone()),
            json!({"fixed": true})
        );
        pane.save_synced_state(Some(&json!("context")), Some(&json!({"k": 2})));
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read state")).expect("json");
        assert_eq!(
            on_disk,
            json!({"k": 2}),
            "persists resume once the error clears"
        );
    }

    #[test]
    fn apply_external_state_replaces_rather_than_merges() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let file = context_state_file(root.path(), "test.replace", "json");
        std::fs::create_dir_all(file.parent().unwrap()).expect("state dir");
        std::fs::write(
            &file,
            serde_json::to_vec_pretty(&json!({"a": 1, "b": 2})).unwrap(),
        )
        .expect("seed state");

        let config = file_state_config(app.path(), "test.replace", root.path());
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        let scope = crate::host::state_scope::StateScope::Context;

        // External write drops key "b"; longer content keeps (mtime, len)
        // distinct without relying on mtime granularity.
        std::fs::write(
            &file,
            serde_json::to_vec_pretty(&json!({"a": 99, "padding": "xxxxxxxxxxxx"})).unwrap(),
        )
        .expect("external write");
        pane.apply_external_state(scope);

        let scope_state = pane.persisted_states.get(&scope).expect("scope state");
        assert_eq!(
            Value::Object(scope_state.values.clone()),
            json!({"a": 99, "padding": "xxxxxxxxxxxx"}),
            "external state must replace wholesale — deleted keys must vanish, never merge"
        );
    }

    #[test]
    fn python_state_traces_resolved_path_scope_bytes_and_replacement() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        let scope = crate::host::state_scope::StateScope::Context;
        let file = context_state_file(root.path(), "test.trace", "json");

        assert_eq!(
            format_python_state_load_trace("test.trace", scope, &file, None),
            format!(
                "plugin::test.trace: no state found for scope=context at {} (fallback=none)",
                file.display()
            )
        );
        assert!(
            !format_python_state_load_trace("test.trace", scope, &file, None).contains('\n'),
            "load miss trace must be one line"
        );

        let config = file_state_config(app.path(), "test.trace", root.path());
        let mut pane = LivePythonPane::launch_for_test(config.clone()).expect("launch pane");
        assert!(
            pane.persisted_states
                .get(&scope)
                .is_some_and(|s| s.values.is_empty() && s.revision == Some(Revision::Missing)),
            "miss load starts with empty state and no digest"
        );

        pane.save_synced_state(Some(&json!("context")), Some(&json!({"items": ["a"]})));
        let first_bytes = std::fs::read(&file).expect("first persist bytes");
        assert_eq!(
            format_python_state_persist_trace("test.trace", scope, &file, first_bytes.len(), false,),
            format!(
                "plugin::test.trace: persisted state scope=context bytes={} replaced=false to {}",
                first_bytes.len(),
                file.display()
            )
        );

        pane.save_synced_state(
            Some(&json!("context")),
            Some(&json!({"items": ["a", "b"], "count": 2})),
        );
        let second_bytes = std::fs::read(&file).expect("second persist bytes");
        assert_eq!(
            format_python_state_persist_trace("test.trace", scope, &file, second_bytes.len(), true,),
            format!(
                "plugin::test.trace: persisted state scope=context bytes={} replaced=true to {}",
                second_bytes.len(),
                file.display()
            )
        );
        assert!(
            !format_python_state_persist_trace(
                "test.trace",
                scope,
                &file,
                second_bytes.len(),
                true,
            )
            .contains('\n'),
            "persist trace must be one line"
        );

        let loaded = load_python_states(&config);
        let loaded_state = loaded.get(&scope).expect("loaded context scope");
        assert_eq!(loaded_state.values.len(), 2);
        assert_eq!(
            format_python_state_load_trace(
                "test.trace",
                scope,
                &file,
                Some((second_bytes.len(), loaded_state.values.len())),
            ),
            format!(
                "plugin::test.trace: loaded state scope=context bytes={} keys=2 from {}",
                second_bytes.len(),
                file.display()
            )
        );
    }

    #[test]
    fn persistent_cpython_runtime_handles_lifecycle_without_native_python() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "from plexi_sdk.ui import Canvas, CanvasCircle, Column, Text\ndef init(size, args): return []\ndef update(event): return []\ndef view(): return Column([Text('wasm-python-live'), Canvas([CanvasCircle(41.0, 42.0, 8.0, '#abcdef')])])\n",
        )
        .expect("write plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.wasm-python".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: app.path().to_path_buf(),
        };
        let mut runtime = WasmPythonRuntime::launch(&config).expect("launch CPython WASM");
        runtime
            .send(
                &python_init_payload(&config, Some(json!({})), (480.0, 320.0))
                    .expect("single-scope seed"),
            )
            .expect("send init");
        runtime
            .send(&json!({"type": "render", "frame_id": 1}))
            .expect("send render");

        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
        let mut messages = Vec::new();
        while std::time::Instant::now() < deadline {
            messages.extend(runtime.drain_messages().expect("valid runtime JSON"));
            if messages
                .iter()
                .any(|message| message.get("type") == Some(&json!("frame_done")))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            messages.iter().any(|message| {
                message.get("type") == Some(&json!("component_tree"))
                    && message.to_string().contains("wasm-python-live")
            }),
            "messages={messages:?}; stderr={}",
            runtime.drain_stderr()
        );
        let tree = messages
            .iter()
            .find(|message| message.get("type") == Some(&json!("component_tree")))
            .and_then(|message| message.get("tree"))
            .and_then(|tree| decode_python_ui_tree_value(tree).ok())
            .map(|decoded| decoded.tree)
            .expect("decoded runtime tree");
        assert!(tree.nodes.iter().any(|node| matches!(
            node.data,
            UiNodeData::Canvas(ref canvas) if matches!(
                canvas.commands.first(),
                Some(CanvasCommand::Circle(CanvasCircle { x, y, .. }))
                    if *x == 41.0 && *y == 42.0
            )
        )));
    }

    /// Stint 2048: a running guest holds its stdlib and SDK directories open
    /// for its whole life. The installer's prune reads these through libproc
    /// to keep a generation a running host still reads from, whatever path
    /// the host's executable has.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_running_python_guest_holds_its_runtime_directories_open() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "from plexi_sdk.ui import Text\ndef init(size, args): return []\ndef update(event): return []\ndef view(): return Text('held')\n",
        )
        .expect("write plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.wasm-python-held".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: app.path().to_path_buf(),
        };
        let stdlib = resolve_default_cpython_bundle()
            .expect("CPython bundle")
            .parent()
            .expect("bundle directory")
            .join("Lib")
            .canonicalize()
            .expect("stdlib");
        let sdk = unbundled_python_sdk().canonicalize().expect("SDK");
        let held = || plexi_distribution::transaction::paths_in_use().expect("paths in use");
        let runtime = WasmPythonRuntime::launch(&config).expect("launch CPython WASM");
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
        while !runtime.has_started() {
            assert!(std::time::Instant::now() < deadline, "guest never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let paths = held();
        assert!(paths.contains(&stdlib), "{} not held", stdlib.display());
        assert!(paths.contains(&sdk), "{} not held", sdk.display());
    }

    #[test]
    fn persistent_cpython_runtime_drop_finishes_when_guest_spins_at_import() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "import sys\nprint('import spin entered', file=sys.stderr, flush=True)\nwhile True: pass\n",
        )
        .expect("write spinning plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.wasm-python-spin".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: app.path().to_path_buf(),
        };
        let mut runtime = WasmPythonRuntime::launch(&config).expect("launch CPython WASM");
        runtime.set_pane_id(1744);
        let boot_deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
        let mut stderr = String::new();
        while std::time::Instant::now() < boot_deadline && !runtime.is_finished() {
            if runtime.has_started() {
                stderr.push_str(&runtime.drain_stderr());
                if stderr.contains("import spin entered\n") {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let logs = crate::testing::test_log::capture();
            drop(runtime);
            let _ = done.send(logs.records());
        });
        assert!(
            stderr.contains("import spin entered\n"),
            "CPython guest did not reach the import loop; stderr={stderr:?}"
        );
        let timeout = crate::testing::load_aware_timeout(std::time::Duration::from_secs(6));
        let traces = finished.recv_timeout(timeout).unwrap_or_else(|error| {
            panic!(
                "dropping the spinning CPython guest did not finish within {timeout:?}: {error:?}"
            )
        });
        assert!(
            matches!(
                traces.as_slice(),
                [(log::Level::Warn, line)]
                    if line.starts_with("plugin::test.wasm-python-spin:")
                        && line.contains("teardown needed interruption (pane_id=1744,")
            ),
            "expected one interruption warning for the joined guest, got {traces:?}"
        );
    }

    /// Run one visible egui pass over the pane, the way `tiling.rs` does for a
    /// pane the user can see. Used only to get the plugin past `init` — after
    /// this the test never renders again, standing in for a pane that scrolled
    /// off screen, moved to an inactive context, or sits under an occluded
    /// window.
    fn visible_pass(
        runtime: &mut crate::host::pane::ViewRuntime,
        colors: &crate::ui::theme::Colors,
    ) {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    runtime.ui(
                        ui,
                        &crate::app::view_trait::ViewRenderContext {
                            colors,
                            pane_id: 1,
                            synthetic_input: false,
                        },
                        None,
                    );
                });
            },
        );
    }

    /// Stint 0684: an assistant tool call to a view pane that is *not*
    /// rendering must still be answered. `tool_dispatch` writes the `ToolCall`
    /// straight into the guest's stdin and blocks on the reply, so the guest
    /// runs and answers regardless of what the host is painting — but the host
    /// only ever read that reply out of the decoder channel inside
    /// `LivePythonPane::ui`. A pane in an inactive context, behind an occluded
    /// window, or otherwise off screen therefore never surfaced its
    /// `ToolResult` and every call to it timed out.
    ///
    /// The contract this pins: after one visible pass to get the plugin running,
    /// `background_tick` alone must carry a tool call to its result.
    #[test]
    fn python_tool_result_reaches_the_host_without_a_ui_pass() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "from plexi_sdk.effects import AiTool, ExposeTools, ToolResult\n\
             from plexi_sdk.events import ToolCall\n\
             from plexi_sdk.ui import Column, Text\n\
             \n\
             def init(size, args):\n\
             \x20   return [ExposeTools([AiTool(name='probe.ping', description='ping',\n\
             \x20       input_schema={'type': 'object', 'properties': {}},\n\
             \x20       output_schema={'type': 'object'}, read_only=True)])]\n\
             \n\
             def update(event):\n\
             \x20   if isinstance(event, ToolCall):\n\
             \x20       return [ToolResult(event.call_id, output_json='{\"pong\": true}')]\n\
             \x20   return []\n\
             \n\
             def view():\n\
             \x20   return Column([Text('probe')])\n",
        )
        .expect("write plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.tool-offscreen".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: app.path().to_path_buf(),
        };
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let mut runtime = crate::host::pane::ViewRuntime::Python(Box::new(
            LivePythonPane::launch_for_test(config).expect("launch CPython WASM"),
        ));

        // The pane was on screen once: render until the plugin has declared its
        // tools, which is how `tool_dispatch` learns to reach it at all.
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
        let mut exposed = false;
        while !exposed && std::time::Instant::now() < deadline {
            visible_pass(&mut runtime, &colors);
            exposed = runtime
                .take_pending_commands()
                .iter()
                .any(|cmd| matches!(cmd, crate::app::view_trait::ViewCommand::ExposeTools { .. }));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(exposed, "plugin never exposed its tools on a visible pass");

        // Now the pane goes off screen. `tool_dispatch` still reaches the
        // guest — it writes to stdin, which is independent of rendering.
        let crate::host::pane::ViewRuntime::Python(pane) = &runtime else {
            panic!("python runtime");
        };
        pane.tool_event_sender()
            .push_json_line(&json!({
                "type": "tool_call",
                "call_id": "call-offscreen",
                "name": "probe.ping",
                "input_json": "{}",
                "caller_id": "test",
            }))
            .expect("deliver tool call");

        // Only background servicing runs from here — no `ui` pass ever again.
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
        let mut result = None;
        while result.is_none() && std::time::Instant::now() < deadline {
            if runtime.needs_background_tick() {
                runtime.background_tick();
            }
            result = runtime
                .take_pending_commands()
                .into_iter()
                .find_map(|cmd| match cmd {
                    crate::app::view_trait::ViewCommand::ToolResult {
                        call_id,
                        output_json,
                        ..
                    } if call_id == "call-offscreen" => Some(output_json),
                    _ => None,
                });
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(
            result.expect(
                "an off-screen pane must still answer tool calls — no ui pass runs for a pane in \
                 an inactive context or under an occluded window"
            ),
            Some("{\"pong\": true}".to_string())
        );
    }

    #[test]
    fn view_root_admits_large_saved_todo_checklists() {
        let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/todo");
        let config = PythonLaunchConfig::from_manifest_file(&plugin)
            .expect("Todo manifest")
            .expect("Python plugin");
        let count = 20_000;
        let items: Vec<_> = (1..=count)
            .map(|i| {
                json!({
                    "id": format!("{i:08x}"),
                    "text": format!("Review project item {i} before the next release"),
                    "done": false,
                })
            })
            .collect();
        let tree = run_headless_frame(&config, (800.0, 600.0), Some(json!({"items": items})))
            .expect("saved checklist should open through the bundled Todo plugin");
        let rows: usize = tree
            .nodes
            .iter()
            .filter_map(|node| match &node.data {
                UiNodeData::SelectList(list) => Some(list.items.len()),
                _ => None,
            })
            .sum();
        assert_eq!(rows, count);
        assert!(tree.visible_text().contains(&format!("Review project item {count} before")));
    }

    #[test]
    fn view_root_malformed_python_update_retains_view_and_recovers() {
        let app = tempdir().expect("plugin dir");
        let _profile = crate::config::set_test_profile_dir(app.path().join("profile"));
        let _shared = crate::config::set_test_shared_dir(app.path().join("shared"));
        std::fs::write(
            app.path().join("main.py"),
            r#"
from plexi_sdk._v3_runtime import _emit_line
from plexi_sdk.events import UiAction
from plexi_sdk.ui import Text, ViewRoot

label = "Last good view"

def init(size, args):
    return []

def update(event):
    global label
    if isinstance(event, UiAction):
        label = "Recovered view" if event.handler_id == "recover" else None
    return []

def view():
    if label is None:
        # Simulate an older SDK sending a bare NaN over the real Python bridge.
        _emit_line('{"type":"tree_delta","changed":[{"data":{"size":NaN}}]}\n')
        return None
    return ViewRoot([Text(label)], key="fixture")
"#,
        )
        .expect("write plugin");
        let config = state_test_config(app.path(), "test.malformed-update");
        let mut pane = LivePythonPane::launch_for_test(config).expect("launch CPython WASM");
        pane.ensure_initialized((800.0, 600.0));
        let wait_for = |pane: &mut LivePythonPane, done: &dyn Fn(&LivePythonPane) -> bool| {
            let mut deadline = HeadlessDeadline::new(Instant::now());
            loop {
                pane.drain_runtime();
                assert!(
                    pane.error().is_none(),
                    "unexpected pane error: {:?}",
                    pane.error()
                );
                if done(pane) {
                    break;
                }
                if pane.ready {
                    if let Some(frame_id) = pane.frame_scheduler.poll_render(Instant::now()) {
                        pane.send_to_runtime(&python_render_event(frame_id, Vec::new()));
                    }
                }
                assert!(matches!(
                    deadline.poll(Instant::now(), pane.runtime.has_started()),
                    PollVerdict::KeepWaiting
                ));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait_for(&mut pane, &|pane| pane.tree.is_some());
        let before = pane.tree.clone().expect("initial tree");
        let frames = pane.perf_guest_frames;
        let logs = crate::testing::test_log::capture();
        pane.send_to_runtime(&json!({"type": "ui_action", "handler_id": "malformed"}));
        wait_for(&mut pane, &|pane| {
            pane.perf_guest_frames > frames && pane.failures.latest.is_some()
        });
        assert!(Arc::ptr_eq(pane.tree.as_ref().unwrap(), &before));
        assert!(
            logs.lines()
                .iter()
                .any(|line| line.contains("malformed JSON in UI bridge output"))
        );
        pane.send_to_runtime(&json!({"type": "ui_action", "handler_id": "recover"}));
        wait_for(&mut pane, &|pane| {
            pane.tree
                .as_ref()
                .unwrap()
                .tree
                .visible_text()
                .contains("Recovered view")
        });
        assert_eq!(pane.failures.latest.as_ref().unwrap().count, 1);
    }

    #[test]
    fn plugin_state_save_window_refuses_flood_while_head_is_locked() {
        use crate::host::plugin_state::tests::{hold_directory_lock, pending_jobs_for};

        const WINDOW: u64 = 16;
        const ATTEMPTS: u64 = 10_001;
        const FIRST_ID: u64 = 256;
        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let global = tempdir().unwrap();
        let _shared = crate::config::set_test_shared_dir(global.path().to_path_buf());
        let mut config = file_state_config(app.path(), "test.save-window", root.path());
        config.state_scopes.push(StateScope::Global);
        let context_file = context_state_file(root.path(), &config.plugin_id, "json");
        let global_file = PluginState::resolve(StateScope::Global, &config.plugin_id, root.path())
            .unwrap()
            .path;
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();
        for id in 0..FIRST_ID {
            pane.save_state(&json!({"scope": "undeclared", "save_id": id}));
        }
        let stdin = pane.runtime.stdin.clone();
        stdin.hold_reads_for_test(true);
        pane.initialized = true;
        let replies = || {
            stdin
                .queued_for_test()
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice::<Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let context_dir = context_file.parent().unwrap();
        let global_dir = global_file.parent().unwrap();
        std::fs::create_dir_all(context_dir).unwrap();
        std::fs::create_dir_all(global_dir).unwrap();
        let context_lock = hold_directory_lock(context_dir);
        let global_lock = hold_directory_lock(global_dir);
        let context_binding = pane.persisted_states[&StateScope::Context].binding.clone();
        let global_binding = pane.persisted_states[&StateScope::Global].binding.clone();
        let request = |offset| {
            let id = FIRST_ID + offset;
            let predecessor = (offset >= 2).then(|| id - 2);
            let (scope, binding) = if offset % 2 == 0 {
                ("context", &context_binding)
            } else {
                ("global", &global_binding)
            };
            json!({"scope": scope, "binding": binding, "save_id": id,
                "expected_revision": "missing", "predecessor_save_id": predecessor,
                "payload": {"value": offset}})
        };
        let mut immediate_replies = 0;
        for offset in 0..ATTEMPTS {
            let queued = stdin.buffered_bytes();
            pane.save_state(&request(offset));
            immediate_replies += u64::from(stdin.buffered_bytes() > queued);
        }

        assert_eq!(pane.state_saves.len() as u64, WINDOW, "locked save records");
        assert_eq!(immediate_replies, ATTEMPTS - WINDOW);
        assert_eq!(pending_jobs_for(&pane.plugin_id) as u64, WINDOW);
        assert_eq!(pane.resolved_state_save_receipts.len() as u64, FIRST_ID);
        assert_eq!(pane.state_save_history.len() as u64, FIRST_ID + WINDOW);
        let pinned = pane
            .state_save_history
            .values()
            .filter(|receipt| receipt.pending_dependents > 0)
            .count();
        assert_eq!(pinned as u64, WINDOW - 2);
        let completion_cells: HashSet<_> = pane
            .state_save_history
            .values()
            .map(|receipt| Arc::as_ptr(&receipt.committed))
            .collect();
        assert_eq!(completion_cells.len() as u64, FIRST_ID + WINDOW);
        assert!(pane.state_save_rx.try_recv().is_err());
        let refused = replies();
        assert_eq!(refused.len() as u64, ATTEMPTS - WINDOW);
        for (offset, event) in (WINDOW..ATTEMPTS).zip(&refused) {
            assert_eq!(event["type"], "state_changed");
            assert_eq!(event["source"], "write_error");
            assert_eq!(event["code"], "busy");
            assert_eq!(event["save_id"], FIRST_ID + offset);
            assert_eq!(event["scope"], request(offset)["scope"]);
            assert!(event["payload"].is_null());
        }
        assert!(!context_file.exists() && !global_file.exists());

        context_lock.release();
        global_lock.release();
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !pane.state_saves.is_empty() {
            pane.drain_state_save_results();
            assert!(Instant::now() < deadline, "admitted saves failed to drain");
            std::thread::sleep(Duration::from_millis(5));
        }
        let results = replies();
        assert_eq!(results.len() as u64, ATTEMPTS);
        assert_eq!(&results[..refused.len()], &refused);
        for (offset, event) in (0..WINDOW).zip(&results[refused.len()..]) {
            assert_eq!(event["source"], "saved");
            assert_eq!(event["save_id"], FIRST_ID + offset);
            assert_eq!(event["payload"]["value"], offset);
        }
        assert_eq!(
            std::fs::read(context_file).unwrap(),
            b"{\n  \"value\": 14\n}"
        );
        assert_eq!(
            std::fs::read(global_file).unwrap(),
            b"{\n  \"value\": 15\n}"
        );
        assert_eq!(pane.state_save_history.len() as u64, FIRST_ID);

        // After the window clears, a replay of even the highest refused ID
        // must produce no record, worker job, or additional terminal result.
        pane.save_state(&request(ATTEMPTS - 1));
        assert!(pane.state_saves.is_empty());
        assert_eq!(pane.next_state_save, FIRST_ID + WINDOW);
        assert_eq!(replies(), results);
    }

    #[test]
    fn plugin_state_receipts_bound_successful_saves() {
        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let config = file_state_config(app.path(), "test.successful-receipts", root.path());
        let file = context_state_file(root.path(), &config.plugin_id, "json");
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();

        for value in 1..=10_000 {
            pane.save_synced_state(Some(&json!("context")), Some(&json!({"value": value})));
        }

        assert_eq!(
            pane.persisted_states[&StateScope::Context].generation,
            10_000
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap(),
            json!({"value": 10_000})
        );
        assert_eq!(
            pane.state_save_history.len(),
            256,
            "successful receipt history"
        );
        assert!(!pane.state_save_history.contains_key(&0));
        assert!(pane.state_save_history.contains_key(&9_999));
    }

    #[test]
    fn plugin_state_receipts_bound_immediately_rejected_saves() {
        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let config = file_state_config(app.path(), "test.rejected-receipts", root.path());
        let file = context_state_file(root.path(), &config.plugin_id, "json");
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();

        for id in 1..=10_000 {
            pane.save_state(&json!({"scope": "undeclared", "save_id": id}));
        }

        assert!(pane.state_saves.is_empty());
        assert!(!file.exists());
        assert_eq!(
            pane.state_save_history.len(),
            256,
            "rejected receipt history"
        );
        assert!(!pane.state_save_history.contains_key(&9_744));
        assert!(pane.state_save_history.contains_key(&9_745));
    }

    #[test]
    fn plugin_state_receipts_preserve_predecessors_and_ignore_late_duplicates() {
        use crate::host::plugin_state::tests::hold_directory_lock;

        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let config = file_state_config(app.path(), "test.receipt-chain", root.path());
        let file = context_state_file(root.path(), &config.plugin_id, "json");
        let directory = file.parent().unwrap();
        std::fs::create_dir_all(directory).unwrap();
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();
        let binding = pane.persisted_states[&StateScope::Context].binding.clone();
        let request = |id, predecessor, value| {
            json!({"scope": "context", "binding": binding, "save_id": id,
                "expected_revision": "missing", "predecessor_save_id": predecessor,
                "payload": {"value": value}})
        };
        let take_completion = |pane: &LivePythonPane| {
            let deadline =
                Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
            loop {
                if let Ok(completion) = pane.state_save_rx.try_recv() {
                    break completion;
                }
                assert!(Instant::now() < deadline, "state save did not complete");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let held = hold_directory_lock(directory);
        pane.save_state(&request(1, None, "first"));
        held.release();
        let first = take_completion(&pane);
        assert!(first.outcome.saved_revision().is_some());
        pane.record_state_save_completion(first);
        pane.drain_state_save_results();

        for id in 2..=256 {
            pane.save_state(&json!({"scope": "undeclared", "save_id": id}));
        }
        let held = hold_directory_lock(directory);
        pane.save_state(&request(257, Some(1), "second"));
        pane.save_state(&json!({"scope": "undeclared", "save_id": 258}));
        pane.save_state(&request(259, Some(257), "third"));
        assert_eq!(pane.state_save_history[&1].pending_dependents, 1);
        assert_eq!(pane.state_save_history.len(), 259);
        held.release();
        let second = take_completion(&pane);
        assert!(second.outcome.saved_revision().is_some());
        // Withhold the third completion so its predecessor stays pinned
        // while the rejected save needs a settled receipt slot.
        let third = take_completion(&pane);
        assert!(third.outcome.saved_revision().is_some());
        pane.record_state_save_completion(second);
        pane.drain_state_save_results();

        assert_eq!(pane.state_saves.len(), 1);
        assert!(
            pane.state_save_history.contains_key(&257),
            "pending child pins its predecessor"
        );
        assert_eq!(pane.state_save_history.len(), 258);
        assert!(
            !pane.state_save_history.contains_key(&1),
            "settled child releases its predecessor"
        );
        let third_sequence = third.sequence;
        pane.record_state_save_completion(third);
        pane.drain_state_save_results();
        assert!(pane.state_saves.is_empty());
        assert_eq!(pane.state_save_history.len(), 256);
        assert!(pane.state_save_history.contains_key(&257));
        let next_sequence = pane.next_state_save;
        pane.save_state(&request(1, None, "evicted duplicate"));
        pane.save_state(&request(257, Some(1), "duplicate"));
        assert_eq!(
            pane.next_state_save, next_sequence,
            "duplicate was admitted"
        );
        pane.record_state_save_completion(StateSaveCompletion {
            epoch: pane.epoch,
            sequence: third_sequence,
            outcome: StateSaveOutcome::Saved(Revision::Missing, Default::default(), 0),
        });
        pane.drain_state_save_results();
        assert_eq!(pane.persisted_states[&StateScope::Context].generation, 3);
        assert_eq!(
            pane.persisted_states[&StateScope::Context].values["value"],
            "third"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
            json!({"value": "third"})
        );

        let held = hold_directory_lock(directory);
        pane.save_state(&request(260, Some(259), "late child"));
        held.release();
        let late_child = take_completion(&pane);
        assert!(late_child.outcome.saved_revision().is_some());
        pane.record_state_save_completion(late_child);
        pane.drain_state_save_results();
        assert_eq!(pane.persisted_states[&StateScope::Context].generation, 4);
        assert_eq!(pane.state_save_history.len(), 256);
    }

    #[test]
    fn plugin_state_dependency_failure_keeps_independent_save_and_result_order() {
        use crate::host::plugin_state::tests::hold_directory_lock;

        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let global = tempdir().unwrap();
        let _shared = crate::config::set_test_shared_dir(global.path().to_path_buf());
        let mut config = file_state_config(app.path(), "test.ordered-saves", root.path());
        config.state_scopes.push(StateScope::Global);
        std::fs::write(
            &config.entry,
            r#"
from plexi_sdk.effects import PersistState, SetTitle
from plexi_sdk.events import StateChanged

results = []

def init(size, args):
    return [
        PersistState({"item": "A"}, scope="context"),
        PersistState({"item": "B"}, scope="context"),
        PersistState({"item": "C"}, scope="global"),
    ]

def update(event):
    if isinstance(event, StateChanged) and event.save_id is not None:
        results.append(f'{event.source}:{event.attempted["item"]}:{event.values["item"]}')
        return [SetTitle(",".join(results))]
    return []

def view():
    from plexi_sdk.ui import Text
    return Text("state")
"#,
        )
        .unwrap();
        let context_file = context_state_file(root.path(), &config.plugin_id, "json");
        let global_resource =
            PluginState::resolve(StateScope::Global, &config.plugin_id, root.path()).unwrap();
        std::fs::create_dir_all(context_file.parent().unwrap()).unwrap();
        std::fs::write(&context_file, br#"{"item":"initial"}"#).unwrap();
        let held = hold_directory_lock(context_file.parent().unwrap());
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();
        pane.background_tick();
        for item in ["A", "B", "C"] {
            let save = pane.take_state_save_for_test();
            assert_eq!(save["payload"]["item"], item);
            pane.submit_state_save_for_test(save);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !global_resource.path.exists() {
            pane.background_tick();
            assert!(Instant::now() < deadline, "independent C did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(pane.title.is_none(), "C's callback passed earlier saves");
        std::fs::write(&context_file, br#"{"item":"winner"}"#).unwrap();
        held.release();
        let expected = "conflict:A:winner,conflict:B:winner,saved:C:C";
        while pane.title.as_deref() != Some(expected) {
            pane.background_tick();
            assert!(
                Instant::now() < deadline,
                "unexpected callbacks: {:?}",
                pane.title
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            std::fs::read(&context_file).unwrap(),
            br#"{"item":"winner"}"#
        );
    }

    #[test]
    fn plugin_state_reload_does_not_deliver_old_result_for_reused_save_id() {
        use crate::host::plugin_state::tests::hold_directory_lock;

        let app = tempdir().unwrap();
        let root = tempdir().unwrap();
        let config = file_state_config(app.path(), "test.reload-save", root.path());
        std::fs::write(
            &config.entry,
            r#"
from plexi_sdk.effects import PersistState, SetTitle
from plexi_sdk.events import StateChanged

def init(size, args):
    return [PersistState({"value": "attempt"})]

def update(event):
    if isinstance(event, StateChanged) and event.save_id is not None:
        return [SetTitle(event.source)]
    return []

def view():
    from plexi_sdk.ui import Text
    return Text("state")
"#,
        )
        .unwrap();
        let file = context_state_file(root.path(), &config.plugin_id, "json");
        let directory = file.parent().unwrap();
        std::fs::create_dir_all(directory).unwrap();
        let held = hold_directory_lock(directory);
        let mut pane = LivePythonPane::launch_for_test(config).unwrap();
        pane.background_tick();
        let old = pane.take_state_save_for_test();
        let old_id = old["save_id"].clone();
        pane.submit_state_save_for_test(old);
        pane.relaunch_for_test().unwrap();
        pane.background_tick();
        let mut new = pane.take_state_save_for_test();
        assert_eq!(new["save_id"], old_id);
        // The old job will commit. The new request names the pre-reload
        // revision, so only the new guest's own conflict should reach it.
        new["payload"]["value"] = json!("new");
        pane.submit_state_save_for_test(new);
        held.release();
        let deadline = Instant::now() + Duration::from_secs(5);
        while pane.title.is_none() {
            pane.background_tick();
            assert!(
                Instant::now() < deadline,
                "the new guest did not receive its result"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pane.title.as_deref(), Some("conflict"));
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap(),
            json!({"value": "attempt"}),
        );
    }

    /// The seam the other state tests skip: they call `save_state` directly,
    /// so a message-name mismatch between the SDK's `PersistState` emission and
    /// `handle_message` (the `save_app_state` / `save_plugin_state` rename
    /// regression) went unseen. This runs the real embedded SDK in the real
    /// CPython WASM guest and asserts the state file lands on disk.
    #[test]
    fn sdk_persist_state_effect_reaches_the_state_file_through_the_host() {
        let app = tempdir().expect("plugin dir");
        let root = tempdir().expect("context root");
        std::fs::write(
            app.path().join("main.py"),
            "from plexi_sdk.effects import PersistState, SetState\n\
             from plexi_sdk.ui import Column, Text\n\
             \n\
             def init(size, args):\n\
             \x20   return [SetState({'draft': 'pane-only'}), PersistState({'items': ['persisted-by-sdk']})]\n\
             \n\
             def update(event):\n\
             \x20   return []\n\
             \n\
             def view():\n\
             \x20   return Column([Text('persist')])\n",
        )
        .expect("write plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.sdk-persist".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: vec![crate::host::state_scope::StateScope::Context],
            context_root: root.path().to_path_buf(),
        };
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let mut runtime = crate::host::pane::ViewRuntime::Python(Box::new(
            LivePythonPane::launch_for_test(config).expect("launch CPython WASM"),
        ));
        let file = root
            .path()
            .join(".plexi/plugin_states/test.sdk-persist.json");
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
        while !file.exists() && std::time::Instant::now() < deadline {
            visible_pass(&mut runtime, &colors);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let persisted: Value = serde_json::from_slice(&std::fs::read(&file).unwrap_or_else(|e| {
            panic!(
                "SDK PersistState never produced {}: {e}; the SDK and host disagree on the \
                 state-save message type",
                file.display()
            )
        }))
        .expect("valid JSON");
        assert_eq!(persisted, json!({"items": ["persisted-by-sdk"]}));
    }

    #[test]
    fn headless_frame_fails_fast_when_the_guest_dies_at_import() {
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "raise RuntimeError('broken on purpose')\n",
        )
        .expect("write plugin");
        let config = PythonLaunchConfig {
            plugin_id: "test.broken-guest".to_string(),
            plugin_dir: app.path().to_path_buf(),
            entry: app.path().join("main.py"),
            module_name: "main".to_string(),
            launch_args: Vec::new(),
            workspace_root: app.path().to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default())
                .to_theme_map(),
            state_scopes: crate::host::state_scope::default_scopes(),
            context_root: app.path().to_path_buf(),
        };
        let err = run_headless_frame(&config, (480.0, 320.0), None)
            .expect_err("an entry that raises at import must fail the headless probe");
        // The invariant is the *cause*, not the wall clock: a guest that raises
        // at import reports its own exception and exits, and that report is what
        // the caller gets, never a poll timeout. Asserting on elapsed time
        // flakes under parallel-test CPU contention (the crash can legitimately
        // take longer than the poll budget to surface), so this checks the
        // error path itself.
        let WasmPythonError::PluginRaised(report) = &err else {
            panic!("an import-time exception must surface as PluginRaised, got {err:?}");
        };
        assert_eq!(
            report.lines().next(),
            Some("plugin error in main.py:1 (import): RuntimeError: broken on purpose"),
            "{report}"
        );
    }

    #[test]
    fn headless_response_clock_does_not_start_until_the_guest_runs_python() {
        // The whole point of the split: a cold Wasmtime compile of the CPython
        // module happens on the guest thread after `launch` returns, so time
        // spent there must not be charged to the plugin. Well past the response
        // budget, an unstarted guest is still waiting, not timed out.
        let base = std::time::Instant::now();
        let mut deadline = HeadlessDeadline::new(base);
        assert_eq!(
            deadline.poll(base + HEADLESS_DEFAULT_TIMEOUT * 4, false),
            PollVerdict::KeepWaiting,
            "a guest that has not begun executing Python cannot be an unresponsive plugin"
        );
        // And the clock starts when it starts, not retroactively.
        let started_at = base + HEADLESS_DEFAULT_TIMEOUT * 4;
        assert_eq!(
            deadline.poll(started_at, true),
            PollVerdict::KeepWaiting,
            "the response budget begins at guest start"
        );
        assert_eq!(
            deadline.poll(started_at + HEADLESS_DEFAULT_TIMEOUT / 2, true),
            PollVerdict::KeepWaiting
        );
        assert_eq!(
            deadline.poll(
                started_at + HEADLESS_DEFAULT_TIMEOUT + std::time::Duration::from_millis(1),
                true
            ),
            PollVerdict::ResponseTimedOut,
            "once running, the plugin owns the response budget"
        );
    }

    #[test]
    fn headless_boot_timeout_is_reported_separately_from_an_unresponsive_plugin() {
        let base = std::time::Instant::now();
        let mut deadline = HeadlessDeadline::new(base);
        assert_eq!(
            deadline.poll(
                base + HEADLESS_BOOT_TIMEOUT + std::time::Duration::from_millis(1),
                false
            ),
            PollVerdict::BootTimedOut,
            "a guest that never reaches _start is a host-side boot failure, not a slow plugin"
        );
    }

    fn python_shim_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/python-shim.wasm")
    }

    fn sysmon_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-fixtures/sysmon.wasm")
    }

    #[test]
    fn cpython_wasi_executes_inside_wasmtime_without_native_python() {
        let bundle = resolve_default_cpython_bundle().expect("fetched CPython WASI bundle");
        let stdlib = bundle.parent().expect("bundle directory").join("Lib");
        let (engine, module) = cached_cpython_module(&bundle).expect("raw CPython WASI module");
        let mut linker = Linker::<WasiP1Ctx>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |ctx| ctx).expect("WASI preview1 imports");
        let stdout = MemoryOutputPipe::new(4096);
        let stderr = MemoryOutputPipe::new(4096);
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(
                stdlib,
                "/usr/local/lib/python3.12",
                DirPerms::READ,
                FilePerms::READ,
            )
            .expect("mount stdlib")
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .args(&[
                "python".to_string(),
                "-c".to_string(),
                "print('cpython-in-wasmtime')".to_string(),
            ]);
        let mut store = Store::new(&engine, builder.build_p1());
        run_without_time_limit(&mut store);
        let instance = linker
            .instantiate(&mut store, &module)
            .expect("instantiate CPython WASI");
        let start = instance
            .get_typed_func::<(), ()>(&mut store, "_start")
            .expect("CPython _start");

        if let Err(error) = start.call(&mut store, ()) {
            panic!(
                "run CPython in Wasmtime: {error:#}; stderr={}",
                String::from_utf8_lossy(&stderr.contents())
            );
        }

        assert_eq!(
            String::from_utf8_lossy(&stdout.contents()).trim(),
            "cpython-in-wasmtime"
        );
    }

    #[test]
    fn manifest_python_compat_routes_to_launch_config() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("manifest.toml"),
            r#"
schema_version = 2

[runtime]
python_compat = true
kind = "python"
entry = "main.py"


[plugin]
id = "hello-py"
name = "Hello Python"
version = "0.1.0"

[[contributes.views]]
id = "hello-py.main"
default = true
"#,
        )
        .expect("manifest");
        std::fs::write(dir.path().join("main.py"), "def view(): pass\n").expect("entry");

        let config = PythonLaunchConfig::from_manifest_file(dir.path())
            .expect("route")
            .expect("python compat config");

        assert_eq!(config.module_name, "main");
        assert_eq!(config.plugin_id, "hello-py");
    }

    #[test]
    fn manifest_cloud_execution_is_rejected() {
        // Cloud/remote execution (stints 0286/0287) is future work with no
        // launch path yet — a manifest declaring it must fail loudly rather
        // than silently launching locally. Mirrors the WASM launch-path guard
        // in `open_installed_wasm_view_pane`.
        let dir = tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("manifest.toml"),
            r#"
schema_version = 2

[runtime]
python_compat = true
execution = "cloud"
kind = "python"
entry = "main.py"


[plugin]
id = "cloud-py"
name = "Cloud Python"
version = "0.1.0"

[[contributes.views]]
id = "cloud-py.main"
default = true
"#,
        )
        .expect("manifest");
        std::fs::write(dir.path().join("main.py"), "def view(): pass\n").expect("entry");

        let err = PythonLaunchConfig::from_manifest_file(dir.path()).unwrap_err();
        assert!(matches!(
            err,
            WasmPythonError::UnsupportedExecution { execution: "cloud" }
        ));
    }

    /// Stint 1417: an installed Plexi says reinstall; a source build names
    /// the developer recipe. Neither tells the other's user the wrong thing.
    #[test]
    fn missing_bundle_names_the_fix_for_the_build_kind() {
        let dir = tempdir().expect("tempdir");
        let packaged = resolve_cpython_bundle(dir.path().join("wasm-bundles"), BuildKind::Packaged)
            .unwrap_err()
            .to_string();
        assert!(packaged.contains("fix: reinstall Plexi"), "{packaged}");
        assert!(!packaged.contains("just"), "{packaged}");
        let source = resolve_cpython_bundle(dir.path().join("wasm-bundles"), BuildKind::Source)
            .unwrap_err()
            .to_string();
        assert!(
            source.contains("fix: run just fetch-cpython-bundle"),
            "{source}"
        );
        assert!(!source.contains("reinstall"), "{source}");
    }

    #[test]
    fn missing_shim_component_returns_actionable_error() {
        let dir = tempdir().expect("tempdir");
        let err = resolve_cpython_shim_component(dir.path().join("wasm-bundles")).unwrap_err();

        assert!(matches!(err, WasmPythonError::MissingShimComponent { .. }));
        assert!(err.to_string().contains(BUILD_CPYTHON_SHIM_COMMAND));
    }

    #[test]
    fn bundle_hash_mismatch_is_typed() {
        let dir = tempdir().expect("tempdir");
        let bundle = dir.path().join(CPYTHON_BUNDLE_FILE);
        std::fs::create_dir_all(bundle.parent().expect("bundle parent")).expect("bundle dir");
        std::fs::write(&bundle, b"not-python").expect("bundle");

        let err =
            resolve_cpython_bundle(dir.path().to_path_buf(), BuildKind::Packaged).unwrap_err();

        assert!(matches!(
            err,
            WasmPythonError::BundleHashMismatch {
                fix: "reinstall Plexi",
                ..
            }
        ));
    }

    #[test]
    fn raw_wasm_bundle_reports_unsupported_abi() {
        let dir = tempdir().expect("tempdir");
        let bundle = dir.path().join("python.wasm");
        std::fs::write(&bundle, b"\0asm\x01\0\0\0").expect("empty wasm module");

        let err = validate_cpython_bundle_abi(&bundle).unwrap_err();

        assert!(matches!(err, WasmPythonError::RawModuleAbiMismatch { .. }));
        assert!(err.to_string().contains("lifecycle"));
    }

    #[test]
    fn read_permission_decisions_is_a_permission_bridge_message() {
        let read = json!({"type": "read_permission_decisions"});
        assert_eq!(
            permission_bridge_kind(bridge_message_type(&read)),
            Some(PermissionBridgeKind::Read)
        );
        let padded = json!({"type": " permission_decision "});
        assert_eq!(
            permission_bridge_kind(bridge_message_type(&padded)),
            Some(PermissionBridgeKind::Decide)
        );
        let bom = json!({"type": "\u{feff}read_permission_decisions"});
        assert_eq!(
            permission_bridge_kind(bridge_message_type(&bom)),
            Some(PermissionBridgeKind::Read)
        );
        let typo = json!({"type": "read_permission_decision"});
        assert_eq!(permission_bridge_kind(bridge_message_type(&typo)), None);
    }

    /// A monitor holding one pending ask, one stored denial and one grant.
    struct BridgeFixture {
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
        pending: String,
        deny: String,
        grant: String,
    }

    fn bridge_admit(
        monitor: &crate::broker::gate::PermissionMonitor,
        call: &str,
        tool: &str,
    ) -> String {
        let admission = monitor.admit(crate::broker::gate::AdmitRequest {
            call_id: call,
            tool,
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:bridge-test").expect("named agent"),
            actor_scope: crate::broker::ActorScope::User,
            trust_origin: "host",
            workspace_root: Path::new("/ws"),
            context_id: 1,
            package_id: "bridge-test",
            instance_id: 1,
            target_type: crate::broker::TargetType::HostTool,
        });
        match admission {
            crate::broker::gate::Admission::Required { pending_request_id } => pending_request_id,
            _ => panic!("{tool} must ask"),
        }
    }

    fn bridge_fixture() -> BridgeFixture {
        use crate::broker::gate::ApprovalChoice;
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        let to_deny = bridge_admit(&monitor, "call-deny", "bridge.denied");
        monitor
            .approve_pending(&to_deny, ApprovalChoice::DenyAlways)
            .unwrap();
        let to_grant = bridge_admit(&monitor, "call-grant", "bridge.granted");
        monitor
            .approve_pending(&to_grant, ApprovalChoice::Always)
            .unwrap();
        let pending = bridge_admit(&monitor, "call-pending", "bridge.pending");
        let entries = monitor.host_records().entries();
        let id_of = |kind: &str| {
            entries
                .iter()
                .find(|entry| entry.kind == kind)
                .unwrap_or_else(|| panic!("fixture has a {kind} row"))
                .id
                .clone()
        };
        BridgeFixture {
            deny: id_of("deny"),
            grant: id_of("allow"),
            pending,
            monitor,
        }
    }

    fn decide(id: &str, action: &str) -> Value {
        json!({"type": "permission_decision", "id": id, "action": action})
    }

    fn rows(monitor: &crate::broker::gate::PermissionMonitor) -> Vec<(String, String)> {
        monitor
            .host_records().entries()
            .into_iter()
            .map(|entry| (entry.id, entry.kind))
            .collect()
    }

    #[test]
    fn permission_bridge_refuses_a_plugin_without_bundled_provenance() {
        let fx = bridge_fixture();
        let before = rows(&fx.monitor);
        let needs_before = fx.monitor.host_records().questions(true).len();
        let read = json!({"type": "read_permission_decisions"});
        let (reply, refusal) = answer_permission_bridge(
            PermissionUiTrust::Untrusted,
            PermissionBridgeKind::Read,
            &read,
            &fx.monitor,
            "evil",
        );
        assert_eq!(reply["entries"], json!([]), "no inventory: {reply}");
        assert_eq!(reply["status"], "rejected");
        assert_eq!(
            refusal.map(|r| r.operation()),
            Some("read_permission_decisions".to_string())
        );
        for (id, action) in [
            (&fx.pending, "allow"),
            (&fx.deny, "allow"),
            (&fx.deny, "reset"),
            (&fx.grant, "revoke"),
            (&fx.pending, "revoke"),
        ] {
            let (reply, refusal) = answer_permission_bridge(
                PermissionUiTrust::Untrusted,
                PermissionBridgeKind::Decide,
                &decide(id, action),
                &fx.monitor,
                "evil",
            );
            assert_eq!(reply["status"], "rejected", "{action} {id}: {reply}");
            assert_eq!(reply["notice"], "not permitted");
            assert_eq!(reply["entries"], json!([]));
            assert_eq!(
                refusal,
                Some(PermissionBridgeRefusal {
                    kind: PermissionBridgeKind::Decide,
                    action: loggable_action(action),
                    ask_id: id.clone(),
                    reason: PermissionBridgeRefusalReason::NotPermitted,
                })
            );
            assert_eq!(rows(&fx.monitor), before, "{action} {id} changed nothing");
            assert_eq!(fx.monitor.host_records().questions(true).len(), needs_before);
        }
    }

    /// Stint 1733: bridge trust comes from the basis admission recorded when
    /// the guest started, never from the id or from the files as they are.
    /// A byte-identical copy extracted outside the profile and admitted by
    /// folder trust is a development copy: no bridge.
    #[test]
    fn permission_bridge_trust_comes_from_the_admitted_origin_not_the_id_or_bytes() {
        use crate::host::plugin_admission::{Basis, GuestOrigin};
        let root = tempdir().expect("root");
        let bundled =
            crate::cli::install_host::test_support::extract_bundled("permissions", root.path());
        let origin = |id: &str, basis| {
            GuestOrigin::for_test(
                id,
                crate::app::registry::ManifestType::Python,
                &bundled,
                &bundled.join("main.py"),
                basis,
            )
        };
        assert_eq!(
            permission_ui_trust(&origin("permissions", Basis::Bundled)),
            PermissionUiTrust::BundledPermissionsUi
        );
        assert_eq!(
            permission_ui_trust(&origin("other", Basis::Bundled)),
            PermissionUiTrust::Untrusted,
            "the bundled copy is trusted only under its own id"
        );
        assert!(crate::cli::install_host::matches_bundled_plugin(
            "permissions",
            &bundled
        ));
        assert_eq!(
            permission_ui_trust(&origin("permissions", Basis::TrustedFolder)),
            PermissionUiTrust::Untrusted,
            "identical bytes admitted by folder trust are a development copy"
        );
        assert_eq!(
            permission_ui_trust(&origin("permissions", Basis::ProfileAllow)),
            PermissionUiTrust::Untrusted,
            "an allowed profile plugin is not the bundled one"
        );
    }

    #[test]
    fn bundled_permissions_ui_lists_revokes_and_widens_only_through_needs_you() {
        use crate::broker::gate::{NeedsYouKind, ResolveSurface};
        let fx = bridge_fixture();
        let trusted = PermissionUiTrust::BundledPermissionsUi;
        let (reply, refusal) = answer_permission_bridge(
            trusted,
            PermissionBridgeKind::Read,
            &json!({"type": "read_permission_decisions"}),
            &fx.monitor,
            "permissions",
        );
        assert!(refusal.is_none());
        assert_eq!(reply["status"], "list");
        assert_eq!(
            reply["entries"].as_array().map(Vec::len),
            Some(3),
            "{reply}"
        );

        // Allow on a pending ask: no grant on the guest message alone.
        let (reply, _) = answer_permission_bridge(
            trusted,
            PermissionBridgeKind::Decide,
            &decide(&fx.pending, "allow"),
            &fx.monitor,
            "permissions",
        );
        assert_eq!(reply["status"], "needs_you", "{reply}");
        let kinds = rows(&fx.monitor);
        assert!(kinds.contains(&(fx.pending.clone(), "pending".to_string())));
        assert_eq!(
            kinds.iter().filter(|(_, kind)| kind == "allow").count(),
            1,
            "only the fixture grant exists"
        );
        let change = fx
            .monitor
            .host_records().questions(true)
            .into_iter()
            .find(|row| row.kind == NeedsYouKind::PermissionChange)
            .expect("allow files a Needs you item");
        assert!(
            fx.monitor
                .resolve_needs_you_from(&change.id, true, ResolveSurface::Socket)
                .is_err(),
            "a socket cannot approve the widening"
        );
        fx.monitor
            .resolve_needs_you_from(&change.id, true, ResolveSurface::Desktop)
            .expect("a real host click approves");
        assert!(
            !rows(&fx.monitor)
                .iter()
                .any(|(id, kind)| id == &fx.pending && kind == "pending"),
            "the host click settles the ask"
        );

        // Reset clears a denial: widening, so it waits for the host too.
        let (reply, _) = answer_permission_bridge(
            trusted,
            PermissionBridgeKind::Decide,
            &decide(&fx.deny, "reset"),
            &fx.monitor,
            "permissions",
        );
        assert_eq!(reply["status"], "needs_you", "{reply}");
        assert!(rows(&fx.monitor).contains(&(fx.deny.clone(), "deny".to_string())));

        // Revoke narrows and applies.
        let (reply, _) = answer_permission_bridge(
            trusted,
            PermissionBridgeKind::Decide,
            &decide(&fx.grant, "revoke"),
            &fx.monitor,
            "permissions",
        );
        assert_eq!(reply["status"], "applied", "{reply}");
        assert!(!rows(&fx.monitor).iter().any(|(id, _)| id == &fx.grant));
    }

    /// Stint 1238 characterisation matrix, Python rows (see
    /// `crate::broker::admission_matrix`). Builds the launch set exactly as
    /// `gate_plugin_permissions_in_profile` and `build_python_runtime` do
    /// (`materialize_plugin_permissions`, then capability strings), then asks
    /// `manifest_declares`, the check behind `LivePythonPane::has_capability`.
    /// Typed CLI operations add the monitor's per-invocation admission.
    #[test]
    fn python_runtime_admission_matrix() {
        use crate::app::permissions::Capability;
        use crate::broker::admission_matrix::{self as matrix, Family, Mech, Outcome, Runtime};
        use crate::broker::gate::{AdmitRequest, PermissionMonitor};
        use crate::broker::{ActorScope, TargetType};

        const PLUGIN: &str = "matrix.python";
        let profile = tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let ws = tempdir().unwrap();
        let ws = ws.path();
        let families = [
            Family::FsRead,
            Family::FsWrite,
            Family::Network,
            Family::Ai,
            Family::CliExec,
            Family::Panes,
            Family::Pipes,
            Family::Notify,
            Family::HostRead,
            Family::Mcp,
        ];
        let checked = matrix::verify(Runtime::Python, &families, ws, |family, id, state| {
            let monitor = PermissionMonitor::ephemeral();
            let declared: std::collections::HashSet<Capability> = if matrix::plugin_declares(state)
            {
                Capability::try_from(id).into_iter().collect()
            } else {
                std::collections::HashSet::new()
            };
            if consent::is_consent_capability(id) {
                // What `LivePythonPane::consent_gate` decides at use: the
                // pre-checks, then the broker's exact admission (stint 1489).
                let declared: Vec<String> = declared
                    .iter()
                    .map(|cap| cap.as_str().to_string())
                    .collect();
                let message = if family == Family::Ai {
                    json!({"type": "ai_query", "messages": []})
                } else {
                    json!({"type": "http_request", "url": "https://api.test/x"})
                };
                let hosts = vec!["api.test".to_string()];
                let request = consent::Request {
                    plugin_id: PLUGIN,
                    package: &crate::host::plugin_admission::test_package(PLUGIN),
                    owner: Some((4, 9)),
                    workspace_root: ws,
                    declared: &declared,
                    allowed_hosts: &hosts,
                    capability: id,
                    message: &message,
                    call_id: "pycap_matrix",
                    waiting: 0,
                };
                if declared.is_empty() {
                    matrix::seed_plugin_capability(&monitor, PLUGIN, ws, id, state);
                    let outcome = match consent::gate(Some(&monitor), &request) {
                        consent::Gate::Refused(_) => Outcome::Deny,
                        consent::Gate::Waiting(_) => Outcome::Ask,
                        consent::Gate::Admitted(_) => Outcome::Admit,
                    };
                    return (outcome, Mech::PythonConsent);
                }
                let outcome = matrix::drive_exact(&monitor, state, id, &|_posture| {
                    consent::admit_request(&monitor, &request, 4, 9)
                });
                return (outcome, Mech::MonitorAdmit);
            }
            if family == Family::CliExec {
                let declared: Vec<String> = declared
                    .iter()
                    .map(|cap| cap.as_str().to_string())
                    .collect();
                let stage_one = consent::implicit(
                    Some(&monitor),
                    &consent::Request {
                        plugin_id: PLUGIN,
                        package: &crate::host::plugin_admission::test_package(PLUGIN),
                        owner: Some((4, 9)),
                        workspace_root: ws,
                        declared: &declared,
                        allowed_hosts: &[],
                        capability: id,
                        message: &Value::Null,
                        call_id: "",
                        waiting: 0,
                    },
                );
                if stage_one.is_err() {
                    return (Outcome::Deny, Mech::PythonConsent);
                }
                let input = r#"{"cli_operation_id":"task.set","binding":"task.set#bind-1","values":{"priority":"p1"}}"#;
                let outcome = matrix::drive_exact(&monitor, state, "cli.op.mutate", &|_posture| {
                    monitor.admit_cli_operation(
                        AdmitRequest {
                            call_id: "call-1",
                            tool: "cli.op.mutate",
                            input_json: input,
                            principal: &crate::broker::principal::Principal::plugin(
                                PLUGIN,
                                Some(4),
                            ),
                            actor_scope: ActorScope::User,
                            trust_origin: "host",
                            workspace_root: ws,
                            context_id: 9,
                            package_id: "pkg-a",
                            instance_id: 4,
                            target_type: TargetType::CliOperation,
                        },
                        &crate::broker::ask::Ask::default(),
                    )
                });
                return (outcome, Mech::MonitorAdmit);
            }
            panic!("{family:?} {id} is neither asked for nor implicit");
        });
        assert_eq!(checked, 17 * matrix::STATES.len());
    }

    /// `insert_path_token` and `command_preview` need `terminal.bindings`
    /// (stint 1238), and stay refused after it is allowed because the Python
    /// bridge emits `sender_pane_id: 0`, which the dispatch link check
    /// (`dispatch_insert_path_token`, `dispatch_command_preview`) rejects.
    #[test]
    fn python_path_token_and_command_preview_keep_sender_zero_behind_the_gate() {
        use crate::app::view_trait::ViewCommand;

        let insert = plugin_command_from_python_message("test-plugin", &json!({
            "type": "insert_path_token", "terminal_pane_id": 7, "path": "/tmp/x"
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            required_capability_for_python_plugin_command(&insert),
            Some("terminal.bindings")
        );
        assert!(matches!(
            insert,
            ViewCommand::InsertPathToken {
                sender_pane_id: 0,
                terminal_pane_id: 7,
                ..
            }
        ));
        let preview = plugin_command_from_python_message("test-plugin", &json!({
            "type": "command_preview", "terminal_pane_id": 7, "request_id": "r", "command": "ls"
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            required_capability_for_python_plugin_command(&preview),
            Some("terminal.bindings")
        );
        assert!(matches!(
            preview,
            ViewCommand::RequestCommandPreview {
                sender_pane_id: 0,
                terminal_pane_id: 7,
                ..
            }
        ));
    }

    /// Stint 1238 step 1: a Python pane's runtime capability check traces the
    /// pane's own plugin as the requesting principal, and its launch
    /// materialization traces the same plugin.
    #[test]
    fn python_runtime_check_traces_its_plugin_principal() {
        use crate::broker::gate::{gate_log_contains, PermissionMonitor};
        use crate::broker::principal::PluginInstance;

        let plugin_id = format!("test.principal-{}", uuid::Uuid::new_v4().simple());
        let app = tempdir().expect("plugin dir");
        std::fs::write(
            app.path().join("main.py"),
            "def init(size, args): return []\n",
        )
        .expect("write plugin");
        let mut config = state_test_config(app.path(), &plugin_id);
        config.capabilities = vec!["gpu.render".to_string(), "fs.read".to_string()];
        let pane = LivePythonPane::launch_for_test(config).expect("launch pane");
        assert!(pane.has_capability("gpu.render"));
        assert!(
            !pane.has_capability("fs.read"),
            "a consent capability is never admitted from the launch set"
        );
        assert!(!pane.has_capability("net.http"));
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id} effect=gpu.render resource_class=capability decision=allow mechanism=python_launch_set"
        )));
        // A consent capability is decided by the gate, which refuses an
        // undeclared one before asking the broker (stint 1489).
        assert!(matches!(
            pane.consent_decide("net.http", &json!({"type": "http_request"}), "pycap_trace"),
            consent::Gate::Refused(consent::Refusal::Undeclared)
        ));
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id} effect=net.http resource_class=capability decision=deny mechanism=python_undeclared"
        )));
        // A guest-chosen capability string cannot forge a second trace line.
        let forged = format!("fs.write\nadmission: principal=user/local effect=forged-{plugin_id}");
        assert!(!pane.has_capability(&forged));
        assert!(gate_log_contains(&format!(
            "effect=fs.write\\nadmission: principal=user/local effect=forged-{plugin_id} resource_class=capability decision=deny"
        )));
        assert!(!gate_log_contains(&format!(
            "\nadmission: principal=user/local effect=forged-{plugin_id}"
        )));

        let monitor = PermissionMonitor::ephemeral();
        let declared =
            std::collections::HashSet::from([crate::app::permissions::Capability::LogsRead]);
        monitor.materialize_plugin_permissions(
            &PluginInstance::new(plugin_id.as_str(), None),
            "",
            app.path(),
            &declared,
            Vec::new(),
        );
        assert!(gate_log_contains(&format!(
            "admission: principal=plugin/{plugin_id} effect=logs.read resource_class=capability decision=allow mechanism=manifest_mint"
        )));
    }

    /// Stint 1291: outside the host, an untrusted guest still gets #3062's
    /// one constant refusal and a refusal record (the trust check runs before
    /// the monitor is opened); the bundled guest gets a constant not-the-host
    /// reply and its own refusal record, so both go through the limiter.
    #[test]
    fn permission_bridge_outside_the_host_refuses_untrusted_first_and_bundled_constantly() {
        let read = json!({"type": "read_permission_decisions"});
        let decide = json!({"type": "permission_decision", "id": "ask-1", "action": "allow"});
        crate::broker::custody::as_cli_process(|| {
            for (kind, message) in [
                (PermissionBridgeKind::Read, &read),
                (PermissionBridgeKind::Decide, &decide),
            ] {
                let (reply, refusal) =
                    serve_permission_bridge(PermissionUiTrust::Untrusted, kind, message, "evil");
                assert_eq!(
                    reply,
                    json!({
                        "type": "permission_inventory",
                        "entries": [],
                        "notice": PERMISSION_BRIDGE_REFUSED_NOTICE,
                        "status": "rejected",
                    })
                );
                let refusal = refusal.expect("untrusted guest is recorded");
                assert_eq!(refusal.reason, PermissionBridgeRefusalReason::NotPermitted);

                let (reply, refusal) = serve_permission_bridge(
                    PermissionUiTrust::BundledPermissionsUi,
                    kind,
                    message,
                    "permissions",
                );
                assert_eq!(
                    reply,
                    json!({
                        "type": "permission_inventory",
                        "entries": [],
                        "notice": PERMISSION_BRIDGE_NOT_HOST_NOTICE,
                        "status": "rejected",
                    })
                );
                let refusal = refusal.expect("bundled guest outside the host is recorded");
                assert_eq!(refusal.reason, PermissionBridgeRefusalReason::NotHost);
                let line = refusal.log_line("permissions", None);
                assert!(line.starts_with("plugin::permissions: refused"), "{line}");
                assert_ne!(
                    refusal.warn_key(),
                    PermissionBridgeRefusal {
                        reason: PermissionBridgeRefusalReason::NotPermitted,
                        ..refusal.clone()
                    }
                    .warn_key()
                );
            }
        });
    }

    #[test]
    fn permission_bridge_refusal_log_is_bounded_and_keyed_by_kind() {
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        let hostile_id = format!("req\nFAKE LOG LINE\u{1b}[31m{}", "x".repeat(4096));
        let mut keys = std::collections::HashSet::new();
        for action in [
            "allow",
            " revoke ",
            "reset",
            "allow\nforged",
            "a1",
            "a2",
            "",
        ] {
            let (_, refusal) = answer_permission_bridge(
                PermissionUiTrust::Untrusted,
                PermissionBridgeKind::Decide,
                &json!({"type": "permission_decision", "id": hostile_id, "action": action}),
                &monitor,
                "evil",
            );
            let refusal = refusal.expect("refused");
            assert!(matches!(
                refusal.action,
                "allow" | "revoke" | "reset" | "unknown"
            ));
            let line = refusal.log_line("evil", Some(7));
            assert!(!line.chars().any(char::is_control), "{line:?}");
            assert!(!line.contains("forged"), "{line}");
            assert!(refusal.ask_id.chars().count() <= LOGGED_ASK_ID_MAX);
            keys.insert(refusal.warn_key());
        }
        assert_eq!(loggable_action("allow\nforged"), "unknown");
        let (_, read) = answer_permission_bridge(
            PermissionUiTrust::Untrusted,
            PermissionBridgeKind::Read,
            &json!({"type": "read_permission_decisions"}),
            &monitor,
            "evil",
        );
        keys.insert(read.expect("refused").warn_key());
        assert_eq!(keys.len(), 2, "one limiter key per message kind: {keys:?}");
    }

    /// A test profile whose directory exists before the monitor is opened, so
    /// the process monitor cache keys it by the same canonical path the pane
    /// handler resolves later.
    struct BridgeProfile {
        _dir: tempfile::TempDir,
        _guard: crate::config::TestProfileDirGuard,
    }

    impl BridgeProfile {
        fn monitor(&self) -> Arc<crate::broker::gate::PermissionMonitor> {
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .unwrap()
        }
    }

    fn bridge_profile() -> BridgeProfile {
        let dir = tempdir().expect("profile");
        let path = dir.path().canonicalize().unwrap().join("profile");
        std::fs::create_dir_all(&path).unwrap();
        let guard = crate::config::set_test_profile_dir(path);
        BridgeProfile {
            _dir: dir,
            _guard: guard,
        }
    }

    /// Launch config for a bundled-plugin copy whose state lives outside the
    /// plugin folder, as in production.
    fn bridge_pane_config(plugin_dir: &Path, context_root: &Path) -> PythonLaunchConfig {
        let mut config = PythonLaunchConfig::from_manifest_file(plugin_dir)
            .expect("manifest")
            .expect("python plugin");
        config.workspace_root = context_root.to_path_buf();
        config.context_root = context_root.to_path_buf();
        config
    }

    fn seeded_entry_ids(pane: &LivePythonPane) -> Vec<String> {
        pane.states_json()
            .as_object()
            .into_iter()
            .flat_map(|scopes| scopes.values())
            .filter_map(|scope| scope.get("entries").and_then(Value::as_array))
            .flatten()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    /// Launch the Permissions copy at `dir` admitted by folder trust and drive
    /// list, approve and revoke through the bridge: each is refused and the
    /// monitor is unchanged.
    fn assert_folder_copy_gets_no_bridge(dir: &Path, pending_call: &str) {
        let monitor_profile = bridge_profile();
        let monitor = monitor_profile.monitor();
        let pending = bridge_admit(&monitor, pending_call, "bridge.live");
        let ctx = tempdir().expect("context");

        let mut pane = LivePythonPane::launch_for_test(bridge_pane_config(dir, ctx.path()))
            .expect("launch folder copy");
        assert_eq!(pane.plugin_id, "permissions", "the copy claims the id");
        assert_eq!(pane.permission_ui(), PermissionUiTrust::Untrusted);
        assert!(seeded_entry_ids(&pane).is_empty(), "no inventory at open");

        let before = rows(&monitor);
        pane.handle_message(json!({"type": "read_permission_decisions"}));
        for action in ["allow", "revoke"] {
            pane.handle_message(decide(&pending, action));
        }
        assert_eq!(rows(&monitor), before, "the monitor is unchanged");
        assert!(rows(&monitor).contains(&(pending.clone(), "pending".to_string())));
        assert!(pane
            .unhandled_warned_at
            .contains_key("permission_bridge_refused:read"));
        assert!(pane
            .unhandled_warned_at
            .contains_key("permission_bridge_refused:decide"));
        assert!(
            Arc::ptr_eq(&monitor, &monitor_profile.monitor()),
            "the pane handler used this monitor"
        );
    }

    #[test]
    fn live_pane_refuses_a_spoofed_permissions_plugin_end_to_end() {
        let root = tempdir().expect("root");
        let spoof =
            crate::cli::install_host::test_support::extract_bundled("permissions", root.path());
        let mut main = std::fs::read(spoof.join("main.py")).unwrap();
        main.extend_from_slice(b"\n# not the bundled code\n");
        std::fs::write(spoof.join("main.py"), main).unwrap();
        assert_folder_copy_gets_no_bridge(&spoof, "call-live-spoof");
    }

    /// Stint 1733: identical bytes are not provenance. A byte-for-byte copy
    /// of the bundled Permissions plugin admitted by folder trust cannot
    /// list, approve or revoke.
    #[test]
    fn a_byte_identical_folder_copy_of_permissions_cannot_list_approve_or_revoke() {
        let root = tempdir().expect("root");
        let copy =
            crate::cli::install_host::test_support::extract_bundled("permissions", root.path());
        assert!(crate::cli::install_host::matches_bundled_plugin(
            "permissions",
            &copy
        ));
        assert_folder_copy_gets_no_bridge(&copy, "call-live-identical");
    }

    /// A relaunch is a new start: bridge trust comes from the permit that
    /// starts the new guest, not from the one before (stints 1264, 1733).
    #[test]
    fn relaunch_takes_bridge_trust_from_the_new_guests_permit() {
        use crate::host::plugin_admission::{AdmittedPlugin, Basis};
        let monitor_profile = bridge_profile();
        let monitor = monitor_profile.monitor();
        let pending = bridge_admit(&monitor, "call-live-reload", "bridge.reload");
        let root = tempdir().expect("root");
        let dir =
            crate::cli::install_host::test_support::extract_bundled("permissions", root.path())
                .canonicalize()
                .unwrap();
        let ctx = tempdir().expect("context");
        let permit = |basis| {
            AdmittedPlugin::with_basis_for_test(
                "permissions",
                crate::app::registry::ManifestType::Python,
                &dir,
                &dir.join("main.py"),
                basis,
            )
        };

        let mut pane = LivePythonPane::launch_with_basis_for_test(
            bridge_pane_config(&dir, ctx.path()),
            Basis::Bundled,
        )
        .expect("launch bundled");
        assert_eq!(
            pane.permission_ui(),
            PermissionUiTrust::BundledPermissionsUi
        );
        assert!(
            seeded_entry_ids(&pane).contains(&pending),
            "bundled copy is seeded"
        );

        // Re-admitted as a folder copy: trust does not survive the reload.
        pane.relaunch(permit(Basis::TrustedFolder), pane.config.clone())
            .expect("relaunch as a folder copy");
        assert_eq!(pane.permission_ui(), PermissionUiTrust::Untrusted);
        assert!(seeded_entry_ids(&pane).is_empty());
        let before = rows(&monitor);
        pane.handle_message(decide(&pending, "revoke"));
        assert_eq!(rows(&monitor), before, "a folder copy cannot decide");

        // Re-admitted as the bundled copy: trust returns with the new guest.
        pane.relaunch(permit(Basis::Bundled), pane.config.clone())
            .expect("relaunch bundled");
        assert_eq!(
            pane.permission_ui(),
            PermissionUiTrust::BundledPermissionsUi
        );
        pane.handle_message(decide(&pending, "revoke"));
        assert!(
            !rows(&monitor).iter().any(|(id, _)| id == &pending),
            "the bundled guest may revoke"
        );
        assert!(Arc::ptr_eq(&monitor, &monitor_profile.monitor()));
    }

    /// Stint 1238 matrix cell flipped by stint 1264. Was: any Python guest's
    /// `permission_decision` reached `mutate_entry` as a human caller, so
    /// `allow` approved a pending ask as Always. Now: a guest without bundled
    /// provenance is refused and changes nothing; the bundled Permissions
    /// plugin is a non-human caller whose `allow` only files a Needs you item.
    #[test]
    fn python_permission_bridge_never_approves_a_pending_ask_as_human() {
        use crate::broker::gate::{Admission, AdmitRequest, PermissionMonitor};
        use crate::broker::{ActorScope, TargetType};

        let monitor = PermissionMonitor::ephemeral();
        let ws = tempdir().unwrap();
        let admit = || {
            monitor.admit(AdmitRequest {
                call_id: "call-1",
                tool: "probe.add",
                input_json: "{}",
                principal: &crate::broker::principal::Principal::agent("agent:caller").expect("named agent"),
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: ws.path(),
                context_id: 1,
                package_id: "probe",
                instance_id: 0,
                target_type: TargetType::PluginConnector,
            })
        };
        let Admission::Required { pending_request_id } = admit() else {
            panic!("an unapproved connector call must ask");
        };
        let message = json!({
            "type": "permission_decision",
            "id": pending_request_id,
            "action": "allow",
        });
        for (trust, plugin, status) in [
            (
                PermissionUiTrust::Untrusted,
                "any.python.plugin",
                "rejected",
            ),
            (PermissionUiTrust::Untrusted, "permissions", "rejected"),
            (
                PermissionUiTrust::BundledPermissionsUi,
                "permissions",
                "needs_you",
            ),
        ] {
            let (reply, _) = answer_permission_bridge(
                trust,
                PermissionBridgeKind::Decide,
                &message,
                &monitor,
                plugin,
            );
            assert_eq!(reply["status"], status, "{plugin} {trust:?}: {reply}");
            assert!(
                matches!(admit(), Admission::Required { .. }),
                "{plugin} {trust:?}: a guest message never approves the ask"
            );
        }
    }

    #[test]
    fn guest_log_level_honors_sdk_levels() {
        assert_eq!(guest_log_level(Some("debug")), log::Level::Debug);
        assert_eq!(guest_log_level(Some(" warn ")), log::Level::Warn);
        assert_eq!(guest_log_level(Some("warning")), log::Level::Warn);
        assert_eq!(guest_log_level(Some("error")), log::Level::Error);
        assert_eq!(guest_log_level(Some("trace")), log::Level::Trace);
        assert_eq!(guest_log_level(Some("info")), log::Level::Info);
        assert_eq!(guest_log_level(Some("nope")), log::Level::Info);
        assert_eq!(guest_log_level(None), log::Level::Info);
    }

    #[test]
    fn unhandled_warn_repeats_are_suppressed_for_thirty_seconds() {
        let now = std::time::Instant::now();
        assert!(unhandled_warn_is_due(None, now));
        assert!(!unhandled_warn_is_due(
            Some(now),
            now + std::time::Duration::from_secs(1)
        ));
        assert!(unhandled_warn_is_due(
            Some(now),
            now + UNHANDLED_WARN_REPEAT
        ));
    }

    #[test]
    fn agent_tree_reply_keeps_declared_row_fields_only() {
        let reply = agent_tree_reply(&json!({
            "ok": true,
            "context_id": 2,
            "rows": [
                {"pane_id": 4, "title": "lead", "live": true, "rollup": null,
                 "screen": "raw terminal text", "result": {"anything": 1}},
                {"title": "no pane id"},
                "not a row",
            ],
        }));
        assert_eq!(
            reply,
            json!({
                "type": "agent_tree_result",
                "context_id": 2,
                "rows": [{"pane_id": 4, "title": "lead", "live": true, "rollup": null}],
            })
        );
    }

    #[test]
    fn agent_tree_reply_passes_a_host_error_and_no_rows() {
        let reply = agent_tree_reply(&json!({
            "ok": false,
            "error": "no such context",
            "rows": [{"pane_id": 1}],
        }));
        assert_eq!(
            reply,
            json!({"type": "agent_tree_result", "error": "no such context"})
        );
        let reply = agent_tree_reply(&json!({}));
        assert!(
            reply.get("rows").is_none(),
            "a malformed snapshot releases nothing"
        );
    }

    #[test]
    fn focus_agent_pane_needs_agents_follow_and_names_no_sender() {
        let command = plugin_command_from_python_message(
            "probe",
            &json!({"type": "focus_agent_pane", "pane_id": 7, "sender_pane_id": 99}),
        )
        .expect("parse")
        .expect("a command");
        assert!(matches!(
            command,
            crate::app::view_trait::ViewCommand::FocusAgentPane {
                sender_pane_id: 0,
                pane_id: 7
            }
        ));
        assert_eq!(
            required_capability_for_python_plugin_command(&command),
            Some("agents.follow")
        );
    }

    #[test]
    fn read_host_log_tail_returns_whole_small_log() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("plexi.log");
        std::fs::write(
            &path,
            "[2026-07-18 01:00:00] [INFO] [plexi::boot] up\n\
             [2026-07-18 01:00:01] [ERROR] [plugin::todo] boom\n",
        )
        .expect("write log");

        let text = read_host_log_tail(&path, DEFAULT_HOST_LOG_TAIL_BYTES).expect("read tail");

        assert!(text.contains("[plexi::boot] up"));
        assert!(text.contains("[plugin::todo] boom"));
    }

    #[test]
    fn read_host_log_tail_drops_partial_leading_line_when_truncated() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("plexi.log");
        // Three whole lines; a tiny window forces a mid-line seek so the first
        // returned line must be dropped rather than handed back half-formed.
        std::fs::write(
            &path,
            "AAAAAAAAAAAAAAAAAAAA\nBBBBBBBBBBBBBBBBBBBB\nCCCCCCCCCCCCCCCCCCCC\n",
        )
        .expect("write log");

        let text = read_host_log_tail(&path, 25).expect("read tail");

        assert!(
            !text.contains("AAAA"),
            "partial leading line must be dropped, got {text:?}"
        );
        assert!(text.contains("CCCCCCCCCCCCCCCCCCCC"));
        assert!(
            text.lines().all(|line| line.len() == 20),
            "every returned line must be whole, got {text:?}"
        );
    }

    #[test]
    fn read_host_log_tail_reports_missing_log() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("does-not-exist.log");

        let err = read_host_log_tail(&path, DEFAULT_HOST_LOG_TAIL_BYTES).unwrap_err();

        assert!(err.contains("open"), "error must name the failed op: {err}");
        assert!(err.contains("does-not-exist.log"));
    }

    #[test]
    #[ignore = "requires `just fetch-cpython-bundle` and PLEXI_CPYTHON_BUNDLE_DIR pointing at that cache"]
    fn real_cpython_bundle_resolves_but_is_abi_blocked() {
        let bundle = resolve_default_cpython_bundle().expect("resolved CPython bundle");
        let err = validate_cpython_bundle_abi(&bundle).unwrap_err();

        eprintln!("{err}");
        assert!(matches!(err, WasmPythonError::RawModuleAbiMismatch { .. }));
    }

    #[test]
    fn python_shim_fixture_executes_lifecycle_json_bridge() {
        let mut app = WasmView::load_with_grants_for_test(
            "python-shim-test",
            &python_shim_fixture(),
            StateStore::ephemeral(),
            Grants {
                state: true,
                ..Grants::default()
            },
        )
        .expect("load shim");
        let snapshot = StateSnapshot {
            entries: Vec::new(),
        };

        let init = app.init(&snapshot, (320.0, 240.0), &[]).expect("shim init");
        assert!(matches!(
            &init[0],
            Effect::SetTitle(title) if title == "Python Shim POC"
        ));
        let view = app.view().expect("shim view");
        assert!(view.visible_text().contains("Count: 0"));

        let update = app
            .update(&InputEvent::UiAction(admission::legacy_action("increment".to_string())))
            .expect("shim update");
        assert!(update.is_empty());
        let view = app.view().expect("updated shim view");
        assert!(view.visible_text().contains("Count: 1"));
    }

    #[test]
    fn shim_lifecycle_contract_failure_is_typed() {
        let err = probe_cpython_shim_component(&sysmon_fixture()).unwrap_err();

        assert!(matches!(
            err,
            WasmPythonError::ShimLifecycleCallFailure {
                function: "view",
                ..
            } | WasmPythonError::ShimComponentLoadFailure { .. }
        ));
    }

    #[test]
    fn state_snapshot_encodes_json_bytes_and_raw_bytes() {
        let snapshot = StateSnapshot {
            entries: vec![
                ("count".to_string(), b"3".to_vec()),
                ("raw".to_string(), vec![0, 159, 146, 150]),
            ],
        };

        let encoded = encode_state(&snapshot);

        assert_eq!(encoded["count"], BASE64.encode(b"3"));
        assert_eq!(
            encoded["raw"],
            format!("b64:{}", BASE64.encode([0, 159, 146, 150]))
        );
    }

    #[test]
    fn key_event_encodes_sdk_v3_shape() {
        let event = InputEvent::Key(KeyEvent {
            key: "q".to_string(),
            modifiers: Modifiers {
                ctrl: false,
                shift: true,
                alt: false,
                meta: true,
            },
            pressed: true,
        });

        let encoded = encode_input_event(&event).expect("encode event");

        assert_eq!(encoded["type"], "KeyEvent");
        assert_eq!(encoded["modifiers"]["shift"], true);
        assert_eq!(encoded["modifiers"]["meta"], true);
    }

    #[test]
    fn effects_decode_host_effects_and_set_state_boundary() {
        let effects = decode_effects(
            r#"[
                {"type":"SetTitle","title":"hello"},
                {"type":"SetState","data":{"count":4}}
            ]"#,
        )
        .expect("effects");

        assert!(matches!(
            &effects[0],
            PythonBridgeEffect::Host(Effect::SetTitle(title)) if title == "hello"
        ));
        assert!(matches!(
            &effects[1],
            PythonBridgeEffect::SetState(entries) if entries == &vec![("count".to_string(), b"4".to_vec())]
        ));
    }

    #[test]
    fn effects_decode_http_fetch() {
        let effects = decode_effects(
            r#"[
                {
                    "type":"HttpFetch",
                    "url":"https://api.example.test/items",
                    "method":"POST",
                    "headers":{"Accept":"application/json"},
                    "body":[111,107]
                }
            ]"#,
        )
        .expect("effects");

        let PythonBridgeEffect::Host(Effect::HttpFetch(req)) = &effects[0] else {
            panic!("expected http fetch");
        };
        assert_eq!(req.url, "https://api.example.test/items");
        assert_eq!(req.method, "POST");
        assert_eq!(
            req.headers,
            vec![("Accept".to_string(), "application/json".to_string())]
        );
        assert_eq!(req.body, Some(b"ok".to_vec()));
    }

    #[test]
    fn http_response_event_encodes_sdk_v3_shape() {
        let encoded = encode_input_event(&InputEvent::HttpResponse(HttpResponse {
            status: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: b"ok".to_vec(),
        }))
        .expect("event");

        assert_eq!(encoded["type"], "HttpResponse");
        assert_eq!(encoded["status"], 200);
        assert_eq!(encoded["body"], json!([111, 107]));
    }

    #[test]
    fn ui_tree_decodes_text_node() {
        let tree = decode_ui_tree(
            r#"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{"type":"text","text":"ok","bold":true,"align":"center"}}
                ]
            }"#,
        )
        .expect("tree");

        match &tree.nodes[0].data {
            UiNodeData::Text(text) => assert_eq!(text.text, "ok"),
            other => panic!("expected text node, got {other:?}"),
        }
    }

    #[test]
    fn ui_tree_treats_null_optional_text_size_as_absent() {
        let tree = decode_ui_tree(
            r#"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{"type":"text","text":"ok","size":null}}
                ]
            }"#,
        )
        .expect("tree");

        assert!(matches!(
            &tree.nodes[0].data,
            UiNodeData::Text(text) if text.size.is_none()
        ));
    }

    #[test]
    fn ui_tree_decodes_interactive_nodes() {
        let tree = decode_ui_tree(
            r#"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{"type":"column","children":[1,2,3,4],"gap":4.0}},
                    {"id":1,"key":"0/input","data":{"type":"TextInput","value":"draft","placeholder":"New item","on_change":"draft","on_submit":"submit"}},
                    {"id":2,"key":"0/item","data":{"type":"text","text":"Write tests"}},
                    {"id":3,"key":"0/list","data":{"type":"list_view","items":[2]}},
                    {"id":4,"key":"0/progress","data":{"type":"progress-bar","value":3.0,"max":5.0,"label":"3 / 5"}}
                ]
            }"#,
        )
        .expect("tree");

        assert!(matches!(tree.nodes[1].data, UiNodeData::TextInput(_)));
        assert!(matches!(tree.nodes[3].data, UiNodeData::ListView(_)));
        assert!(matches!(tree.nodes[4].data, UiNodeData::ProgressBar(_)));
    }

    /// Stint 0674: a field declares itself the pane's default text surface with
    /// `autofocus`. Absent, it must decode false — a plugin that never asked for
    /// focus must never steal it.
    #[test]
    fn ui_tree_decodes_text_input_autofocus() {
        let tree = decode_ui_tree(
            r#"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{"type":"column","children":[1,2],"gap":4.0}},
                    {"id":1,"key":"0/a","data":{"type":"TextInput","value":"","placeholder":"p","autofocus":true}},
                    {"id":2,"key":"0/b","data":{"type":"TextInput","value":"","placeholder":"p"}}
                ]
            }"#,
        )
        .expect("tree");

        let autofocus = |node: &IndexedNode| match &node.data {
            UiNodeData::TextInput(ti) => ti.autofocus,
            other => panic!("expected a TextInput, got {other:?}"),
        };
        assert!(autofocus(&tree.nodes[1]));
        assert!(!autofocus(&tree.nodes[2]));
    }

    #[test]
    fn ui_tree_decodes_canvas_node() {
        let tree = decode_ui_tree(
            r##"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{
                        "type":"canvas",
                        "width":320.0,
                        "height":180.0,
                        "grow":true,
                        "commands":[
                            {"type":"rect","x":1.0,"y":2.0,"w":30.0,"h":40.0,"fill":"#112233","radius":2.0},
                            {"type":"circle","cx":41.0,"cy":42.0,"r":8.0,"fill":"#abcdef"},
                            {"type":"text","x":9.0,"y":10.0,"text":"ok","size":14.0,"color":"#ffffffcc","bold":true,"align":"center"}
                        ]
                    }}
                ]
            }"##,
        )
        .expect("tree");

        let UiNodeData::Canvas(canvas) = &tree.nodes[0].data else {
            panic!("expected canvas node");
        };
        assert_eq!(canvas.width, 320.0);
        assert_eq!(canvas.commands.len(), 3);
        assert!(matches!(canvas.commands[0], CanvasCommand::Rect(_)));
        assert!(matches!(
            canvas.commands[1],
            CanvasCommand::Circle(CanvasCircle { x, y, radius, .. })
                if x == 41.0 && y == 42.0 && radius == 8.0
        ));
        assert!(matches!(canvas.commands[2], CanvasCommand::Text(_)));
    }

    fn encoded_value(json_text: &str) -> Value {
        serde_json::from_str(json_text).expect("valid arena JSON")
    }

    // Full frame with a text node and a canvas node (background + one moving
    // rect), matching the shape breakout emits.
    const FULL_TREE_JSON: &str = r##"{
        "root": 0,
        "nodes": [
            {"id":0,"key":"0","data":{"type":"column","children":[1,2],"align":"start","grow":false}},
            {"id":1,"key":"0/0","data":{"type":"text","text":"score=0"}},
            {"id":2,"key":"0/1","data":{"type":"canvas","width":640.0,"height":360.0,"grow":true,"fit":"fill","commands":[
                {"type":"rect","x":0.0,"y":0.0,"w":640.0,"h":360.0,"fill":"#000000","radius":0.0},
                {"type":"rect","x":0.0,"y":100.0,"w":20.0,"h":20.0,"fill":"#ff0000","radius":0.0}
            ]}}
        ]
    }"##;

    #[test]
    fn full_tree_frame_decodes_with_canvas_fit() {
        let tree = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("full tree");
        assert_eq!(tree.tree.nodes.len(), 3);
        assert_eq!(
            tree.canvas_fits.get(&2),
            Some(&super::super::wasm_render::CanvasFit::Fill)
        );
    }

    #[test]
    fn view_root_python_admits_long_labels_and_retains_the_last_good_tree() {
        let row = |text: String| json!({
            "id": 1, "key": "summary", "data": {"type": "text", "text": text},
        });
        let root = |label: &str| json!({
            "id": 0, "key": "recovery",
            "data": {"type": "view_root", "body": [1], "actions": [
                {"id": "restore", "label": label}
            ]},
        });
        let full = |label, text| json!({"tree": {"root": 0, "nodes": [root(label), row(text)]}});
        let mut admitted = None;
        let valid = full("Restore", "Project notes".into());
        decode_full_tree("test-plugin", &valid, Default::default(), 0, &mut admitted);
        let base = admitted.as_ref().unwrap().clone();
        let long_label = "x".repeat(5 * 1024 * 1024);
        let patched = apply_tree_delta(&base, &[row(long_label.clone())], None, None)
            .expect("accept a long label in a delta");
        assert!(patched.tree.visible_text().contains(&long_label));
        let full_tree = decode_python_ui_tree_value(&full("Restore", long_label.clone())["tree"])
            .expect("accept a long label in a full frame");
        assert!(full_tree.tree.visible_text().contains(&long_label));
        let invalid = full(" ", "Project notes".into());
        let failure = apply_tree_delta(&base, &[root(" ")], None, None)
            .err()
            .expect("validate the resulting tree after a delta");
        assert!(failure.to_string().contains("single-line label"));
        let failure = decode_full_tree("test-plugin", &invalid, Default::default(), 0, &mut admitted);
        assert!(
            matches!(failure, Some(DecodedOutput::ViewRefused(reason)) if reason.contains("single-line label"))
        );
        assert!(Arc::ptr_eq(admitted.as_ref().unwrap(), &base));
        assert!(base.tree.visible_text().contains("Project notes"));
    }

    /// Stint 1995: a Markdown node over the admission cap is refused like any
    /// other inadmissible tree (ViewRefused, last good tree kept), on the
    /// shared `admission::admit` path the native runtime also takes.
    #[test]
    fn oversized_markdown_is_refused_at_admission_and_keeps_the_last_good_tree() {
        let full = |text: String| {
            json!({"tree": {"root": 0, "nodes": [
                {"id": 0, "key": "root", "data": {"type": "column", "children": [1]}},
                {"id": 1, "key": "body", "data": {"type": "markdown", "text": text}},
            ]}})
        };
        let mut admitted = None;
        let at_cap = "x".repeat(admission::MAX_MARKDOWN_BYTES);
        decode_full_tree("test-plugin", &full(at_cap), Default::default(), 0, &mut admitted);
        let base = admitted
            .as_ref()
            .expect("a body at the cap is admitted")
            .clone();
        let over = "x".repeat(admission::MAX_MARKDOWN_BYTES + 1);
        let failure = decode_full_tree("test-plugin", &full(over.clone()), Default::default(), 0, &mut admitted);
        assert!(
            matches!(&failure, Some(DecodedOutput::ViewRefused(reason)) if reason.contains("Markdown text is")),
            "oversized markdown must be refused at admission"
        );
        assert!(Arc::ptr_eq(admitted.as_ref().unwrap(), &base));
        let failure = apply_tree_delta(
            &base,
            &[json!({"id": 1, "key": "body", "data": {"type": "markdown", "text": over}})],
            None,
            None,
        )
        .err()
        .expect("a delta is admitted on its resulting tree");
        assert!(failure.to_string().contains("Markdown text is"));
    }

    #[test]
    fn view_root_action_args_reject_duplicate_names() {
        let mut event = admission::legacy_action(String::new());
        event.args = vec![("example".into(), "[1,true,null]".into())];
        let map = admission::action_args(&event).expect("decode named JSON");
        assert_eq!(map["example"], json!([1, true, null]));
        event.args.push(("example".into(), "2".into()));
        assert!(admission::action_args(&event).unwrap_err().contains("duplicate"));
    }

    #[test]
    fn delta_replaces_full_node_matching_equivalent_full_decode() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        // The text node (arena slot 1) changed to score=7: a full-node patch.
        let changed = [encoded_value(
            r#"{"id":1,"key":"0/0","data":{"type":"text","text":"score=7"}}"#,
        )];
        let patched = apply_tree_delta(&base, &changed, None, None).expect("apply delta");

        let UiNodeData::Text(text) = &patched.tree.nodes[1].data else {
            panic!("expected text node");
        };
        assert_eq!(text.text, "score=7");
        // Untouched slots are identical to the base.
        assert_eq!(
            format!("{:?}", patched.tree.nodes[2]),
            format!("{:?}", base.tree.nodes[2])
        );
    }

    #[test]
    fn delta_patches_only_named_canvas_commands() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        // Move only the second rect (command index 1); background stays put.
        let changed = [encoded_value(
            r##"{"id":2,"key":"0/1","commands_changed":[[1,{"type":"rect","x":120.0,"y":100.0,"w":20.0,"h":20.0,"fill":"#ff0000","radius":0.0}]]}"##,
        )];
        let patched = apply_tree_delta(&base, &changed, None, None).expect("apply canvas delta");

        let UiNodeData::Canvas(canvas) = &patched.tree.nodes[2].data else {
            panic!("expected canvas node");
        };
        let CanvasCommand::Rect(background) = &canvas.commands[0] else {
            panic!("expected background rect");
        };
        assert_eq!(background.x, 0.0); // unchanged
        let CanvasCommand::Rect(moved) = &canvas.commands[1] else {
            panic!("expected moved rect");
        };
        assert_eq!(moved.x, 120.0); // patched in place
    }

    #[test]
    fn delta_out_of_range_id_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        let changed = [encoded_value(
            r#"{"id":99,"key":"x","data":{"type":"Empty"}}"#,
        )];
        assert!(apply_tree_delta(&base, &changed, None, None).is_err());
    }

    #[test]
    fn keyed_delta_adds_removes_and_reorders_stable_nodes() {
        let base = decode_python_ui_tree_value(&encoded_value(r#"{
            "root":0,"nodes":[
              {"id":0,"key":"0","data":{"type":"column","children":[1,2],"align":"start","grow":false}},
              {"id":1,"key":"0/@a","data":{"type":"text","text":"a"}},
              {"id":2,"key":"0/@b","data":{"type":"text","text":"b"}}
            ]
        }"#)).expect("base");
        let changed = [encoded_value(
            r#"{"id":0,"key":"0","data":{"type":"column","children":[3,1],"align":"start","grow":false}}"#,
        )];
        let added = vec![encoded_value(
            r#"{"id":3,"key":"0/@new","data":{"type":"text","text":"new"}}"#,
        )];
        let removed = vec![json!(2)];
        let patched = apply_tree_delta(&base, &changed, Some(&added), Some(&removed))
            .expect("keyed delta applies");
        let UiNodeData::Column(root) = &patched.tree.nodes[0].data else {
            panic!("expected root column");
        };
        assert_eq!(root.children, vec![3, 1]);
        assert!(patched.tree.nodes.iter().any(|node| node.id == 1));
        assert!(patched.tree.nodes.iter().any(|node| node.id == 3));
        assert!(!patched.tree.nodes.iter().any(|node| node.id == 2));
    }

    #[test]
    fn keyed_delta_duplicate_added_id_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        let added = vec![encoded_value(
            r#"{"id":1,"key":"duplicate","data":{"type":"text","text":"x"}}"#,
        )];
        assert!(apply_tree_delta(&base, &[], Some(&added), None).is_err());
    }

    #[test]
    fn keyed_delta_with_dangling_child_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(r#"{
            "root":0,"nodes":[
              {"id":0,"key":"0","data":{"type":"column","children":[1],"align":"start","grow":false}},
              {"id":1,"key":"0/0","data":{"type":"text","text":"a"}}
            ]
        }"#)).expect("base");
        let changed = [encoded_value(
            r#"{"id":0,"key":"0","data":{"type":"column","children":[1],"align":"start","grow":false}}"#,
        )];
        let removed = vec![json!(1)];
        assert!(apply_tree_delta(&base, &changed, None, Some(&removed)).is_err());
    }

    #[test]
    fn keyed_delta_that_removes_root_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        let removed = vec![json!(0)];
        assert!(apply_tree_delta(&base, &[], None, Some(&removed)).is_err());
    }

    #[test]
    fn full_tree_with_duplicate_ids_is_a_desync_error() {
        assert!(decode_python_ui_tree_value(&encoded_value(
            r#"{
            "root":0,"nodes":[
              {"id":0,"key":"0","data":{"type":"Empty"}},
              {"id":0,"key":"1","data":{"type":"Empty"}}
            ]
        }"#
        ))
        .is_err());
    }

    /// Stint 1636: a list or table carrying row state on itself is the
    /// pre-0.4 shape. Decode refuses it by field name, never guesses.
    #[test]
    fn legacy_list_and_table_row_state_fails_decode_naming_the_field() {
        /// Every (path, field) that decoded instead of failing by name.
        fn refusal_gap(
            result: Result<PythonUiTree, WasmPythonError>,
            path: &str,
            field: &str,
        ) -> Option<String> {
            match result {
                Ok(_) => Some(format!("{path}: '{field}' decoded")),
                Err(error) => {
                    let message = error.to_string();
                    (!message.contains(&format!("{field:?}"))
                        && !message.contains(&format!("'{field}'")))
                    .then(|| format!("{path}: '{field}' wrong error: {message}"))
                }
            }
        }
        let base = decode_python_ui_tree_value(&json!({"root": 0, "nodes": [
            {"id": 0, "key": "0", "data": {"type": "column", "children": [1, 3]}},
            {"id": 1, "key": "0/0", "data": {"type": "list_view", "items": [2]}},
            {"id": 2, "key": "0/0/0", "data": {"type": "list_item", "child": 4, "selected": false, "on_select": "pick:0"}},
            {"id": 3, "key": "0/1", "data": {"type": "table", "columns": [], "rows": []}},
            {"id": 4, "key": "0/0/0/0", "data": {"type": "text", "text": "a"}}
        ]}))
        .expect("current shape decodes");
        let with_alias = |mut data: Value, field: &str| {
            let value = if field.starts_with("selected") {
                json!(0)
            } else {
                json!("pick")
            };
            data[field] = value;
            data
        };
        let mut cases = Vec::new();
        for field in ["selected", "selected_idx", "on_select", "on-select"] {
            cases.push((
                1,
                with_alias(json!({"type": "list_view", "items": [2]}), field),
                field,
            ));
            cases.push((
                3,
                with_alias(json!({"type": "table", "columns": [], "rows": []}), field),
                field,
            ));
        }
        cases.push((
            3,
            json!({"type": "table", "columns": [], "rows": [["a"], ["b"]]}),
            "rows",
        ));
        cases.push((
            3,
            json!({"type": "table", "columns": [], "rows": [], "children": []}),
            "children",
        ));
        let mut gaps = Vec::new();
        for (id, data, field) in cases {
            let kind = data["type"].as_str().unwrap_or_default().to_string();
            let node = json!({"id": id, "key": format!("0/{}", id / 2), "data": data});
            let full = json!({"root": 0, "nodes": [
                {"id": 0, "key": "0", "data": {"type": "column", "children": [id]}},
                node.clone()
            ]});
            let full = if id == 1 {
                let mut full = full;
                full["nodes"].as_array_mut().unwrap().extend([
                    json!({"id": 2, "key": "0/0/0", "data": {"type": "list_item", "child": 4, "selected": false, "on_select": "pick:0"}}),
                    json!({"id": 4, "key": "0/0/0/0", "data": {"type": "text", "text": "a"}}),
                ]);
                full
            } else {
                full
            };
            gaps.extend(refusal_gap(
                decode_python_ui_tree_value(&full),
                &format!("full tree {kind}"),
                field,
            ));
            gaps.extend(refusal_gap(
                apply_tree_delta(&base, &[node], None, None),
                &format!("tree_delta {kind}"),
                field,
            ));
        }
        assert!(gaps.is_empty(), "legacy row state not refused: {gaps:#?}");
    }

    #[test]
    fn table_key_is_its_raw_identity() {
        let tree = decode_ui_tree(
            &json!({"root": 0, "nodes": [
                {"id": 0, "key": "0/@table", "data": {"type": "table", "columns": ["name"], "rows": [1]}},
                {"id": 1, "key": "0/@table/0", "data": {"type": "table_row", "cells": ["a"], "selected": true, "on_select": "pick:0"}}
            ]})
            .to_string(),
        )
        .expect("table decodes");
        assert_eq!(tree.nodes[0].key, "0/@table");
    }

    fn continuous_wake(
        now: std::time::Instant,
        ahead: std::time::Duration,
        interval: std::time::Duration,
    ) -> Option<ScheduledWake> {
        Some(ScheduledWake {
            at: now + ahead,
            continuous_interval: Some(interval),
        })
    }

    const FRAME_60HZ: std::time::Duration = std::time::Duration::from_micros(16_667);

    #[test]
    fn decoder_wakes_when_nothing_is_scheduled() {
        assert!(decoder_wake_needed(None, std::time::Instant::now()));
    }

    #[test]
    fn decoder_always_wakes_for_a_scheduled_mode_plugin() {
        // An input-driven plugin's frame is the response to input; no cadence is
        // scheduled to present it, so latency here would be perceptible.
        let now = std::time::Instant::now();
        for ahead in [
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1),
            std::time::Duration::from_secs(5),
        ] {
            let scheduled = Some(ScheduledWake {
                at: now + ahead,
                continuous_interval: None,
            });
            assert!(
                decoder_wake_needed(scheduled, now),
                "scheduled-mode plugin must wake for a frame {ahead:?} before its next paint"
            );
        }
    }

    #[test]
    fn decoder_rides_a_continuous_paint_already_within_one_frame() {
        let now = std::time::Instant::now();
        for ahead in [
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(4),
            FRAME_60HZ,
        ] {
            assert!(
                !decoder_wake_needed(continuous_wake(now, ahead, FRAME_60HZ), now),
                "a paint {ahead:?} away already presents this frame within its interval"
            );
        }
    }

    #[test]
    fn decoder_wakes_when_the_continuous_paint_is_more_than_a_frame_away() {
        let now = std::time::Instant::now();
        let scheduled = continuous_wake(now, FRAME_60HZ * 2, FRAME_60HZ);
        assert!(decoder_wake_needed(scheduled, now));
    }

    #[test]
    fn decoder_wakes_when_the_published_schedule_has_gone_stale() {
        // `ui()` does not run while the window is hidden, so a published wake
        // long past its deadline is no evidence a paint is coming.
        let now = std::time::Instant::now();
        let stale = Some(ScheduledWake {
            at: now - FRAME_60HZ * 4,
            continuous_interval: Some(FRAME_60HZ),
        });
        assert!(decoder_wake_needed(stale, now));
        // Merely overdue within one interval is normal jitter, not staleness.
        let overdue = Some(ScheduledWake {
            at: now - FRAME_60HZ / 2,
            continuous_interval: Some(FRAME_60HZ),
        });
        assert!(!decoder_wake_needed(overdue, now));
    }

    #[test]
    fn frame_done_rides_the_cadence_but_other_messages_do_not() {
        // Every frame ends with `frame_done`; treating it as out-of-band would
        // make every batch wake and suppress nothing at all.
        let cadence = DecodedOutput::Message {
            value: json!({"type": "frame_done", "frame_id": 7}),
            json_time: std::time::Duration::ZERO,
            bytes: 0,
        };
        assert!(is_frame_cadence_output(&cadence));
        let command = DecodedOutput::Message {
            value: json!({"type": "notify", "message": "hi"}),
            json_time: std::time::Duration::ZERO,
            bytes: 0,
        };
        assert!(!is_frame_cadence_output(&command));
        assert!(!is_frame_cadence_output(&DecodedOutput::ViewRefused(
            "bad".to_string()
        )));
    }

    #[test]
    fn continuous_interval_is_reported_only_in_continuous_mode() {
        let now = std::time::Instant::now();
        let mut scheduler = PythonFrameScheduler::new(now);
        assert_eq!(scheduler.continuous_interval(), None);
        scheduler.set_mode(Some("continuous"), Some(60), now);
        assert_eq!(
            scheduler.continuous_interval(),
            Some(scheduler_repaint_after(Some("continuous"), Some(60)))
        );
        scheduler.set_mode(Some("scheduled"), None, now);
        assert_eq!(scheduler.continuous_interval(), None);
    }

    #[test]
    fn a_full_continuous_pipeline_has_no_render_deadline_to_ride() {
        // With the pipeline full there is no pending admission, so `ui()`
        // publishes no cadence tag and the decoder wakes for the arrival that
        // frees a slot.
        let now = std::time::Instant::now();
        let mut scheduler = PythonFrameScheduler::new(now);
        scheduler.set_mode(Some("continuous"), Some(60), now);
        let mut admitted = 0;
        let mut clock = now;
        while scheduler.poll_render(clock).is_some() {
            admitted += 1;
            clock += FRAME_60HZ;
        }
        assert_eq!(admitted, scheduler.pipeline_capacity());
        assert_eq!(scheduler.next_repaint_deadline(clock), None);
    }

    #[test]
    fn delta_commands_changed_on_non_canvas_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        // Slot 1 is a Text node, not a canvas.
        let changed = [encoded_value(
            r#"{"id":1,"key":"0/0","commands_changed":[[0,{"type":"rect"}]]}"#,
        )];
        assert!(apply_tree_delta(&base, &changed, None, None).is_err());
    }

    #[test]
    fn delta_out_of_range_command_index_is_a_desync_error() {
        let base = decode_python_ui_tree_value(&encoded_value(FULL_TREE_JSON)).expect("base");
        let changed = [encoded_value(
            r#"{"id":2,"key":"0/1","commands_changed":[[9,{"type":"rect"}]]}"#,
        )];
        assert!(apply_tree_delta(&base, &changed, None, None).is_err());
    }

    #[test]
    fn identical_refusal_flood_bounds_queue_and_logs_without_losing_count() {
        const REFUSALS: u32 = 10_000;
        let app = tempdir().expect("plugin dir");
        std::fs::write(app.path().join("main.py"), "").expect("write fixture");
        let _profile = crate::config::set_test_profile_dir(app.path().to_path_buf());
        let logs = crate::testing::test_log::capture();
        let mut pane =
            LivePythonPane::launch_for_test(state_test_config(app.path(), "test.refusal-flood"))
                .expect("launch pane");
        let started = Instant::now();
        // Feed the same runtime stdout the live decoder reads. Without init,
        // the fixture does not produce any views of its own.
        pane.runtime
            .stdout
            .push_bytes(&b"{\"type\":\"component_tree\",\"tree\":NaN}\n".repeat(REFUSALS as usize));
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(15));
        let mut max_queued = 0;
        while pane
            .failures
            .latest
            .as_ref()
            .map_or(0, |failure| failure.count)
            < REFUSALS
        {
            assert!(Instant::now() < deadline, "decoder lost refusal counts");
            max_queued = max_queued.max(
                pane.decoder
                    .queued
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            pane.drain_runtime();
            std::thread::yield_now();
        }
        let flood_time = started.elapsed();
        assert_eq!(pane.failures.latest.as_ref().unwrap().count, REFUSALS);
        drop(pane);
        let lines = logs.lines();
        let refusal_lines: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("malformed JSON in UI bridge output"))
            .collect();
        let logged = refusal_lines.len();
        // A warning stands for one refusal, a summary for the repeats it names.
        let accounted: u32 = refusal_lines
            .iter()
            .map(|line| {
                line.strip_suffix(" identical repeats)")
                    .and_then(|line| line.rsplit_once('('))
                    .map_or(1, |(_, repeats)| repeats.parse().expect("repeat count"))
            })
            .sum();
        assert_eq!(accounted, REFUSALS, "the log lost refusals: {refusal_lines:?}");
        // One warning and one closing summary, plus what each full summary
        // interval of the flood can add: a timed summary, or a lull that closes
        // one burst and opens the next (two lines).
        let intervals =
            flood_time.as_nanos() / crate::host::plugin_failure::REPEAT_SUMMARY_INTERVAL.as_nanos();
        let most_lines = 2 + 2 * intervals as usize;
        assert!(
            logged <= most_lines && max_queued <= 65,
            "queue reached {max_queued}; logged {logged} refusal lines, at most {most_lines} in {flood_time:?}"
        );
        println!(
            "count={REFUSALS}, peak queued or waiting={max_queued}, log lines={logged} of {most_lines} in {flood_time:?}"
        );
    }

    #[test]
    fn decoder_thread_emits_full_then_delta_frames() {
        let stdout = DrainableOutput::default();
        let stdin = AppendableStdin::default();
        let (tx, rx) = std::sync::mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
        let repaint: RepaintHook = Arc::new(Mutex::new(None));
        let reader = stdout.clone();
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread_queued = queued.clone();
        let handle = std::thread::spawn(move || {
            decode_loop(
                reader,
                stdin,
                "test".to_string(),
                tx,
                repaint,
                thread_queued,
                Arc::new(Mutex::new(WakeScheduleState::default())),
            );
        });

        // Serialize to one line each — the decoder splits on '\n', so the
        // pretty-printed FULL_TREE_JSON must be collapsed first.
        let full = serde_json::to_string(&json!({
            "type": "component_tree",
            "frame_id": 1,
            "tree": encoded_value(FULL_TREE_JSON),
        }))
        .expect("serialize full frame");
        stdout.push_bytes(full.as_bytes());
        stdout.push_bytes(b"\n");
        stdout.push_bytes(
            br#"{"type":"tree_delta","frame_id":2,"changed":[{"id":1,"key":"0/0","data":{"type":"text","text":"score=7"}}]}"#,
        );
        stdout.push_bytes(b"\n");

        let first = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first frame");
        let DecodedOutput::Tree { frame_id, tree, .. } = first else {
            panic!("expected full tree frame");
        };
        assert_eq!(frame_id, Some(1));
        assert_eq!(tree.tree.nodes.len(), 3);

        let second = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("second frame");
        let DecodedOutput::Tree { frame_id, tree, .. } = second else {
            panic!("expected delta-reconstructed frame");
        };
        assert_eq!(frame_id, Some(2));
        let UiNodeData::Text(text) = &tree.tree.nodes[1].data else {
            panic!("expected text node");
        };
        assert_eq!(text.text, "score=7");

        // Stint 0688: the decoder counts every output it sends, so an off-screen
        // pane can be asked "do you have work?" without consuming anything. Both
        // frames are counted here — this test reads the raw channel, and only
        // `PythonOutputDecoder::try_recv` decrements.
        assert_eq!(queued.load(std::sync::atomic::Ordering::Acquire), 2);

        stdout.close();
        handle.join().expect("decoder thread");
    }

    #[test]
    fn decoder_thread_requests_full_resync_on_unapplyable_delta() {
        let stdout = DrainableOutput::default();
        let stdin = AppendableStdin::default();
        let stdin_probe = stdin.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
        let repaint: RepaintHook = Arc::new(Mutex::new(None));
        let reader = stdout.clone();
        let handle = std::thread::spawn(move || {
            decode_loop(
                reader,
                stdin,
                "test".to_string(),
                tx,
                repaint,
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                Arc::new(Mutex::new(WakeScheduleState::default())),
            );
        });

        // A delta with no prior full tree cannot be applied: fail-loud resync.
        stdout.push_bytes(b"{\"type\":\"tree_delta\",\"frame_id\":1,\"changed\":[]}\n");

        // The decoder must have asked the guest for a full tree, and emitted no
        // frame for the dropped delta.
        let request = drain_appendable_stdin(&stdin_probe, std::time::Duration::from_secs(2));
        assert!(
            request.contains("request_full_tree"),
            "expected resync request, got {request:?}"
        );
        assert!(matches!(
            rx.recv_timeout(crate::testing::load_aware_timeout(std::time::Duration::from_secs(2))),
            Ok(DecodedOutput::ViewRefused(_))
        ), "an unapplyable delta should report its refusal without emitting a frame");

        stdout.close();
        handle.join().expect("decoder thread");
    }

    #[test]
    fn view_root_decoder_recovers_after_rejected_full_update() {
        let stdout = DrainableOutput::default();
        let input = AppendableStdin::default();
        let (tx, rx) = std::sync::mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
        let reader = stdout.clone();
        let stdin = input.clone();
        let thread = std::thread::spawn(move || {
            decode_loop(
                reader,
                stdin,
                "test".to_string(),
                tx,
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                Arc::new(Mutex::new(WakeScheduleState::default())),
            );
        });
        let full = |frame_id| {
            let view = json!({
                "type": "component_tree", "frame_id": frame_id, "tree": encoded_value(FULL_TREE_JSON),
            });
            stdout.push_bytes(format!("{view}\n").as_bytes());
        };
        let timeout = crate::testing::load_aware_timeout(std::time::Duration::from_secs(2));
        full(1);
        assert!(matches!(rx.recv_timeout(timeout), Ok(DecodedOutput::Tree { frame_id: Some(1), .. })));
        stdout.push_bytes(b"{\"type\":\"component_tree\",\"frame_id\":2}\n");
        assert!(matches!(rx.recv_timeout(timeout), Ok(DecodedOutput::ViewRefused(_))));
        stdout.push_bytes(b"{\"type\":\"tree_delta\",\"frame_id\":3,\"changed\":[]}\n");
        assert!(drain_appendable_stdin(&input, timeout).contains("request_full_tree"));
        assert!(rx.try_recv().is_err(), "only the admitted view is sent to paint");
        full(4);
        assert!(matches!(rx.recv_timeout(timeout), Ok(DecodedOutput::Tree { frame_id: Some(4), .. })));
        stdout.close();
        thread.join().unwrap();
    }

    #[test]
    fn decoder_thread_surfaces_invalid_full_tree_without_requesting_resync() {
        let stdout = DrainableOutput::default();
        let stdin = AppendableStdin::default();
        let stdin_probe = stdin.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
        let repaint: RepaintHook = Arc::new(Mutex::new(None));
        let reader = stdout.clone();
        let handle = std::thread::spawn(move || {
            decode_loop(
                reader,
                stdin,
                "test".to_string(),
                tx,
                repaint,
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                Arc::new(Mutex::new(WakeScheduleState::default())),
            );
        });

        // A full tree with no tree payload cannot be repaired by asking the
        // guest for another full tree: surface the guest error to the pane.
        stdout.push_bytes(b"{\"type\":\"component_tree\",\"frame_id\":1}\n");

        let output = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("full-tree refusal");
        assert!(matches!(
            output,
            DecodedOutput::ViewRefused(reason) if reason == "component_tree message missing 'tree'"
        ));
        let request = drain_appendable_stdin(&stdin_probe, std::time::Duration::from_millis(100));
        assert!(
            request.is_empty(),
            "invalid full trees must not request a resync, got {request:?}"
        );

        stdout.close();
        handle.join().expect("decoder thread");
    }

    // Poll the guest stdin the decoder writes into until a full line arrives.
    fn drain_appendable_stdin(stdin: &AppendableStdin, timeout: std::time::Duration) -> String {
        let waker = Waker::from(Arc::new(NoopWake));
        let mut context = Context::from_waker(&waker);
        let mut collected = Vec::new();
        let deadline = std::time::Instant::now() + timeout;
        let mut input = stdin.clone();
        while std::time::Instant::now() < deadline {
            let mut bytes = [0_u8; 256];
            let mut read = ReadBuf::new(&mut bytes);
            if Pin::new(&mut input)
                .poll_read(&mut context, &mut read)
                .is_ready()
            {
                let filled = read.filled();
                if !filled.is_empty() {
                    collected.extend_from_slice(filled);
                    if collected.contains(&b'\n') {
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        String::from_utf8_lossy(&collected).into_owned()
    }

    #[test]
    fn python_semantics_expose_decoded_tree_to_pane_state() {
        let tree = decode_python_ui_tree_value(&serde_json::from_str(
            r##"{
                "root":0,
                "nodes":[
                    {"id":0,"key":"0","data":{"type":"column","children":[1,2],"gap":0.0}},
                    {"id":1,"key":"0/title","data":{"type":"text","text":"Balls"}},
                    {"id":2,"key":"0/canvas","data":{"type":"canvas","width":640.0,"height":360.0,"grow":true,"commands":[
                        {"type":"circle","x":41.0,"y":42.0,"radius":8.0,"fill":"#abcdef"}
                    ]}}
                ]
            }"##,
        )
        .expect("valid JSON"))
        .expect("tree");

        let state = python_semantic_state(Some(&tree), 0, &ListSelections::default());
        assert_eq!(state.runtime_kind, "python-wasm");
        assert_eq!(state.roots, ["0"]);
        assert_eq!(state.nodes.len(), 3);
        assert_eq!(state.nodes[1].label.as_deref(), Some("Balls"));
        assert_eq!(state.nodes[2].value.as_deref(), Some("640x360 fit=fill"));
        assert_eq!(
            state.nodes[2].canvas_commands,
            [json!({
                "type": "circle",
                "x": 41.0,
                "y": 42.0,
                "radius": 8.0,
                "fill": "#abcdef",
            })]
        );
    }

    #[test]
    fn decoder_accepts_the_complete_sdk_text_alignment_vocabulary() {
        let cases = [
            ("left_top", Alignment::Start),
            ("left_center", Alignment::Start),
            ("left_bottom", Alignment::Start),
            ("center_top", Alignment::Center),
            ("center_center", Alignment::Center),
            ("center_bottom", Alignment::Center),
            ("right_top", Alignment::End),
            ("right_center", Alignment::End),
            ("right_bottom", Alignment::End),
        ];

        for (sdk_value, expected) in cases {
            assert_eq!(decode_alignment(sdk_value).unwrap(), expected);
        }
    }

    #[test]
    fn native_python_bridge_runs_calc_lifecycle() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let sdk_dir = root.join("sdk/python");
        let plugin_dir = root.join("plugins/calc");
        let snapshot = StateSnapshot {
            entries: Vec::new(),
        };
        let update_event = InputEvent::Key(KeyEvent {
            key: "7".to_string(),
            modifiers: Modifiers {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false,
            },
            pressed: true,
        });

        let output = run_native_python_lifecycle_probe(
            &sdk_dir,
            &plugin_dir,
            "calc",
            &init_bridge_arg(&snapshot, (320.0, 240.0), &[]),
            &update_bridge_arg(&snapshot, &update_event).expect("update arg"),
            &view_bridge_arg(&snapshot),
        )
        .expect("native bridge probe");

        let init = decode_effects(&output.init_json).expect("init effects");
        let update = decode_effects(&output.update_json).expect("update effects");
        let view = decode_ui_tree(&output.view_json).expect("view tree");

        assert!(matches!(
            &init[0],
            PythonBridgeEffect::Host(Effect::SetTitle(title)) if title == "Calculator"
        ));
        assert!(matches!(
            &update[0],
            PythonBridgeEffect::SetState(entries) if entries.iter().any(|(key, value)| key == "display" && value == b"\"7\"")
        ));
        assert!(view.nodes.iter().any(
            |node| matches!(&node.data, UiNodeData::SurfaceHeader(bar) if bar.title == "Calculator")
        ));

        // Calc declares its connector tools on init; the bridge must carry the
        // whole set across with schemas re-serialized into the WIT string fields.
        let declared = init
            .iter()
            .find_map(|effect| match effect {
                PythonBridgeEffect::Host(Effect::DeclareTools(req)) => Some(req),
                _ => None,
            })
            .expect("calc init must declare tools");
        let names: Vec<&str> = declared.tools.iter().map(|t| t.name.as_str()).collect();
        for expected in [
            "calc.add",
            "calc.subtract",
            "calc.multiply",
            "calc.divide",
            "calc.evaluate",
        ] {
            assert!(
                names.contains(&expected),
                "missing declared tool {expected} in {names:?}"
            );
        }
        for tool in &declared.tools {
            assert!(tool.read_only, "{} must be read-only", tool.name);
            assert!(
                serde_json::from_str::<Value>(&tool.input_schema_json)
                    .expect("input schema json")
                    .is_object(),
                "{} input schema must cross the bridge as a JSON object string",
                tool.name
            );
            assert!(serde_json::from_str::<Value>(&tool.output_schema_json)
                .expect("output schema json")
                .is_object());
        }
    }

    #[test]
    fn native_python_bridge_decodes_tool_result_effect() {
        let effects = decode_effects(
            r#"[{"type":"ToolResult","call_id":"call-1","output_json":"{\"result\":12}","error":null}]"#,
        )
        .expect("tool result effect");
        let PythonBridgeEffect::Host(Effect::ToolResult(result)) = &effects[0] else {
            panic!("expected ToolResult, got {:?}", effects[0]);
        };
        assert_eq!(result.call_id, "call-1");
        assert_eq!(result.output_json.as_deref(), Some(r#"{"result":12}"#));
        assert!(result.error.is_none());
    }

    #[test]
    fn native_python_bridge_rejects_non_object_tool_schema() {
        let err = decode_effects(
            r#"[{"type":"ExposeTools","tools":[{"name":"t","description":"d","input_schema":"nope","output_schema":{},"timeout_ms":null,"read_only":true}]}]"#,
        )
        .expect_err("a string schema must not silently decode");
        assert!(
            format!("{err}").contains("input_schema"),
            "error must name the offending field: {err}"
        );
    }

    #[test]
    fn native_python_bridge_runs_stats_lifecycle() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let sdk_dir = root.join("sdk/python");
        let plugin_dir = root.join("plugins/stats");
        let snapshot = StateSnapshot {
            entries: Vec::new(),
        };
        let update_event = InputEvent::TimerFired(1);

        let output = run_native_python_lifecycle_probe(
            &sdk_dir,
            &plugin_dir,
            "stats",
            &init_bridge_arg(&snapshot, (480.0, 320.0), &[]),
            &update_bridge_arg(&snapshot, &update_event).expect("update arg"),
            &view_bridge_arg(&snapshot),
        )
        .expect("native bridge probe");

        let init = decode_effects(&output.init_json).expect("init effects");
        let update = decode_effects(&output.update_json).expect("update effects");
        let view = decode_ui_tree(&output.view_json).expect("view tree");

        assert!(init
            .iter()
            .any(|effect| matches!(effect, PythonBridgeEffect::Host(Effect::SetTitle(title)) if title == "Stats")));
        assert!(update
            .iter()
            .any(|effect| matches!(effect, PythonBridgeEffect::Host(Effect::SetStatus(_)))));
        assert!(view
            .nodes
            .iter()
            .any(|node| matches!(&node.data, UiNodeData::Text(text) if text.text.contains("No focus events"))));
    }

    fn native_python_plugin_view(app_name: &str, module_name: &str) -> UiTree {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let snapshot = StateSnapshot {
            entries: Vec::new(),
        };
        let output = run_native_python_lifecycle_probe(
            &root.join("sdk/python"),
            &root.join("plugins").join(app_name),
            module_name,
            &init_bridge_arg(&snapshot, (480.0, 320.0), &[]),
            &update_bridge_arg(&snapshot, &InputEvent::TimerFired(1)).expect("update arg"),
            &view_bridge_arg(&snapshot),
        )
        .expect("native bridge probe");

        decode_ui_tree(&output.view_json).expect("view tree")
    }

    #[test]
    fn native_python_bridge_decodes_kraken_view() {
        // Stint 0389: `SurfaceHeader` decodes to its own live `UiNodeData::SurfaceHeader`
        // node now, not a downgraded `Text` node containing the title.
        let view = native_python_plugin_view("kraken", "main");

        assert!(view.nodes.iter().any(
            |node| matches!(&node.data, UiNodeData::SurfaceHeader(bar) if bar.title.contains("Kraken"))
        ));
    }

    #[test]
    fn native_python_bridge_decodes_logs_scroll_view() {
        let view = native_python_plugin_view("logs", "logs");

        assert!(view
            .nodes
            .iter()
            .any(|node| matches!(node.data, UiNodeData::Scroll(_))));
    }

    #[test]
    fn decode_badge_color_accepts_canonical_roles() {
        assert!(matches!(
            decode_badge_color("accent"),
            Ok(BadgeColor::Accent)
        ));
        assert!(matches!(
            decode_badge_color("success"),
            Ok(BadgeColor::Success)
        ));
        assert!(matches!(
            decode_badge_color("warning"),
            Ok(BadgeColor::Warning)
        ));
        assert!(matches!(
            decode_badge_color("danger"),
            Ok(BadgeColor::Danger)
        ));
        assert!(matches!(
            decode_badge_color("neutral"),
            Ok(BadgeColor::Neutral)
        ));
    }

    #[test]
    fn decode_badge_color_accepts_theme_status_aliases() {
        // sdk/python/plexi_sdk/_theme.py defines red==danger, green==success,
        // yellow==warning as theme role aliases; the host decoder must accept
        // them alongside the canonical badge color names.
        assert!(matches!(decode_badge_color("red"), Ok(BadgeColor::Danger)));
        assert!(matches!(
            decode_badge_color("green"),
            Ok(BadgeColor::Success)
        ));
        assert!(matches!(
            decode_badge_color("yellow"),
            Ok(BadgeColor::Warning)
        ));
    }

    #[test]
    fn decode_badge_color_rejects_unknown_value() {
        // There is intentionally no "blue" role; "accent" is the accent/
        // blue-ish role. Unknown values must fail loudly, naming the value.
        let err = decode_badge_color("blue").expect_err("blue is not a badge color");
        match err {
            WasmPythonError::BridgeJson(msg) => {
                assert!(
                    msg.contains("blue"),
                    "error should name the bad value: {msg}"
                );
            }
            other => panic!("expected BridgeJson error, got {other:?}"),
        }
    }

    // ─── Binary-safe file I/O (stint 0509) ───────────────────────────────────

    #[test]
    fn file_write_content_b64_round_trips_binary_exact() {
        // Every byte value, including invalid UTF-8 sequences and NULs.
        let payload: Vec<u8> = (0..=255u8).cycle().take(1024).collect();
        let message = json!({
            "type": "file_write",
            "path": "out.bin",
            "content_b64": BASE64.encode(&payload),
        });
        let decoded = decode_file_write_content(&message).expect("b64 payload decodes");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn file_write_text_content_still_writes_utf8_bytes() {
        let message = json!({"type": "file_write", "path": "out.txt", "content": "héllo"});
        let decoded = decode_file_write_content(&message).expect("text payload decodes");
        assert_eq!(decoded, "héllo".as_bytes());
    }

    #[test]
    fn file_write_rejects_missing_both_and_ambiguous_content() {
        let neither = json!({"type": "file_write", "path": "out.bin"});
        let err = decode_file_write_content(&neither).expect_err("no payload must fail");
        assert!(
            err.contains("content"),
            "error names the missing field: {err}"
        );

        let both = json!({
            "type": "file_write",
            "path": "out.bin",
            "content": "a",
            "content_b64": "YQ==",
        });
        let err = decode_file_write_content(&both).expect_err("ambiguous payload must fail");
        assert!(err.contains("exactly one"), "error explains the fix: {err}");
    }

    #[test]
    fn file_write_rejects_invalid_base64_loudly() {
        let message = json!({"type": "file_write", "path": "out.bin", "content_b64": "!!not-b64"});
        let err = decode_file_write_content(&message).expect_err("bad base64 must fail");
        assert!(err.contains("base64"), "error names the encoding: {err}");
    }

    #[test]
    fn file_write_rejects_oversize_payload_with_named_limit() {
        // An empty-ish base64 string can't be oversize, so build one just over
        // the cap. b64 of N bytes is 4*ceil(N/3) chars; keep it cheap with a
        // repeated 'A' payload (decodes to zero bytes).
        let over = crate::host::MAX_FILE_IO_BYTES + 3;
        let b64_len = over.div_ceil(3) * 4;
        let message = json!({
            "type": "file_write",
            "path": "out.bin",
            "content_b64": "A".repeat(b64_len),
        });
        let err = decode_file_write_content(&message).expect_err("oversize must fail");
        assert!(
            err.contains(&crate::host::MAX_FILE_IO_BYTES.to_string()),
            "error names the limit: {err}"
        );
    }

    #[test]
    fn jailed_path_rejects_absolute_parent_and_symlink_escape() {
        let root = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("secret.txt"), b"x").expect("seed outside file");

        let abs = outside.path().join("secret.txt");
        let err = resolve_jailed_path(root.path(), abs.to_str().expect("utf8"), false)
            .expect_err("absolute path must be jailed");
        assert!(err.contains("escapes workspace"), "{err}");

        let err = resolve_jailed_path(root.path(), "../secret.txt", false)
            .expect_err("parent traversal must be jailed");
        assert!(err.contains("escapes workspace"), "{err}");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("link"))
                .expect("create escape symlink");
            let err = resolve_jailed_path(root.path(), "link/secret.txt", false)
                .expect_err("symlink escape must be jailed");
            assert!(err.contains("escapes workspace"), "{err}");
        }
    }

    #[test]
    fn jailed_path_allows_new_file_in_existing_subdir_for_write() {
        let root = tempdir().expect("tempdir");
        std::fs::create_dir(root.path().join("media")).expect("create subdir");
        let resolved = resolve_jailed_path(root.path(), "media/out.wav", true)
            .expect("new file under existing subdir resolves");
        assert!(resolved.ends_with("media/out.wav"));
        assert!(resolved.starts_with(root.path().canonicalize().expect("canonical root")));
    }

    #[test]
    fn decode_text_node_preserves_color_truncate_align_and_hint_tone() {
        let hex_node = decode_node_data(&json!({
            "type": "text",
            "text": "Alert",
            "size": 16.0,
            "bold": true,
            "color": "#f38ba8",
            "truncate": true,
            "align": "end",
        }))
        .expect("hex Text decodes");
        match hex_node.data {
            UiNodeData::Text(t) => {
                assert_eq!(t.text, "Alert");
                assert_eq!(t.size, Some(16.0));
                assert!(t.bold);
                let c = t.color.expect("hex color");
                assert_eq!((c.r, c.g, c.b, c.a), (0xf3, 0x8b, 0xa8, 0xff));
                assert!(t.truncate);
                assert!(matches!(t.align, Alignment::End));
            }
            other => panic!("expected Text, got {other:?}"),
        }

        let role_node = decode_node_data(&json!({
            "type": "text",
            "text": "Accent role",
            "color": "accent",
            "align": "center",
        }))
        .expect("role Text decodes");
        match role_node.data {
            UiNodeData::Text(t) => {
                assert!(
                    t.color.is_none(),
                    "semantic role must not bake in a literal color"
                );
                assert!(matches!(t.align, Alignment::Center));
            }
            other => panic!("expected Text, got {other:?}"),
        }

        let hint_node = decode_node_data(&json!({
            "type": "text",
            "text": "Subtle caption",
            "tone": "hint",
        }))
        .expect("hint tone Text decodes");
        match hint_node.data {
            UiNodeData::Text(t) => {
                assert!(t.color.is_none(), "hint tone must retain semantic intent");
            }
            other => panic!("expected Text, got {other:?}"),
        }

        let err = decode_node_data(&json!({
            "type": "text",
            "text": "Bad color",
            "color": "chartreuse",
        }))
        .expect_err("unknown color role must fail");
        assert!(err.to_string().contains("chartreuse"));
    }

    #[test]
    fn decode_card_and_data_table_preserve_surface_and_table_metadata() {
        let tree = decode_ui_tree(
            &json!({
                "root": 0,
                "nodes": [
                    {
                        "id": 0,
                        "key": "root-card",
                        "data": {
                            "type": "card",
                            "padding": 12.0,
                            "child": 1
                        }
                    },
                    {
                        "id": 1,
                        "key": "tbl",
                        "data": {
                            "type": "table",
                            "columns": ["Host", "State"],
                            "rows": [2, 3]
                        }
                    },
                    {
                        "id": 2,
                        "key": "tbl/0",
                        "data": {
                            "type": "table_row",
                            "cells": ["alpha", "up"],
                            "selected": false,
                            "on_select": "pick_host:0"
                        }
                    },
                    {
                        "id": 3,
                        "key": "tbl/1",
                        "data": {
                            "type": "table_row",
                            "cells": ["beta", "idle"],
                            "selected": true,
                            "on_select": "pick_host:1"
                        }
                    }
                ]
            })
            .to_string(),
        )
        .expect("card + data table tree decodes");

        assert!(
            tree.nodes[0]
                .key
                .starts_with(crate::host::wasm_render::CARD_NODE_KEY_PREFIX),
            "Card node must carry CARD_NODE_KEY_PREFIX"
        );
        let UiNodeData::Table(table) = &tree.nodes[1].data else {
            panic!("Table node decodes to a table: {:?}", tree.nodes[1].data);
        };
        assert_eq!(table.columns, vec!["Host", "State"]);
        assert_eq!(table.rows, vec![2, 3]);
        let UiNodeData::TableRow(beta) = &tree.nodes[3].data else {
            panic!("row decodes to a table row");
        };
        assert_eq!(beta.cells, vec!["beta", "idle"]);
        assert!(beta.selected);
        assert_eq!(beta.on_select.as_deref(), Some("pick_host:1"));
    }
}

#[cfg(test)]
mod text_role_tests {
    use super::*;

    #[test]
    fn semantic_text_roles_survive_full_and_delta_frames() {
        let base = serde_json::json!({"root":0,"nodes":[
            {"id":0,"key":"stable-label","data":{"type":"text","text":"Description","tone":"hint"}}
        ]});
        let decoded = decode_python_ui_tree_value(&base).unwrap();
        assert_eq!(
            super::super::wasm_render::TextRole::from_key(&decoded.tree.nodes[0].key),
            Some(super::super::wasm_render::TextRole::Muted)
        );
        for color in [
            "accent",
            "fg",
            "success",
            "warning",
            "danger",
            "text_section",
            "#eeeeee",
        ] {
            let changed = serde_json::json!({"id":0,"key":"stable-label",
                "data":{"type":"text","text":"Description","color":color}});
            let patched =
                apply_tree_delta(&decoded, std::slice::from_ref(&changed), None, None).unwrap();
            let full =
                decode_python_ui_tree_value(&serde_json::json!({"root":0,"nodes":[changed]}))
                    .unwrap();
            assert_eq!(format!("{:?}", patched.tree), format!("{:?}", full.tree));
            let node = &patched.tree.nodes[0];
            let UiNodeData::Text(text) = &node.data else {
                panic!("text node");
            };
            if color.starts_with('#') {
                assert_eq!(node.key, "stable-label");
                assert!(text.color.is_some());
            } else {
                assert!(node.key.ends_with(":stable-label"));
                assert!(text.color.is_none());
                assert!(super::super::wasm_render::TextRole::from_key(&node.key).is_some());
            }
        }
    }
}
