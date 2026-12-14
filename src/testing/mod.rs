//! HostHarness — headless egui test harness for host self-validation (issue #552).
//!
//! Layers:
//!   1. `HostHarness` — runs `PlexiApp` in a headless `egui::Context`. Input
//!      events are injected via `RawInput`; observable state is extracted into
//!      `HostSnapshot` after each frame.
//!   2. Pane/IPC injection for host-model behavior without a display server.

/// Prompt-equals-infrastructure-fail, as a mechanism rather than a rule
/// (2026-07-28 keychain incident): a pre-main constructor disables keychain
/// user interaction for the whole test process before `main`/libtest run —
/// so it covers code outside test bodies too (ordering relative to other
/// pre-main initializers is unspecified; none in this binary touch the
/// keychain). A keychain call that would have raised a macOS credential
/// dialog fails loudly instead of prompting: observed on the ACL value-read
/// path as `errSecAuthFailed` (-25293), not the keychain-level
/// `errSecInteractionNotAllowed` (-25308) the API name suggests — same
/// error-not-dialog class, recorded errno from the live falsification.
/// `__mod_init_func` is the macOS constructor section (what the `ctor`
/// crate emits); no dependency needed. The returned lock is leaked
/// deliberately — its `Drop` would re-enable interaction.
///
/// Honest scope: this suppresses UI, not access. Mechanism A (the
/// `system_store()` seam in `src/workspace/secrets/`) removes every
/// keychain ROUTE in our own code from test builds, and this guard removes
/// PROMPTS — but the `security_framework` dependency itself is callable
/// from any test in this crate (a same-crate test sees all dependencies;
/// no cfg can hide one), and a deliberate direct call performs a real,
/// silent, unprompted keychain operation. That is banned by contract
/// (`src/workspace/AGENTS.md`) and is genuinely closed only by pointing the
/// process's keychain search list at a throwaway keychain — stint 0603.
/// This module is itself the one sanctioned `security_framework` call site
/// in test builds.
#[cfg(all(test, target_os = "macos"))]
mod keychain_prompt_guard {
    extern "C" fn disable_keychain_prompts() {
        use security_framework::os::macos::keychain::SecKeychain;
        match SecKeychain::disable_user_interaction() {
            Ok(lock) => std::mem::forget(lock),
            Err(e) => {
                eprintln!(
                    "FATAL: could not disable keychain user interaction for the test process \
                     ({e}); refusing to run — a test that can prompt is an infrastructure failure"
                );
                std::process::abort();
            }
        }
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func"]
    static GUARD: extern "C" fn() = disable_keychain_prompts;
}

use crate::app::permissions::PluginPermissions;
use crate::app::PlexiApp;
use crate::config::set_test_profile_dir;
use crate::host::pane::{Pane, ViewPane, ViewRuntime};
use plexi_protocol::HostRequest;
use plexi_host_model::model::PaneId;
use egui::RawInput;
use std::collections::HashMap;
use std::sync::{atomic::AtomicU64, Arc};

pub(crate) mod approval_clock;
mod timeout;
pub(crate) mod source_tree;
pub(crate) mod reply;
pub(crate) mod test_log;
pub(crate) use timeout::load_aware_timeout;

// ─── HostSnapshot ────────────────────────────────────────────────────────────

/// Observable state extracted from `PlexiApp` after a frame. Returned by
/// `HostHarness::state()` — tests assert against this instead of reaching
/// into `PlexiApp` internals.
#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub open_panes: Vec<PaneId>,
    pub pane_titles: HashMap<PaneId, String>,
}

impl HostSnapshot {
    fn from_plugin(app: &PlexiApp) -> Self {
        let win = &app.windows[app.active_window];
        let open_panes: Vec<PaneId> = win.panes.keys().copied().collect();
        let pane_titles: HashMap<PaneId, String> = win
            .panes
            .iter()
            .map(|(id, pane)| {
                let title = match pane {
                    Pane::View(p) => p.name.clone(),
                    Pane::Terminal(p) => p.display_name().unwrap_or("Terminal").to_string(),
                    Pane::Portal(p) => format!("Portal({})", p.target_context_id),
                };
                (*id, title)
            })
            .collect();
        Self {
            open_panes,
            pane_titles,
        }
    }
}

/// Queue these press and release edges together in one RawInput frame.
pub(crate) fn physical_key_taps(keys: &[egui::Key]) -> impl Iterator<Item = egui::Event> + '_ {
    keys.iter().flat_map(|&key| {
        [true, false].map(move |pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        })
    })
}

/// Install an embedded plugin in the isolated profile and open it by id.
pub(crate) fn open_bundled_view(
    app: &mut PlexiApp,
    id: &str,
    args: &[String],
    workspace: std::path::PathBuf,
) -> Result<PaneId, String> {
    open_bundled_view_with_layout(app, id, None, args, workspace)
}

/// [`open_bundled_view`] with an explicit placement (`overlay`, `tab`, `split_h`).
pub(crate) fn open_bundled_view_with_layout(
    app: &mut PlexiApp,
    id: &str,
    layout: Option<&str>,
    args: &[String],
    workspace: std::path::PathBuf,
) -> Result<PaneId, String> {
    if !crate::cli::install_host::is_bundled_plugin_id(id) {
        return Err(format!("unknown bundled plugin '{id}'"));
    }
    let plugins = crate::config::config_dir().join("plugins");
    if !plugins.join(id).is_dir() {
        crate::cli::install_host::test_support::extract_bundled(id, &plugins);
        app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
    }
    let before = HostSnapshot::from_plugin(app).open_panes;
    let focused =
        app.launch_view_by_id_with_layout(id, layout.map(str::to_string), args, Some(workspace))?;
    HostSnapshot::from_plugin(app)
        .open_panes
        .into_iter()
        .find(|pane| !before.contains(pane))
        .or(focused)
        .ok_or_else(|| format!("no pane appeared after opening bundled '{id}'"))
}

// ─── HostHarness ─────────────────────────────────────────────────────────────

/// Process-wide pane-id block allocator for test hosts.
///
/// `cargo test` runs every `#[test]` in one process across a thread pool, and
/// production singletons that are correctly process-global in a real host
/// (e.g. `plexi_ai::tool_dispatch::GLOBAL_REGISTRY`, keyed by `pane_id`) stay
/// exactly that global in test builds too — there is no per-test process to
/// isolate them. `HostModel` is the allocator for panes opened through the
/// plugin (`open_view_by_path`, scenes). `HostHarness` keeps a second counter
/// for panes it inserts directly. Both draw from this atomic, and
/// `PlexiApp::new_for_test` seeds `HostModel` from it. A fixed start of `1`
/// made every chess launch and every scene claim pane 1; `ViewPane`'s drop
/// then unregistered whichever test still held that key.
static NEXT_TEST_PANE_ID_BLOCK: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(100);

/// Reserve a fresh block of pane ids for one test host. `10_000` is far more
/// than any single test creates, so blocks never collide; `u64` has no
/// realistic risk of exhausting across even a very large test run.
pub(crate) fn reserve_pane_id_block() -> u64 {
    NEXT_TEST_PANE_ID_BLOCK.fetch_add(10_000, std::sync::atomic::Ordering::SeqCst)
}

static NEXT_TEST_CONTEXT_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1_000_000);

/// Reserve a context id for one harness window.
///
/// `plexi_ai::tool_dispatch::GLOBAL_REGISTRY` is process-global and namespaces
/// tools by `context_id`. `new_for_test` starts every plugin at context 1, so
/// concurrent chess tests otherwise see one namespace. Ids start at 1_000_000
/// so they stay clear of the small ids fixtures still use for a second context.
pub(crate) fn reserve_test_context_id() -> u64 {
    NEXT_TEST_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// A private, per-process directory for a test fixture that needs a real
/// context or workspace root.
///
/// Never hand a fixture `std::env::temp_dir()` itself. Opening a context at a
/// root makes the host write workspace state under it — `<root>/.plexi*/` —
/// and on Linux `temp_dir()` is the shared `/tmp`, the parent of every
/// `tempfile::tempdir()` in the suite. One such fixture turns `/tmp` into a
/// workspace and the workspace-resolution tests then fail on every later run,
/// on a machine where nothing changed. macOS hides this: `temp_dir()` is a
/// private per-user dir there.
#[cfg(test)]
pub(crate) fn scratch_context_root(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("plexi-scratch-{label}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Headless egui test harness wrapping `PlexiApp`.
///
/// ```rust,no_run
/// let mut h = HostHarness::new();
/// let pane = h.add_test_pane();
/// h.inject_ipc(HostRequest::SetPipStatus {
///     pane_id: pane,
///     status: plexi_protocol::PipStatus::Green,
/// });
/// h.run_frames(1);
/// ```
pub struct HostHarness {
    /// The plugin under test.
    pub app: PlexiApp,
    /// Shared egui context — same instance that `plugin.ctx` holds.
    ctx: egui::Context,
    /// Next pane id to assign.
    next_pane_id: u64,
    /// IPC mailbox for injecting HostRequests into the pane_ipc channel.
    pub ipc_tx: crate::app::ui_mailbox::UiMailbox<crate::app::socket_caller::PaneIpcMessage>,
    /// Platform output from the most recently completed frame.
    /// Contains clipboard writes, open URLs, etc.
    pub last_platform_output: egui::PlatformOutput,
    /// Full output from the most recently completed frame, retained for offscreen render.
    pub last_full_output: Option<egui::FullOutput>,
    /// When the most recent pass, visible or hidden, asked egui for the next
    /// one: `Duration::MAX` means an idle host runs no further pass.
    pub last_repaint_delay: std::time::Duration,
    /// Offscreen renderer for headless screenshots.
    renderer: egui_kittest::LazyRenderer,
    /// Keeps the per-test tempdir alive for the harness lifetime when owned; auto-deletes on drop.
    _profile_dir: Option<crate::host::flight_recorder::HarnessProfile>,
    /// Profile directory backing this harness (`workspaces/default.json`, `config.toml`, etc.).
    profile_path: std::path::PathBuf,
    /// Isolated workspace root for panes the harness creates. Held alive for the
    /// harness lifetime and auto-deleted on drop, so any channel dir a pane
    /// writes (e.g. the assistant's `AssistantStore`) lands here — never in the
    /// shared `std::env::temp_dir()` root, where it would leak into the walk-up
    /// path of every other test's tempdir.
    _workspace_dir: tempfile::TempDir,
    /// Keeps the thread-local profile dir override active for the harness lifetime.
    _profile_guard: crate::config::TestProfileDirGuard,
    /// Same isolation for the channel-neutral shared dir (`~/.plexi`), which is
    /// where user-data tiers live (`state_scope::UserDataKind`). Without this a
    /// test touching the global notes tier would read and write the developer's
    /// real notes — `config_dir()` isolation alone does not cover it, because the
    /// shared dir is deliberately *not* channel-scoped. Rooted at
    /// `<profile_path>/shared` so a second harness booted via
    /// [`Self::from_profile_dir`] shares the same global user-data tier.
    _shared_guard: crate::config::TestSharedDirGuard,
}

impl HostHarness {
    pub(crate) fn write_saved_command_fixture(&self, name: &str, definition: toml::Table) {
        let dir = self.workspace_root().join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).expect("create workspace config");
        let commands = toml::Table::from_iter([(name.into(), toml::Value::Table(definition))]);
        let doc = toml::Table::from_iter([("commands".into(), toml::Value::Table(commands))]);
        std::fs::write(dir.join("commands.toml"), toml::to_string(&doc).unwrap())
            .expect("write saved command fixture");
    }

    /// Create a harness with an empty `PlexiApp` and a 1280×800 viewport.
    pub fn new() -> Self {
        test_log::install();
        let profile_dir = tempfile::TempDir::new().expect("failed to create test profile tempdir");
        let profile_path = profile_dir.path().to_path_buf();
        let shared_path = profile_path.join("shared");
        std::fs::create_dir_all(&shared_path).expect("failed to create test shared dir");
        let workspace_dir =
            tempfile::TempDir::new().expect("failed to create test workspace tempdir");
        let profile_guard = set_test_profile_dir(profile_path.clone());
        let shared_guard = crate::config::set_test_shared_dir(shared_path);
        let ctx = egui::Context::default();
        let frame_tick = Arc::new(AtomicU64::new(0));
        let (mut app, ipc_tx) = PlexiApp::new_for_test(ctx.clone(), frame_tick);
        let ws_path = workspace_dir.path().to_path_buf();
        let _ = crate::workspace::secrets::ensure_plugin_state_gitignore(&ws_path);
        app.router.get_mut(0).root = ws_path.clone();
        app.windows[0].path = ws_path;
        app.set_initial_context_id_for_test(reserve_test_context_id());
        // `add_test_pane` draws from `next_pane_id`. Launches draw from
        // `HostModel`, which starts at 1 in every `new_for_test`. Seed a
        // second block so two harnesses cannot register the same pane id
        // into the process-global tool registry.
        app.host.seed_next_pane_id(reserve_pane_id_block());
        Self {
            app,
            ctx,
            next_pane_id: reserve_pane_id_block(),
            ipc_tx,
            last_platform_output: egui::PlatformOutput::default(),
            last_full_output: None,
            last_repaint_delay: std::time::Duration::MAX,
            renderer: egui_kittest::LazyRenderer::default(),
            _profile_dir: Some(crate::host::flight_recorder::HarnessProfile(profile_dir)),
            profile_path,
            _workspace_dir: workspace_dir,
            _profile_guard: profile_guard,
            _shared_guard: shared_guard,
        }
    }

    /// Boot a `HostHarness` from a caller-managed `profile_dir`. If
    /// `<profile_dir>/workspaces/default.json` already exists, reconstructs
    /// windows, contexts, heartbeats, and focus state through
    /// [`crate::app::restore_workspace`] and installs the restored workspace
    /// into the harness's `PlexiApp`.
    pub fn from_profile_dir(profile_dir: impl Into<std::path::PathBuf>) -> Self {
        let profile_path = profile_dir.into();
        let shared_path = profile_path.join("shared");
        std::fs::create_dir_all(&shared_path).expect("failed to create test shared dir");
        let workspace_dir =
            tempfile::TempDir::new().expect("failed to create test workspace tempdir");
        let profile_guard = set_test_profile_dir(profile_path.clone());
        let shared_guard = crate::config::set_test_shared_dir(shared_path);
        let ctx = egui::Context::default();
        let frame_tick = Arc::new(AtomicU64::new(0));
        let config = crate::config::PlexiConfig::load_with_workspace(None);
        let (mut app, ipc_tx) = PlexiApp::new_for_test_with_config(ctx.clone(), frame_tick, config);
        app.permission_store_dir = profile_path.clone();
        app.focus_journal_path = profile_path.join("focus-journal.jsonl");

        // Mirrors `PlexiApp::new`: an unusable file blocks this session's saves.
        let loaded = crate::workspace::WorkspaceFile::load_from(&profile_path);
        if let Err(error) = &loaded {
            if error.save_block().is_some() {
                app.workspace_load_failure = Some(error.clone());
            }
        }
        let restored = loaded.ok().and_then(|ws| {
            let cfg = app.config.clone();
            let colors = app.colors.clone();
            let pty_event_tx = app.pty_event_tx.clone();
            crate::app::restore_workspace(
                ws,
                &cfg,
                crate::app::WorkspaceRestoreCollaborators {
                    profile_dir: &profile_path,
                    colors: &colors,
                    hot_reload: &mut app.hot_reload,
                    state_watch: &mut app.state_watch,
                    terminal_spawner: Some((&ctx, &pty_event_tx)),
                },
            )
        });
        if let Some(restored) = restored {
            app.install_restored_workspace(restored);
        } else {
            app.set_initial_context_id_for_test(reserve_test_context_id());
            app.host.seed_next_pane_id(reserve_pane_id_block());
        }

        Self {
            app,
            ctx,
            next_pane_id: reserve_pane_id_block(),
            ipc_tx,
            last_platform_output: egui::PlatformOutput::default(),
            last_full_output: None,
            last_repaint_delay: std::time::Duration::MAX,
            renderer: egui_kittest::LazyRenderer::default(),
            _profile_dir: None,
            profile_path,
            _workspace_dir: workspace_dir,
            _profile_guard: profile_guard,
            _shared_guard: shared_guard,
        }
    }

    /// Profile directory backing this harness (`workspaces/default.json`, etc.).
    pub fn profile_dir(&self) -> &std::path::Path {
        &self.profile_path
    }

    // ── Pane management ──────────────────────────────────────────────────────

    /// Add a builtin view pane (not a Terminal) for host testing.
    /// The pane has builtin permissions (all capability checks pass).
    pub fn add_test_pane(&mut self) -> PaneId {
        self.add_test_pane_with_permissions(PluginPermissions::builtin())
    }

    /// Add a test view pane with the given permissions.
    pub fn add_test_pane_with_permissions(&mut self, permissions: PluginPermissions) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;

        // Root the file browser in the harness's empty workspace dir — NEVER
        // the real temp_dir(), which on a dev machine can hold ~50k entries
        // and balloons any test that renders the pane by gigabytes.
        let browser_root = self._workspace_dir.path().to_path_buf();
        let view_pane = ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
                browser_root.clone(),
            ))),
            workspace_root: browser_root,
            permissions,
            manifest_id: "test".to_string(),
            name: "Test App".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: HashMap::new(),
            semantic_state: Default::default(),
        };

        let win = &mut self.app.windows[0];
        win.panes
            .insert(pane_id, Pane::View(Box::new(view_pane)))
            .unwrap();
        let tile_id = win.tree.tiles.insert_pane(pane_id);
        if win.tree.root.is_none() {
            win.tree.root = Some(tile_id);
        }

        pane_id
    }

    /// Add a builtin Assistant view pane backed by an inert AI broker. Used by
    /// input-ownership tests that assert on the composer's observable state.
    /// Always lands in `windows[0]` — for a pane in a specific (e.g.
    /// secondary-context) window, use
    /// [`Self::add_assistant_pane_in_window`].
    pub fn add_assistant_pane(&mut self) -> PaneId {
        self.add_assistant_pane_in_window(0)
    }

    /// Like [`Self::add_assistant_pane`] but lands the pane in `windows[win_idx]`
    /// — lets a multi-context test put an Assistant pane in a specific
    /// (non-active) context's window (stint 0724 Phase C connector-tool
    /// reachability regression coverage).
    pub fn add_assistant_pane_in_window(&mut self, win_idx: usize) -> PaneId {
        struct InertBroker;
        impl crate::plexi_ai::broker::AiBroker for InertBroker {
            fn dispatch(
                &self,
                request: crate::plexi_ai::broker::AiBrokerRequest,
                _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
            ) -> crate::plexi_ai::broker::AiBrokerResponse {
                log::warn!(
                    "testing: InertBroker dispatch for '{}' — no AI in harness",
                    request.plugin_id
                );
                crate::plexi_ai::broker::AiBrokerResponse {
                    content: None,
                    tokens_in: 0,
                    tokens_out: 0,
                    error: Some("no AI broker in HostHarness".to_string()),
                }
            }
        }
        self.add_assistant_pane_with_broker(win_idx, Arc::new(InertBroker))
    }

    /// Like [`Self::add_assistant_pane_in_window`] with a caller-supplied broker,
    /// so a host-command test can stub the model without a network provider.
    pub fn add_assistant_pane_with_broker(
        &mut self,
        win_idx: usize,
        broker: Arc<dyn crate::plexi_ai::broker::AiBroker>,
    ) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;
        let workspace_root = self._workspace_dir.path().to_path_buf();
        // Scope the store to the target window's own context — never
        // `windows[0]`'s, so a pane placed in a secondary context gets that
        // context's identity.
        let context_id = self.app.windows[win_idx].context_id;
        let mut assistant = crate::assistant::AssistantView::new(
            workspace_root.clone(),
            broker,
            &crate::config::config_dir(),
            context_id,
        );
        crate::app::view_trait::View::bind_host_identity(&mut assistant, pane_id, context_id);
        let view_pane = ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            runtime: ViewRuntime::Builtin(Box::new(assistant)),
            workspace_root,
            permissions: PluginPermissions::builtin(),
            manifest_id: "assistant".to_string(),
            name: "Assistant".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: HashMap::new(),
            semantic_state: Default::default(),
        };
        let win = &mut self.app.windows[win_idx];
        win.panes
            .insert(pane_id, Pane::View(Box::new(view_pane)))
            .unwrap();
        let tile_id = win.tree.tiles.insert_pane(pane_id);
        // Join the layout so this pane actually renders each frame — a tile
        // outside the root container would never reach the tiling behavior.
        match win.tree.root {
            None => win.tree.root = Some(tile_id),
            Some(old_root) => {
                let new_root = win
                    .tree
                    .tiles
                    .insert_horizontal_tile(vec![old_root, tile_id]);
                win.tree.root = Some(new_root);
            }
        }
        pane_id
    }

    /// Mutable access to an assistant pane's concrete plugin for state assertions.
    /// Searches every window, not just `windows[0]` — a pane placed via
    /// [`Self::add_assistant_pane_in_window`] with a non-zero index must
    /// still be found.
    pub fn assistant_mut(&mut self, pane_id: PaneId) -> &mut crate::assistant::AssistantView {
        let pane = self
            .app
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .expect("assistant pane not found");
        let ViewRuntime::Builtin(app) = &mut pane.as_view_mut().expect("not a view pane").runtime
        else {
            panic!("pane {pane_id} is not a builtin plugin");
        };
        app.as_any_mut()
            .downcast_mut::<crate::assistant::AssistantView>()
            .expect("pane is not an AssistantView")
    }

    /// Mutable access to a text-editor pane's concrete plugin for scroll/focus
    /// assertions. Searches every window, matching [`Self::assistant_mut`].
    pub fn text_editor_mut(
        &mut self,
        pane_id: PaneId,
    ) -> &mut crate::app::text_editor_view::TextEditorView {
        let pane = self
            .app
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .expect("text editor pane not found");
        let ViewRuntime::Builtin(app) = &mut pane.as_view_mut().expect("not a view pane").runtime
        else {
            panic!("pane {pane_id} is not a builtin plugin");
        };
        app.as_any_mut()
            .downcast_mut::<crate::app::text_editor_view::TextEditorView>()
            .expect("pane is not a TextEditorView")
    }

    // ── Frame pump ───────────────────────────────────────────────────────────

    /// Run one egui frame with the given raw input.
    ///
    /// Mirrors eframe's visible-window pass: `raw_input_hook`, then `logic`,
    /// then `ui` inside one egui pass — the same order
    /// `epi_integration::update` uses. One pass; see [`Self::frame_pass`].
    pub fn frame(&mut self, input: RawInput) -> &mut Self {
        self.frame_pass(input)
    }

    /// Exactly one eframe pass for one delivery. Tests cut between deliveries
    /// here, so it must never drain input held for later passes.
    pub fn frame_pass(&mut self, mut input: RawInput) -> &mut Self {
        let app = &mut self.app;
        use eframe::App;
        app.raw_input_hook(&self.ctx, &mut input);
        let full_output = self.ctx.run_ui(input, |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
            app.ui(ui, &mut eframe::Frame::_new_kittest());
        });
        use egui_kittest::TestRenderer;
        self.renderer.handle_delta(&full_output.textures_delta);
        self.last_platform_output = full_output.platform_output.clone();
        self.last_repaint_delay = root_repaint_delay(&full_output);
        self.last_full_output = Some(full_output);
        self
    }

    /// Run one egui pass the way eframe runs it for a *hidden* window
    /// (minimized, or fully occluded by other windows): `raw_input_hook` and
    /// `App::logic` only — `App::ui` runs only while injected input is queued
    /// (stint 2141), and paints nothing. External servicing
    /// (pane IPC, spawn queue, PTY events, shutdown) must complete on these
    /// passes alone; anything only drained in `ui` wedges until the window is
    /// next uncovered.
    pub fn hidden_frame(&mut self) -> &mut Self {
        self.hidden_frame_with(Vec::new())
    }

    /// A hidden pass that also delivers `events`.
    pub fn hidden_frame_with(&mut self, events: Vec<egui::Event>) -> &mut Self {
        let app = &mut self.app;
        use eframe::App;
        let viewport_id = egui::ViewportId::ROOT;
        let mut input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        input.viewports.entry(viewport_id).or_default().occluded = Some(true);
        // As the patched eframe does: `ui` runs, unpainted, while the app
        // holds injected input (`App::wants_hidden_ui_pass`).
        let run_ui = app.wants_hidden_ui_pass();
        app.raw_input_hook(&self.ctx, &mut input);
        let full_output = self.ctx.run_ui(input, |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
            if run_ui {
                app.ui(ui, &mut eframe::Frame::_new_kittest());
            }
        });
        use egui_kittest::TestRenderer;
        self.renderer.handle_delta(&full_output.textures_delta);
        self.last_repaint_delay = root_repaint_delay(&full_output);
        self.last_platform_output = full_output.platform_output;
        self
    }

    /// Run hidden passes only when the previous pass scheduled one, sleeping
    /// its requested delay first: an idle, occluded host with no input. Stops
    /// when a pass schedules nothing and returns how many passes ran; panics
    /// past `max_passes`, which means the host never goes idle.
    pub fn run_scheduled_hidden_frames(&mut self, max_passes: u32) -> u32 {
        for passes in 0..=max_passes {
            if self.last_repaint_delay == std::time::Duration::MAX {
                return passes;
            }
            std::thread::sleep(self.last_repaint_delay);
            self.hidden_frame();
        }
        panic!(
            "host still scheduling passes after {max_passes} (last delay {:?})",
            self.last_repaint_delay
        );
    }

    /// Run `n` hidden-window passes. See [`Self::hidden_frame`].
    pub fn run_hidden_frames(&mut self, n: u32) -> &mut Self {
        for _ in 0..n {
            self.hidden_frame();
        }
        self
    }

    /// Run hidden passes until no launch is waiting on its checkout worker
    /// (stint 1960), failing past a load-aware bound.
    pub fn wait_for_launches(&mut self) -> &mut Self {
        let limit = load_aware_timeout(std::time::Duration::from_secs(60));
        let start = std::time::Instant::now();
        while !self.app.pending_launches.is_empty() {
            assert!(
                start.elapsed() < limit,
                "{} launch(es) still preparing a checkout after {limit:?}",
                self.app.pending_launches.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.hidden_frame();
        }
        self
    }

    /// Run `n` idle frames (no input events).
    pub fn run_frames(&mut self, n: u32) -> &mut Self {
        for _ in 0..n {
            self.frame(RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            });
        }
        self
    }

    // ── State inspection ─────────────────────────────────────────────────────

    /// Snapshot observable state from the plugin after the last frame.
    pub fn state(&self) -> HostSnapshot {
        HostSnapshot::from_plugin(&self.app)
    }

    /// Number of panes in the active window.
    pub fn pane_count(&self) -> usize {
        self.app.windows[self.app.active_window].panes.len()
    }

    /// Number of windows in the active window list.
    pub fn window_count(&self) -> usize {
        self.app.windows.len()
    }

    /// Stint 1230: assert that `windows[window]` is settled after a tree
    /// mutation, with no frame run in between. Settled means the tree is
    /// already in the host's simplified form (so egui's per-frame simplify
    /// cannot re-id a tile under the window's focus), `focused_pane` and any
    /// `zoomed_pane` name `Tile::Pane` tiles of that tree, and the workspace
    /// saves. `step` names the mutation in failure messages.
    pub fn assert_window_settled(&mut self, window: usize, step: &str) {
        let win = &self.app.windows[window];
        let mut simplified = win.tree.clone();
        simplified.simplify(&crate::spatial::tiling::host_simplification_options());
        assert!(
            simplified == win.tree,
            "{step}: window {window} tree is not simplified; the next frame would re-id its tiles"
        );
        let is_pane = |tile: egui_tiles::TileId| {
            matches!(win.tree.tiles.get(tile), Some(egui_tiles::Tile::Pane(_)))
        };
        assert!(
            win.focused_pane.is_some_and(is_pane),
            "{step}: window {window} focused_pane {:?} must be a Tile::Pane",
            win.focused_pane
        );
        assert!(
            win.zoomed_pane.is_none_or(is_pane),
            "{step}: window {window} zoomed_pane {:?} must be a Tile::Pane",
            win.zoomed_pane
        );
        assert!(
            self.app.save_workspace_now(),
            "{step}: workspace save failed for window {window}"
        );
    }

    /// Focus a pane by PaneId, looking up its TileId in the active window's
    /// tile tree. No-op if the pane has no corresponding tile.
    pub fn focus_pane(&mut self, pane_id: PaneId) -> &mut Self {
        let win = &mut self.app.windows[self.app.active_window];
        let tile_id = win.tree.tiles.iter().find_map(|(tid, tile)| {
            if let egui_tiles::Tile::Pane(pid) = tile {
                if *pid == pane_id {
                    Some(tid)
                } else {
                    None
                }
            } else {
                None
            }
        });
        if tile_id.is_some() {
            win.focused_pane = tile_id.copied();
            self.app.resume_standby_pane(pane_id).expect("standby wake");
            self.app.focus_pane_in_strip(pane_id);
        } else {
            win.focused_pane = None;
        }
        self
    }

    /// Split off a real terminal pane, focus it, and settle enough frames for
    /// the reconciler to establish the terminal's egui focus *and* its stint
    /// 0505 traversal-key lock. The lock only applies once the terminal has
    /// held egui focus for a prior frame (`set_focus_lock_filter`'s
    /// `had_focus_last_frame` gate), so a single frame is not enough — tests
    /// asserting that Tab/Escape reach the PTY must start from a settled
    /// terminal. Returns the terminal's `PaneId`.
    pub fn add_focused_terminal(&mut self) -> PaneId {
        if self.app.windows[0].tree.root.is_none() {
            let view_pane = self.add_test_pane();
            self.focus_pane(view_pane);
        } else if self.app.windows[0].focused_pane.is_none() {
            if let Some(root) = self.app.windows[0].tree.root {
                self.app.windows[0].focused_pane = self.app.windows[0].find_first_pane_in(root);
            }
        }
        self.run_frames(1);
        let term = self
            .app
            .split_focused(true, None, false, false, None)
            .expect(
                "split_focused did not create a terminal pane; the cause is the \
                 `PTY spawn ... failed` error line in this test's captured output",
            );
        self.focus_pane(term);
        self.run_frames(3);
        term
    }

    /// Mutable access to a terminal pane's backend, for input-tap assertions
    /// (`enable_input_tap` / `take_input_tap`) that prove a keystroke reached
    /// the PTY writer.
    /// The shell pid of terminal `pane_id`, wherever its window is.
    pub fn shell_pid(&self, pane_id: PaneId) -> u32 {
        self.app
            .terminal_incarnation(pane_id)
            .expect("pane is not a terminal")
            .backend
            .child_pid()
    }

    /// The origin a socket request from terminal `pane_id`'s own shell gets.
    pub fn origin_from_pane(&self, pane_id: PaneId) -> crate::broker::caller::RequestOrigin {
        self.app.socket_origin_for_pids(&[self.shell_pid(pane_id)])
    }

    pub fn terminal_backend(&mut self, pane_id: PaneId) -> &mut egui_term::TerminalBackend {
        &mut self
            .app
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .and_then(|pane| pane.as_terminal_mut())
            .expect("pane is not a terminal")
            .backend
    }

    /// Run one frame delivering a single key press (with modifiers) through the
    /// production `RawInput` path — the same route a physical keystroke takes.
    pub fn press_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) -> &mut Self {
        self.frame(RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        })
    }

    /// Render the current frame's output to a PNG file using wgpu offscreen rendering.
    pub fn render_png(&mut self, path: impl AsRef<std::path::Path>) -> Result<(), String> {
        let full_output = self
            .last_full_output
            .as_ref()
            .ok_or_else(|| "render_png: no frame rendered yet".to_string())?;
        use egui_kittest::TestRenderer;
        let img = self.renderer.render(&self.ctx, full_output)?;
        img.save(path.as_ref())
            .map_err(|e| format!("failed to save PNG: {e}"))
    }

    /// Inject a `HostRequest` as host code would send it (origin
    /// `HostSystem`). Socket callers go through `inject_socket`.
    pub fn inject_ipc(&self, cmd: HostRequest) -> &Self {
        let _ = self
            .ipc_tx
            .send(crate::app::socket_caller::PaneIpcMessage::host(cmd));
        self
    }

    /// Inject a request as the command socket delivers it: the admission
    /// entry classifies `peer` and applies the request's policy (stint 1285).
    pub fn inject_socket(
        &self,
        cmd: HostRequest,
        peer: Option<crate::broker::caller::PeerWitness>,
    ) -> &Self {
        let reply = serde_json::to_value(&cmd)
            .ok()
            .and_then(|value| value["response_file"].as_str().map(str::to_string))
            .filter(|token| !token.is_empty());
        let _ = self
            .ipc_tx
            .send(crate::app::socket_caller::PaneIpcMessage::Request {
                ingress: crate::app::socket_caller::Ingress::Socket { peer, reply },
                request: Box::new(cmd),
            });
        self
    }

    /// Inject a request from a live pane's own shell, over the socket path.
    pub fn inject_from_pane(&self, pane: PaneId, cmd: HostRequest) -> &Self {
        let peer = crate::broker::caller::PeerWitness::for_live_pids(&[self.shell_pid(pane)]);
        self.inject_socket(cmd, Some(peer))
    }

    /// Handle a launch request as the person's own gesture in the host's UI
    /// would (origin `HostUi`): its named pane is placement, never a grant.
    pub fn inject_in_process(&mut self, cmd: HostRequest) -> &Self {
        self.app
            .handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostUi, cmd);
        self
    }

    /// Launch a real process plugin from `plugins/dev/<name>` and return its pane
    /// id, without waiting for the guest's first render. Use this when the
    /// test drives startup itself (a title-phase poll, a scheduler-wake
    /// probe); otherwise prefer `launch_dev_view`, which also waits.
    pub fn launch_dev_view_without_render(&mut self, name: &str) -> PaneId {
        let plugin_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("plugins/dev/{name}"));
        self.trust_plugin_folder(plugin_dir.parent().expect("plugins/dev"));
        let before = self.state().open_panes;
        let focused = self
            .app
            .launch_view_by_path_with_layout(&plugin_dir.to_string_lossy(), None, None, &[])
            .unwrap_or_else(|e| panic!("launch {name}: {e}"));
        self.state()
            .open_panes
            .into_iter()
            .find(|id| !before.contains(id))
            .or(focused)
            .unwrap_or_else(|| panic!("a pane appears after launching {name}"))
    }

    /// Launch a real process plugin from `plugins/dev/<name>` and poll frames until
    /// its guest has committed a first rendered tree. Returns the pane id.
    /// Anything layout-dependent (pane rect resolution, clicking, reading the
    /// semantic tree) needs that first commit, so this is the default launch.
    pub fn launch_dev_view(&mut self, name: &str) -> PaneId {
        let pane_id = self.launch_dev_view_without_render(name);
        self.wait_for_first_render(pane_id);
        pane_id
    }

    /// Trust the plugin folder `folder` in this harness's profile, as a
    /// desktop click on its ask does (stint 1398). Path launches of fixtures
    /// outside the profile need it.
    pub fn trust_plugin_folder(&mut self, folder: &std::path::Path) {
        // Canonical paths must match the scan's, so the folder must exist.
        std::fs::create_dir_all(folder).expect("create plugin folder");
        crate::host::plugin_admission::PluginAdmission::current().trust_folder_for_test(folder);
    }

    /// Open a bundled tool provider in the scratch workspace and wait for it to be ready.
    pub fn launch_bundled_view(&mut self, id: &str, args: &[String]) -> PaneId {
        let workspace = self.workspace_root();
        let pane_id = open_bundled_view(&mut self.app, id, args, workspace)
            .unwrap_or_else(|e| panic!("launch {id}: {e}"));
        self.wait_for_first_render(pane_id);
        self.wait_for_exposed_tools(pane_id);
        pane_id
    }

    /// Poll until `pane_id` has tools in the process-global registry.
    ///
    /// `launch_bundled_view` is the chess launch path. Chess declares tools from
    /// `init`, but under a parallel `cargo test` that declaration can arrive
    /// after the first rendered tree. A call in that gap is `tool_not_found`.
    pub fn wait_for_exposed_tools(&mut self, pane_id: PaneId) {
        let start = std::time::Instant::now();
        while !crate::plexi_ai::tool_dispatch::pane_has_registered_tools(pane_id) {
            self.run_frames(1);
            assert!(
                start.elapsed() < load_aware_timeout(std::time::Duration::from_secs(30)),
                "pane {pane_id} did not register tools"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Add a command `[agents.<name>]` entry to `root`'s workspace config, so
    /// `pane new --agent <name>` in a context rooted there types `command`.
    pub fn write_agent_entry(root: &std::path::Path, name: &str, command: &str) {
        let path = crate::config::workspace_config_path(root);
        std::fs::create_dir_all(path.parent().expect("config dir")).expect("mkdir config dir");
        let mut config: toml::Table = std::fs::read_to_string(&path)
            .map(|text| text.parse().expect("workspace config parses"))
            .unwrap_or_default();
        let agents = config
            .entry("agents")
            .or_insert_with(|| toml::Table::new().into())
            .as_table_mut()
            .expect("[agents] is a table");
        agents.insert(name.into(), toml::toml! { command = command }.into());
        std::fs::write(&path, toml::to_string(&config).expect("serialize")).expect("write config");
    }

    /// The harness's scratch workspace root.
    pub fn workspace_root(&self) -> std::path::PathBuf {
        self._workspace_dir.path().to_path_buf()
    }

    /// Poll frames until the Python guest backing `pane_id` has committed its
    /// first rendered tree, then run two idle frames so the tile tree's
    /// layout settles. Panics naming the plugin's manifest id on timeout.
    pub fn wait_for_first_render(&mut self, pane_id: PaneId) {
        let name = self.app.windows[self.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| pane.manifest_id.clone())
            .unwrap_or_else(|| format!("pane {pane_id}"));
        let start = std::time::Instant::now();
        loop {
            self.run_frames(1);
            let rendered = self.app.windows[self.app.active_window]
                .panes
                .get(&pane_id)
                .and_then(Pane::as_view)
                .is_some_and(
                    |pane| matches!(&pane.runtime, ViewRuntime::Python(p) if p.has_rendered_tree()),
                );
            if rendered {
                break;
            }
            assert!(
                start.elapsed() < load_aware_timeout(std::time::Duration::from_secs(30)),
                "{name} did not render its first frame in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        self.run_frames(2);
    }

    /// Poll the recorded event bus — the global `PluginTimeline`, the same store
    /// production `EmitEvent` requests record into — until an event on
    /// `stream` whose serialized JSON payload contains `payload_contains`
    /// (when set) appears, pumping one harness frame per poll (stint 0511).
    /// Returns the matched record, or a timeout error naming what was
    /// expected. The timeline is process-global, so use a distinct stream
    /// name (or payload marker) per test to stay isolated under parallel
    /// test runs.
    pub fn wait_for_view_event(
        &mut self,
        stream: &str,
        payload_contains: Option<&str>,
        timeout: std::time::Duration,
    ) -> Result<crate::host::plugin_timeline::PluginEventRecord, String> {
        let started = std::time::Instant::now();
        loop {
            {
                let timeline = crate::host::plugin_timeline::global();
                let timeline = timeline.lock().expect("plugin timeline lock");
                let matched = timeline.events().iter().rev().find(|record| {
                    record.event == stream
                        && payload_contains.is_none_or(|needle| {
                            record
                                .payload
                                .as_ref()
                                .is_some_and(|payload| payload.to_string().contains(needle))
                        })
                });
                if let Some(record) = matched {
                    return Ok(record.clone());
                }
            }
            if started.elapsed() > timeout {
                let payload_note = payload_contains
                    .map(|needle| format!(" with payload containing {needle:?}"))
                    .unwrap_or_default();
                return Err(format!(
                    "no event on stream '{stream}'{payload_note} within {timeout:?}"
                ));
            }
            self.run_frames(1);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Inject a synthetic pointer click at pane-pixel coordinates (origin at
    /// the pane's top-left), through the real `HostRequest::ClickPane`
    /// dispatch path — the same host code `plexi pane click` drives. A real
    /// pointer move + press + release is delivered into the live production
    /// egui pass, so it exercises the pane's own `canvas_transform`
    /// inversion, never a parallel resolver. Call `run_frames` afterward to
    /// let the dispatch (and, for process plugins, the async IPC round trip to
    /// the guest) take effect. `button` is `"left"`, `"right"`, or `"middle"`.
    pub fn inject_click(
        &self,
        pane_id: PaneId,
        x: f32,
        y: f32,
        button: &str,
        response_file: Option<String>,
    ) -> &Self {
        self.inject_ipc(HostRequest::ClickPane {
            pane_id,
            x,
            y,
            button: Some(button.to_string()),
            response_file,
        })
    }

    /// Inject a sanctioned pointer drag through the real
    /// `HostRequest::DragPane` dispatch path — the same host code
    /// `plexi pane drag` drives (stint 0510). `from`/`to` are pane-pixel
    /// coordinates (origin at the pane's top-left). The host queues a
    /// press → `steps` moves → release schedule delivered one frame at a
    /// time through production input paths (raw-input merge for builtin
    /// panes, per-frame render-pass samples for canvas/process/WASM panes),
    /// so call `run_frames(steps + 2)` or more afterward to let the whole
    /// trajectory land. `button` is `"left"`, `"right"`, or `"middle"`.
    pub fn inject_drag(
        &self,
        pane_id: PaneId,
        from: (f32, f32),
        to: (f32, f32),
        steps: u32,
        button: &str,
        response_file: Option<String>,
    ) -> &Self {
        self.inject_ipc(HostRequest::DragPane {
            pane_id,
            from: Some([from.0, from.1]),
            from_node: None,
            to: Some([to.0, to.1]),
            to_node: None,
            steps: Some(steps),
            button: Some(button.to_string()),
            response_file,
        })
    }

    /// Inject a node-addressed pointer drag: each endpoint is a node ref (as
    /// reported by `plexi pane state`) whose cached bounds center becomes
    /// that endpoint. A stale ref, a builtin pane (no refs) and a node without
    /// recorded bounds (plugin trees record none yet) fail loudly in the
    /// response file.
    pub fn inject_node_drag(
        &self,
        pane_id: PaneId,
        from_node: &str,
        to_node: &str,
        steps: u32,
        button: &str,
        response_file: Option<String>,
    ) -> &Self {
        self.inject_ipc(HostRequest::DragPane {
            pane_id,
            from: None,
            from_node: Some(from_node.to_string()),
            to: None,
            to_node: Some(to_node.to_string()),
            steps: Some(steps),
            button: Some(button.to_string()),
            response_file,
        })
    }

    /// Activate a plugin pane node through the real
    /// `HostRequest::ClickPaneNode` dispatch, the host code
    /// `plexi pane click <pane_id> --node <ref>` drives. `node_ref` is the
    /// `ref` a node carries in the pane's `semantic_state()`. The host checks
    /// and delivers it while the request is dispatched, so the answer is in
    /// `response_file` once the IPC queue drains; no paint is involved.
    pub fn inject_node_click(
        &self,
        pane_id: PaneId,
        node_ref: &str,
        response_file: Option<String>,
    ) -> &Self {
        self.inject_ipc(HostRequest::ClickPaneNode {
            pane_id,
            node_ref: node_ref.to_string(),
            response_file,
        })
    }
}

#[cfg(test)]
mod cargo_lease;
#[cfg(test)]
mod daw_gate;
#[cfg(all(test, unix))]
mod desktop_launch_tests;
#[cfg(all(test, unix))]
mod injected_input_tests;
#[cfg(test)]
mod occluded_input_tests;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod harness_tests;
#[cfg(test)]
mod agent_chat_tests;
#[cfg(all(test, unix))]
mod agent_result_tests;
#[cfg(all(test, unix))]
mod agent_submission_tests;
#[cfg(all(test, unix))]
mod host_launch_env_tests;

#[cfg(test)]
mod agent_security_tests;
#[cfg(test)]
pub(crate) mod socket_policy_tests;
#[cfg(test)]
mod cli_operation_tests;
#[cfg(test)]
mod file_open_tests;
#[cfg(test)]
mod permission_gate_tests;

#[cfg(test)]
mod profile_isolation_tests {
    use super::HostHarness;

    #[test]
    fn host_harness_profile_dir_is_not_in_home() {
        let _h = HostHarness::new();
        let dir = crate::config::config_dir();
        let home = dirs::home_dir().expect("no home dir");
        assert!(
            !dir.starts_with(&home),
            "config_dir() must not point into $HOME inside HostHarness, got: {}",
            dir.display()
        );
    }
}

fn root_repaint_delay(output: &egui::FullOutput) -> std::time::Duration {
    output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(std::time::Duration::MAX, |viewport| viewport.repaint_delay)
}
