//! Declarative scene runner — TOML scenes ARE the UI tests.
//!
//! A scene file describes setup steps, actions, structured assertions, and
//! optional screenshots. `HeadlessBackend` executes through `PlexiUiHarness`;
//! `LiveBackend` executes the same schema against one explicit installed host
//! channel through sanctioned CLI/IPC commands.
//!
//! # Entry points
//!
//! - `scene_suite_<file>` tests — build.rs emits one per `tests/scenes/*.toml`, each runs its scene with
//!   `suite = true` (the default). A new scene file is automatically a
//!   regression test; no Rust required.
//! - `scene_single` test (`#[ignore]`) — runs one scene named by the
//!   `PLEXI_SCENE` env var. Wrapped by `just scene <file>`.
//!
//! # Output
//!
//! Every run writes a schema-v3 `SceneReport` JSON to the out dir: backend,
//! channel, pass/fail per step, resolved pane ids, host state, teardown result,
//! and the last-opened plugin's available state/semantic snapshot. Screenshots are
//! an optional headless artifact (`shot` steps; suppressed by
//! `PLEXI_SCENE_NO_SHOTS=1`).
//!
//! # DSL
//!
//! Assertions are structured keys (typed matchers), never expression strings.
//! New verbs require a scene that needs them.
//!
//! A literal `{tmp}` anywhere in a scene file expands to a fresh per-run temp
//! dir (removed when the run ends). Scenes that touch the filesystem must use
//! it — a fixed path leaks state into the next run of the same scene.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::host::pane::{Pane, ViewRuntime};
use plexi_host_model::model::PaneId;
use crate::ui_tests::PlexiUiHarness;

pub const SCENE_REPORT_SCHEMA_VERSION: u32 = 4;
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Scales a scene-declared timeout by `PLEXI_SCENE_TIMEOUT_SCALE`.
///
/// A scene's `timeout_s` exists to catch a hang, not to assert a performance
/// budget: the same wait that finishes in 10s on a developer's machine can
/// exceed 15s on a shared CI runner, and the resulting failure says "too slow
/// to observe" while reading as "the thing never happened". The scale factor
/// keeps one deadline in the scene file and lets a slower executor widen it
/// without editing every scene.
///
/// Unset means 1.0. A non-numeric or non-positive value is a configuration
/// error and panics rather than silently reverting to the default.
fn scene_timeout(secs: f32) -> Duration {
    let raw = std::env::var(SCENE_TIMEOUT_SCALE_VAR).ok();
    Duration::from_secs_f32(secs * scene_timeout_scale(raw.as_deref()))
}

const SCENE_TIMEOUT_SCALE_VAR: &str = "PLEXI_SCENE_TIMEOUT_SCALE";

/// Parses the scale factor. `None` means unset, which is 1.0.
///
/// A malformed or non-positive value panics: a scene deadline silently
/// reverting to its default is the failure this knob exists to prevent.
fn scene_timeout_scale(raw: Option<&str>) -> f32 {
    let Some(raw) = raw else {
        return 1.0;
    };
    let parsed: f32 = raw
        .parse()
        .unwrap_or_else(|e| panic!("{SCENE_TIMEOUT_SCALE_VAR}={raw:?} is not a number: {e}"));
    assert!(
        parsed.is_finite() && parsed > 0.0,
        "{SCENE_TIMEOUT_SCALE_VAR}={raw:?} must be a finite number greater than zero"
    );
    parsed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostStatusClass {
    Running,
    Stopped,
    Unknown,
}

fn classify_host_status(status: &serde_json::Value) -> HostStatusClass {
    let ready = status.get("ready").and_then(serde_json::Value::as_bool);
    let pid = status.get("pid");
    if ready == Some(true) || pid.is_some_and(|value| !value.is_null()) {
        HostStatusClass::Running
    } else if ready == Some(false) && pid.is_some_and(serde_json::Value::is_null) {
        HostStatusClass::Stopped
    } else {
        HostStatusClass::Unknown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveStartAction {
    /// Reuse the already-running host; teardown must leave it untouched.
    Attach,
    /// Boot a runner-owned ephemeral host and stop it on teardown.
    StartOwned,
}

/// Pure decision behind [`LiveBackend::start_or_attach`]. Attach mode
/// (`PLEXI_SCENE_ATTACH=1`) is a hard requirement, not a preference: the
/// driver (e.g. editor-gate.sh) booted a specific host and the run is only
/// meaningful against that host, so a stopped channel in attach mode is an
/// error — silently starting an owned replacement would let a mid-gate host
/// crash masquerade as a green run. Errors are `(code, detail)` for
/// [`SceneError`].
fn live_start_action(
    class: HostStatusClass,
    attach: bool,
) -> Result<LiveStartAction, (&'static str, &'static str)> {
    match (class, attach) {
        (HostStatusClass::Running, true) => Ok(LiveStartAction::Attach),
        (HostStatusClass::Running, false) => Err((
            "live_host_already_running",
            "channel already has a host; set PLEXI_SCENE_ATTACH=1 to attach",
        )),
        (HostStatusClass::Stopped, true) => Err((
            "live_attach_host_missing",
            "PLEXI_SCENE_ATTACH=1 but the channel has no running host; \
             the attached host crashed or was stopped",
        )),
        (HostStatusClass::Stopped, false) => Ok(LiveStartAction::StartOwned),
        (HostStatusClass::Unknown, _) => Err((
            "live_status_invalid",
            "could not classify host status for the channel",
        )),
    }
}

fn host_seed_ready(status: &serde_json::Value, minimum_panes: u64) -> bool {
    status.get("ready").and_then(serde_json::Value::as_bool) == Some(true)
        && status
            .get("pane_count")
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|count| count >= minimum_panes)
}

fn poll_until<T>(
    timeout: Duration,
    interval: Duration,
    mut observe: impl FnMut() -> Option<T>,
) -> Result<T, SceneError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = observe() {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(SceneError::new(
                "eventual_timeout",
                "eventual assertion did not pass before timeout",
            ));
        }
        std::thread::sleep(interval);
    }
}

/// Polls an installed host response with a correctness budget. Live scenes
/// exercise a real host and CLI transport, so their timeout is a liveness
/// bound rather than an idle-machine performance claim.
fn poll_live_until<T>(
    base_timeout: Duration,
    interval: Duration,
    mut observe: impl FnMut(Duration) -> Result<Option<T>, SceneError>,
) -> Result<T, SceneError> {
    let started = Instant::now();
    let deadline = started + crate::testing::load_aware_timeout(base_timeout);
    loop {
        if let Some(value) = observe(started.elapsed())? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(SceneError::new(
                "eventual_timeout",
                "eventual assertion did not pass before timeout",
            ));
        }
        std::thread::sleep(interval);
    }
}

fn live_context_count(contexts: Option<&serde_json::Value>, panes: &[serde_json::Value]) -> usize {
    contexts
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or_else(|| {
            panes
                .iter()
                .filter_map(|pane| pane.get("context_id").and_then(serde_json::Value::as_u64))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        })
}

fn live_context_pane_count(panes: &serde_json::Value, target: PaneId) -> Result<usize, SceneError> {
    let entries = panes
        .as_array()
        .ok_or_else(|| SceneError::new("live_json_invalid", "pane list did not return an array"))?;
    if entries.iter().any(|pane| {
        pane.get("id").and_then(serde_json::Value::as_u64).is_none()
            || pane
                .get("context_id")
                .and_then(serde_json::Value::as_u64)
                .is_none()
    }) {
        return Err(SceneError::new(
            "live_json_invalid",
            "pane list contains a pane without an id or owning context",
        ));
    }
    let context_id = entries
        .iter()
        .find(|pane| pane.get("id").and_then(serde_json::Value::as_u64) == Some(target))
        .and_then(|pane| pane.get("context_id").and_then(serde_json::Value::as_u64))
        .ok_or_else(|| SceneError::new("missing_target", "target pane has no live context"))?;
    Ok(entries
        .iter()
        .filter(|pane| {
            pane.get("context_id").and_then(serde_json::Value::as_u64) == Some(context_id)
        })
        .count())
}

fn live_seed_to_clear(
    owned_host: bool,
    attached_host: bool,
    handles_empty: bool,
    panes: &serde_json::Value,
) -> Result<PaneId, SceneError> {
    if !owned_host || attached_host || !handles_empty {
        return Err(SceneError::new(
            "unsafe_seed_clear",
            "clear_seed requires a fresh runner-owned host before opening scene panes",
        ));
    }
    let Some(entries) = panes.as_array() else {
        return Err(SceneError::new(
            "live_json_invalid",
            "pane list did not return an array",
        ));
    };
    if entries.len() != 1
        || entries[0].get("type").and_then(serde_json::Value::as_str) != Some("terminal")
    {
        return Err(SceneError::new(
            "unsafe_seed_clear",
            "clear_seed requires exactly one initial terminal pane",
        ));
    }
    entries[0]
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| SceneError::new("live_json_invalid", "initial terminal has no pane id"))
}

fn live_focused_pane_id(panes: &serde_json::Value) -> Result<PaneId, SceneError> {
    let entries = panes
        .as_array()
        .ok_or_else(|| SceneError::new("live_json_invalid", "pane list did not return an array"))?;
    let mut focused = entries
        .iter()
        .filter(|pane| pane.get("focused").and_then(serde_json::Value::as_bool) == Some(true));
    let pane = focused.next().ok_or_else(|| {
        SceneError::new(
            "missing_target",
            "push_to_subcontext requires a focused pane",
        )
    })?;
    if focused.next().is_some() {
        return Err(SceneError::new(
            "live_focus_ambiguous",
            "pane list reported more than one focused pane",
        ));
    }
    pane.get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| SceneError::new("live_json_invalid", "focused pane has no pane id"))
}

fn live_builtin_cwd(open: &OpenSpec) -> Option<PathBuf> {
    match open {
        OpenSpec::Builtin { cwd, .. } => cwd.as_deref().map(resolve),
        OpenSpec::Process { .. } | OpenSpec::Wasm { .. } | OpenSpec::Bundled { .. } => None,
    }
}

fn resolve_live_pane_target(
    handles: &PaneHandles,
    target: &str,
    operation: &str,
) -> Result<PaneId, SceneError> {
    match handles.resolve_input(target)? {
        InputTarget::Pane(pane_id) => Ok(pane_id),
        InputTarget::Host => Err(SceneError::new(
            "unsupported_live_target",
            format!("live {operation} does not support target = 'host'"),
        )),
    }
}

// ─── Scene file format ───────────────────────────────────────────────────────

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    /// Headless startup policy; live scenes use the installed profile.
    #[serde(default)]
    pub core_only: bool,
    /// Harness surface size in points. Defaults to 1280x800. Mutually
    /// exclusive with `sizes`.
    #[serde(default)]
    pub size: Option<[f32; 2]>,
    /// Run the whole step list once per surface size, so one scene file
    /// covers a responsive-layout matrix instead of a file per breakpoint.
    /// Every `shot` name gains a `-WxH` suffix so the passes do not overwrite
    /// each other. Mutually exclusive with `size`.
    #[serde(default)]
    pub sizes: Option<Vec<[f32; 2]>>,
    /// Headless matrix dimensions. Sizes remain physical; zoom and native
    /// backing density are independent, as in the production viewport.
    #[serde(default)]
    pub scales: Vec<f32>,
    #[serde(default)]
    pub themes: Vec<String>,
    #[serde(default)]
    pub reduced_motion: Vec<bool>,
    /// When false, `scene_suite` skips this scene (run it via `just scene`).
    /// Use for scenes that spawn real plugin processes or need wall-clock time.
    #[serde(default = "default_true")]
    pub suite: bool,
    /// When true, `scene_suite` runs this scene only on macOS. Use for chords
    /// that rely on Cmd and Ctrl being distinct modifiers: egui folds Cmd into
    /// Ctrl elsewhere, so e.g. Ctrl+L collides with the Cmd+L host binding.
    #[serde(default)]
    pub macos_only: bool,
    /// Scripted file-picker outcomes (stint 0508), consumed in order by
    /// `OpenFilePicker` requests from plugins this scene opens. Each entry is
    /// `{ paths = ["..."] }` or `{ cancel = true }`; a literal `{out}` prefix
    /// in a path resolves to the scene's out dir. Headless-only: a live host
    /// scripts its picker through `PLEXI_PICKER_SCRIPT` at host launch.
    #[serde(default)]
    pub picker_script: Option<Vec<PickerScriptEntry>>,
    /// Experiments (`ReleaseFeature` keys) switched on for this scene. Every
    /// experiment is off by default, so a scene that drives one lists it here.
    /// Headless-only: a live host reads its own sealed policy.
    #[serde(default)]
    pub experiments: Vec<String>,
    pub steps: Vec<Step>,
}

/// One scripted picker outcome in a scene file.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct PickerScriptEntry {
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub cancel: Option<bool>,
}

const DEFAULT_SCENE_SIZE: [f32; 2] = [1280.0, 800.0];

impl Scene {
    /// The surface sizes this scene runs at, in order. `sizes` is the matrix
    /// form; `size` is the single-size form; neither means the default.
    /// Setting both is a scene-authoring error.
    fn size_matrix(&self) -> Result<Vec<[f32; 2]>, SceneError> {
        match (self.size, self.sizes.as_deref()) {
            (Some(_), Some(_)) => Err(SceneError::new(
                "scene_parse",
                "a scene sets either `size` or `sizes`, never both",
            )),
            (_, Some([])) => Err(SceneError::new(
                "scene_parse",
                "`sizes` must list at least one [width, height]",
            )),
            (_, Some(sizes)) => Ok(sizes.to_vec()),
            (Some(size), None) => Ok(vec![size]),
            (None, None) => Ok(vec![DEFAULT_SCENE_SIZE]),
        }
    }

    /// Reject a builtin `cwd` that resolves to the repository root. A scanning
    /// view rooted there walks every worktree checkout and `target/`, which
    /// costs scene time and memory and makes screenshots depend on the
    /// developer's machine. Paths are compared after resolution, so `.` and
    /// `tests/..` are caught alike.
    fn reject_repository_root_cwd(&self) -> Result<(), SceneError> {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = std::fs::canonicalize(repo_root).map_err(|error| {
            SceneError::new(
                "scene_parse",
                format!("resolve repository root {}: {error}", repo_root.display()),
            )
        })?;
        for step in &self.steps {
            let Step::Open {
                open:
                    OpenSpec::Builtin {
                        cwd: Some(cwd),
                        handle,
                        ..
                    },
            } = step
            else {
                continue;
            };
            let resolved = std::fs::canonicalize(resolve(cwd)).map_err(|error| {
                SceneError::new(
                    "scene_parse",
                    format!(
                        "builtin `{handle}` cwd `{cwd}` does not resolve to a directory: {error}; \
                         point it at an existing directory such as tests/fixtures/<name>"
                    ),
                )
            })?;
            if resolved == repo_root {
                log::info!("scene: rejected builtin `{handle}` cwd `{cwd}` at the repository root");
                return Err(SceneError::new(
                    "scene_parse",
                    format!(
                        "builtin `{handle}` cwd `{cwd}` resolves to the repository root, which \
                         scans every worktree and target/; drop `cwd` to use the harness-owned \
                         directory or point it at a tests/fixtures/ directory"
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

/// One scene step. Untagged: each variant is identified by its unique key.
#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub enum Step {
    /// Start empty: close only a runner-owned live host's sole seed terminal.
    ClearSeed {
        clear_seed: bool,
    },
    /// Open one process, WASM, or builtin plugin and bind its pane id to a handle.
    Open {
        open: OpenSpec,
    },
    /// Insert text through egui's normal text-input event path. Printable
    /// characters only: the editor drops control-character `Event::Text`
    /// echoes, so multi-line content must arrive as `paste`.
    Text {
        text: TextSpec,
    },
    /// Deliver text through egui's paste event path — the production route
    /// for multi-line content (`pane send --paste` on the live backend).
    Paste {
        paste: TextSpec,
    },
    /// Press a key combo against a pane handle or the whole host.
    Key {
        key: KeySpec,
    },
    /// Deliver a local file or image URL through the production pane drop path.
    DropFile {
        drop_file: DropFileSpec,
    },
    /// Drag the pointer across a pane through the production input path:
    /// press, N moves, release — one frame each (stint 0510).
    Drag {
        drag: DragSpec,
    },
    /// Focus an opened pane through the production pane-navigation path.
    Focus {
        focus: String,
    },
    /// Close an opened pane through the production pane-close path.
    Close {
        close: String,
    },
    /// Toggle the host sidebar.
    Sidebar {
        sidebar: bool,
    },
    /// Make the isolated harness workspace the active context (headless only).
    SeedWorkspace {
        seed_workspace: bool,
    },
    /// Seed one message notification through the real host modal render path.
    /// Headless-only: live scenes must create notifications through a plugin.
    SeedNotification {
        seed_notification: NotificationSeedSpec,
    },
    /// Park a real event subscription without opening the queue (headless).
    SeedPaneSubscription {
        seed_pane_subscription: bool,
    },
    /// Seed a pane-send approval whose caller has stopped waiting (headless).
    SeedPaneSendTimeout {
        seed_pane_send_timeout: bool,
    },
    /// Seed a typed CLI operation approval with the production disclosure text
    /// (headless).
    SeedCliOperationApproval {
        seed_cli_operation_approval: bool,
    },
    SeedFailedAgent {
        seed_failed_agent: bool,
    },
    /// A real terminal agent for the dashboard fixture, on a background tab.
    SeedAgentDashboard {
        seed_agent_dashboard: bool,
    },
    /// Switch to the context at this router index.
    SwitchContext {
        switch_context: usize,
    },
    /// Push the focused pane into a new subcontext with this name.
    PushToSubcontext {
        push_to_subcontext: String,
    },
    /// Block until a process plugin handle commits its first real frame.
    WaitViewFrame {
        wait_view_frame: WaitSpec,
    },
    /// Wait for the native Notes index worker to publish its result (headless).
    WaitNotesIndex {
        /// Correctness timeout in seconds, scaled for machine load.
        wait_notes_index: f32,
    },
    /// Advance N harness frames.
    RunSteps {
        run_steps: usize,
    },
    /// Structured assertions — every present key must match.
    Assert {
        assert: AssertSpec,
    },
    /// Eventual semantic assertion, optionally after normal input delivery.
    Expect {
        expect: ExpectSpec,
    },
    /// Assert that the headless host accessibility tree contains an exact label.
    AssertLabel {
        assert_label: AssertLabelSpec,
    },
    /// Save a headless screenshot to `<out_dir>/<name>`.
    Shot {
        shot: String,
    },
    /// Chess approval through the production assistant turn, plus a human
    /// move through `KeyPane` when `phase` is `human`.
    ChessApproval {
        chess_approval: ChessApprovalSpec,
    },
    /// Spawn (through `agent spawn`) or complete a lead's agent children.
    AgentChildren {
        agent_children: String,
    },
}

/// One phase of the chess approval scene. `pending` queues a scripted
/// `chess.play` and waits for the sheet. `human` plays `move` from the
/// board's keyboard path. `host_pending` seeds the host's permission panel.
/// `arm` puts the sheet past its arm delay so a real key decides it.
/// `wait` pumps until the attributed or stale result
/// is on screen.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ChessApprovalSpec {
    pub phase: String,
    pub chess: String,
    pub assistant: String,
    #[serde(default, rename = "move")]
    pub move_uci: Option<String>,
    #[serde(default)]
    pub revision: Option<i64>,
    /// Label the `wait` phase must observe. Keeps an earlier attributed row
    /// from satisfying a later stale-result wait.
    #[serde(default)]
    pub expect: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct NotificationSeedSpec {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub focused_source: bool,
}

/// One generic plugin-opening request. `kind` determines which production launch
/// path runs; `as` binds the resulting pane id for later steps.
#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenSpec {
    /// Open the embedded copy of a plugin by its installed id.
    Bundled {
        id: String,
        #[serde(rename = "as")]
        handle: String,
        #[serde(default)]
        args: Vec<String>,
    },
    /// Launch a real PGAP process from a plugin directory.
    Process {
        path: String,
        #[serde(rename = "as")]
        handle: String,
        #[serde(default)]
        args: Vec<String>,
        /// Headless only: manifest capability ids the scene grants this plugin
        /// before launch, in place of the human approval a sensitive
        /// capability needs. Live runs refuse it.
        #[serde(default)]
        grants: Vec<String>,
    },
    /// Launch a reviewed raw WASM component.
    Wasm {
        path: String,
        #[serde(rename = "as")]
        handle: String,
        #[serde(default)]
        args: Vec<String>,
    },
    /// Open a compiled-in plugin by its production builtin id.
    Builtin {
        id: String,
        #[serde(rename = "as")]
        handle: String,
        cwd: Option<String>,
        #[serde(default)]
        args: Vec<String>,
    },
}

impl OpenSpec {
    fn handle(&self) -> &str {
        match self {
            Self::Bundled { handle, .. }
            | Self::Process { handle, .. }
            | Self::Wasm { handle, .. }
            | Self::Builtin { handle, .. } => handle,
        }
    }

    fn target_kind(&self) -> &'static str {
        match self {
            Self::Bundled { .. } => "bundled",
            Self::Process { .. } => "process",
            Self::Wasm { .. } => "wasm",
            Self::Builtin { .. } => "builtin",
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct TextSpec {
    pub target: String,
    pub value: String,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct KeySpec {
    pub target: String,
    pub value: String,
}

/// One pointer drag: endpoints are pane-pixel coordinates (`from`/`to`) or
/// node refs from pane state (`from_node`/`to_node` — the drag targets the
/// node's rendered bounds center). Exactly one form per endpoint.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct DragSpec {
    pub target: String,
    pub from: Option<[f32; 2]>,
    pub from_node: Option<String>,
    pub to: Option<[f32; 2]>,
    pub to_node: Option<String>,
    /// Intermediate pointer moves between press and release (default 8).
    #[serde(default = "default_drag_steps")]
    pub steps: u32,
    /// "left" (default), "right", or "middle".
    #[serde(default)]
    pub button: Option<String>,
}

fn default_drag_steps() -> u32 {
    8
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct DropFileSpec {
    pub target: String,
    pub value: String,
    #[serde(default)]
    pub expect_rejected: bool,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct AssertLabelSpec {
    pub target: String,
    pub label: String,
    pub macos_label: Option<String>,
}

impl AssertLabelSpec {
    fn expected_label(&self) -> &str {
        if cfg!(target_os = "macos") {
            self.macos_label.as_deref().unwrap_or(&self.label)
        } else {
            &self.label
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct WaitSpec {
    pub target: String,
    pub timeout_s: f32,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct AssertSpec {
    /// Pane handle used by plugin lifecycle and tree assertions.
    pub target: Option<String>,
    pub pane_count: Option<usize>,
    /// All owned panes across pages in the target pane's context.
    pub context_pane_count: Option<usize>,
    pub window_count: Option<usize>,
    pub context_count: Option<usize>,
    /// Portal panes across all windows.
    pub portal_count: Option<usize>,
    pub sidebar: Option<bool>,
    /// App-wide UI scale (headless backend only), e.g. `1.0` after Reset UI scale.
    pub ui_scale: Option<f32>,
    /// Whether the target pane currently exists.
    pub exists: Option<bool>,
    /// Whether the target pane is the active focused pane.
    pub focused: Option<bool>,
    /// Lifecycle of the target view pane, lowercase (e.g. "running").
    pub lifecycle: Option<String>,
    /// Substring match against the target plugin's serialized L1 tree.
    pub tree_contains: Option<String>,
    pub fit: Option<String>,
    pub aspect: Option<[f64; 2]>,
    pub layout_valid: Option<bool>,
    #[serde(default)]
    pub layout_surfaces: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ExpectSpec {
    pub target: String,
    pub after_key: Option<String>,
    pub after_text: Option<String>,
    pub node_changes: Option<String>,
    pub tree_contains: Option<String>,
    pub focused: Option<bool>,
    pub caret: Option<usize>,
    pub selection: Option<[usize; 2]>,
    pub undo_available: Option<bool>,
    pub redo_available: Option<bool>,
    pub save_result: Option<String>,
    pub source_text_contains: Option<String>,
    pub active_markdown_contains: Option<String>,
    /// Exact match on the editor's Markdown presentation:
    /// "live_preview" | "source".
    pub preview_mode: Option<String>,
    pub rendered_text_contains: Option<String>,
    pub visible_link_target: Option<String>,
    pub visible_image_target: Option<String>,
    pub drop_result: Option<String>,
    /// Event-bus expectation (stint 0511): a stream name (e.g. "probe.tick")
    /// that must appear as a recorded emitted event within `timeout_s`.
    /// Headless-only — the live backend has no sanctioned event-query seam.
    pub event_stream: Option<String>,
    /// Substring that must appear in the matched event's JSON payload.
    /// Requires `event_stream`.
    pub event_payload_contains: Option<String>,
    #[serde(default = "default_expect_timeout")]
    pub timeout_s: f32,
}

/// True when the recorded plugin-event expectation (if any) is satisfied: some
/// emitted event on `event_stream` whose serialized payload contains
/// `event_payload_contains` (when set). Reads the same global `PluginTimeline`
/// the production event bus records into.
fn plugin_event_expectation_match(spec: &ExpectSpec) -> bool {
    let Some(stream) = &spec.event_stream else {
        return true;
    };
    let timeline = crate::host::plugin_timeline::global();
    let timeline = timeline.lock().expect("plugin timeline lock");
    timeline.events().iter().any(|record| {
        &record.event == stream
            && spec.event_payload_contains.as_ref().is_none_or(|needle| {
                record
                    .payload
                    .as_ref()
                    .is_some_and(|payload| payload.to_string().contains(needle))
            })
    })
}

fn notes_expectations_match(spec: &ExpectSpec, state: &serde_json::Value) -> bool {
    let app = state
        .pointer("/app_state")
        .unwrap_or(&serde_json::Value::Null);
    let string_contains = |pointer: &str, needle: &Option<String>| {
        needle.as_ref().is_none_or(|needle| {
            app.pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| value.contains(needle))
        })
    };
    let array_contains = |pointer: &str, needle: &Option<String>| {
        needle.as_ref().is_none_or(|needle| {
            app.pointer(pointer)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(needle)))
        })
    };
    let rendered_matches = spec.rendered_text_contains.as_ref().is_none_or(|needle| {
        state
            .pointer("/semantic/nodes")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|nodes| nodes.iter().any(|node| node.to_string().contains(needle)))
    });
    spec.focused.is_none_or(|expected| {
        app.get("focused").and_then(serde_json::Value::as_bool) == Some(expected)
    }) && spec.caret.is_none_or(|expected| {
        app.get("caret").and_then(serde_json::Value::as_u64) == Some(expected as u64)
    }) && spec.selection.is_none_or(|[anchor, caret]| {
        app.pointer("/primary_selection/anchor")
            .and_then(serde_json::Value::as_u64)
            == Some(anchor as u64)
            && app
                .pointer("/primary_selection/caret")
                .and_then(serde_json::Value::as_u64)
                == Some(caret as u64)
    }) && spec.undo_available.is_none_or(|expected| {
        app.get("undo_available")
            .and_then(serde_json::Value::as_bool)
            == Some(expected)
    }) && spec.redo_available.is_none_or(|expected| {
        app.get("redo_available")
            .and_then(serde_json::Value::as_bool)
            == Some(expected)
    }) && spec.save_result.as_ref().is_none_or(|expected| {
        app.get("last_save_result")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                app.pointer("/last_save_result/result")
                    .and_then(serde_json::Value::as_str)
            })
            == Some(expected)
    }) && string_contains("/source_text", &spec.source_text_contains)
        && string_contains(
            "/active_markdown_block/source",
            &spec.active_markdown_contains,
        )
        && spec.preview_mode.as_ref().is_none_or(|expected| {
            app.get("preview_mode").and_then(serde_json::Value::as_str) == Some(expected)
        })
        && rendered_matches
        && array_contains("/visible_link_targets", &spec.visible_link_target)
        && array_contains("/visible_images", &spec.visible_image_target)
        && spec.drop_result.as_ref().is_none_or(|expected| {
            app.pointer("/last_drop_result/result")
                .and_then(serde_json::Value::as_str)
                == Some(expected)
        })
}

fn default_expect_timeout() -> f32 {
    5.0
}

// ─── Report format ───────────────────────────────────────────────────────────

#[derive(Serialize, Debug)]
pub struct SceneReport {
    pub schema_version: u32,
    pub backend: String,
    pub channel: String,
    pub scene: String,
    pub passed: bool,
    pub steps: Vec<StepResult>,
    pub shots: Vec<String>,
    /// Symbolic pane handles resolved during this run.
    pub handles: BTreeMap<String, PaneId>,
    pub host: HostState,
    /// Last-opened view pane state, when a scene opened one.
    pub app: Option<PluginState>,
    pub teardown: TeardownResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_bundle: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TeardownResult {
    pub attempted: bool,
    pub ok: bool,
    pub detail: String,
}

impl TeardownResult {
    fn headless() -> Self {
        Self {
            attempted: false,
            ok: true,
            detail: "not_required".to_string(),
        }
    }
}

#[derive(Serialize, Debug)]
pub struct StepResult {
    pub index: usize,
    pub step: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<StepDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<SceneError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_bundle: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepDetail {
    Opened {
        target_kind: String,
        handle: String,
        pane_id: PaneId,
    },
    TextInput {
        target: String,
        pane_id: Option<PaneId>,
        length: usize,
    },
    KeyInput {
        target: String,
        pane_id: Option<PaneId>,
        value: String,
    },
    LabelMatched {
        target: String,
        pane_id: Option<PaneId>,
        label: String,
    },
    Message {
        message: String,
    },
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SceneError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub poll_history: Vec<PollSample>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct PollSample {
    pub timestamp_ms: u128,
    pub observed: serde_json::Value,
}

impl SceneError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            poll_history: Vec::new(),
        }
    }

    fn with_poll_history(mut self, poll_history: Vec<PollSample>) -> Self {
        self.poll_history = poll_history;
        self
    }
}

#[derive(Serialize, Debug)]
pub struct HostState {
    pub context_count: usize,
    pub window_count: usize,
    /// Panes in the active window.
    pub pane_count: usize,
    /// Portal panes across all windows.
    pub portal_count: usize,
    pub sidebar: bool,
}

#[derive(Serialize, Debug)]
pub struct PluginState {
    pub pane_id: PaneId,
    pub lifecycle: String,
    /// Committed L1 render tree (the plugin's UI state), as JSON.
    pub tree: serde_json::Value,
}

// ─── Runner ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputTarget {
    Host,
    Pane(PaneId),
}

#[derive(Default)]
struct PaneHandles {
    by_name: HashMap<String, PaneId>,
}

impl PaneHandles {
    fn ensure_available(&self, handle: &str) -> Result<(), SceneError> {
        if handle.trim().is_empty() {
            return Err(SceneError::new(
                "invalid_handle",
                "open: symbolic handle cannot be empty",
            ));
        }
        if handle == "host" {
            return Err(SceneError::new(
                "reserved_handle",
                "open: 'host' is reserved for whole-host input",
            ));
        }
        if self.by_name.contains_key(handle) {
            return Err(SceneError::new(
                "duplicate_handle",
                format!("open: symbolic handle '{handle}' is already bound"),
            ));
        }
        Ok(())
    }

    fn bind(&mut self, handle: &str, pane_id: PaneId) -> Result<(), SceneError> {
        self.ensure_available(handle)?;
        self.by_name.insert(handle.to_string(), pane_id);
        Ok(())
    }

    fn resolve(&self, target: &str) -> Result<PaneId, SceneError> {
        self.by_name.get(target).copied().ok_or_else(|| {
            SceneError::new(
                "missing_target",
                format!("target '{target}' has not been opened in this scene"),
            )
        })
    }

    fn resolve_input(&self, target: &str) -> Result<InputTarget, SceneError> {
        if target == "host" {
            Ok(InputTarget::Host)
        } else {
            self.resolve(target).map(InputTarget::Pane)
        }
    }

    fn report(&self) -> BTreeMap<String, PaneId> {
        self.by_name
            .iter()
            .map(|(name, pane_id)| (name.clone(), *pane_id))
            .collect()
    }
}

pub struct HeadlessBackend {
    h: PlexiUiHarness,
    last_view_pane: Option<PaneId>,
    handles: PaneHandles,
    out_dir: PathBuf,
    no_shots: bool,
    /// `-WxH` appended to every `shot` stem when the scene declares a `sizes`
    /// matrix, so the passes write distinct files. `None` for a single size.
    shot_suffix: Option<String>,
    seeded_approval: Option<(PathBuf, String)>,
}

impl Drop for HeadlessBackend {
    fn drop(&mut self) {
        if let Some((profile, id)) = self.seeded_approval.take() {
            let monitor = crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
            if let Err(error) =
                monitor.approve_pending(&id, crate::broker::gate::ApprovalChoice::Deny)
            {
                log::warn!("scene: failed to clear seeded approval: {error}");
            }
        }
    }
}

/// Run a scene file. Writes `<out_dir>/<scene-stem>.json` and returns the
/// report. Execution stops at the first failing step (fail fast); the report
/// records everything up to and including the failure.
/// Clears the process-wide picker override when a scene run ends.
struct ScenePickerGuard;

impl Drop for ScenePickerGuard {
    fn drop(&mut self) {
        crate::host::services::set_picker_override(None);
    }
}

/// Turn a scene's `picker_script` entries into a scripted picker override.
/// `{out}` path prefixes resolve to the scene out dir so round-trip scenes
/// stay self-contained.
fn install_scene_picker(
    entries: &[PickerScriptEntry],
    out_dir: &Path,
) -> Result<ScenePickerGuard, SceneError> {
    use crate::host::services::{FilePickOutcome, ScriptedPickerService};
    let mut outcomes = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match (&entry.paths, entry.cancel) {
            (Some(paths), None) => {
                let paths = paths
                    .iter()
                    .map(|path| {
                        PathBuf::from(match path.strip_prefix("{out}/") {
                            Some(rest) => out_dir.join(rest).display().to_string(),
                            None => path.clone(),
                        })
                    })
                    .collect();
                outcomes.push(FilePickOutcome::Picked(paths));
            }
            (None, Some(true)) => outcomes.push(FilePickOutcome::Cancelled),
            _ => {
                return Err(SceneError::new(
                    "picker_script_invalid",
                    format!(
                        "picker_script entry {index} must set exactly one of `paths` or `cancel = true`"
                    ),
                ));
            }
        }
    }
    crate::host::services::set_picker_override(Some(std::sync::Arc::new(
        ScriptedPickerService::from_outcomes(outcomes),
    )));
    Ok(ScenePickerGuard)
}

/// Expand `{tmp}` in raw scene TOML to a fresh per-run temp dir so scenes
/// never see filesystem state left behind by a previous run. The returned
/// guard keeps the dir alive for the run and removes it on drop.
fn expand_scene_tmp(raw: String) -> Result<(String, Option<tempfile::TempDir>), SceneError> {
    if !raw.contains("{tmp}") {
        return Ok((raw, None));
    }
    let dir = tempfile::tempdir()
        .map_err(|error| SceneError::new("scene_tmp", format!("create scene temp dir: {error}")))?;
    let expanded = raw.replace("{tmp}", &dir.path().display().to_string());
    Ok((expanded, Some(dir)))
}

pub fn run_scene(scene_path: &Path, out_dir: &Path, no_shots: bool) -> SceneReport {
    if std::env::var("PLEXI_SCENE_BACKEND").is_ok_and(|value| value == "live") {
        return run_live_scene(scene_path, out_dir, no_shots);
    }
    let scene_name = scene_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| scene_path.display().to_string());

    let raw = match std::fs::read_to_string(scene_path) {
        Ok(r) => r,
        Err(e) => {
            return failed_report(
                scene_name,
                SceneError::new("scene_read", format!("read {}: {e}", scene_path.display())),
            );
        }
    };
    let replay_source = raw.clone();
    let (raw, _tmp_guard) = match expand_scene_tmp(raw) {
        Ok(expanded) => expanded,
        Err(e) => return failed_report(scene_name, e),
    };
    let scene: Scene = match toml::from_str(&raw) {
        Ok(s) => s,
        Err(e) => {
            return failed_report(
                scene_name,
                SceneError::new(
                    "scene_parse",
                    format!("parse {}: {e}", scene_path.display()),
                ),
            );
        }
    };
    if let Err(e) = scene.reject_repository_root_cwd() {
        return failed_report(scene_name, e);
    }

    let mut enabled = Vec::new();
    for key in &scene.experiments {
        match crate::release::ReleaseFeature::from_key(key) {
            Some(feature) => enabled.push(feature),
            None => {
                return failed_report(
                    scene_name,
                    SceneError::new(
                        "scene_experiment",
                        format!("scene names unknown experiment `{key}`"),
                    ),
                )
            }
        }
    }
    let _experiments_guard = crate::release::set_test_experiments(&enabled);

    let size_matrix = match scene.size_matrix() {
        Ok(sizes) => sizes,
        Err(e) => return failed_report(scene_name, e),
    };
    let scales = if scene.scales.is_empty() {
        vec![1.0]
    } else {
        scene.scales.clone()
    };
    let themes = if scene.themes.is_empty() {
        vec!["plexi-dusk".to_string()]
    } else {
        scene.themes.clone()
    };
    let motions = if scene.reduced_motion.is_empty() {
        vec![false]
    } else {
        scene.reduced_motion.clone()
    };
    if scales
        .iter()
        .any(|s| !s.is_finite() || !(0.6..=2.0).contains(s))
        || themes
            .iter()
            .any(|t| crate::ui::theme::preset_colors(t).is_none())
        || size_matrix
            .iter()
            .flatten()
            .any(|s| !s.is_finite() || *s <= 0.0)
    {
        return failed_report(
            scene_name,
            SceneError::new("scene_parse", "invalid layout matrix dimensions"),
        );
    }
    let styled =
        !scene.scales.is_empty() || !scene.themes.is_empty() || !scene.reduced_motion.is_empty();
    let mut cases = Vec::new();
    for size in &size_matrix {
        for scale in &scales {
            for theme in &themes {
                for motion in &motions {
                    cases.push((*size, *scale, theme.clone(), *motion));
                }
            }
        }
    }
    let is_matrix = cases.len() > 1 || styled;

    std::fs::create_dir_all(out_dir).ok();

    // Install the scene's scripted picker before any view opens, and clear it
    // however this run ends so no override leaks into the next scene.
    let _picker_guard = match scene.picker_script.as_deref() {
        Some(entries) => match install_scene_picker(entries, out_dir) {
            Ok(guard) => Some(guard),
            Err(e) => return failed_report(scene_name, e),
        },
        None => None,
    };

    // Each size is an independent pass over the same step list, on its own
    // harness. Step results and shots accumulate into the one report so a
    // matrix scene stays one file, one JSON, one pass/fail.
    let mut steps = Vec::new();
    let mut shots = Vec::new();
    let mut passed = true;
    let mut index = 0usize;
    let mut runner = None;
    for (size, scale, theme, reduced_motion) in &cases {
        let suffix = is_matrix.then(|| {
            if styled {
                format!(
                    "-{}x{}-s{scale}-{theme}-motion{}",
                    size[0] as i64, size[1] as i64, !reduced_motion
                )
            } else {
                format!("-{}x{}", size[0] as i64, size[1] as i64)
            }
        });
        let size_label = suffix
            .as_ref()
            .map(|suffix| format!("[{suffix}] "))
            .unwrap_or_default();
        // Release the previous case's thread-local profile before constructing
        // the next harness; overlapping guards would reuse a deleted profile.
        drop(runner.take());
        let mut h = PlexiUiHarness::new_sized_scaled_with_config(
            size[0],
            size[1],
            *scale,
            crate::config::PlexiConfig {
                core_only: Some(scene.core_only),
                ..Default::default()
            },
        );
        if styled {
            // Pane focus reloads configuration. Persist the matrix selection in
            // the harness-owned profile so a reload cannot restore the default.
            let config_path = crate::config::config_path();
            if let Err(error) = std::fs::write(
                &config_path,
                format!("ui_scale = {scale}\n[theme]\npreset = {theme:?}\n"),
            ) {
                log::error!(
                    "scene: write matrix config {}: {error}",
                    config_path.display()
                );
                return failed_report(
                    scene_name,
                    SceneError::new("scene_config", error.to_string()),
                );
            }
            h.with_app_mut(|app| {
                let cfg = crate::ui::theme::preset_colors(theme).expect("validated matrix theme");
                app.colors = crate::ui::theme::Colors::from_config(&cfg);
                app.theme = crate::ui::theme::terminal_theme(
                    &cfg,
                    crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
                );
                crate::ui::theme::setup_style(&app.ctx, &app.colors);
                app.ctx.global_style_mut(|s| {
                    s.animation_time = if *reduced_motion { 0.0 } else { 0.15 }
                });
            });
        }
        h.step();
        let pass = runner.insert(HeadlessBackend {
            h,
            last_view_pane: None,
            handles: PaneHandles::default(),
            out_dir: out_dir.to_path_buf(),
            no_shots,
            shot_suffix: suffix,
            seeded_approval: None,
        });

        for step in &scene.steps {
            let label = format!("{size_label}{}", step_label(step));
            let result = pass.exec(step, &mut shots);
            index += 1;
            match result {
                Ok(detail) => steps.push(StepResult {
                    index: index - 1,
                    step: label,
                    ok: true,
                    detail,
                    error: None,
                    failure_bundle: None,
                }),
                Err(e) => {
                    let bundle = write_failure_bundle(
                        out_dir,
                        &scene_name,
                        index - 1,
                        "headless",
                        &e,
                        pass.plugin_state(),
                        Some(pass),
                    );
                    // Replay only the failing case and the prefix needed to reach it.
                    if let Ok(mut replay) = toml::from_str::<toml::Value>(&replay_source) {
                        if let Some(table) = replay.as_table_mut() {
                            table.remove("sizes");
                            table.insert("size".into(), toml::Value::try_from(size).expect("size"));
                            table.insert(
                                "scales".into(),
                                toml::Value::try_from(vec![scale]).expect("scale"),
                            );
                            table.insert(
                                "themes".into(),
                                toml::Value::try_from(vec![theme]).expect("theme"),
                            );
                            table.insert(
                                "reduced_motion".into(),
                                toml::Value::try_from(vec![reduced_motion]).expect("motion"),
                            );
                            if let Some(steps) =
                                table.get_mut("steps").and_then(toml::Value::as_array_mut)
                            {
                                steps.truncate((index - 1) % scene.steps.len() + 1);
                            }
                        }
                        if let Ok(replay) = toml::to_string_pretty(&replay) {
                            if let Err(error) =
                                std::fs::write(Path::new(&bundle).join("replay.toml"), replay)
                            {
                                log::warn!("scene replay: {error}");
                            }
                        }
                    }
                    steps.push(StepResult {
                        index: index - 1,
                        step: label,
                        ok: false,
                        detail: None,
                        error: Some(e),
                        failure_bundle: Some(bundle),
                    });
                    passed = false;
                    break;
                }
            }
        }
        if !passed {
            break;
        }
    }
    // The matrix always runs at least one pass, so a runner exists here.
    let runner = runner.expect("a scene runs at least one size pass");

    let failure_bundle = steps.iter().find_map(|step| step.failure_bundle.clone());
    let report = SceneReport {
        schema_version: SCENE_REPORT_SCHEMA_VERSION,
        backend: "headless".to_string(),
        channel: "isolated-test".to_string(),
        scene: scene_name.clone(),
        passed,
        steps,
        shots,
        handles: runner.handles.report(),
        host: runner.host_state(),
        app: runner.plugin_state(),
        teardown: TeardownResult::headless(),
        failure_bundle,
    };
    let report_path = out_dir.join(format!("{scene_name}.json"));
    match serde_json::to_string_pretty(&report) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&report_path, json) {
                log::warn!(
                    "scene {scene_name}: failed to write report {}: {e}",
                    report_path.display()
                );
            }
        }
        Err(e) => log::warn!("scene {scene_name}: failed to serialize report: {e}"),
    }
    report
}

fn failed_report(scene: String, error: SceneError) -> SceneReport {
    SceneReport {
        schema_version: SCENE_REPORT_SCHEMA_VERSION,
        backend: "headless".to_string(),
        channel: "isolated-test".to_string(),
        scene,
        passed: false,
        steps: vec![StepResult {
            index: 0,
            step: "load".to_string(),
            ok: false,
            detail: None,
            error: Some(error),
            failure_bundle: None,
        }],
        shots: Vec::new(),
        handles: BTreeMap::new(),
        host: HostState {
            context_count: 0,
            window_count: 0,
            pane_count: 0,
            portal_count: 0,
            sidebar: false,
        },
        app: None,
        teardown: TeardownResult::headless(),
        failure_bundle: None,
    }
}

fn write_failure_bundle(
    out_dir: &Path,
    scene: &str,
    step: usize,
    backend: &str,
    error: &SceneError,
    app: Option<PluginState>,
    mut headless: Option<&mut HeadlessBackend>,
) -> String {
    let dir = out_dir.join(format!("{scene}.failure-{step}"));
    let _ = std::fs::create_dir_all(&dir);
    let screenshot = if let Some(runner) = headless.as_mut() {
        let reports = runner
            .h
            .with_app(|app| crate::ui::layout_report::snapshot(&app.ctx));
        let value: Vec<_> = reports.iter().map(|r| r.json()).collect();
        if let Err(error) = std::fs::write(
            dir.join("layout.json"),
            serde_json::to_vec_pretty(&value).unwrap_or_default(),
        ) {
            log::warn!("scene layout report: {error}");
        }
        let path = dir.join("screenshot.png");
        runner
            .h
            .save_screenshot(&path.to_string_lossy())
            .ok()
            .map(|_| "screenshot.png")
    } else {
        None
    };
    let semantic = app
        .map(|state| state.tree)
        .unwrap_or(serde_json::Value::Null);
    let _ = std::fs::write(
        dir.join("semantic.json"),
        serde_json::to_vec_pretty(&semantic).unwrap_or_default(),
    );
    let log_path = Some(crate::config::config_dir().join("plexi.log"));
    let log_tail = log_path
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|log| {
            log.lines()
                .rev()
                .take(200)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let _ = std::fs::write(dir.join("log-tail.txt"), log_tail);
    let _ = std::fs::write(
        dir.join("scene-event-trace.json"),
        serde_json::to_vec_pretty(&error.poll_history).unwrap_or_default(),
    );
    let note_path = semantic
        .pointer("/app_state/path")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from);
    if let Some(path) = &note_path {
        if let Ok(saved) = std::fs::read(path) {
            let _ = std::fs::write(dir.join("saved-note.md"), saved);
        }
    }
    let attachments = note_path
        .as_deref()
        .and_then(Path::parent)
        .map(|parent| parent.join("assets"))
        .and_then(|assets| std::fs::read_dir(assets).ok())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().display().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let _ = std::fs::write(
        dir.join("attachment-manifest.json"),
        serde_json::to_vec_pretty(&attachments).unwrap_or_default(),
    );
    let manifest = serde_json::json!({"step_index": step, "backend": backend, "code": error.code, "message": error.message, "poll_history": error.poll_history, "screenshot": screenshot});
    let _ = std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
    dir.display().to_string()
}

struct LiveBackend {
    binary: String,
    channel: String,
    socket: PathBuf,
    owned_host: bool,
    attached_host: bool,
    handles: PaneHandles,
    last_view_pane: Option<PaneId>,
    teardown: TeardownResult,
    owner_file: Option<PathBuf>,
    out_dir: PathBuf,
    no_shots: bool,
}

impl LiveBackend {
    fn from_env(out_dir: &Path, no_shots: bool) -> Result<Self, SceneError> {
        let channel = std::env::var("PLEXI_SCENE_CHANNEL").map_err(|_| {
            SceneError::new(
                "live_channel_required",
                "live scenes require PLEXI_SCENE_CHANNEL=<explicit-channel>",
            )
        })?;
        if channel.trim().is_empty() {
            return Err(SceneError::new(
                "live_channel_required",
                "live scene channel cannot be empty",
            ));
        }
        let binary = std::env::var("PLEXI_SCENE_BIN").unwrap_or_else(|_| match channel.as_str() {
            "main" => "plexi".to_string(),
            other => format!("plexi-{other}"),
        });
        let home = crate::config::profile_home()
            .map_err(|error| SceneError::new("home_unavailable", error))?;
        let profile = home.join(plexi_distribution::host_presence::profile_dir_name(&channel));
        Ok(Self {
            binary,
            channel,
            socket: plexi_distribution::host_presence::endpoint_in(&profile),
            owned_host: false,
            attached_host: false,
            handles: PaneHandles::default(),
            last_view_pane: None,
            teardown: TeardownResult {
                attempted: false,
                ok: false,
                detail: "pending".to_string(),
            },
            owner_file: std::env::var_os("PLEXI_SCENE_OWNER_FILE").map(PathBuf::from),
            out_dir: out_dir.to_path_buf(),
            no_shots,
        })
    }

    fn command(&self, args: &[String], drive: bool) -> Result<Output, SceneError> {
        self.command_with_cwd(args, drive, None)
    }

    fn command_with_cwd(
        &self,
        args: &[String],
        drive: bool,
        cwd: Option<&Path>,
    ) -> Result<Output, SceneError> {
        let mut command = Command::new(&self.binary);
        command.args(args).env("PLEXI_CHANNEL", &self.channel);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        if drive {
            command
                .env("PLEXI_SOCKET", &self.socket)
                .env_remove("PLEXI_PANE_ID")
                .env_remove("PLEXI_CONTEXT_ID")
                .env_remove("PLEXI_CONTEXT_ROOT")
                .env_remove("PLEXI_RUNNING");
        }
        let output = command.output().map_err(|error| {
            SceneError::new(
                "live_command_failed",
                format!("run {}: {error}", self.binary),
            )
        })?;
        if !output.status.success() {
            let operation = args.iter().take(2).cloned().collect::<Vec<_>>().join(" ");
            let stderr = if args.first().map(String::as_str) == Some("pane")
                && args.get(1).map(String::as_str) == Some("key")
            {
                "input delivery failed".to_string()
            } else {
                String::from_utf8_lossy(&output.stderr).trim().to_string()
            };
            return Err(SceneError::new(
                "live_command_failed",
                format!("{} {} failed: {}", self.binary, operation, stderr),
            ));
        }
        Ok(output)
    }

    fn json(&self, args: &[&str]) -> Result<serde_json::Value, SceneError> {
        let args: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
        let output = self.command(&args, true)?;
        serde_json::from_slice(&output.stdout).map_err(|error| {
            SceneError::new(
                "live_json_invalid",
                format!("{} returned invalid JSON: {error}", args.join(" ")),
            )
        })
    }

    fn start_or_attach(&mut self) -> Result<(), SceneError> {
        let status_args = vec![
            "host".to_string(),
            "status".to_string(),
            "--json".to_string(),
        ];
        let status = self
            .command(&status_args, false)
            .ok()
            .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok());
        let class = status
            .as_ref()
            .map_or(HostStatusClass::Unknown, classify_host_status);
        let attach = std::env::var("PLEXI_SCENE_ATTACH").is_ok_and(|value| value == "1");
        match live_start_action(class, attach) {
            Ok(LiveStartAction::Attach) => {
                self.attached_host = true;
                log::info!(
                    "scene_live: attached channel={} binary={}",
                    self.channel,
                    self.binary
                );
                return Ok(());
            }
            Ok(LiveStartAction::StartOwned) => {}
            Err((code, detail)) => {
                return Err(SceneError::new(
                    code,
                    format!("channel '{}': {detail}", self.channel),
                ));
            }
        }
        // Hermetic by construction: a runner-owned host must never restore
        // (or overwrite) the channel's saved session — stale panes from a
        // human session would pollute every live assertion. The fresh host
        // already creates its root terminal; --pane would queue a second one
        // after readiness and race the scene's initial topology.
        self.command_with_cwd(
            &[
                "host".to_string(),
                "start".to_string(),
                "--ephemeral".to_string(),
            ],
            false,
            Some(Path::new(env!("CARGO_MANIFEST_DIR"))),
        )?;
        self.owned_host = true;
        if let Some(owner_file) = &self.owner_file {
            std::fs::write(owner_file, format!("{}\n", self.channel)).map_err(|error| {
                SceneError::new(
                    "owner_marker_failed",
                    format!("could not create live-scene ownership marker: {error}"),
                )
            })?;
        }
        poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
            Ok(self
                .json(&["host", "status", "--json"])
                .ok()
                .filter(|status| host_seed_ready(status, 1)))
        })
        .map_err(|_| {
            SceneError::new(
                "live_seed_not_ready",
                "host became reachable but its declared seed pane did not settle",
            )
        })?;
        log::info!(
            "scene_live: started channel={} binary={} ready=true seed_panes>=1",
            self.channel,
            self.binary
        );
        Ok(())
    }

    fn teardown(&mut self) {
        if !self.owned_host {
            self.teardown = TeardownResult {
                attempted: false,
                ok: true,
                detail: if self.attached_host {
                    "attached_host_untouched"
                } else {
                    "host_not_started"
                }
                .to_string(),
            };
            return;
        }
        self.teardown.attempted = true;
        let stopped = self.command(&["host".into(), "stop".into()], false).is_ok();
        let gone = poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
            Ok(self
                .command(&["host".into(), "status".into(), "--json".into()], false)
                .ok()
                .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
                .filter(|status| classify_host_status(status) == HostStatusClass::Stopped))
        })
        .is_ok();
        self.teardown.ok = stopped && gone;
        self.teardown.detail = if self.teardown.ok {
            "runner_host_stopped"
        } else {
            "runner_host_teardown_failed"
        }
        .to_string();
        log::info!(
            "scene_live: teardown channel={} ok={}",
            self.channel,
            self.teardown.ok
        );
        if self.teardown.ok {
            if let Some(owner_file) = &self.owner_file {
                let _ = std::fs::remove_file(owner_file);
            }
        }
        self.owned_host = false;
    }

    fn pane_state(&self, pane_id: PaneId) -> Result<serde_json::Value, SceneError> {
        self.json(&["pane", "state", &pane_id.to_string()])
    }

    fn settled_state(
        &self,
        pane_id: PaneId,
        timeout: Duration,
    ) -> Result<serde_json::Value, SceneError> {
        let mut previous = None;
        poll_live_until(timeout, LIVE_POLL_INTERVAL, |_| {
            if let Ok(state) = self.pane_state(pane_id) {
                if previous.as_ref() == Some(&state) {
                    return Ok(Some(state));
                }
                previous = Some(state);
            }
            Ok(None)
        })
    }

    /// Capture a framebuffer PNG from the runner-owned/attached host through
    /// `plexi host screenshot` — the same sanctioned capture path the
    /// `drive-host` skill uses, never OS-level screen capture. Always
    /// captures the whole window, matching the headless backend's `shot`
    /// (`PlexiUiHarness::save_screenshot`), which never crops to a pane
    /// either (`TESTING.md`'s host-surface-coverage table: "shot captures
    /// the entire ... framebuffer, so pane type does not require a separate
    /// capture path"). Cropping to `last_view_pane` was tried and reverted: it
    /// tracks the last *opened* pane, not the last *live* one, so a scene
    /// that opens, closes, and refocuses before its `shot` step (as
    /// `pane-lifecycle.toml` does) handed the CLI a pane id that no longer
    /// exists. A CLI failure (including the host's own typed readback
    /// timeout, stint 0633) is surfaced with a stable `screenshot_failed`
    /// code rather than the generic `live_command_failed` other CLI calls
    /// use, so a failure bundle or test can tell "pixels genuinely
    /// unavailable" apart from any other live command error.
    fn capture_shot(
        &self,
        shot: &str,
        shots: &mut Vec<String>,
    ) -> Result<Option<StepDetail>, SceneError> {
        if self.no_shots {
            return Ok(Some(StepDetail::Message {
                message: "skipped (no-shots)".to_string(),
            }));
        }
        let path = self.out_dir.join(shot);
        let args = vec![
            "host".to_string(),
            "screenshot".to_string(),
            "--output".to_string(),
            path.to_string_lossy().into_owned(),
        ];
        self.command(&args, true).map_err(|error| {
            SceneError::new(
                "screenshot_failed",
                format!("shot {shot}: {}", error.message),
            )
        })?;
        let metadata = std::fs::metadata(&path).map_err(|io_error| {
            SceneError::new(
                "screenshot_failed",
                format!(
                    "shot {shot}: capture reported success but {} is unreadable: {io_error}",
                    path.display()
                ),
            )
        })?;
        if metadata.len() == 0 {
            return Err(SceneError::new(
                "screenshot_failed",
                format!("shot {shot}: {} is empty", path.display()),
            ));
        }
        shots.push(path.display().to_string());
        Ok(Some(StepDetail::Message {
            message: path.display().to_string(),
        }))
    }

    fn exec(
        &mut self,
        step: &Step,
        shots: &mut Vec<String>,
    ) -> Result<Option<StepDetail>, SceneError> {
        match step {
            Step::ClearSeed { clear_seed } => {
                if !clear_seed {
                    return Err(SceneError::new(
                        "invalid_seed_clear",
                        "clear_seed must be true",
                    ));
                }
                if !self.owned_host || self.attached_host || !self.handles.by_name.is_empty() {
                    return Err(SceneError::new(
                        "unsafe_seed_clear",
                        "clear_seed requires a fresh runner-owned host before opening scene panes",
                    ));
                }
                let panes = self.json(&["pane", "list"])?;
                let pane_id = live_seed_to_clear(
                    self.owned_host,
                    self.attached_host,
                    self.handles.by_name.is_empty(),
                    &panes,
                )?;
                self.command(&["pane".into(), "close".into(), pane_id.to_string()], true)?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    Ok(self.json(&["pane", "list"]).ok().and_then(|panes| {
                        panes
                            .as_array()
                            .filter(|panes| panes.is_empty())
                            .map(|_| ())
                    }))
                })?;
                log::info!("scene_live: cleared runner-owned seed pane={pane_id}");
                Ok(Some(StepDetail::Message {
                    message: format!("cleared seed pane {pane_id}"),
                }))
            }
            Step::Open { open } => {
                self.handles.ensure_available(open.handle())?;
                if matches!(open, OpenSpec::Process { grants, .. } if !grants.is_empty()) {
                    return Err(SceneError::new(
                        "unsupported_live_verb",
                        "open grants is headless-only: a live host is never preapproved",
                    ));
                }
                let target = match open {
                    OpenSpec::Process { path, .. } | OpenSpec::Wasm { path, .. } => {
                        resolve(path).display().to_string()
                    }
                    OpenSpec::Builtin { id, .. } | OpenSpec::Bundled { id, .. } => id.clone(),
                };
                // Live opens use the ordinary admission route. The scene runner
                // never preapproves capabilities or changes the host's grants.
                let mut args = vec!["view".to_string(), "open".to_string(), target];
                match open {
                    OpenSpec::Bundled {
                        args: launch_args, ..
                    }
                    | OpenSpec::Process {
                        args: launch_args, ..
                    }
                    | OpenSpec::Wasm {
                        args: launch_args, ..
                    }
                    | OpenSpec::Builtin {
                        args: launch_args, ..
                    } => args.extend(launch_args.iter().cloned()),
                }
                let cwd = live_builtin_cwd(open);
                let output = self.command_with_cwd(&args, true, cwd.as_deref())?;
                let pane_id = String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse::<PaneId>()
                    .map_err(|error| {
                        SceneError::new(
                            "open_response_invalid",
                            format!("view open did not return a pane id: {error}"),
                        )
                    })?;
                self.handles.bind(open.handle(), pane_id)?;
                self.last_view_pane = Some(pane_id);
                let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                log::info!(
                    "scene_live: step=open channel={} kind={} pane_id={pane_id}",
                    self.channel,
                    open.target_kind()
                );
                Ok(Some(StepDetail::Opened {
                    target_kind: open.target_kind().to_string(),
                    handle: open.handle().to_string(),
                    pane_id,
                }))
            }
            Step::Text { text } | Step::Paste { paste: text } => {
                let paste = matches!(step, Step::Paste { .. });
                let pane_id = resolve_live_pane_target(&self.handles, &text.target, "text input")?;
                let mut args = vec![
                    "pane".into(),
                    "send".into(),
                    pane_id.to_string(),
                    text.value.clone(),
                ];
                if paste {
                    args.push("--paste".into());
                }
                self.command(&args, true)?;
                let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                let length = text.value.chars().count();
                log::info!(
                    "scene_live: step=text channel={} pane_id={pane_id} paste={paste} length={length}",
                    self.channel
                );
                Ok(Some(StepDetail::TextInput {
                    target: text.target.clone(),
                    pane_id: Some(pane_id),
                    length,
                }))
            }
            Step::Key { key } => {
                let pane_id = resolve_live_pane_target(&self.handles, &key.target, "key input")?;
                self.command(
                    &[
                        "pane".into(),
                        "key".into(),
                        pane_id.to_string(),
                        key.value.clone(),
                    ],
                    true,
                )?;
                let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                Ok(Some(StepDetail::KeyInput {
                    target: key.target.clone(),
                    pane_id: Some(pane_id),
                    value: key.value.clone(),
                }))
            }
            Step::DropFile { drop_file } => {
                let pane_id =
                    resolve_live_pane_target(&self.handles, &drop_file.target, "file drop")?;
                let result = self.command(
                    &[
                        "pane".into(),
                        "drop".into(),
                        pane_id.to_string(),
                        drop_file.value.clone(),
                    ],
                    true,
                );
                match (result, drop_file.expect_rejected) {
                    (Ok(_), false) | (Err(_), true) => {}
                    (Ok(_), true) => {
                        return Err(SceneError::new(
                            "drop_unexpectedly_accepted",
                            "drop was accepted but the scene expected rejection",
                        ));
                    }
                    (Err(error), false) => return Err(error),
                }
                let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                Ok(Some(StepDetail::Message {
                    message: format!("dropped file onto {} (pane {pane_id})", drop_file.target),
                }))
            }
            Step::Drag { drag } => {
                let pane_id =
                    resolve_live_pane_target(&self.handles, &drag.target, "pointer drag")?;
                let mut args = vec!["pane".to_string(), "drag".to_string(), pane_id.to_string()];
                if let Some([x, y]) = drag.from {
                    args.extend(["--from".to_string(), format!("{x},{y}")]);
                }
                if let Some(node) = &drag.from_node {
                    args.extend(["--from-node".to_string(), node.clone()]);
                }
                if let Some([x, y]) = drag.to {
                    args.extend(["--to".to_string(), format!("{x},{y}")]);
                }
                if let Some(node) = &drag.to_node {
                    args.extend(["--to-node".to_string(), node.clone()]);
                }
                args.extend(["--steps".to_string(), drag.steps.to_string()]);
                if let Some(button) = &drag.button {
                    args.extend(["--button".to_string(), button.clone()]);
                }
                self.command(&args, true)?;
                let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                log::info!(
                    "scene_live: step=drag channel={} pane_id={pane_id} steps={}",
                    self.channel,
                    drag.steps
                );
                Ok(Some(StepDetail::Message {
                    message: format!("dragged pointer across {} (pane {pane_id})", drag.target),
                }))
            }
            Step::Focus { focus } => {
                let pane_id = self.handles.resolve(focus)?;
                self.command(&["pane".into(), "focus".into(), pane_id.to_string()], true)?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    Ok(self.json(&["pane", "list"]).ok().and_then(|value| {
                        value.as_array()?.iter().find_map(|pane| {
                            (pane.get("id").and_then(serde_json::Value::as_u64) == Some(pane_id)
                                && pane.get("focused").and_then(serde_json::Value::as_bool)
                                    == Some(true))
                            .then_some(())
                        })
                    }))
                })?;
                log::info!(
                    "scene_live: step=focus channel={} handle={} pane_id={pane_id}",
                    self.channel,
                    focus
                );
                Ok(Some(StepDetail::Message {
                    message: format!("focused {focus} (pane {pane_id})"),
                }))
            }
            Step::Close { close } => {
                let pane_id = self.handles.resolve(close)?;
                self.command(&["pane".into(), "close".into(), pane_id.to_string()], true)?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    Ok(self.json(&["pane", "list"]).ok().and_then(|value| {
                        value
                            .as_array()?
                            .iter()
                            .all(|pane| {
                                pane.get("id").and_then(serde_json::Value::as_u64) != Some(pane_id)
                            })
                            .then_some(())
                    }))
                })?;
                log::info!(
                    "scene_live: step=close channel={} handle={} pane_id={pane_id}",
                    self.channel,
                    close
                );
                Ok(Some(StepDetail::Message {
                    message: format!("closed {close} (pane {pane_id})"),
                }))
            }
            Step::WaitViewFrame { wait_view_frame } => {
                let pane_id = self.handles.resolve(&wait_view_frame.target)?;
                let _ = self.settled_state(pane_id, scene_timeout(wait_view_frame.timeout_s))?;
                Ok(None)
            }
            Step::RunSteps { .. } => {
                if let Some(pane_id) = self.last_view_pane {
                    let _ = self.settled_state(pane_id, Duration::from_secs(5))?;
                }
                Ok(None)
            }
            Step::AssertLabel { assert_label } => {
                let pane_id = resolve_live_pane_target(
                    &self.handles,
                    &assert_label.target,
                    "semantic label assertion",
                )?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    let state = self.pane_state(pane_id)?;
                    let matched = state
                        .pointer("/semantic/nodes")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|nodes| {
                            nodes.iter().any(|node| {
                                node.get("label").and_then(serde_json::Value::as_str)
                                    == Some(assert_label.expected_label())
                                    || node.get("value").and_then(serde_json::Value::as_str)
                                        == Some(assert_label.expected_label())
                            })
                        });
                    if matched {
                        return Ok(Some(Some(StepDetail::LabelMatched {
                            target: assert_label.target.clone(),
                            pane_id: Some(pane_id),
                            label: assert_label.label.clone(),
                        })));
                    }
                    Ok(None)
                })
                .map_err(|error| {
                    if error.code == "eventual_timeout" {
                        SceneError::new(
                            "label_not_found",
                            format!(
                                "assert_label: {:?} not found in live pane {}",
                                assert_label.expected_label(),
                                pane_id
                            ),
                        )
                    } else {
                        error
                    }
                })
            }
            Step::Assert { assert } => self.check_eventually(assert).map(|()| None),
            Step::Expect { expect } => self.expect(expect),
            Step::Shot { shot } => self.capture_shot(shot, shots),
            Step::AgentChildren { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "agent_children is a headless fixture",
            )),
            Step::ChessApproval { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "chess_approval is a headless scene verb",
            )),
            Step::SwitchContext { switch_context } => {
                let contexts = self.json(&["context", "list"])?;
                let entries = contexts.as_array().ok_or_else(|| {
                    SceneError::new("live_json_invalid", "context list did not return an array")
                })?;
                let context = entries.get(*switch_context).ok_or_else(|| {
                    SceneError::new(
                        "invalid_context",
                        format!(
                            "switch_context {}: only {} contexts exist",
                            switch_context,
                            entries.len()
                        ),
                    )
                })?;
                let context_id = context
                    .get("context_id")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        SceneError::new("live_json_invalid", "context entry has no context_id")
                    })?;
                self.command(
                    &["context".into(), "zoom".into(), context_id.to_string()],
                    true,
                )?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    Ok(self.json(&["context", "list"]).ok().and_then(|value| {
                        value
                            .as_array()?
                            .iter()
                            .find(|entry| {
                                entry.get("context_id").and_then(serde_json::Value::as_u64)
                                    == Some(context_id)
                            })
                            .and_then(|entry| {
                                entry.get("is_active").and_then(serde_json::Value::as_bool)
                            })
                            .filter(|active| *active)
                    }))
                })?;
                Ok(None)
            }
            Step::PushToSubcontext { push_to_subcontext } => {
                let pane_id = live_focused_pane_id(&self.json(&["pane", "list"])?)?;
                let before = self
                    .json(&["context", "list"])?
                    .as_array()
                    .map(Vec::len)
                    .unwrap_or(0);
                self.command(
                    &[
                        "context".into(),
                        "push".into(),
                        push_to_subcontext.clone(),
                        "--pane-id".into(),
                        pane_id.to_string(),
                    ],
                    true,
                )?;
                poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
                    Ok(self
                        .json(&["context", "list"])
                        .ok()
                        .and_then(|value| (value.as_array()?.len() > before).then_some(())))
                })?;
                Ok(None)
            }
            Step::Sidebar { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "sidebar mutation has no sanctioned live CLI/IPC command",
            )),
            Step::SeedWorkspace { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_workspace is headless-only",
            )),
            Step::SeedNotification { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_notification is headless-only; live scenes must notify through a plugin",
            )),
            Step::SeedAgentDashboard { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_agent_dashboard is headless-only",
            )),
            Step::SeedFailedAgent { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_failed_agent is headless-only",
            )),
            Step::SeedPaneSubscription { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_pane_subscription is headless-only",
            )),
            Step::SeedPaneSendTimeout { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_pane_send_timeout is headless-only",
            )),
            Step::WaitNotesIndex { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "wait_notes_index is headless-only; live hosts do not expose index readiness",
            )),
            Step::SeedCliOperationApproval { .. } => Err(SceneError::new(
                "unsupported_live_verb",
                "seed_cli_operation_approval is headless-only",
            )),
        }
    }

    fn host_state(&self) -> HostState {
        let panes = self
            .json(&["pane", "list"])
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let contexts = self.json(&["context", "list"]).ok();
        let context_count = live_context_count(contexts.as_ref(), &panes);
        let window_count = panes
            .iter()
            .filter_map(|pane| pane.get("window_id").and_then(serde_json::Value::as_u64))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        HostState {
            context_count,
            window_count,
            pane_count: panes.len(),
            portal_count: panes
                .iter()
                .filter(|pane| {
                    pane.get("type").and_then(serde_json::Value::as_str) == Some("portal")
                })
                .count(),
            sidebar: false,
        }
    }

    fn plugin_state(&self) -> Option<PluginState> {
        let pane_id = self.last_view_pane?;
        let tree = self.pane_state(pane_id).ok()?;
        let lifecycle = tree
            .get("lifecycle")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unavailable")
            .to_string();
        Some(PluginState {
            pane_id,
            lifecycle,
            tree,
        })
    }

    fn check(&self, spec: &AssertSpec) -> Result<(), SceneError> {
        if spec.layout_valid.is_some() || !spec.layout_surfaces.is_empty() {
            return Err(SceneError::new(
                "unsupported_live_verb",
                "layout reports are not exposed by live host IPC",
            ));
        }
        if spec.sidebar.is_some() {
            return Err(SceneError::new(
                "unsupported_live_assertion",
                "sidebar state is not exposed by the live pane metadata API",
            ));
        }
        if spec.ui_scale.is_some() {
            return Err(SceneError::new(
                "unsupported_live_assertion",
                "ui_scale is not exposed by the live pane metadata API",
            ));
        }
        let host = self.host_state();
        let mut failures = Vec::new();
        if let Some(expected) = spec
            .pane_count
            .filter(|expected| *expected != host.pane_count)
        {
            failures.push(format!(
                "pane_count: expected {expected}, got {}",
                host.pane_count
            ));
        }
        if let Some(expected) = spec.context_pane_count {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert context_pane_count requires target",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let actual = live_context_pane_count(&self.json(&["pane", "list"])?, pane_id)?;
            if actual != expected {
                failures.push(format!(
                    "context_pane_count: expected {expected}, got {actual}"
                ));
            }
        }
        if let Some(expected) = spec
            .window_count
            .filter(|expected| *expected != host.window_count)
        {
            failures.push(format!(
                "window_count: expected {expected}, got {}",
                host.window_count
            ));
        }
        if let Some(expected) = spec
            .context_count
            .filter(|expected| *expected != host.context_count)
        {
            failures.push(format!(
                "context_count: expected {expected}, got {}",
                host.context_count
            ));
        }
        if let Some(expected) = spec.focused {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert focused requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let panes = self.json(&["pane", "list"])?;
            let actual = panes.as_array().and_then(|entries| {
                entries.iter().find_map(|pane| {
                    (pane.get("id").and_then(serde_json::Value::as_u64) == Some(pane_id))
                        .then(|| pane.get("focused").and_then(serde_json::Value::as_bool))
                        .flatten()
                })
            });
            if actual != Some(expected) {
                failures.push(format!(
                    "focused: expected {expected}, got {}",
                    actual.map_or_else(|| "unavailable".to_string(), |value| value.to_string())
                ));
            }
        }
        if let Some(expected) = spec.exists {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert exists requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let panes = self.json(&["pane", "list"])?;
            let actual = panes.as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|pane| pane.get("id").and_then(serde_json::Value::as_u64) == Some(pane_id))
            });
            if actual != expected {
                failures.push(format!("exists: expected {expected}, got {actual}"));
            }
        }
        if spec.lifecycle.is_some()
            || spec.tree_contains.is_some()
            || spec.fit.is_some()
            || spec.aspect.is_some()
        {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert lifecycle/tree_contains requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let state = self.pane_state(pane_id)?;
            if let Some(expected) = &spec.lifecycle {
                let actual = state
                    .get("lifecycle")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unavailable");
                if actual != expected {
                    failures.push(format!("lifecycle: expected {expected}, got {actual}"));
                }
            }
            if let Some(needle) = &spec.tree_contains {
                if !state.to_string().contains(needle) {
                    failures.push(format!(
                        "tree_contains: {needle:?} not found in plugin tree"
                    ));
                }
            }
            geometry_failures(spec, &state, &mut failures);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SceneError::new("assertion_failed", failures.join("; ")))
        }
    }

    fn check_eventually(&self, spec: &AssertSpec) -> Result<(), SceneError> {
        poll_live_until(Duration::from_secs(5), LIVE_POLL_INTERVAL, |_| {
            Ok(self.check(spec).ok())
        })
    }

    fn expect(&mut self, spec: &ExpectSpec) -> Result<Option<StepDetail>, SceneError> {
        if spec.event_stream.is_some() || spec.event_payload_contains.is_some() {
            return Err(SceneError::new(
                "unsupported_live_verb",
                "event expectations are headless-only — the installed host exposes no \
                 sanctioned event-query seam yet",
            ));
        }
        let pane_id = self.handles.resolve(&spec.target)?;
        let before = self.pane_state(pane_id)?;
        if let Some(key) = &spec.after_key {
            self.command(
                &[
                    "pane".into(),
                    "key".into(),
                    pane_id.to_string(),
                    key.clone(),
                ],
                true,
            )?;
        }
        if let Some(text) = &spec.after_text {
            self.command(
                &[
                    "pane".into(),
                    "send".into(),
                    pane_id.to_string(),
                    text.clone(),
                ],
                true,
            )?;
        }
        let mut history = Vec::new();
        let result = poll_live_until(
            scene_timeout(spec.timeout_s),
            LIVE_POLL_INTERVAL,
            |elapsed| {
                let state = self.pane_state(pane_id)?;
                history.push(PollSample {
                    timestamp_ms: elapsed.as_millis(),
                    observed: state.clone(),
                });
                let changed = spec
                    .node_changes
                    .as_ref()
                    .is_none_or(|needle| state.to_string().contains(needle) && state != before);
                let contains = spec
                    .tree_contains
                    .as_ref()
                    .is_none_or(|needle| state.to_string().contains(needle));
                if changed && contains && notes_expectations_match(spec, &state) {
                    return Ok(Some(()));
                }
                Ok(None)
            },
        );
        match result {
            Ok(()) => Ok(None),
            Err(error) if error.code == "eventual_timeout" => Err(SceneError::new(
                if spec.after_key.is_some() || spec.after_text.is_some() {
                    "input_no_effect"
                } else {
                    "eventual_timeout"
                },
                format!(
                    "expect target '{}' did not satisfy semantic predicate; before={before}",
                    spec.target
                ),
            )
            .with_poll_history(history)),
            Err(error) => Err(error),
        }
    }
}

fn geometry_failures(spec: &AssertSpec, tree: &serde_json::Value, failures: &mut Vec<String>) {
    if spec.fit.is_none() && spec.aspect.is_none() {
        return;
    }
    let Some(nodes) = tree
        .pointer("/semantic/nodes")
        .and_then(serde_json::Value::as_array)
    else {
        failures.push("geometry: semantic tree unavailable".into());
        return;
    };
    let Some(canvas) = nodes
        .iter()
        .find(|node| node.get("role").and_then(serde_json::Value::as_str) == Some("canvas"))
    else {
        failures.push("geometry: no canvas semantic node".into());
        return;
    };
    let value = canvas
        .get("value")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if let Some(expected) = spec.fit.as_deref() {
        let actual = value.split("fit=").nth(1).unwrap_or("missing");
        if actual != expected {
            failures.push(format!("fit: expected {expected}, got {actual}"));
        }
    }
    if let Some([aw, ah]) = spec.aspect {
        let matched = canvas
            .get("canvas_commands")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|commands| {
                commands
                    .iter()
                    .filter_map(|command| {
                        let w = command.get("width")?.as_f64()?;
                        let h = command.get("height")?.as_f64()?;
                        (w > 0.0 && h > 0.0).then_some((w / h - aw / ah).abs() <= 0.03)
                    })
                    .any(|matches| matches)
            });
        if !matched {
            failures.push(format!(
                "aspect: expected {aw}:{ah}, no committed canvas command matched"
            ));
        }
    }
}

impl Drop for LiveBackend {
    fn drop(&mut self) {
        if self.owned_host {
            self.teardown();
        }
    }
}

fn run_live_scene(scene_path: &Path, out_dir: &Path, no_shots: bool) -> SceneReport {
    let scene_name = scene_path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| scene_path.display().to_string());
    let raw = match std::fs::read_to_string(scene_path) {
        Ok(raw) => raw,
        Err(error) => {
            return live_failed_report(
                scene_name,
                None,
                SceneError::new(
                    "scene_read",
                    format!("read {}: {error}", scene_path.display()),
                ),
            )
        }
    };
    let (raw, _tmp_guard) = match expand_scene_tmp(raw) {
        Ok(expanded) => expanded,
        Err(error) => return live_failed_report(scene_name, None, error),
    };
    let scene: Scene = match toml::from_str(&raw) {
        Ok(scene) => scene,
        Err(error) => {
            return live_failed_report(
                scene_name,
                None,
                SceneError::new(
                    "scene_parse",
                    format!("parse {}: {error}", scene_path.display()),
                ),
            )
        }
    };
    if let Err(error) = scene.reject_repository_root_cwd() {
        return live_failed_report(scene_name, std::env::var("PLEXI_SCENE_CHANNEL").ok(), error);
    }
    if !scene.scales.is_empty() || !scene.themes.is_empty() || !scene.reduced_motion.is_empty() {
        return live_failed_report(scene_name, std::env::var("PLEXI_SCENE_CHANNEL").ok(), SceneError::new("unsupported_live_verb", "layout matrices require the headless backend; installed zoom/theme must be validated independently"));
    }
    if scene.core_only {
        return live_failed_report(scene_name, std::env::var("PLEXI_SCENE_CHANNEL").ok(), SceneError::new("unsupported_live_verb", "core_only scene startup is headless-only; configure the installed profile explicitly"));
    }
    if scene.picker_script.is_some() {
        return live_failed_report(
            scene_name,
            std::env::var("PLEXI_SCENE_CHANNEL").ok(),
            SceneError::new(
                "unsupported_live_verb",
                format!(
                    "picker_script is headless-only. Launch a numbered PR host with {} to script live picks.",
                    crate::config::test_hooks::PICKER_SCRIPT
                ),
            ),
        );
    }
    if let Err(error) = std::fs::create_dir_all(out_dir) {
        return live_failed_report(
            scene_name,
            std::env::var("PLEXI_SCENE_CHANNEL").ok(),
            SceneError::new(
                "scene_out_dir",
                format!("create {}: {error}", out_dir.display()),
            ),
        );
    }
    let mut backend = match LiveBackend::from_env(out_dir, no_shots) {
        Ok(backend) => backend,
        Err(error) => {
            return live_failed_report(scene_name, std::env::var("PLEXI_SCENE_CHANNEL").ok(), error)
        }
    };
    let channel = backend.channel.clone();
    let mut steps = Vec::new();
    let mut shots = Vec::new();
    let start_error = backend.start_or_attach().err();
    let mut passed = start_error.is_none();
    if passed {
        for (index, step) in scene.steps.iter().enumerate() {
            match backend.exec(step, &mut shots) {
                Ok(detail) => steps.push(StepResult {
                    index,
                    step: step_label(step),
                    ok: true,
                    detail,
                    error: None,
                    failure_bundle: None,
                }),
                Err(error) => {
                    let bundle = write_failure_bundle(
                        out_dir,
                        &scene_name,
                        index,
                        "live",
                        &error,
                        backend.plugin_state(),
                        None,
                    );
                    if let Some(pane_id) = backend.last_view_pane {
                        let screenshot = PathBuf::from(&bundle).join("screenshot.png");
                        let _ = backend.command(
                            &[
                                "host".into(),
                                "screenshot".into(),
                                "--pane".into(),
                                pane_id.to_string(),
                                "--output".into(),
                                screenshot.to_string_lossy().into_owned(),
                            ],
                            true,
                        );
                    }
                    steps.push(StepResult {
                        index,
                        step: step_label(step),
                        ok: false,
                        detail: None,
                        error: Some(error),
                        failure_bundle: Some(bundle),
                    });
                    passed = false;
                    break;
                }
            }
        }
    } else {
        steps.push(StepResult {
            index: 0,
            step: "live_start".to_string(),
            ok: false,
            detail: None,
            error: start_error,
            failure_bundle: None,
        });
    }
    let handles = backend.handles.report();
    let host = backend.host_state();
    let app = backend.plugin_state();
    backend.teardown();
    passed &= backend.teardown.ok;
    let failure_bundle = steps.iter().find_map(|step| step.failure_bundle.clone());
    let report = SceneReport {
        schema_version: SCENE_REPORT_SCHEMA_VERSION,
        backend: "live".to_string(),
        channel,
        scene: scene_name.clone(),
        passed,
        steps,
        shots,
        handles,
        host,
        app,
        teardown: backend.teardown.clone(),
        failure_bundle,
    };
    if let Err(error) = std::fs::create_dir_all(out_dir).and_then(|()| {
        std::fs::write(
            out_dir.join(format!("{scene_name}.json")),
            serde_json::to_vec_pretty(&report).unwrap_or_default(),
        )
    }) {
        log::warn!("scene_live: failed to write report: {error}");
    }
    report
}

fn live_failed_report(scene: String, channel: Option<String>, error: SceneError) -> SceneReport {
    let mut report = failed_report(scene, error);
    report.backend = "live".to_string();
    report.channel = channel.unwrap_or_else(|| "unconfigured".to_string());
    report.teardown = TeardownResult {
        attempted: false,
        ok: true,
        detail: "host_not_started".to_string(),
    };
    report
}

fn step_label(step: &Step) -> String {
    match step {
        Step::ClearSeed { .. } => "clear_seed".to_string(),
        Step::Open { open } => format!("open {} as {}", open.target_kind(), open.handle()),
        Step::Text { text } => format!(
            "text {} ({} chars)",
            text.target,
            text.value.chars().count()
        ),
        Step::Paste { paste } => format!(
            "paste {} ({} chars)",
            paste.target,
            paste.value.chars().count()
        ),
        Step::Key { key } => format!("key {} {}", key.target, key.value),
        Step::DropFile { drop_file } => format!("drop_file {}", drop_file.target),
        Step::Drag { drag } => format!("drag {} ({} steps)", drag.target, drag.steps),
        Step::Focus { focus } => format!("focus {focus}"),
        Step::Close { close } => format!("close {close}"),
        Step::Sidebar { sidebar } => format!("sidebar {sidebar}"),
        Step::SeedWorkspace { seed_workspace } => format!("seed_workspace {seed_workspace}"),
        Step::SeedNotification { seed_notification } => {
            format!("seed_notification {:?}", seed_notification.title)
        }
        Step::SeedAgentDashboard {
            seed_agent_dashboard,
        } => format!("seed_agent_dashboard {seed_agent_dashboard}"),
        Step::SeedFailedAgent { seed_failed_agent } => {
            format!("seed_failed_agent {seed_failed_agent}")
        }
        Step::SeedPaneSubscription {
            seed_pane_subscription,
        } => format!("seed_pane_subscription {seed_pane_subscription}"),
        Step::SeedPaneSendTimeout {
            seed_pane_send_timeout,
        } => format!("seed_pane_send_timeout {seed_pane_send_timeout}"),
        Step::SeedCliOperationApproval {
            seed_cli_operation_approval,
        } => format!("seed_cli_operation_approval {seed_cli_operation_approval}"),
        Step::SwitchContext { switch_context } => format!("switch_context {switch_context}"),
        Step::PushToSubcontext { push_to_subcontext } => {
            format!("push_to_subcontext {push_to_subcontext}")
        }
        Step::WaitViewFrame { wait_view_frame } => {
            format!(
                "wait_view_frame {} {}s",
                wait_view_frame.target, wait_view_frame.timeout_s
            )
        }
        Step::WaitNotesIndex { wait_notes_index } => {
            format!("wait_notes_index {wait_notes_index}s")
        }
        Step::RunSteps { run_steps } => format!("run_steps {run_steps}"),
        Step::Assert { .. } => "assert".to_string(),
        Step::Expect { .. } => "expect".to_string(),
        Step::AssertLabel { assert_label } => {
            format!(
                "assert_label {} {:?}",
                assert_label.target,
                assert_label.expected_label()
            )
        }
        Step::Shot { shot } => format!("shot {shot}"),
        Step::AgentChildren { agent_children } => format!("agent_children {agent_children}"),
        Step::ChessApproval { chess_approval } => {
            format!("chess_approval {}", chess_approval.phase)
        }
    }
}

/// Resolve a scene-relative path: absolute stays as-is, relative is joined to
/// the repo root (`CARGO_MANIFEST_DIR`).
fn resolve(path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(p)
    }
}

/// Grants the scene's listed manifest capabilities to a headless process
/// fixture in the in-process test profile, keyed the way a path launch
/// materializes them (manifest id, plugin directory as workspace). Only ids
/// the manifest declares are accepted, so a scene cannot widen a plugin.
fn preapprove_process_scene_grants(plugin_dir: &Path, grants: &[String]) -> Result<(), String> {
    if grants.is_empty() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(plugin_dir.join("manifest.toml"))
        .map_err(|error| format!("read {}/manifest.toml: {error}", plugin_dir.display()))?;
    let manifest = crate::app::registry::PluginManifest::parse(&raw)
        .map_err(|error| format!("{}: {error}", plugin_dir.display()))?;
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
        .map_err(|error| format!("open the test profile's grant store: {error}"))?;
    let package = crate::app::registry::resolve_plugin_dir(plugin_dir).and_then(|resolved| {
        crate::host::plugin_admission::package_key(&resolved).map_err(|r| r.to_string())
    })?;
    for capability_id in grants {
        if !manifest
            .plugin
            .capabilities
            .capabilities
            .iter()
            .any(|declared| declared == capability_id)
        {
            return Err(format!(
                "grant {capability_id:?} is not declared by plugin {}",
                manifest.plugin.id
            ));
        }
        // A Python consent capability is admitted per use by an exact
        // broker grant, the one "Always allow" stores (stint 1489).
        match crate::host::wasm_python::consent_grant_resource(
            capability_id,
            &manifest.plugin.capabilities.allowed_hosts,
        ) {
            Some(resource_id) => {
                monitor
                    .remember_plugin_capability(
                        &manifest.plugin.id,
                        &package,
                        plugin_dir,
                        capability_id,
                        resource_id,
                    )
                    .map_err(|error| format!("grant {capability_id:?}: {error}"))?;
            }
            None => monitor.grant_capability_id(
                crate::broker::consent::DecisionEvidence::for_test("scene", "grant")
                .admit("scene", "grant")
                .expect("the fixture evidence covers itself"),
                &manifest.plugin.id,
                &package,
                plugin_dir,
                capability_id,
                crate::broker::Decision::Allow,
            )?,
        }
    }
    log::info!(
        "scene: preapproved process grants plugin={} grants={grants:?}",
        manifest.plugin.id
    );
    Ok(())
}

/// Seeds the in-process test profile's grant store with Allow rows for a
/// headless scene fixture's raw-WASM imports so the scene never stalls on an
/// unanswerable capability review. Enforcement reads that store. The legacy
/// `permissions.toml` write stays so a later import of a fresh profile sees
/// the same rows. Headless only: the in-process host and this call share the
/// same (test-isolated) profile. The live backend cannot use this — a
/// `#[cfg(test)]` binary is walled off from real channel profiles
/// (`assert_test_profile_is_isolated`) — so it pre-approves through the real
/// channel binary with `plexi plugin trust` instead.
fn preapprove_wasm_scene_grants(wasm_path: &Path) -> Result<(), String> {
    let plugin_id = wasm_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wasm");
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let grants = crate::host::wasm_view::WasmView::inspect_required_grants(wasm_path)
        .map_err(|e| format!("inspect {}: {e}", wasm_path.display()))?;
    let config_dir = crate::config::config_dir();
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(&config_dir).unwrap();
    let package = crate::app::registry::resolve_component(wasm_path)
        .and_then(|resolved| {
            crate::host::plugin_admission::package_key(&resolved).map_err(|r| r.to_string())
        })?;
    // Link-time host-interface grants (state/pipes/gpu/audio) come from the
    // component's imports. `fs.pick` is not an import — it gates the picker
    // effect at runtime — so preapprove it unconditionally: a scene never opens
    // a real dialog (the scripted picker override / `PLEXI_PICKER_SCRIPT`
    // always answers it), and the pick itself is what grants concrete fs paths.
    // Without this, a fixture driving the file picker would stall on an
    // unanswerable capability prompt.
    for capability_id in grants
        .capability_ids()
        .into_iter()
        .chain(std::iter::once("fs.pick".to_string()))
    {
        monitor.grant_capability_id(
            crate::broker::consent::DecisionEvidence::for_test("scene", "grant")
                .admit("scene", "grant")
                .expect("the fixture evidence covers itself"),
            plugin_id,
            &package,
            &workspace_root,
            &capability_id,
            crate::broker::Decision::Allow,
        )?;
    }
    log::info!(
        "scene: preapproved raw wasm grants plugin={} path={} workspace={}",
        plugin_id,
        wasm_path.display(),
        workspace_root.display()
    );
    Ok(())
}

impl HeadlessBackend {
    fn exec(
        &mut self,
        step: &Step,
        shots: &mut Vec<String>,
    ) -> Result<Option<StepDetail>, SceneError> {
        match step {
            Step::ClearSeed { clear_seed } => {
                let pane_count = self.h.with_app(|app| {
                    app.windows
                        .iter()
                        .map(|window| window.panes.len())
                        .sum::<usize>()
                });
                if !clear_seed || pane_count != 0 || !self.handles.by_name.is_empty() {
                    return Err(SceneError::new(
                        "unsafe_seed_clear",
                        "headless clear_seed requires a fresh empty scene",
                    ));
                }
                Ok(Some(StepDetail::Message {
                    message: "headless host already empty".into(),
                }))
            }
            Step::Open { open } => {
                let handle = open.handle();
                self.handles.ensure_available(handle)?;
                let pane_id = match open {
                    OpenSpec::Bundled { id, args, .. } => {
                        let workspace = self.h.workspace_root().to_path_buf();
                        self.h.with_app_mut(|app| {
                            crate::testing::open_bundled_view(app, id, args, workspace)
                        })
                    }
                    OpenSpec::Process {
                        path, args, grants, ..
                    } => {
                        let path = resolve(path);
                        preapprove_process_scene_grants(&path, grants).map_err(|message| {
                            SceneError::new("process_preapproval_failed", message)
                        })?;
                        self.h
                            .open_target(crate::ui_tests::HarnessOpenTarget::Process {
                                path: &path,
                                args,
                            })
                    }
                    OpenSpec::Wasm { path, args, .. } => {
                        let path = resolve(path);
                        preapprove_wasm_scene_grants(&path).map_err(|message| {
                            SceneError::new("wasm_preapproval_failed", message)
                        })?;
                        self.h
                            .open_target(crate::ui_tests::HarnessOpenTarget::Wasm {
                                path: &path,
                                args,
                            })
                    }
                    OpenSpec::Builtin { id, cwd, args, .. } => {
                        let cwd = cwd
                            .as_deref()
                            .map(resolve)
                            .unwrap_or_else(|| self.h.workspace_root().to_path_buf());
                        self.h
                            .open_target(crate::ui_tests::HarnessOpenTarget::Builtin {
                                id,
                                cwd: &cwd,
                                args,
                            })
                    }
                }
                .map_err(|message| SceneError::new("open_failed", message))?;
                self.handles.bind(handle, pane_id)?;
                self.last_view_pane = Some(pane_id);
                self.h.step();
                log::info!(
                    "scene: open kind={} handle={} pane_id={pane_id}",
                    open.target_kind(),
                    handle
                );
                Ok(Some(StepDetail::Opened {
                    target_kind: open.target_kind().to_string(),
                    handle: handle.to_string(),
                    pane_id,
                }))
            }
            Step::Text { text } => {
                let target = self.handles.resolve_input(&text.target)?;
                let pane_id = self.focus_target(target)?;
                self.h
                    .harness()
                    .input_mut()
                    .events
                    .push(egui::Event::Text(text.value.clone()));
                self.h.step();
                let length = text.value.chars().count();
                log::info!(
                    "scene: text target={} pane_id={pane_id:?} length={length}",
                    text.target
                );
                Ok(Some(StepDetail::TextInput {
                    target: text.target.clone(),
                    pane_id,
                    length,
                }))
            }
            Step::Paste { paste } => {
                let target = self.handles.resolve_input(&paste.target)?;
                let pane_id = self.focus_target(target)?;
                self.h
                    .harness()
                    .input_mut()
                    .events
                    .push(egui::Event::Paste(paste.value.clone()));
                self.h.step();
                let length = paste.value.chars().count();
                log::info!(
                    "scene: paste target={} pane_id={pane_id:?} length={length}",
                    paste.target
                );
                Ok(Some(StepDetail::TextInput {
                    target: paste.target.clone(),
                    pane_id,
                    length,
                }))
            }
            Step::Key { key } => {
                // Bare printable character — not a named key or modifier chord.
                // Live Plexi delivers these via egui::Event::Text, not Event::Key
                // (the host suppresses Event::Key for printable chars to avoid
                // double-dispatch, relying on Event::Text for OS-resolved chars).
                // Mirror that path here so scene injection reaches the plugin the
                // same way a real keypress does.
                //
                // A single non-control character is unambiguously a bare key:
                // named keys ("enter", "left") and chords ("ctrl+z") are always
                // multi-character. No `+`-prefix check needed — a literal `+`
                // key has len == 1 and must take the Event::Text path.
                let target = self.handles.resolve_input(&key.target)?;
                let pane_id = self.focus_target(target)?;
                let mut key_chars = key.value.chars();
                let is_bare_printable = key_chars
                    .next()
                    .is_some_and(|character| !character.is_control())
                    && key_chars.next().is_none();
                if is_bare_printable {
                    self.h
                        .harness()
                        .input_mut()
                        .events
                        .push(egui::Event::Text(key.value.clone()));
                } else {
                    let (modifiers, k) = parse_key(&key.value)
                        .map_err(|message| SceneError::new("invalid_key", message))?;
                    self.h.harness().key_press_modifiers(modifiers, k);
                }
                self.h.step();
                log::info!(
                    "scene: key target={} pane_id={pane_id:?} value={}",
                    key.target,
                    key.value
                );
                Ok(Some(StepDetail::KeyInput {
                    target: key.target.clone(),
                    pane_id,
                    value: key.value.clone(),
                }))
            }
            Step::DropFile { drop_file } => {
                // A `host` target delivers a raw window drop through the same
                // egui input the OS uses, so host overlays (QuickNote) receive
                // it without a pane. Pane targets keep the IPC path.
                if let InputTarget::Host = self.handles.resolve_input(&drop_file.target)? {
                    if drop_file.expect_rejected {
                        return Err(SceneError::new(
                            "unsupported_scene_target",
                            "a host file drop cannot observe rejection",
                        ));
                    }
                    self.h
                        .harness()
                        .input_mut()
                        .dropped_files
                        .push(egui::DroppedFile {
                            path: Some(resolve(&drop_file.value)),
                            ..Default::default()
                        });
                    self.h.step();
                    return Ok(Some(StepDetail::Message {
                        message: "dropped file onto host".to_string(),
                    }));
                }
                let pane_id = self.handles.resolve(&drop_file.target)?;
                let response = crate::rpc::InProcessReply::open("scene-drop", || {});
                self.h.with_app_mut(|app| {
                    app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::DropFile {
                        pane_id,
                        path_or_url: drop_file.value.clone(),
                        response_file: response.token().to_string(),
                    })
                });
                self.h.step();
                let bytes = response.take().ok_or_else(|| {
                    SceneError::new("drop_delivery_failed", "the host did not answer")
                })?;
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| SceneError::new("drop_delivery_failed", e.to_string()))?;
                let rejected = value.get("error").and_then(|v| v.as_str());
                match (rejected, drop_file.expect_rejected) {
                    (None, false) | (Some(_), true) => {}
                    (None, true) => {
                        return Err(SceneError::new(
                            "drop_unexpectedly_accepted",
                            "drop was accepted but the scene expected rejection",
                        ));
                    }
                    (Some(error), false) => {
                        return Err(SceneError::new("drop_rejected", error));
                    }
                }
                Ok(Some(StepDetail::Message {
                    message: format!("dropped file onto {} (pane {pane_id})", drop_file.target),
                }))
            }
            Step::Drag { drag } => {
                let pane_id = self.handles.resolve(&drag.target)?;
                let response = crate::rpc::InProcessReply::open("scene-drag", || {});
                self.h.with_app_mut(|app| {
                    app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::DragPane {
                        pane_id,
                        from: drag.from,
                        from_node: drag.from_node.clone(),
                        to: drag.to,
                        to_node: drag.to_node.clone(),
                        steps: Some(drag.steps),
                        button: drag.button.clone(),
                        response_file: Some(response.token().to_string()),
                    })
                });
                self.h.step();
                let bytes = response.take().ok_or_else(|| {
                    SceneError::new("drag_delivery_failed", "the host did not answer")
                })?;
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| SceneError::new("drag_delivery_failed", e.to_string()))?;
                if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
                    return Err(SceneError::new("drag_rejected", error));
                }
                // Deliver the whole press → moves → release schedule (one
                // frame each) plus settling frames for the guest round trip.
                self.h.run_steps(drag.steps as usize + 4);
                log::info!(
                    "scene: drag target={} pane_id={pane_id} steps={}",
                    drag.target,
                    drag.steps
                );
                Ok(Some(StepDetail::Message {
                    message: format!("dragged pointer across {} (pane {pane_id})", drag.target),
                }))
            }
            Step::Focus { focus } => {
                let pane_id = self.handles.resolve(focus)?;
                self.h
                    .focus_pane(pane_id)
                    .map_err(|message| SceneError::new("focus_failed", message))?;
                // Focus changes can invalidate pane rectangles for the current
                // frame; settle one render and one post-layout frame before a
                // following assertion or screenshot observes the host.
                self.h.run_steps(2);
                log::info!("scene: focus handle={focus} pane_id={pane_id}");
                Ok(Some(StepDetail::Message {
                    message: format!("focused {focus} (pane {pane_id})"),
                }))
            }
            Step::Close { close } => {
                let pane_id = self.handles.resolve(close)?;
                self.h
                    .close_pane(pane_id)
                    .map_err(|message| SceneError::new("close_failed", message))?;
                // Closing rewrites the tile tree before egui recomputes the
                // surviving pane rect. Settle both phases so an immediately
                // following shot cannot capture the transient old clip rect.
                self.h.run_steps(2);
                log::info!("scene: close handle={close} pane_id={pane_id}");
                Ok(Some(StepDetail::Message {
                    message: format!("closed {close} (pane {pane_id})"),
                }))
            }
            Step::Sidebar { sidebar } => {
                let v = *sidebar;
                self.h.with_app_mut(|app| app.sidebar_visible = v);
                self.h.step();
                Ok(None)
            }
            Step::SeedWorkspace { seed_workspace } => {
                if *seed_workspace {
                    let root = self.h.workspace_root().to_path_buf();
                    std::fs::create_dir_all(root.join(crate::config::workspace_channel_dir()))
                        .map_err(|error| SceneError::new("seed_workspace", error.to_string()))?;
                    self.h.with_app_mut(|app| {
                        app.router.get_mut(app.router.active_idx()).root = root.clone();
                        app.windows[app.active_window].path = root;
                    });
                    self.h.step();
                }
                Ok(None)
            }
            Step::SeedNotification { seed_notification } => {
                // Deliberately bypasses `enqueue_notification`: this is a
                // screenshot fixture, not a notification surface. It force-opens
                // the modal so scenes can photograph it.
                let title = seed_notification.title.clone();
                let body = seed_notification.body.clone();
                let required = seed_notification.required;
                let focused_source = seed_notification.focused_source;
                let id = self.h.with_app_mut(|app| {
                    let id = format!("__scene_notification_{}", app.pending_notifications.len());
                    let sender_pane_id = if focused_source {
                        app.active_focused_pane_id().unwrap_or(0)
                    } else {
                        0
                    };
                    app.pending_notifications
                        .push(crate::app::PendingNotification {
                            notify_id: id.clone(),
                            sender_pane_id,
                            dismiss_owner_pane_id: 0,
                            source_context_id: 0,
                            source_window_id: 0,
                            title,
                            body,
                            kind: plexi_protocol::NotifyKind::Message,
                            options: Vec::new(),
                            input_prompt: None,
                            required,
                            scope: plexi_protocol::NotifyScope::Global,
                            image_inline: None,
                            image_pipe_id: None,
                            response_file: None,
                            timeout_secs: None,
                            on_dismiss: None,
                            enqueued_at: std::time::Instant::now(),
                            tombstoned: false,
                            delivery_unknown: false,
                            host_integrity: false,
                            deliver_after: None,
                        });
                    app.sync_attention_queue();
                    app.attention_queue.open = true;
                    app.sync_attention_queue_layer();
                    id
                });
                self.h.run_steps(2);
                Ok(Some(StepDetail::Message {
                    message: format!("seeded notification {id}"),
                }))
            }
            Step::SeedAgentDashboard {
                seed_agent_dashboard,
            } => {
                if !seed_agent_dashboard {
                    return Err(SceneError::new(
                        "seed_failed",
                        "seed_agent_dashboard must be true",
                    ));
                }
                let cwd = self.h.workspace_root().to_path_buf();
                self.h.with_app_mut(|app| {
                    let pane_id = app.host.alloc_pane_id();
                    let mut terminal = crate::host::pane::TerminalPane::fixture(
                        pane_id,
                        app.ctx.clone(),
                        app.pty_event_tx.clone(),
                        egui_term::BackendSettings {
                            shell: "/bin/sh".into(),
                            args: vec!["-c".into(), "sleep 300".into()],
                            working_directory: Some(cwd),
                            ..Default::default()
                        },
                        14.0,
                    )
                    .map_err(|error| {
                        log::error!("scene: could not create dashboard terminal: {error}");
                        SceneError::new(
                            "seed_failed",
                            format!("could not create dashboard terminal: {error}"),
                        )
                    })?;
                    terminal.agent_role = Some("Reviewer".into());
                    terminal.agent_harness = Some("scene-agent".into());
                    terminal.agent = Some(plexi_protocol::PaneAgentState {
                        pane_id,
                        state: plexi_protocol::AgentState::Failed,
                        agent: "scene-agent".into(),
                        detail: Some("Review command failed".into()),
                        session_id: None,
                    });
                    terminal.tail_preview =
                        Some("Review stopped; inspect output and retry.".into());
                    let window = &mut app.windows[app.active_window];
                    if window
                        .panes
                        .insert(
                            pane_id,
                            crate::host::pane::Pane::Terminal(Box::new(terminal)),
                        )
                        .is_err()
                    {
                        return Err(SceneError::new(
                            "pane_id_taken",
                            &format!("scene pane {pane_id} id is taken"),
                        ));
                    }
                    let terminal_tile = window.tree.tiles.insert_pane(pane_id);
                    window.tree.root = Some(match window.tree.root {
                        Some(root) => window.tree.tiles.insert_tab_tile(vec![root, terminal_tile]),
                        None => terminal_tile,
                    });
                    window.zoomed_pane = window.focused_pane;
                    Ok::<_, SceneError>(())
                })?;
                self.h.run_steps(2);
                Ok(None)
            }
            Step::SeedFailedAgent { seed_failed_agent } => {
                if !seed_failed_agent {
                    return Err(SceneError::new(
                        "seed_failed",
                        "seed_failed_agent must be true",
                    ));
                }
                let seeded = self.h.with_app_mut(|app| {
                    let Some(pane_id) = app.active_focused_pane_id() else {
                        return false;
                    };
                    let Some(pane) = app
                        .windows
                        .iter_mut()
                        .find_map(|w| w.panes.get_mut(&pane_id))
                    else {
                        return false;
                    };
                    if !pane.set_agent(Some(plexi_protocol::PaneAgentState {
                        pane_id,
                        state: plexi_protocol::AgentState::Failed,
                        agent: "scene-agent".into(),
                        detail: Some("Scene agent failed".into()),
                        session_id: None,
                    })) {
                        return false;
                    }
                    app.sync_attention_queue();
                    app.attention_queue.open = true;
                    app.sync_attention_queue_layer();
                    app.attention_queue
                        .items
                        .iter()
                        .any(|bar| bar.id == format!("agent-failed-{pane_id}"))
                });
                if !seeded {
                    return Err(SceneError::new(
                        "seed_failed",
                        "failed agent bar was not created",
                    ));
                }
                self.h.run_steps(2);
                Ok(None)
            }
            Step::SeedPaneSubscription {
                seed_pane_subscription,
            } => {
                if !seed_pane_subscription {
                    return Err(SceneError::new(
                        "seed_failed",
                        "seed_pane_subscription must be true",
                    ));
                }
                self.h.seed_pane_subscription();
                self.h.run_steps(2);
                Ok(None)
            }
            Step::SeedPaneSendTimeout {
                seed_pane_send_timeout,
            } => {
                if !seed_pane_send_timeout {
                    return Err(SceneError::new(
                        "seed_failed",
                        "seed_pane_send_timeout must be true",
                    ));
                }
                let (pane_id, context_id) = self.h.with_app(|app| {
                    (
                        app.active_focused_pane_id().unwrap_or(0),
                        app.windows[app.active_window].context_id,
                    )
                });
                let profile = crate::config::config_dir();
                let monitor =
                    crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
                // The sender is a live terminal holding its own authority; the
                // focused pane of a bare scene is a view with none.
                let cwd = self.h.workspace_root().to_path_buf();
                let owner = self.h.with_app_mut(|app| {
                    if let Some(owner) = app.pane_principal(pane_id) {
                        return Ok(owner);
                    }
                    let sender = app.host.alloc_pane_id();
                    let mut terminal = crate::host::pane::TerminalPane::fixture(
                        sender,
                        app.ctx.clone(),
                        app.pty_event_tx.clone(),
                        egui_term::BackendSettings {
                            shell: "/bin/sh".into(),
                            args: vec!["-c".into(), "sleep 300".into()],
                            working_directory: Some(cwd.clone()),
                            ..Default::default()
                        },
                        14.0,
                    )
                    .map_err(|error| {
                        SceneError::new(
                            "seed_failed",
                            format!("could not create the sending terminal: {error}"),
                        )
                    })?;
                    terminal.replace_grant_for_test(
                        crate::broker::pane_authority::PaneAuthority::for_test(
                            sender,
                            crate::broker::pane_authority::Ceiling::Baseline,
                            context_id,
                            cwd,
                        ),
                    );
                    app.windows[app.active_window]
                        .panes
                        .insert(sender, crate::host::pane::Pane::Terminal(Box::new(terminal)))
                        .map_err(|_| {
                            SceneError::new("pane_id_taken", format!("scene pane {sender} id is taken"))
                        })?;
                    // A tile outside the layout keeps the screenshot as it was
                    // while the host can still find the sender.
                    let _outside_layout = app.windows[app.active_window].tree.tiles.insert_pane(sender);
                    app.pane_principal(sender)
                        .ok_or_else(|| SceneError::new("seed_failed", "terminal has no authority"))
                })?;
                let admitted = monitor.admit(crate::broker::gate::AdmitRequest {
                    call_id: "pane-send",
                    tool: "pane.send",
                    input_json: r#"{"pane_id":42,"operation_id":"scene-retry"}"#,
                    principal: &crate::broker::principal::Principal::Pane(owner.clone()),
                    actor_scope: crate::broker::ActorScope::Workspace,
                    trust_origin: "host",
                    workspace_root: &profile,
                    package_id: "",
                    instance_id: 0,
                    context_id,
                    target_type: crate::broker::TargetType::Capability,
                });
                let crate::broker::gate::Admission::Required { pending_request_id } = admitted
                else {
                    return Err(SceneError::new(
                        "seed_failed",
                        "expected an approval request",
                    ));
                };
                monitor
                    .detach_pane_send_waiter(&owner, "scene-retry", &pending_request_id)
                    .map_err(|error| SceneError::new("seed_failed", error))?;
                self.seeded_approval = Some((profile, pending_request_id));
                self.h.with_app_mut(|app| {
                    app.sync_attention_queue();
                    app.attention_queue.open = true;
                    app.sync_attention_queue_layer();
                });
                self.h.run_steps(2);
                Ok(Some(StepDetail::Message {
                    message: "seeded timed-out pane send".to_string(),
                }))
            }
            Step::SeedCliOperationApproval {
                seed_cli_operation_approval,
            } => {
                if !seed_cli_operation_approval {
                    return Err(SceneError::new(
                        "seed_failed",
                        "seed_cli_operation_approval must be true",
                    ));
                }
                let context_id = self
                    .h
                    .with_app(|app| app.windows[app.active_window].context_id);
                let profile = crate::config::config_dir();
                let monitor =
                    crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
                let authority = crate::app::cli_operation::AuthorityDecl {
                    mode: crate::app::cli_operation::OperationMode::Mutate,
                    fs_read: vec!["workspace".into()],
                    fs_write: vec!["workspace/.stint".into()],
                    net_hosts: Vec::new(),
                };
                let argv: Vec<std::ffi::OsString> =
                    ["set", "--priority=p1", "--", "1175"].map(Into::into).to_vec();
                let ask = crate::host::cli_ops::service::Disclosure {
                    operation_id: "task.set_priority",
                    mode: authority.mode,
                    executable: std::path::Path::new("/Users/demo/.cargo/bin/stint"),
                    executable_sha256: "9f2c41ab07e35d1c8a6e",
                    argv: &argv,
                    authority: &authority,
                    changed_since_approval: false,
                }
                .ask();
                let admitted = monitor.admit_cli_operation(crate::broker::gate::AdmitRequest {
                    call_id: "scene-cli-operation",
                    tool: "cli.op.mutate",
                    input_json: r#"{"cli_operation_id":"task.set_priority","binding":"task.set_priority#scene","values":{"priority":"p1","task":"1175"}}"#,
                    principal: &crate::broker::principal::Principal::plugin("stint-board", None),
                    actor_scope: crate::broker::ActorScope::User,
                    trust_origin: "host", workspace_root: &profile, package_id: "scene-package",
                    instance_id: 0, context_id, target_type: crate::broker::TargetType::CliOperation,
                }, &ask);
                let crate::broker::gate::Admission::Required { pending_request_id } = admitted
                else {
                    return Err(SceneError::new(
                        "seed_failed",
                        "expected an approval request",
                    ));
                };
                self.seeded_approval = Some((profile, pending_request_id));
                self.h.with_app_mut(|app| {
                    app.sync_attention_queue();
                    app.attention_queue.open = true;
                    app.sync_attention_queue_layer();
                });
                self.h.run_steps(2);
                Ok(Some(StepDetail::Message {
                    message: "seeded cli operation approval".to_string(),
                }))
            }
            Step::SwitchContext { switch_context } => {
                let idx = *switch_context;
                let len = self.h.with_app(|app| app.router.len());
                if idx >= len {
                    return Err(SceneError::new(
                        "invalid_context",
                        format!("switch_context {idx}: only {len} contexts exist"),
                    ));
                }
                self.h.with_app_mut(|app| app.switch_workspace(idx));
                self.h.step();
                Ok(None)
            }
            Step::PushToSubcontext { push_to_subcontext } => {
                self.h
                    .push_focused_pane_to_subcontext(Some(push_to_subcontext.clone()));
                self.h.step();
                Ok(None)
            }
            Step::WaitViewFrame { wait_view_frame } => {
                let pane_id = self.handles.resolve(&wait_view_frame.target)?;
                self.h
                    .wait_for_view_frame(pane_id, scene_timeout(wait_view_frame.timeout_s))
                    .map_err(|message| SceneError::new("wait_view_frame_failed", message))?;
                Ok(None)
            }
            Step::WaitNotesIndex { wait_notes_index } => {
                self.wait_notes_index(scene_timeout(*wait_notes_index))?;
                Ok(None)
            }
            Step::RunSteps { run_steps } => {
                self.h.run_steps(*run_steps);
                Ok(None)
            }
            Step::Assert { assert } => self.check(assert).map(|()| None),
            Step::Expect { expect } => self.expect(expect),
            Step::AssertLabel { assert_label } => {
                let target = self.handles.resolve_input(&assert_label.target)?;
                let pane_id = self.focus_target(target)?;
                let label = assert_label.expected_label();
                let matched = match pane_id {
                    Some(pane_id) => self.h.pane_has_label(pane_id, label),
                    None => self.h.host_has_label(label),
                };
                if !matched {
                    return Err(SceneError::new(
                        "label_not_found",
                        format!(
                            "assert_label: {:?} not found after focusing target '{}'",
                            label, assert_label.target
                        ),
                    ));
                }
                Ok(Some(StepDetail::LabelMatched {
                    target: assert_label.target.clone(),
                    pane_id,
                    label: label.to_string(),
                }))
            }
            Step::Shot { shot } => {
                if self.no_shots {
                    return Ok(Some(StepDetail::Message {
                        message: "skipped (no-shots)".to_string(),
                    }));
                }
                let name = match &self.shot_suffix {
                    Some(suffix) => {
                        let path = Path::new(shot);
                        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                        match path.extension() {
                            Some(ext) => format!("{stem}{suffix}.{}", ext.to_string_lossy()),
                            None => format!("{stem}{suffix}"),
                        }
                    }
                    None => shot.clone(),
                };
                let path = self.out_dir.join(name);
                self.h
                    .save_screenshot(&path.to_string_lossy())
                    .map_err(|error| {
                        SceneError::new("screenshot_failed", format!("shot {shot}: {error}"))
                    })?;
                shots.push(path.display().to_string());
                Ok(Some(StepDetail::Message {
                    message: path.display().to_string(),
                }))
            }
            Step::AgentChildren { agent_children } => self.agent_children(agent_children),
            Step::ChessApproval { chess_approval } => self.chess_approval(chess_approval),
        }
    }

    // Deliberately exempt from agent_mesh admission: this headless-only fixture
    // seeds worker topology to test child-tab rendering and teardown, not
    // a user launch route. The live runner rejects AgentChildren; production
    // admission is covered by the agent_mesh_gate harness tests.
    fn agent_children(&mut self, phase: &str) -> Result<Option<StepDetail>, SceneError> {
        // Completion reply slots, held until the host has processed them.
        let mut replies = Vec::new();
        match phase {
            // `spawn` places the children through the production `agent
            // spawn` route from the lead's own shell (stint 2126).
            "spawn" => {
                let result = self
                    .h
                    .with_app_mut(|app| -> Result<Vec<(&str, u64)>, String> {
                        let (parent, _) = app.spawn_agent_worker_pane(
                            "lead",
                            "pi",
                            "sleep 120",
                            "Coordinate",
                            None,
                            false,
                            None,
                            None,
                            None,
                            None,
                            false,
                            None,
                        )?;
                        let (_, tile) = app
                            .find_pane_in_any_window(parent)
                            .ok_or("missing parent")?;
                        app.windows[app.active_window].focused_pane = Some(tile);
                        let mut members = vec![("lead", parent)];
                        for role in ["implementer", "tester"] {
                            let pid = app
                                .terminal_incarnation(parent)
                                .ok_or("missing parent")?
                                .backend
                                .child_pid();
                            let origin = app.socket_origin_for_pids(&[pid]);
                            let reply = app.agent_spawn_reply(
                                &origin,
                                &plexi_protocol::HostRequest::AgentSpawn {
                                    role: role.into(),
                                    harness: "pi".into(),
                                    command: "sleep 120".into(),
                                    task: Some("Verify".into()),
                                    subcontext: None,
                                    ephemeral: Some(true),
                                    name: None,
                                    anchor_pane: None,
                                    cwd: None,
                                    worktree: None,
                                    result_schema: None,
                                    initial_slots: vec![],
                                    focus: false,
                                    response_file: String::new(),
                                },
                            );
                            let child = reply["pane_id"]
                                .as_u64()
                                .ok_or_else(|| format!("agent spawn refused: {reply}"))?;
                            members.push((role, child));
                        }
                        Ok(members)
                    })
                    .map_err(|e| SceneError::new("agent_fixture", e))?;
                for (name, id) in result {
                    self.handles.bind(name, id)?;
                }
            }
            "complete" => {
                for role in ["implementer", "tester"] {
                    let id = self.handles.resolve(role)?;
                    let reply = crate::rpc::InProcessReply::open("scene-agent-done", || {});
                    let response_file = reply.token().to_string();
                    self.h.with_app_mut(|app| {
                        app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::AgentDone {
                            pane_id: id,
                            result: Some("{}".into()),
                            summary: Some("Verified".into()),
                            response_file,
                        })
                    });
                    replies.push(reply);
                }
            }
            _ => {
                return Err(SceneError::new(
                    "agent_fixture",
                    "expected spawn or complete",
                ))
            }
        }
        self.h.run_steps(2);
        Ok(None)
    }

    fn chess_approval(
        &mut self,
        spec: &ChessApprovalSpec,
    ) -> Result<Option<StepDetail>, SceneError> {
        #[cfg(test)]
        {
            self.chess_approval_test(spec)
        }
        #[cfg(not(test))]
        {
            let _ = spec;
            Err(SceneError::new(
                "unsupported_live_verb",
                "chess_approval runs in the headless test harness",
            ))
        }
    }

    #[cfg(test)]
    fn chess_approval_test(
        &mut self,
        spec: &ChessApprovalSpec,
    ) -> Result<Option<StepDetail>, SceneError> {
        use crate::app::view_trait::View;
        let chess = self.handles.resolve(&spec.chess)?;
        let assistant = self.handles.resolve(&spec.assistant)?;
        match spec.phase.as_str() {
            "host_pending" => {
                let workspace = self.h.workspace_root().to_path_buf();
                let context_id = self
                    .h
                    .with_app(|app| app.windows[app.active_window].context_id);
                let input = serde_json::json!({
                    "game_id": "game-1",
                    "move": spec.move_uci.as_deref().unwrap_or("e2e4"),
                    "expected_revision": spec.revision.unwrap_or(0),
                });
                let monitor = crate::broker::gate::PermissionMonitor::for_profile(
                    &crate::config::config_dir(),
                )
                .unwrap();
                let admission = monitor.admit(crate::broker::gate::AdmitRequest {
                    call_id: "scene-host-permission",
                    tool: "chess.play",
                    input_json: &input.to_string(),
                    principal: &crate::broker::principal::Principal::agent("agent:writing-helper")
                        .expect("named agent"),
                    actor_scope: crate::broker::ActorScope::User,
                    trust_origin: "host",
                    workspace_root: &workspace,
                    context_id,
                    package_id: "chess",
                    instance_id: chess,
                    target_type: crate::broker::TargetType::PluginConnector,
                });
                if !matches!(admission, crate::broker::gate::Admission::Required { .. }) {
                    return Err(SceneError::new(
                        "permission_not_pending",
                        "host permission fixture must ask",
                    ));
                }
                self.h.run_steps(3);
                Ok(Some(StepDetail::Message {
                    message: "host permission pending".into(),
                }))
            }
            "pending" => {
                let workspace = self.h.workspace_root().to_path_buf();
                let context_id = self
                    .h
                    .with_app(|app| app.windows[app.active_window].context_id);
                let ready = Instant::now();
                loop {
                    let visible = crate::plexi_ai::tool_dispatch::ToolDispatcher::from_registry(
                        crate::plexi_ai::tool_dispatch::DispatchScope::new(
                            0,
                            crate::broker::principal::Principal::agent("agent:default").unwrap(),
                            workspace.clone(),
                            context_id,
                        ),
                        crate::broker::gate::PermissionMonitor::ephemeral(),
                    )
                    .all_tools()
                    .iter()
                    .any(|tool| tool.name == "chess.play");
                    if visible {
                        break;
                    }
                    self.h.step();
                    if ready.elapsed() > Duration::from_secs(40) {
                        return Err(SceneError::new(
                            "approval_timeout",
                            "chess.play was not registered before the approval turn",
                        ));
                    }
                }
                let mv = spec.move_uci.clone().unwrap_or_else(|| "e2e4".to_string());
                let revision = spec.revision.unwrap_or(0);
                let input = serde_json::json!({
                    "game_id": "game-1",
                    "expected_revision": revision,
                    "operation_id": format!("scene-{mv}-{revision}"),
                    "move": mv,
                });
                let reply = crate::testing::reply::expect(&format!("scene-reply-{revision}"));
                self.h.with_app_mut(|app| {
                    let pane = app
                        .windows
                        .iter_mut()
                        .find_map(|window| window.panes.get_mut(&assistant))
                        .expect("assistant pane");
                    let view_pane = pane.as_view_mut().expect("assistant is a plugin");
                    let ViewRuntime::Builtin(builtin) = &mut view_pane.runtime else {
                        panic!("assistant is not a builtin");
                    };
                    let assistant_plugin = builtin
                        .as_any_mut()
                        .downcast_mut::<crate::assistant::AssistantView>()
                        .expect("assistant plugin");
                    assistant_plugin.queue_scripted_tool("chess.play", &input.to_string());
                    assistant_plugin
                        .submit_external_turn(
                            format!("play {mv}"),
                            format!("scene-{revision}-{mv}"),
                            reply,
                            crate::app::view_trait::ExternalTurnOpts {
                                conversation_id: None,
                                join_desktop: true,
                                status_for: None,
                                client: None,
                                kind: None,
                            },
                        )
                        .expect("assistant accepts the scripted turn");
                });
                let started = Instant::now();
                while !self.h.pane_has_label(assistant, "Review permission request") {
                    self.h.step();
                    if started.elapsed() > Duration::from_secs(40) {
                        return Err(SceneError::new(
                            "approval_timeout",
                            "permission request did not appear",
                        ));
                    }
                }
                use egui_kittest::kittest::Queryable;
                let pos = self
                    .h
                    .harness()
                    .get_by_label("Review permission request")
                    .rect()
                    .center();
                for pressed in [true, false] {
                    self.h.harness().input_mut().events.extend([
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]);
                    self.h.step();
                }
                self.h.run_steps(2);
                log::info!("scene: chess approval pending move={mv} revision={revision}");
                Ok(Some(StepDetail::Message {
                    message: format!("pending {mv}"),
                }))
            }
            "arm" => {
                // A real key counts only after the sheet was on screen past
                // the arm delay; the scene does not wait a wall-clock second.
                self.h.with_app_mut(|app| {
                    let pane = app
                        .windows
                        .iter_mut()
                        .find_map(|window| window.panes.get_mut(&assistant))
                        .expect("assistant pane");
                    let view_pane = pane.as_view_mut().expect("assistant is a plugin");
                    let ViewRuntime::Builtin(builtin) = &mut view_pane.runtime else {
                        panic!("assistant is not a builtin");
                    };
                    builtin
                        .as_any_mut()
                        .downcast_mut::<crate::assistant::AssistantView>()
                        .expect("assistant plugin")
                        .arm_permission_sheet_for_test();
                });
                log::info!("scene: permission sheet armed");
                Ok(Some(StepDetail::Message {
                    message: "armed".to_string(),
                }))
            }
            "human" => {
                let keys: &[&str] = if spec.move_uci.as_deref() == Some("e7e5") {
                    &[
                        "up", "up", "up", "up", "up", "enter", "down", "down", "enter",
                    ]
                } else {
                    &["enter", "up", "up", "enter"]
                };
                for key in keys {
                    let response = crate::testing::reply::expect(&format!("chess-key-{key}"));
                    self.h.with_app_mut(|app| {
                        app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::KeyPane {
                            pane_id: chess,
                            key: (*key).to_string(),
                            response_file: Some(response),
                        });
                    });
                    self.h.run_steps(6);
                }
                log::info!("scene: chess human move via KeyPane");
                Ok(Some(StepDetail::Message {
                    message: "human move".to_string(),
                }))
            }
            "wait" => {
                let expect = spec
                    .expect
                    .clone()
                    .unwrap_or_else(|| "actor: agent:default".to_string());
                let started = Instant::now();
                loop {
                    self.h.step();
                    let ready = self.h.pane_has_label(assistant, &expect);
                    let pending = self.h.pane_has_label(assistant, "Permission required");
                    if ready && !pending {
                        break;
                    }
                    if started.elapsed() > Duration::from_secs(40) {
                        return Err(SceneError::new(
                            "approval_timeout",
                            "attributed or stale result did not appear",
                        ));
                    }
                }
                log::info!("scene: chess approval settled");
                Ok(Some(StepDetail::Message {
                    message: "settled".to_string(),
                }))
            }
            other => Err(SceneError::new(
                "invalid_phase",
                format!("unknown chess_approval phase {other}"),
            )),
        }
    }

    fn wait_notes_index(&mut self, timeout: Duration) -> Result<(), SceneError> {
        let started = Instant::now();
        let mut history = Vec::new();
        // Frames alone do not synchronize with the filesystem worker. Drain
        // through normal App::logic, including any invalidated-generation rerun,
        // then paint the published rows before the next semantic assertion.
        let result = poll_until(
            crate::testing::load_aware_timeout(timeout),
            Duration::from_millis(1),
            || {
                self.h.step();
                let (pending, generation, rows) = self.h.with_app(|app| {
                    (
                        app.notes_index_rx.is_some(),
                        app.notes_index.generation(),
                        app.notes_picker_entries.len(),
                    )
                });
                history.push(PollSample {
                    timestamp_ms: started.elapsed().as_millis(),
                    observed: serde_json::json!({
                        "notes_index_pending": pending,
                        "generation": generation,
                        "picker_rows": rows,
                    }),
                });
                (!pending).then_some(())
            },
        );
        result.map_err(|_| {
            SceneError::new("notes_index_timeout", "Notes index worker did not settle")
                .with_poll_history(history)
        })?;
        log::info!(
            "scene: Notes index settled after {}ms",
            started.elapsed().as_millis()
        );
        Ok(())
    }

    fn focus_target(&mut self, target: InputTarget) -> Result<Option<PaneId>, SceneError> {
        match target {
            InputTarget::Host => Ok(None),
            InputTarget::Pane(pane_id) => {
                self.h
                    .focus_pane(pane_id)
                    .map_err(|message| SceneError::new("target_unavailable", message))?;
                self.h.step();
                Ok(Some(pane_id))
            }
        }
    }

    fn check(&mut self, spec: &AssertSpec) -> Result<(), SceneError> {
        if spec.layout_valid.is_some() || !spec.layout_surfaces.is_empty() {
            let reports = self
                .h
                .with_app(|app| crate::ui::layout_report::snapshot(&app.ctx));
            let errors: Vec<_> = reports.iter().flat_map(|r| r.violations()).collect();
            if reports.is_empty()
                || spec
                    .layout_surfaces
                    .iter()
                    .any(|surface| !reports.iter().any(|r| &r.surface == surface))
            {
                return Err(SceneError::new(
                    "layout_missing",
                    format!(
                        "required surfaces {:?}; recorded {:?}",
                        spec.layout_surfaces,
                        reports.iter().map(|r| &r.surface).collect::<Vec<_>>()
                    ),
                ));
            }
            if spec
                .layout_valid
                .is_some_and(|expected| expected != errors.is_empty())
            {
                return Err(SceneError::new("layout_failed", errors.join("; ")));
            }
        }
        let host = self.host_state();
        let mut failures = Vec::new();
        let mut expect = |name: &str, expected: String, actual: String| {
            if expected != actual {
                failures.push(format!("{name}: expected {expected}, got {actual}"));
            }
        };
        if let Some(v) = spec.pane_count {
            expect("pane_count", v.to_string(), host.pane_count.to_string());
        }
        if let Some(expected) = spec.context_pane_count {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert context_pane_count requires target",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let actual = self
                .h
                .with_app(|app| {
                    let context_id = app
                        .windows
                        .iter()
                        .find(|window| window.panes.contains_key(&pane_id))?
                        .context_id;
                    Some(
                        app.windows
                            .iter()
                            .filter(|window| window.context_id == context_id)
                            .map(|window| window.panes.len())
                            .sum::<usize>(),
                    )
                })
                .ok_or_else(|| SceneError::new("missing_target", "target pane has no context"))?;
            expect(
                "context_pane_count",
                expected.to_string(),
                actual.to_string(),
            );
        }
        if let Some(v) = spec.window_count {
            expect("window_count", v.to_string(), host.window_count.to_string());
        }
        if let Some(v) = spec.context_count {
            expect(
                "context_count",
                v.to_string(),
                host.context_count.to_string(),
            );
        }
        if let Some(v) = spec.portal_count {
            expect("portal_count", v.to_string(), host.portal_count.to_string());
        }
        if let Some(v) = spec.sidebar {
            expect("sidebar", v.to_string(), host.sidebar.to_string());
        }
        if let Some(v) = spec.ui_scale {
            let actual = self.h.with_app(|app| app.ui_scale);
            expect("ui_scale", format!("{v:.2}"), format!("{actual:.2}"));
        }
        if let Some(expected) = spec.exists {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert exists requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let actual = self.h.with_app(|app| {
                app.windows
                    .iter()
                    .any(|window| window.panes.contains_key(&pane_id))
            });
            expect("exists", expected.to_string(), actual.to_string());
        }
        if let Some(expected) = spec.focused {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert focused requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let actual = self.h.with_app(|app| {
                app.windows
                    .iter()
                    .enumerate()
                    .any(|(window_index, window)| {
                        window_index == app.active_window
                            && window.focused_pane.is_some_and(|tile_id| {
                                matches!(
                                    window.tree.tiles.get(tile_id),
                                    Some(egui_tiles::Tile::Pane(id)) if *id == pane_id
                                )
                            })
                    })
            });
            expect("focused", expected.to_string(), actual.to_string());
        }
        if spec.lifecycle.is_some()
            || spec.tree_contains.is_some()
            || spec.fit.is_some()
            || spec.aspect.is_some()
        {
            let target = spec.target.as_deref().ok_or_else(|| {
                SceneError::new(
                    "missing_assert_target",
                    "assert lifecycle/tree_contains requires target = '<handle>'",
                )
            })?;
            let pane_id = self.handles.resolve(target)?;
            let app = self.plugin_state_for(pane_id).ok_or_else(|| {
                SceneError::new(
                    "app_state_unavailable",
                    format!(
                        "assert target '{target}' has no process or WASM plugin state; use assert_label for native UI"
                    ),
                )
            })?;
            if let Some(v) = &spec.lifecycle {
                expect("lifecycle", v.clone(), app.lifecycle.clone());
            }
            if let Some(needle) = &spec.tree_contains {
                let haystack = app.tree.to_string();
                if !haystack.contains(needle.as_str()) {
                    failures.push(format!(
                        "tree_contains: \"{needle}\" not found in plugin tree"
                    ));
                }
            }
            if spec.fit.is_some() || spec.aspect.is_some() {
                geometry_failures(spec, &app.tree, &mut failures);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SceneError::new("assertion_failed", failures.join("; ")))
        }
    }

    fn expect(&mut self, spec: &ExpectSpec) -> Result<Option<StepDetail>, SceneError> {
        let pane_id = self.handles.resolve(&spec.target)?;
        let before = self
            .plugin_state_for(pane_id)
            .ok_or_else(|| {
                SceneError::new("app_state_unavailable", "expect requires plugin state")
            })?
            .tree;
        if let Some(key) = &spec.after_key {
            self.exec(
                &Step::Key {
                    key: KeySpec {
                        target: spec.target.clone(),
                        value: key.clone(),
                    },
                },
                &mut Vec::new(),
            )?;
        }
        if let Some(text) = &spec.after_text {
            self.exec(
                &Step::Text {
                    text: TextSpec {
                        target: spec.target.clone(),
                        value: text.clone(),
                    },
                },
                &mut Vec::new(),
            )?;
        }
        let deadline = Instant::now() + scene_timeout(spec.timeout_s);
        let started = Instant::now();
        let mut history = Vec::new();
        loop {
            self.h.step();
            let state = self
                .plugin_state_for(pane_id)
                .ok_or_else(|| {
                    SceneError::new("app_state_unavailable", "expect requires plugin state")
                })?
                .tree;
            history.push(PollSample {
                timestamp_ms: started.elapsed().as_millis(),
                observed: state.clone(),
            });
            let changed = spec
                .node_changes
                .as_ref()
                .is_none_or(|needle| state.to_string().contains(needle) && state != before);
            let contains = spec
                .tree_contains
                .as_ref()
                .is_none_or(|needle| state.to_string().contains(needle));
            if changed
                && contains
                && notes_expectations_match(spec, &state)
                && plugin_event_expectation_match(spec)
            {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(SceneError::new(
                    if spec.after_key.is_some() || spec.after_text.is_some() {
                        "input_no_effect"
                    } else {
                        "eventual_timeout"
                    },
                    format!(
                        "expect target '{}' did not satisfy semantic predicate; before={before}",
                        spec.target
                    ),
                )
                .with_poll_history(history));
            }
        }
    }

    fn host_state(&self) -> HostState {
        self.h.with_app(|app| HostState {
            context_count: app.router.len(),
            window_count: app.windows.len(),
            pane_count: app.windows[app.active_window].panes.len(),
            portal_count: app
                .windows
                .iter()
                .flat_map(|w| w.panes.values())
                .filter(|p| matches!(p, Pane::Portal(_)))
                .count(),
            sidebar: app.sidebar_visible,
        })
    }

    fn plugin_state(&self) -> Option<PluginState> {
        let pane_id = self.last_view_pane?;
        self.plugin_state_for(pane_id)
    }

    fn plugin_state_for(&self, pane_id: PaneId) -> Option<PluginState> {
        self.h.with_app(|app| {
            for win in &app.windows {
                if let Some(Pane::View(view_pane)) = win.panes.get(&pane_id) {
                    let (lifecycle, guest_error) = view_pane.runtime.lifecycle();
                    let tree = match &view_pane.runtime {
                        ViewRuntime::Builtin(_) => serde_json::json!({
                            "semantic": view_pane.semantic_state(),
                            "app_state": view_pane.runtime.semantic_details(),
                        }),
                        ViewRuntime::Python(_) => serde_json::json!({
                            "semantic": view_pane.semantic_state(),
                            // Same nested shape as the get_pane_state IPC
                            // response, so scene assertions exercise what
                            // agents actually read.
                            "failure": guest_error.map(|error| serde_json::json!({ "error": error })),
                        }),
                        ViewRuntime::Wasm(w) => serde_json::json!({
                            "frame": w.last_render_text(),
                            "semantic": view_pane.semantic_state(),
                        }),
                    };
                    return Some(PluginState {
                        pane_id,
                        lifecycle: lifecycle.to_string(),
                        tree,
                    });
                }
            }
            None
        })
    }
}

/// Parse "cmd+shift+b" style combos into egui modifiers + key.
fn parse_key(combo: &str) -> Result<(egui::Modifiers, egui::Key), String> {
    let mut modifiers = egui::Modifiers::NONE;
    let mut key = None;
    for part in combo.split('+') {
        match part.trim().to_lowercase().as_str() {
            "cmd" | "command" => modifiers |= egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND,
            "ctrl" | "control" => modifiers |= egui::Modifiers::CTRL,
            "alt" | "option" => modifiers |= egui::Modifiers::ALT,
            "shift" => modifiers |= egui::Modifiers::SHIFT,
            other => {
                let name = if other.len() == 1 {
                    other.to_uppercase()
                } else {
                    // "enter" -> "Enter", "escape" -> "Escape"
                    let mut c = other.chars();
                    match c.next() {
                        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                        None => return Err(format!("empty key in combo \"{combo}\"")),
                    }
                };
                key = Some(
                    egui::Key::from_name(&name)
                        .ok_or_else(|| format!("unknown key \"{other}\" in combo \"{combo}\""))?,
                );
            }
        }
    }
    Ok((
        modifiers,
        key.ok_or_else(|| format!("no key in combo \"{combo}\""))?,
    ))
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LIVE_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn scene_timeout_scale_defaults_to_one_and_multiplies_when_set() {
        assert_eq!(scene_timeout_scale(None), 1.0);
        assert_eq!(scene_timeout_scale(Some("4")), 4.0);
        assert_eq!(scene_timeout_scale(Some("2.5")), 2.5);
    }

    #[test]
    #[should_panic(expected = "is not a number")]
    fn scene_timeout_scale_rejects_non_numeric() {
        scene_timeout_scale(Some("soon"));
    }

    #[test]
    #[should_panic(expected = "greater than zero")]
    fn scene_timeout_scale_rejects_zero() {
        scene_timeout_scale(Some("0"));
    }

    fn scenes_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("scenes")
    }

    fn out_dir() -> PathBuf {
        std::env::var("PLEXI_SCENE_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("plexi-scenes"))
    }

    /// Replay opening and undo in the real scenes with a cold picker and a
    /// deliberately delayed index result, as on a contended release worker.
    #[test]
    fn notes_scenes_wait_for_background_index() {
        for name in [
            "one-kit-toast.toml",
            "notes-trash-undo.toml",
            "ui-layout-matrix.toml",
        ] {
            let scene: Scene =
                toml::from_str(&std::fs::read_to_string(scenes_dir().join(name)).unwrap()).unwrap();
            let out = tempfile::tempdir().unwrap();
            let mut runner = HeadlessBackend {
                h: PlexiUiHarness::new_sized(520.0, 800.0),
                last_view_pane: None,
                handles: PaneHandles::default(),
                out_dir: out.path().to_path_buf(),
                no_shots: true,
                shot_suffix: None,
                seeded_approval: None,
            };
            let mut worker = None;
            let mut after_undo = false;
            let mut checked_labels = 0;
            for step in &scene.steps {
                if after_undo || matches!(step, Step::Key { key } if key.value == "cmd+o") {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let built = runner.h.with_app_mut(|app| {
                        app.finish_notes_index_refresh_for_test();
                        let anchor = app.router.active().root.clone();
                        let entries = app.notes_index.cached_entries(&anchor).unwrap();
                        assert!(!entries.is_empty());
                        app.notes_index = Default::default();
                        app.notes_index_rx = Some(rx);
                        app.notes_index_inflight_anchor = Some(anchor.clone());
                        app.notes_index_rerun = false;
                        crate::notes::NotesIndexBuild {
                            anchor,
                            snapshot: crate::notes::NotesIndexSnapshot {
                                scopes: vec![],
                                entries,
                            },
                            generation: app.notes_index.generation(),
                            walk_dirs: 0,
                            budget_hit: false,
                            elapsed: Duration::ZERO,
                        }
                    });
                    worker = Some(std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(500));
                        // The red control can drop the receiver before delivery.
                        let _ = tx.send(built);
                    }));
                }
                let result = runner.exec(step, &mut Vec::new());
                if matches!(step, Step::AssertLabel { .. }) && worker.is_some() {
                    worker.take().unwrap().join().unwrap();
                    assert!(result.is_ok(), "{name}: {result:?}");
                    assert!(
                        runner.h.with_app(|app| app.notes_index_rx.is_none()),
                        "{name}: label assertion must wait for the index after opening or undo"
                    );
                    checked_labels += 1;
                    if checked_labels == 2 {
                        break;
                    }
                }
                result.unwrap();
                after_undo = matches!(step, Step::Key { key } if key.value == "cmd+z");
            }
            assert_eq!(
                checked_labels, 2,
                "{name}: opening and undo must be covered"
            );
        }
    }

    #[test]
    fn notes_index_wait_reports_pending_work_without_retrying_labels() {
        let out = tempfile::tempdir().unwrap();
        let mut runner = HeadlessBackend {
            h: PlexiUiHarness::new_sized(520.0, 800.0),
            last_view_pane: None,
            handles: PaneHandles::default(),
            out_dir: out.path().to_path_buf(),
            no_shots: true,
            shot_suffix: None,
            seeded_approval: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        runner.h.with_app_mut(|app| app.notes_index_rx = Some(rx));
        let error = runner.wait_notes_index(Duration::ZERO).unwrap_err();
        assert_eq!(error.code, "notes_index_timeout");
        assert_eq!(error.poll_history.len(), 1);
        assert_eq!(error.poll_history[0].observed["notes_index_pending"], true);
        drop(tx);
        runner.wait_notes_index(Duration::ZERO).unwrap();
        let error = runner
            .exec(
                &Step::AssertLabel {
                    assert_label: AssertLabelSpec {
                        target: "host".into(),
                        label: "nonexistent note".into(),
                        macos_label: None,
                    },
                },
                &mut Vec::new(),
            )
            .unwrap_err();
        assert_eq!(error.code, "label_not_found");
        assert!(
            error.poll_history.is_empty(),
            "assert_label remains immediate"
        );
    }

    // build.rs emits one `scene_suite_<file>` test per `tests/scenes/*.toml`
    // plus `SUITE_SCENE_FILES`. Adding a scene file IS adding a test.
    include!(concat!(env!("OUT_DIR"), "/suite_scenes.rs"));

    /// Run one suite scene, honouring its `suite` and `macos_only` skips.
    fn run_suite_scene(file: &str) {
        let path = scenes_dir().join(file);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read scene {}: {e}", path.display()));
        let scene: Scene =
            toml::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
        if !scene.suite {
            println!("suite_scene: skipping {file} (suite = false)");
            return;
        }
        if scene.macos_only && !cfg!(target_os = "macos") {
            println!("suite_scene: skipping {file} (macos_only = true)");
            return;
        }
        let started = Instant::now();
        let report = run_scene(&path, &out_dir(), false);
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "suite_scene: {} - {} ({elapsed:.1}s)",
            report.scene,
            if report.passed { "ok" } else { "FAILED" }
        );
        assert!(
            report.passed,
            "scene {} failed: {:?}",
            report.scene,
            report.steps.iter().find(|s| !s.ok)
        );
    }

    #[test]
    fn scene_suite_covers_every_scene_file() {
        assert!(
            !SUITE_SCENE_FILES.is_empty(),
            "no scenes found in {}",
            scenes_dir().display()
        );
        let mut on_disk: Vec<String> = std::fs::read_dir(scenes_dir())
            .expect("read scenes dir")
            .map(|e| {
                e.expect("scene dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|n| n.ends_with(".toml"))
            .collect();
        on_disk.sort();
        assert_eq!(
            on_disk, SUITE_SCENE_FILES,
            "scene files changed since build.rs generated the tests"
        );
    }

    /// Run one scene named by `PLEXI_SCENE`. Wrapped by `just scene <file>`.
    /// `PLEXI_SCENE_NO_SHOTS=1` skips screenshot steps.
    #[test]
    #[ignore = "parameterized by PLEXI_SCENE env var; run via `just scene`"]
    fn scene_single() {
        let scene = std::env::var("PLEXI_SCENE").expect("set PLEXI_SCENE=<scene.toml>");
        let no_shots = std::env::var("PLEXI_SCENE_NO_SHOTS").is_ok_and(|v| v == "1");
        let report = run_scene(&resolve(&scene), &out_dir(), no_shots);
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialize report")
        );
        assert!(report.passed, "scene failed — see report above");
    }

    #[test]
    fn scene_matrix_theme_survives_open() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("theme-persistence.toml");
        std::fs::write(
            &scene,
            r#"
size = [600.0, 400.0]
themes = ["plexi-dusk", "plexi-dawn"]
[[steps]]
open = { kind = "builtin", id = "button-gallery-fixture", as = "gallery" }
[[steps]]
run_steps = 3
[[steps]]
shot = "theme.png"
"#,
        )
        .unwrap();
        let report = run_scene(&scene, directory.path(), false);
        assert!(report.passed);
        assert_eq!(report.shots.len(), 2);
        for (shot, name) in report.shots.iter().zip(["plexi-dusk", "plexi-dawn"]) {
            let image = image::open(shot).unwrap().into_rgba8();
            let expected = crate::ui::theme::Colors::from_config(
                &crate::ui::theme::preset_colors(name).unwrap(),
            )
            .bg_darkest;
            assert_eq!(
                image.get_pixel(400, 350).0,
                expected.to_array(),
                "{name}: opening a pane must retain the requested scene theme"
            );
        }
    }

    #[test]
    fn layout_matrix_failure_has_minimal_replay_and_painted_report() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("layout-failure.toml");
        std::fs::write(
            &scene,
            r#"
size = [520.0, 800.0]
scales = [1.0, 2.0]
themes = ["plexi-dusk", "plexi-dawn"]
reduced_motion = [true, false]
[[steps]]
run_steps = 2
[[steps]]
assert = { layout_valid = true, layout_surfaces = ["deliberately-missing-surface"] }
[[steps]]
run_steps = 100
"#,
        )
        .unwrap();
        let report = run_scene(&scene, directory.path(), true);
        assert!(!report.passed);
        let bundle = Path::new(report.failure_bundle.as_ref().unwrap());
        for file in ["layout.json", "screenshot.png", "replay.toml"] {
            assert!(bundle.join(file).is_file(), "missing {file}");
        }
        let replay: Scene =
            toml::from_str(&std::fs::read_to_string(bundle.join("replay.toml")).unwrap()).unwrap();
        assert_eq!(replay.steps.len(), 2);
        assert_eq!(replay.scales, vec![1.0]);
        let live = run_live_scene(&scene, directory.path(), true);
        assert!(!live.passed);
        assert_eq!(
            live.steps[0].error.as_ref().unwrap().code,
            "unsupported_live_verb"
        );
    }

    #[test]
    fn tmp_placeholder_expands_to_fresh_dir_per_run() {
        let (unchanged, guard) = expand_scene_tmp("no placeholder".to_string()).unwrap();
        assert_eq!(unchanged, "no placeholder");
        assert!(guard.is_none(), "no temp dir without a {{tmp}} marker");

        let (first, first_guard) = expand_scene_tmp("open {tmp}/note.md".to_string()).unwrap();
        let (second, _second_guard) = expand_scene_tmp("open {tmp}/note.md".to_string()).unwrap();
        assert!(!first.contains("{tmp}"), "marker fully expanded: {first}");
        assert_ne!(first, second, "each run gets its own temp dir");

        let dir = first_guard.expect("guard exists when {tmp} is used");
        assert!(dir.path().is_dir());
        let path = dir.path().to_path_buf();
        drop(dir);
        assert!(!path.exists(), "temp dir removed when the run ends");
    }

    #[test]
    fn parse_key_combos() {
        let (m, k) = parse_key("cmd+b").unwrap();
        assert!(m.command);
        assert_eq!(k, egui::Key::B);
        let (m, k) = parse_key("enter").unwrap();
        assert_eq!(m, egui::Modifiers::NONE);
        assert_eq!(k, egui::Key::Enter);
        assert!(parse_key("cmd+").is_err());
        assert!(parse_key("cmd+bogus").is_err());
    }

    #[test]
    fn geometry_fit_rejects_contain_for_committed_fill_canvas() {
        let tree = serde_json::json!({"semantic":{"nodes":[{"role":"canvas","value":"1280x720 fit=fill","canvas_commands":[]}]}});
        let spec = AssertSpec {
            layout_valid: None,
            layout_surfaces: Vec::new(),
            fit: Some("contain".to_string()),
            ..Default::default()
        };
        let mut failures = Vec::new();
        geometry_failures(&spec, &tree, &mut failures);
        assert_eq!(failures, vec!["fit: expected contain, got fill"]);
    }

    #[test]
    fn generic_scene_steps_parse_with_typed_targets() {
        let raw = r#"
            [[steps]]
            open = { kind = "builtin", id = "assistant", cwd = ".", as = "assistant" }

            [[steps]]
            text = { target = "assistant", value = "/settings" }

            [[steps]]
            key = { target = "assistant", value = "enter" }

            [[steps]]
            focus = "assistant"

            [[steps]]
            close = "assistant"

            [[steps]]
            assert_label = { target = "assistant", label = "Assistant settings" }
        "#;

        let scene: Scene = toml::from_str(raw).expect("generic scene should parse");

        assert!(matches!(
            &scene.steps[..],
            [
                Step::Open {
                    open: OpenSpec::Builtin { handle, .. }
                },
                Step::Text { text: TextSpec { target: text_target, .. } },
                Step::Key { key: KeySpec { target: key_target, .. } },
                Step::Focus { focus },
                Step::Close { close },
                Step::AssertLabel {
                    assert_label: AssertLabelSpec { target: label_target, .. }
                }
            ] if handle == "assistant"
                && text_target == "assistant"
                && key_target == "assistant"
                && focus == "assistant"
                && close == "assistant"
                && label_target == "assistant"
        ));
    }

    #[test]
    fn generic_open_rejects_fields_from_another_target_kind() {
        let raw = r#"
            [[steps]]
            open = { kind = "builtin", id = "assistant", path = "plugins/dev/balls", as = "assistant" }
        "#;

        assert!(toml::from_str::<Scene>(raw).is_err());
    }

    #[test]
    fn pane_handles_reject_duplicate_names() {
        let mut handles = PaneHandles::default();
        handles.bind("assistant", 41).expect("first bind");

        let error = handles.bind("assistant", 42).unwrap_err();

        assert_eq!(error.code, "duplicate_handle");
    }

    #[test]
    fn pane_handles_reject_missing_targets() {
        let handles = PaneHandles::default();

        let error = handles.resolve("missing").unwrap_err();

        assert_eq!(error.code, "missing_target");
    }

    #[test]
    fn live_missing_target_fails_before_any_host_command() {
        let handles = PaneHandles::default();

        let error = handles.resolve("not-opened").unwrap_err();

        assert_eq!(error.code, "missing_target");
    }

    #[test]
    fn pane_handles_reserve_host_target() {
        let mut handles = PaneHandles::default();

        let error = handles.bind("host", 41).unwrap_err();

        assert_eq!(error.code, "reserved_handle");
    }

    #[test]
    fn pane_handles_resolve_host_only_as_an_input_target() {
        let handles = PaneHandles::default();

        let target = handles.resolve_input("host").expect("host input target");

        assert_eq!(target, InputTarget::Host);
    }

    #[test]
    fn live_backend_requires_an_explicit_channel() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        std::env::remove_var("PLEXI_SCENE_CHANNEL");

        let error = LiveBackend::from_env(&std::env::temp_dir(), true)
            .err()
            .expect("channel must be required");

        assert_eq!(error.code, "live_channel_required");
    }

    #[test]
    fn live_backend_channel_selects_isolated_binary_and_socket() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        std::env::set_var("PLEXI_SCENE_CHANNEL", "pr-4242");
        std::env::remove_var("PLEXI_SCENE_BIN");

        let backend = LiveBackend::from_env(&std::env::temp_dir(), true).expect("live config");

        assert_eq!(backend.binary, "plexi-pr-4242");
        let profile = crate::config::profile_home().unwrap().join(".plexi-pr-4242");
        assert_eq!(backend.socket, plexi_distribution::host_presence::endpoint_in(&profile));
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
    }

    #[test]
    fn live_start_action_attach_mode_requires_running_host() {
        use super::{live_start_action, HostStatusClass, LiveStartAction};
        assert_eq!(
            live_start_action(HostStatusClass::Running, true),
            Ok(LiveStartAction::Attach)
        );
        assert_eq!(
            live_start_action(HostStatusClass::Stopped, false),
            Ok(LiveStartAction::StartOwned)
        );
        // A stopped channel in attach mode is a hard error — never a silent
        // owned replacement (a crashed gate host must fail the gate).
        assert_eq!(
            live_start_action(HostStatusClass::Stopped, true)
                .unwrap_err()
                .0,
            "live_attach_host_missing"
        );
        assert_eq!(
            live_start_action(HostStatusClass::Running, false)
                .unwrap_err()
                .0,
            "live_host_already_running"
        );
        assert_eq!(
            live_start_action(HostStatusClass::Unknown, true)
                .unwrap_err()
                .0,
            "live_status_invalid"
        );
    }

    #[test]
    fn attached_live_backend_teardown_leaves_host_untouched() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        std::env::set_var("PLEXI_SCENE_CHANNEL", "test-attach");
        let mut backend = LiveBackend::from_env(&std::env::temp_dir(), true).expect("live config");
        backend.attached_host = true;

        backend.teardown();

        assert_eq!(
            backend.teardown,
            TeardownResult {
                attempted: false,
                ok: true,
                detail: "attached_host_untouched".to_string(),
            }
        );
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
    }

    #[test]
    fn live_clear_seed_requires_a_single_runner_owned_terminal() {
        let seed = serde_json::json!([{"id": 17, "type": "terminal"}]);
        assert_eq!(live_seed_to_clear(true, false, true, &seed).unwrap(), 17);
        for (owned, attached, empty, panes) in [
            (false, true, true, seed.clone()),
            (true, true, true, seed.clone()),
            (true, false, false, seed.clone()),
            (true, false, true, serde_json::json!([])),
            (
                true,
                false,
                true,
                serde_json::json!([{"id": 1, "type": "view"}]),
            ),
            (
                true,
                false,
                true,
                serde_json::json!([{"id": 1, "type": "terminal"}, {"id": 2, "type": "terminal"}]),
            ),
        ] {
            assert_eq!(
                live_seed_to_clear(owned, attached, empty, &panes)
                    .unwrap_err()
                    .code,
                "unsafe_seed_clear"
            );
        }
    }

    #[test]
    fn live_clear_seed_never_commands_an_attached_host() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        std::env::set_var("PLEXI_SCENE_CHANNEL", "test-attach");
        let mut backend = LiveBackend::from_env(&std::env::temp_dir(), true).unwrap();
        backend.binary = "/nonexistent/should-not-run".into();
        backend.attached_host = true;
        let error = backend
            .exec(&Step::ClearSeed { clear_seed: true }, &mut Vec::new())
            .unwrap_err();
        assert_eq!(error.code, "unsafe_seed_clear");
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
    }

    #[test]
    #[cfg(unix)]
    fn live_push_to_subcontext_uses_focused_not_last_opened_pane() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("plexi-fake");
        let marker = temp.path().join("pushed");
        let script = format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"pane list\" ]; then echo '[{{\"id\":2,\"focused\":true}},{{\"id\":3,\"focused\":false}}]'; exit 0; fi\nif [ \"$1 $2\" = \"context list\" ]; then if [ -f '{}' ]; then echo '[{{\"context_id\":1}},{{\"context_id\":2}}]'; else echo '[{{\"context_id\":1}}]'; fi; exit 0; fi\nif [ \"$1 $2 $4 $5\" = \"context push --pane-id 2\" ]; then touch '{}'; exit 0; fi\necho wrong-target >&2; exit 1\n",
            marker.display(), marker.display()
        );
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("PLEXI_SCENE_CHANNEL", "test-push");
        let mut backend = LiveBackend::from_env(temp.path(), true).unwrap();
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
        backend.binary = binary.to_string_lossy().into_owned();
        backend.last_view_pane = Some(3);
        backend
            .exec(
                &Step::PushToSubcontext {
                    push_to_subcontext: "child".into(),
                },
                &mut Vec::new(),
            )
            .unwrap();
        assert!(marker.exists());
    }

    #[test]
    fn live_push_rejects_missing_or_ambiguous_focus() {
        assert_eq!(
            live_focused_pane_id(&serde_json::json!([{"id": 1, "focused": false}]))
                .unwrap_err()
                .code,
            "missing_target"
        );
        assert_eq!(
            live_focused_pane_id(&serde_json::json!([
                {"id": 1, "focused": true}, {"id": 2, "focused": true}
            ]))
            .unwrap_err()
            .code,
            "live_focus_ambiguous"
        );
        assert_eq!(
            live_focused_pane_id(&serde_json::json!([{"focused": true}]))
                .unwrap_err()
                .code,
            "live_json_invalid"
        );
    }

    #[test]
    fn builtin_cwd_at_repository_root_fails_before_any_view_opens() {
        let temp = tempfile::tempdir().unwrap();
        let scene = temp.path().join("repo-root-cwd.toml");
        // `./tests/..` spells the repository root without being literally ".",
        // so the check must compare resolved paths, not the raw string.
        std::fs::write(
            &scene,
            "[[steps]]\nopen = { kind = \"builtin\", id = \"file_browser\", cwd = \"./tests/..\", as = \"files\" }\n",
        )
        .unwrap();
        let report = run_scene(&scene, temp.path(), true);
        assert!(!report.passed, "a repository-root cwd must fail the scene");
        assert_eq!(report.steps.len(), 1, "no step may run: {report:?}");
        let error = report.steps[0]
            .error
            .as_ref()
            .expect("load step carries the rejection");
        assert_eq!(error.code, "scene_parse");
        assert!(
            error.message.contains("repository root") && error.message.contains("tests/fixtures/"),
            "the message names the problem and the fix: {}",
            error.message
        );
        assert!(report.handles.is_empty(), "no pane may open: {report:?}");
    }

    #[test]
    fn builtin_cwd_below_repository_root_is_accepted_by_validation() {
        let scene: Scene = toml::from_str(
            "[[steps]]\nopen = { kind = \"builtin\", id = \"file_browser\", cwd = \"tests/fixtures/file-browser-tree\", as = \"files\" }\n",
        )
        .unwrap();
        scene
            .reject_repository_root_cwd()
            .expect("a fixture directory is a valid builtin cwd");
    }

    #[test]
    fn unpack_scene_fails_if_an_extra_parent_pane_prevents_transition() {
        let temp = tempfile::tempdir().unwrap();
        let scene = temp.path().join("extra-parent.toml");
        let source = include_str!("../tests/scenes/unpack-sole-subcontext.toml");
        let extra = "[[steps]]\nopen = { kind = \"builtin\", id = \"file_browser\", cwd = \"tests/fixtures/file-browser-tree\", as = \"extra\" }\n\n[[steps]]\nfocus = \"child_files\"";
        let modified = source.replacen("[[steps]]\nfocus = \"child_files\"", extra, 1);
        assert_ne!(modified, source);
        std::fs::write(&scene, modified).unwrap();
        let report = run_scene(&scene, temp.path(), true);
        assert!(
            !report.passed,
            "an extra parent pane must prevent a scene pass"
        );
        assert!(
            report
                .steps
                .iter()
                .any(|step| step.error.as_ref().is_some_and(|error| {
                    error.code == "assertion_failed" && error.message.contains("context_pane_count")
                })),
            "the pre-close topology assertion must catch the extra pane: {report:?}"
        );
    }

    #[test]
    fn live_context_pane_count_uses_target_ownership_across_pages() {
        let panes = serde_json::json!([
            {"id": 1, "context_id": 8, "window_id": 10, "type": "terminal"},
            {"id": 2, "context_id": 8, "window_id": 11, "type": "portal"},
            {"id": 3, "context_id": 9, "window_id": 12, "type": "view"}
        ]);
        assert_eq!(live_context_pane_count(&panes, 1).unwrap(), 2);
        assert_eq!(live_context_pane_count(&panes, 3).unwrap(), 1);
        assert_eq!(
            live_context_pane_count(&panes, 99).unwrap_err().code,
            "missing_target"
        );
        assert_eq!(
            live_context_pane_count(
                &serde_json::json!([{"id": 1, "context_id": 8}, {"id": 2}]),
                1
            )
            .unwrap_err()
            .code,
            "live_json_invalid"
        );
    }

    #[test]
    #[cfg(unix)]
    fn live_clear_seed_closes_owned_seed_and_observes_empty_host() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("plexi-fake");
        let marker = temp.path().join("seed-closed");
        let script = format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"pane list\" ]; then\n  if [ -f '{}' ]; then echo '[]'; else echo '[{{\"id\":17,\"type\":\"terminal\"}}]'; fi\n  exit 0\nfi\nif [ \"$1 $2 $3\" = \"pane close 17\" ]; then touch '{}'; exit 0; fi\nexit 1\n",
            marker.display(), marker.display()
        );
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("PLEXI_SCENE_CHANNEL", "test-owned");
        let mut backend = LiveBackend::from_env(temp.path(), true).unwrap();
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
        backend.binary = binary.to_string_lossy().into_owned();
        backend.owned_host = true;
        backend
            .exec(&Step::ClearSeed { clear_seed: true }, &mut Vec::new())
            .unwrap();
        assert!(marker.exists());
    }

    /// Writes an executable stand-in for the channel binary so `LiveBackend`
    /// tests can exercise `host status`/`start`/`stop`/`screenshot` without a
    /// real installed host. State (whether the fake host is "running", and
    /// whether the next screenshot should fail or write an empty file) is
    /// tracked as marker files under `state_dir` so a script this simple can
    /// stay stateful across the several invocations one scene run makes.
    fn write_fake_plexi_binary(dir: &Path, state_dir: &Path) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
set -e
state_dir="{state_dir}"
if [ "$1" = "host" ] && [ "$2" = "status" ]; then
    if [ -f "$state_dir/running" ]; then
        echo '{{"pane_count":1,"pid":4242,"ready":true,"socket":"fake"}}'
    else
        echo '{{"pane_count":null,"pid":null,"ready":false,"socket":"fake"}}'
    fi
    exit 0
fi
if [ "$1" = "host" ] && [ "$2" = "start" ]; then
    mkdir -p "$state_dir"
    printf '%s\n' "$*" > "$state_dir/start-args"
    touch "$state_dir/running"
    echo "started"
    exit 0
fi
if [ "$1" = "host" ] && [ "$2" = "stop" ]; then
    rm -f "$state_dir/running"
    exit 0
fi
if [ "$1" = "host" ] && [ "$2" = "screenshot" ]; then
    shift 2
    output=""
    saw_pane=""
    while [ $# -gt 0 ]; do
        case "$1" in
            --output) output="$2"; shift 2 ;;
            --pane) saw_pane=1; shift 2 ;;
            *) shift ;;
        esac
    done
    if [ -n "$saw_pane" ] && [ -f "$state_dir/screenshot_reject_pane" ]; then
        echo "error: unexpected --pane: capture_shot must always capture the whole window" >&2
        exit 1
    fi
    if [ -f "$state_dir/screenshot_fail" ]; then
        echo "error: screenshot readback did not complete within 6s: display asleep" >&2
        exit 1
    fi
    if [ -f "$state_dir/screenshot_empty" ]; then
        : > "$output"
        exit 0
    fi
    printf 'PNGDATA' > "$output"
    echo "$output (1x1)"
    exit 0
fi
exit 1
"#,
            state_dir = state_dir.display()
        );
        let path = dir.join("fake-plexi");
        std::fs::write(&path, script).expect("write fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("mark fake binary executable");
        }
        path
    }

    /// Point a `LiveBackend` at [`write_fake_plexi_binary`] under a fresh
    /// per-test channel/state dir. Caller holds `LIVE_ENV_LOCK`.
    fn fake_live_backend(
        channel: &str,
        script_dir: &Path,
        state_dir: &Path,
        out_dir: &Path,
        no_shots: bool,
    ) -> LiveBackend {
        let binary = write_fake_plexi_binary(script_dir, state_dir);
        std::env::set_var("PLEXI_SCENE_CHANNEL", channel);
        std::env::set_var("PLEXI_SCENE_BIN", &binary);
        let backend = LiveBackend::from_env(out_dir, no_shots).expect("live config");
        std::env::remove_var("PLEXI_SCENE_CHANNEL");
        std::env::remove_var("PLEXI_SCENE_BIN");
        backend
    }

    #[test]
    fn live_owned_host_does_not_enqueue_a_second_terminal() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let mut backend = fake_live_backend(
            "test-single-seed",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            true,
        );
        backend.start_or_attach().unwrap();
        let args = std::fs::read_to_string(state_dir.path().join("start-args")).unwrap();
        assert_eq!(args.trim(), "host start --ephemeral");
        backend.teardown();
        assert!(backend.teardown.ok);
    }

    #[test]
    fn live_shot_step_writes_nonempty_png_and_records_it_in_the_report() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        let mut backend = fake_live_backend(
            "test-shot",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            false,
        );
        let mut shots = Vec::new();

        let detail = backend
            .exec(
                &Step::Shot {
                    shot: "balls.png".to_string(),
                },
                &mut shots,
            )
            .expect("shot step succeeds");

        let png_path = out_dir.path().join("balls.png");
        assert!(png_path.exists(), "shot writes a file to the scene out dir");
        let bytes = std::fs::metadata(&png_path).expect("stat shot").len();
        assert!(bytes > 0, "shot step must produce a non-empty PNG");
        assert_eq!(shots, vec![png_path.display().to_string()]);
        assert!(matches!(detail, Some(StepDetail::Message { .. })));
    }

    #[test]
    fn live_shot_step_never_crops_to_a_pane_even_when_one_was_last_opened() {
        // Regression for a live-testing find: `last_view_pane` tracks the last
        // *opened* pane, not the last *live* one. A scene that opens, closes,
        // and refocuses before its `shot` step (`pane-lifecycle.toml`) left a
        // stale pane id here; passing it to `--pane` failed the capture with
        // "pane 3 not found". `capture_shot` must always request the whole
        // window, matching the headless backend's unconditional full-frame
        // `shot` — never pass `--pane` at all, live pane or not.
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        // Any --pane flag fails the fake capture, so a passing shot here
        // proves capture_shot never sent one.
        std::fs::write(state_dir.path().join("screenshot_reject_pane"), "")
            .expect("seed reject-pane marker");
        let mut backend = fake_live_backend(
            "test-shot-pane",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            false,
        );
        backend.last_view_pane = Some(999); // stale: not a pane on this host
        let mut shots = Vec::new();

        backend
            .exec(
                &Step::Shot {
                    shot: "pane.png".to_string(),
                },
                &mut shots,
            )
            .expect("shot step must succeed without ever requesting a pane crop");

        assert!(out_dir.path().join("pane.png").exists());
    }

    #[test]
    fn live_shot_step_skipped_with_no_shots_never_invokes_the_capture_binary() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        // Force any capture attempt to fail loudly, so a passing skip proves
        // the binary was never invoked rather than invoked-and-ignored.
        std::fs::write(state_dir.path().join("screenshot_fail"), "").expect("seed fail marker");
        let mut backend = fake_live_backend(
            "test-shot-skip",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            true,
        );
        let mut shots = Vec::new();

        let detail = backend
            .exec(
                &Step::Shot {
                    shot: "skipped.png".to_string(),
                },
                &mut shots,
            )
            .expect("no-shots is a passing skip, never an error");

        assert!(shots.is_empty(), "no-shots must not record a capture");
        assert!(!out_dir.path().join("skipped.png").exists());
        assert!(matches!(
            detail,
            Some(StepDetail::Message { message }) if message.contains("no-shots")
        ));
    }

    #[test]
    fn live_shot_step_preserves_the_typed_capture_error_when_pixels_are_unavailable() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        std::fs::write(state_dir.path().join("screenshot_fail"), "").expect("seed fail marker");
        let mut backend = fake_live_backend(
            "test-shot-fail",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            false,
        );
        let mut shots = Vec::new();

        let error = backend
            .exec(
                &Step::Shot {
                    shot: "unreachable.png".to_string(),
                },
                &mut shots,
            )
            .expect_err("host's typed readback timeout must surface, not be swallowed");

        assert_eq!(error.code, "screenshot_failed");
        assert!(
            error.message.contains("did not complete within 6s"),
            "the host's own typed timeout text must survive: {}",
            error.message
        );
        assert!(shots.is_empty());
    }

    #[test]
    fn live_shot_step_fails_loudly_when_capture_reports_success_but_writes_nothing() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        std::fs::write(state_dir.path().join("screenshot_empty"), "").expect("seed empty marker");
        let mut backend = fake_live_backend(
            "test-shot-empty",
            script_dir.path(),
            state_dir.path(),
            out_dir.path(),
            false,
        );
        let mut shots = Vec::new();

        let error = backend
            .exec(
                &Step::Shot {
                    shot: "empty.png".to_string(),
                },
                &mut shots,
            )
            .expect_err("an exit-0 capture with no real pixels must still fail loudly");

        assert_eq!(error.code, "screenshot_failed");
        assert!(error.message.contains("is empty"));
        assert!(shots.is_empty());
    }

    #[test]
    fn live_scene_shot_step_produces_a_report_shot_and_still_tears_down_an_owned_host() {
        let _guard = LIVE_ENV_LOCK.lock().unwrap();
        let script_dir = tempfile::tempdir().expect("script dir");
        let state_dir = tempfile::tempdir().expect("state dir");
        let out_dir = tempfile::tempdir().expect("out dir");
        let scene_dir = tempfile::tempdir().expect("scene dir");
        let scene_path = scene_dir.path().join("shot-only.toml");
        std::fs::write(
            &scene_path,
            "suite = false\n\n[[steps]]\nshot = \"host.png\"\n",
        )
        .expect("write scene");
        let binary = write_fake_plexi_binary(script_dir.path(), state_dir.path());

        std::env::set_var("PLEXI_SCENE_CHANNEL", "test-shot-e2e");
        std::env::set_var("PLEXI_SCENE_BIN", &binary);
        std::env::remove_var("PLEXI_SCENE_ATTACH");
        std::env::remove_var("PLEXI_SCENE_OWNER_FILE");

        let report = run_live_scene(&scene_path, out_dir.path(), false);

        std::env::remove_var("PLEXI_SCENE_CHANNEL");
        std::env::remove_var("PLEXI_SCENE_BIN");

        assert!(report.passed, "scene must pass: {report:?}");
        assert_eq!(report.shots.len(), 1, "the shot step must record its PNG");
        let shot_path = PathBuf::from(&report.shots[0]);
        assert!(shot_path.exists());
        assert!(
            std::fs::metadata(&shot_path)
                .expect("stat report shot")
                .len()
                > 0
        );
        assert!(
            report.teardown.attempted,
            "a runner-started host must attempt teardown even though the scene only shot"
        );
        assert!(
            report.teardown.ok,
            "owned-host teardown must succeed: {report:?}"
        );
        assert!(
            !state_dir.path().join("running").exists(),
            "teardown must actually stop the owned fake host"
        );
    }

    #[test]
    fn report_schema_has_backend_channel_errors_and_teardown_parity() {
        let report = failed_report(
            "parity".to_string(),
            SceneError::new("eventual_timeout", "bounded wait expired"),
        );
        let json = serde_json::to_value(report).expect("serialize report");

        assert_eq!(json["schema_version"], SCENE_REPORT_SCHEMA_VERSION);
        assert_eq!(json["backend"], "headless");
        assert!(json.get("channel").is_some());
        assert_eq!(json["steps"][0]["error"]["code"], "eventual_timeout");
        assert!(json.get("teardown").is_some());
    }

    #[test]
    fn real_host_status_json_classifies_running_and_stopped() {
        let running = serde_json::json!({
            "ready": true,
            "pane_count": 2,
            "pid": 47709,
            "socket": "/tmp/notify.sock"
        });
        let starting = serde_json::json!({
            "ready": false,
            "pane_count": null,
            "pid": 47709,
            "socket": "/tmp/notify.sock"
        });
        let stopped = serde_json::json!({
            "ready": false,
            "pane_count": null,
            "pid": null,
            "socket": "/tmp/notify.sock"
        });

        assert_eq!(classify_host_status(&running), HostStatusClass::Running);
        assert_eq!(classify_host_status(&starting), HostStatusClass::Running);
        assert_eq!(classify_host_status(&stopped), HostStatusClass::Stopped);
        assert_eq!(
            classify_host_status(&serde_json::json!({})),
            HostStatusClass::Unknown
        );
    }

    #[test]
    fn live_seed_readiness_requires_ready_and_declared_pane_count() {
        assert!(!host_seed_ready(
            &serde_json::json!({"ready": false, "pane_count": 1, "pid": 42}),
            1,
        ));
        assert!(!host_seed_ready(
            &serde_json::json!({"ready": true, "pane_count": 0, "pid": 42}),
            1,
        ));
        assert!(host_seed_ready(
            &serde_json::json!({"ready": true, "pane_count": 1, "pid": 42}),
            1,
        ));
    }

    #[test]
    fn live_seed_readiness_timeout_is_bounded() {
        let error = poll_until(Duration::from_millis(3), Duration::from_millis(1), || {
            host_seed_ready(
                &serde_json::json!({"ready": true, "pane_count": 0, "pid": 42}),
                1,
            )
            .then_some(())
        })
        .unwrap_err();

        assert_eq!(error.code, "eventual_timeout");
    }

    #[test]
    fn bounded_eventual_timeout_is_structured() {
        let error = poll_until(Duration::from_millis(3), Duration::from_millis(1), || {
            None::<()>
        })
        .unwrap_err();

        assert_eq!(error.code, "eventual_timeout");
    }

    #[test]
    fn live_backend_real_host_polls_use_the_central_boundary() {
        let source = include_str!("scenes.rs");
        let start = source
            .find("impl LiveBackend {")
            .expect("LiveBackend implementation exists");
        let end = source[start..]
            .find("\n}\n\nfn geometry_failures")
            .map(|offset| start + offset)
            .expect("LiveBackend implementation has a stable end marker");
        let live_backend = &source[start..end];

        assert!(
            !live_backend.contains("Instant::now"),
            "LiveBackend host polling must use poll_live_until, never a raw deadline"
        );
        assert!(
            !live_backend.contains("poll_until("),
            "LiveBackend host polling must use load-aware poll_live_until"
        );
        assert!(
            !live_backend.contains("std::thread::sleep(LIVE_POLL_INTERVAL)"),
            "LiveBackend host polling must let poll_live_until own poll cadence"
        );
    }

    #[test]
    fn ownership_marker_distinguishes_runner_host_from_attached_host() {
        let dir = tempfile::tempdir().expect("marker dir");
        let marker = dir.path().join("owner");
        assert!(!marker.exists(), "attached host has no ownership marker");

        std::fs::write(&marker, "pr-4242\n").expect("write owner marker");
        assert!(
            marker.exists(),
            "runner-owned host authorizes interrupt cleanup"
        );

        std::fs::remove_file(&marker).expect("clear marker after teardown");
        assert!(
            !marker.exists(),
            "successful teardown revokes cleanup authority"
        );
    }

    #[test]
    fn live_context_count_includes_empty_contexts_and_has_pane_fallback() {
        let contexts = serde_json::json!([
            {"context_id": 10, "is_active": true},
            {"context_id": 20, "is_active": false}
        ]);
        let panes = vec![serde_json::json!({"id": 1, "context_id": 10})];

        assert_eq!(live_context_count(Some(&contexts), &panes), 2);
        assert_eq!(live_context_count(None, &panes), 1);
    }

    #[test]
    fn live_builtin_open_resolves_explicit_cwd_for_command() {
        let open = OpenSpec::Builtin {
            id: "file_browser".to_string(),
            handle: "files".to_string(),
            cwd: Some("tests".to_string()),
            args: Vec::new(),
        };

        let cwd = live_builtin_cwd(&open).expect("explicit builtin cwd");

        assert_eq!(cwd, Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"));
    }

    #[test]
    fn live_whole_host_target_fails_explicitly() {
        let handles = PaneHandles::default();

        let error = resolve_live_pane_target(&handles, "host", "key input").unwrap_err();

        assert_eq!(error.code, "unsupported_live_target");
    }
}
