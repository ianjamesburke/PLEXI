//! Headless host tests, one file per area. Helpers used by more than one file live here.

use super::*;

// -- Routine firing path (stint 0575) ---------------------------------------
//
// Integration coverage for `tick_scheduler` / `fire_routine`: context
// targeting, focus restore, ephemeral teardown, the missing-context skip,
// the 0573 overlap guard, and the persisted-last_fire startup behavior.

mod routine_firing;
// -- `pane new --agent`: spawn replies are held until the agent boots -------

mod agent_boot;
mod flight_recorder_session;
mod pane_lifecycle_events;
/// `plexi pane send --submit` (stint 0583): the host owns the whole
/// type → settle → Enter → confirm sequence, so an agent driving a TUI pane
/// gets one verb with an exit code it can branch on instead of a sleep and a
/// hope. These run against a real PTY because the signals under test are real
/// PTY signals: the quiet window comes from the pane's event stream, and the
/// confirmation comes from the rendered grid.
#[cfg(test)]
mod pane_send_submit_tests;
/// Stint 0715: the sidebar's context row used to allocate `available_width`
/// plus one unbudgeted `item_spacing.x`. egui stores a panel's *content* rect
/// as that panel's size, so the overflow was read back as the panel width on
/// the next frame and re-overflowed — a monotonic ramp (+8pt/frame here) that
/// pinned the sidebar at its `size_range` maximum and undid any user resize.
/// The first-run state, exactly one context, is the one that showed it.
#[cfg(test)]
mod sidebar_panel_width_tests;
/// Stint 0719: `TerminalView::ui` asks its backend to resize on every frame,
/// so an in-flight pane-divider or window-edge drag used to run a full PTY
/// `SIGWINCH` plus an alacritty grid reflow for *every* visible terminal on
/// *every* intermediate frame — the reflow cost scales with scrollback, and it
/// runs synchronously inside `App::ui`, which is where the reported drag
/// stutter lives. These tests drive real terminal panes through real frames at
/// changing widths and assert the reflow coalesces to the trailing edge of the
/// drag instead of firing once per frame.
#[cfg(test)]
mod terminal_resize_debounce_tests;
// ── Needs-you API round-trip ─────────────────────────────────────────────────

mod agent_activity_tests;
mod agent_ask;
mod child_notices;
mod agent_mesh_gate_tests;
mod agent_pane_restore_tests;
mod agent_rollup_tests;
mod agent_start_tests;
mod agent_state_restoration_tests;
mod attention_review;
mod context_creation_tests;
mod directed_pipe_tests;
mod explorer_open_tests;
mod image_viewer_tests;
mod frame_scheduling_tests;
mod guest_text_tests;
mod hidden_window_tests;
#[cfg(test)]
mod host_induced_terminal_output_tests;
mod http_fetch_tests;
mod input_ownership_tests;
mod minimap_tests;
mod named_agent_tests;
mod node_activation_tests;
mod note_editor_focus_tests;
mod notes_picker_tests;
mod overlay_focus_tests;
mod palette_agents_tests;
mod palette_file_open_tests;
mod pane_close_quit_tests;
mod pane_events_tests;
mod pane_result_harness_tests;
mod pane_slots_messages_tests;
mod pane_status_tests;
mod pane_title_tests;
mod pane_worktree_tests;
mod pipe_runtime_tests;
mod plugin_spawn_tests;
mod plugin_text_input_tests;
/// OSC 7501 program status (stint 0984 stage B): records in the pane's store
/// drive `Pane::agent()` with no screen text involved.
mod program_status_agent;
mod restore_followups_0983b;
/// Stint 1508: observed agent activity follows the text on screen, driven at
/// chosen instants against a real terminal (`cat` with echo off), so no
/// assertion depends on runner speed.
mod screen_change_activity_tests;
/// Stint 1261: Esc closes the shortcuts sheet, whatever pane holds focus.
mod shortcuts_sheet_escape_tests;
mod terminal_key_tests;
/// Stint 1507: a terminal that fails to start names its cause in the failing
/// test's output, through the shared test logger rather than a production hook.
mod terminal_spawn_failure_output;
#[cfg(test)]
mod tiled_navigation_frame_tests;
mod tool_exposure_tests;
mod unsaved_editor_tests;
mod view_input_tests;
mod window_chrome_tests;
mod workspace_restore_tests;
/// Stint 1481 (d): drops, clicks and tab actions reach a zoomed pane through
/// the shared presentation, and leave the zoom consistent.
mod zoomed_pane_input_tests;

/// Push a second context + window (no PTY dependency) and return its window
/// index. Mirrors the pattern in `plugin::tests::context_tests`, duplicated here
/// since that helper is module-private.
pub(super) fn push_secondary_context(
    h: &mut HostHarness,
    context_id: u64,
    root: &std::path::Path,
) -> usize {
    let win_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path: root.to_path_buf(),
        tree: egui_tiles::Tree::empty("tool_dispatch_context_b"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: win_id,
        context_id,
        tree_history: Default::default(),
    });
    h.app.router.push(crate::host::context::Context {
        name: "context-b".to_string().into(),
        root: root.to_path_buf(),
        description: None,
        context_id,
        parent_id: None,
        depth: 0,
        parked: false,
    });
    h.app.windows.len() - 1
}

/// Cover `pane_id` with a builtin view the way `place_view_pane` does for
/// `hint = "overlay"`: the overlay reuses the pane id and stashes the covered
/// pane in `overlay_replaced`.
pub(super) fn overlay_view_on(h: &mut HostHarness, pane_id: u64, manifest_id: &str) {
    let cwd = h.workspace_root();
    let covered = h.app.windows[0].push_overlay(pane_id, |covered| {
        crate::host::pane::Pane::View(Box::new(crate::host::pane::ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            permissions: crate::app::permissions::PluginPermissions::builtin(),
            runtime: crate::host::pane::ViewRuntime::Builtin(Box::new(
                crate::file_browser::FileBrowserView::new(cwd.clone()),
            )),
            workspace_root: cwd,
            manifest_id: manifest_id.to_string(),
            name: manifest_id.to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: Some(Box::new(covered)),
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        }))
    });
    assert!(covered, "covered pane is in the pane map");
}

#[derive(Default)]
struct TextInputProbe {
    text: String,
    enter_handled: bool,
    enter_rendered: bool,
    consume_enter: bool,
    focus_grabbed: bool,
    /// Distinguishes the raw TextEdit ids when a test opens several probes —
    /// auto ids collide across identically-shaped pane uis.
    id_salt: u32,
}

#[derive(Default)]
struct KeyBurstProbe {
    received: Vec<String>,
    released: Vec<String>,
    text: Vec<String>,
}

impl crate::app::view_trait::View for KeyBurstProbe {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "key-burst-probe"
    }

    fn display_name(&self) -> String {
        "Key Burst Probe".to_string()
    }

    fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &crate::app::view_trait::ViewRenderContext<'_>) {}

    fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        for event in input.events() {
            if let egui::Event::Key { key, pressed, .. } = event {
                let name = format!("{key:?}").to_ascii_lowercase();
                let name = name.strip_prefix("arrow").unwrap_or(&name).to_string();
                if *pressed {
                    self.received.push(name);
                } else {
                    self.released.push(name);
                }
            }
            if let egui::Event::Text(text) = event {
                self.text.push(text.clone());
            }
        }
        crate::app::view_trait::KeyDisposition::Consumed
    }

    fn serialize_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "received": self.received,
            "released": self.released,
            "text": self.text,
        }))
    }
}

impl crate::app::view_trait::View for TextInputProbe {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "text-input-probe"
    }

    fn display_name(&self) -> String {
        "Text Input Probe".to_string()
    }

    // Deliberately simulates a misbehaving pane widget grabbing raw egui
    // focus — the exact pattern the reconciler must survive (stint 0429).
    // The grab fires once, not every frame: a per-frame re-grab across two
    // probe panes flips egui focus mid-pass so that neither TextEdit ever
    // draws while focused, and typed/injected text lands in neither.
    #[allow(clippy::disallowed_methods)]
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &crate::app::view_trait::ViewRenderContext<'_>) {
        if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            self.enter_rendered = true;
        }
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.text)
                .id(egui::Id::new(("text_input_probe_edit", self.id_salt))),
        );
        if !self.focus_grabbed {
            response.request_focus();
            self.focus_grabbed = true;
        }
    }

    fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        if input.key_pressed(egui::Key::Enter) {
            self.enter_handled = true;
            if self.consume_enter {
                return crate::app::view_trait::KeyDisposition::Consumed;
            }
        }
        crate::app::view_trait::KeyDisposition::Passthrough
    }

    fn serialize_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "text": self.text,
            "enter_handled": self.enter_handled,
            "enter_rendered": self.enter_rendered,
        }))
    }
}

// ── Directed pipes: context-scoped keys + reachability (stint 0724 Phase D 2/2) ──

/// Minimal `App` stub for directed-pipe tests: `queue_pipe_command` pushes an
/// `ViewCommand` a real plugin would have emitted onto `outgoing`, drained by the
/// next `service_view_commands` pass exactly like a live plugin's own queue;
/// `queue_outbound_event` records every `PlexiEvent` the host delivers back
/// into `received` so a test can assert on what actually arrived. Mirrors
/// `focus_tests::ThemeEventRecorder`. Commands are constructed directly here
/// rather than through an SDK bridge because no SDK exposes
/// `pipe_open_directed`/`pipe_send` to real plugins yet (`wasm_python.rs`'s JSON
/// bridge table is the only current producer, and nothing in `sdk/python`
/// calls it) — the host-side contract under test is the same regardless of
/// which SDK eventually reaches it.
struct PipeTestView {
    outgoing: Vec<crate::app::view_trait::ViewCommand>,
    received: std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>,
    /// Whether it is a directed-pipe endpoint; a test clears it to make the
    /// view end as one while its pane stays mounted.
    endpoint: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl crate::app::view_trait::View for PipeTestView {
    fn type_id(&self) -> &'static str {
        "pipe-test-app"
    }

    fn display_name(&self) -> String {
        "Pipe test plugin".to_string()
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &crate::app::view_trait::ViewRenderContext<'_>) {}

    fn take_pending_commands(&mut self) -> Vec<crate::app::view_trait::ViewCommand> {
        std::mem::take(&mut self.outgoing)
    }

    fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        self.received
            .lock()
            .expect("pipe test plugin event log")
            .push(event);
    }

    fn accepts_directed_pipe_events(&self) -> bool {
        self.endpoint.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Place a `PipeTestView` pane in `windows[win_idx]`, returning its pane id and
/// the shared inbox for asserting on delivered `PipeMessage` events.
fn add_pipe_test_pane(
    h: &mut HostHarness,
    win_idx: usize,
) -> (
    u64,
    std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>,
) {
    let pane_id = h.app.host.alloc_pane_id();
    let (pane, received) = pipe_test_view(pane_id);
    h.app.windows[win_idx].panes.insert(pane_id, pane).unwrap();
    let tile = h.app.windows[win_idx].tree.tiles.insert_pane(pane_id);
    if h.app.windows[win_idx].tree.root().is_none() {
        h.app.windows[win_idx].tree.root = Some(tile);
    }
    (pane_id, received)
}

/// A fresh pipe test view instance for slot `pane_id`, and its inbox.
fn pipe_test_view(
    pane_id: u64,
) -> (
    crate::host::pane::Pane,
    std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>,
) {
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let pane = crate::host::pane::Pane::View(Box::new(crate::host::pane::ViewPane {
        incarnation: Default::default(),
        pip_status: None,
        id: pane_id,
        runtime: crate::host::pane::ViewRuntime::Builtin(Box::new(PipeTestView {
            outgoing: Vec::new(),
            received: received.clone(),
            endpoint: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })),
        workspace_root: "/tmp".into(),
        permissions: crate::app::permissions::PluginPermissions::builtin(),
        manifest_id: "pipe-test-app".to_string(),
        name: "pipe-test-app".to_string(),
        pane_group: None,
        linked_pane_id: None,
        overlay_replaced: None,
        agent: None,
        slots: std::collections::HashMap::new(),
        semantic_state: Default::default(),
    }));
    (pane, received)
}

/// Queue `cmd` onto `pane_id`'s own outgoing queue, exactly as if the plugin
/// itself had emitted it — the next `service_view_commands` pass (driven by
/// `run_hidden_frames`) drains and dispatches it through the real production
/// path, including the `sender_pane_id` rewrite `drain_all_view_commands`
/// performs.
fn queue_pipe_command(h: &mut HostHarness, pane_id: u64, cmd: crate::app::view_trait::ViewCommand) {
    let app = h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane_id))
        .and_then(crate::host::pane::Pane::as_view_mut)
        .expect("pipe test pane must exist");
    let crate::host::pane::ViewRuntime::Builtin(runtime) = &mut app.runtime else {
        panic!("pipe test pane must be a Builtin runtime");
    };
    runtime
        .as_any_mut()
        .downcast_mut::<PipeTestView>()
        .expect("pipe test pane must be a PipeTestView")
        .outgoing
        .push(cmd);
}

/// The live connection named `key`'s two ends, as pane slots, opener first.
fn pipe_ends(h: &HostHarness, key: &(u64, String)) -> Option<(u64, u64)> {
    let generation = h.app.directed_pipes.generation_of(key.0, &key.1)?;
    let (a, b) = h.app.directed_pipes.get(generation)?.ends;
    Some((a.pane_id, b.pane_id))
}

/// Queue `sender`'s request to open `pipe_id` to `target`, returning the
/// request id.
fn request_directed_pipe(h: &mut HostHarness, sender: u64, target: u64, pipe_id: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let request_id = format!(
        "req-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    queue_pipe_command(
        h,
        sender,
        crate::app::view_trait::ViewCommand::OpenDirectedPipe {
            sender_pane_id: sender,
            request_id: request_id.clone(),
            pipe_id: pipe_id.to_string(),
            target_pane_id: target,
            emitter: None,
            admission: None,
        },
    );
    request_id
}

/// The host's answer to `request_id` in an inbox: the generation, or why it
/// was refused.
fn open_answer(
    inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
    request_id: &str,
) -> Option<Result<u64, plexi_protocol::PipeOpenRefusal>> {
    inbox
        .lock()
        .expect("pipe test plugin event log")
        .iter()
        .find_map(|event| match event {
            plexi_protocol::PlexiEvent::DirectedPipeOpened {
                request_id: id,
                generation,
                ..
            } if id == request_id => Some(Ok(*generation)),
            plexi_protocol::PlexiEvent::DirectedPipeOpenRefused {
                request_id: id,
                reason,
                ..
            } if id == request_id => Some(Err(*reason)),
            _ => None,
        })
}

/// Open `pipe_id` from `sender` (inbox `sender_inbox`) to `target` and run
/// the frame that answers it, returning the connection's generation.
fn open_directed_test_pipe(
    h: &mut HostHarness,
    sender: u64,
    sender_inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
    target: u64,
    pipe_id: &str,
) -> u64 {
    let request_id = request_directed_pipe(h, sender, target, pipe_id);
    h.run_hidden_frames(1);
    open_answer(sender_inbox, &request_id)
        .expect("the open is answered")
        .expect("the open is accepted")
}

fn send_on(h: &mut HostHarness, sender: u64, generation: u64, payload: serde_json::Value) {
    queue_pipe_command(
        h,
        sender,
        crate::app::view_trait::ViewCommand::DeliverPipeMessage {
            sender_pane_id: sender,
            generation,
            payload,
            emitter: None,
        },
    );
}

/// `(generation, payload)` of every `PipeMessage` in an inbox, in order.
fn pipe_messages(
    inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
) -> Vec<(u64, serde_json::Value)> {
    inbox
        .lock()
        .expect("pipe test plugin event log")
        .iter()
        .filter_map(|event| match event {
            plexi_protocol::PlexiEvent::PipeMessage {
                generation,
                payload,
                ..
            } => Some((*generation, payload.clone())),
            _ => None,
        })
        .collect()
}

/// `(pipe_id, generation, peer_pane_id)` of every `DirectedPipeIncoming`.
fn pipe_incoming(
    inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
) -> Vec<(String, u64, u64)> {
    inbox
        .lock()
        .expect("pipe test plugin event log")
        .iter()
        .filter_map(|event| match event {
            plexi_protocol::PlexiEvent::DirectedPipeIncoming {
                pipe_id,
                generation,
                peer_pane_id,
            } => Some((pipe_id.clone(), *generation, *peer_pane_id)),
            _ => None,
        })
        .collect()
}

fn python_runtime_mut(
    h: &mut HostHarness,
    pane: u64,
) -> &mut crate::host::wasm_python::LivePythonPane {
    let view = h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .and_then(Pane::as_view_mut)
        .expect("python pane");
    match &mut view.runtime {
        ViewRuntime::Python(app) => app,
        _ => panic!("pane {pane} is not a Python pane"),
    }
}

/// Run hidden frames until `done`, failing after the load-aware timeout.
fn run_until(h: &mut HostHarness, what: &str, done: &dyn Fn(&mut HostHarness) -> bool) {
    let start = std::time::Instant::now();
    while !done(h) {
        h.run_hidden_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Push an empty page into context `context_id` at grid column `grid_x`,
/// returning its window index.
fn push_test_page(h: &mut HostHarness, context_id: u64, grid_x: u32) -> usize {
    let path = h.app.windows[0].path.clone();
    let window_id = h.app.next_window_id;
    h.app.next_window_id += 1;
    h.app.windows.push(crate::host::context::Window {
        name: String::new(),
        path,
        tree: egui_tiles::Tree::empty(egui::Id::new(("test_page", window_id))),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x,
        grid_y: 0,
        window_id,
        context_id,
        tree_history: Default::default(),
    });
    h.app.windows.len() - 1
}

/// Stint 0414: node-targeted counterpart of stint 0398's
/// `click_pane_delivers_canvas_space_coordinate_through_fit_contain_transform`.
fn pane_semantics(h: &HostHarness, pane_id: PaneId) -> crate::host::pane::SemanticPaneState {
    h.app
        .windows
        .iter()
        .find_map(|win| win.panes.get(&pane_id))
        .and_then(Pane::as_view)
        .map(|pane| pane.semantic_state())
        .expect("view pane has a semantic tree")
}

// -- Single-authority input ownership (stint 0429) --------------------------

/// Run one frame with the given input events.
fn frame_with_events(h: &mut HostHarness, events: Vec<egui::Event>) {
    h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events,
        ..Default::default()
    });
}

// -- Stint 0456: focused TextInput typing ----------------------------------

/// One pressed key event with no modifiers.
fn pressed_key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The label of the first `text` semantic node starting with `prefix`, from
/// the pane's current semantic tree.
fn text_label_with_prefix(h: &HostHarness, pane_id: PaneId, prefix: &str) -> Option<String> {
    let state = h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .map(|pane| pane.semantic_state())?;
    state
        .nodes
        .iter()
        .filter(|n| n.role == "text")
        .filter_map(|n| n.label.clone())
        .find(|label| label.starts_with(prefix))
}

/// Poll idle frames until the pane's semantic tree contains a `text` label
/// exactly equal to `expected`, panicking after 30s with the last seen state.
fn wait_for_text_label(h: &mut HostHarness, pane_id: PaneId, prefix: &str, expected: &str) {
    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        let seen = text_label_with_prefix(h, pane_id, prefix);
        if seen.as_deref() == Some(expected) {
            return;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "timed out waiting for label '{expected}' (last seen: {seen:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn open_gate_note(h: &mut HostHarness, dir: &std::path::Path, initial: &str) -> PaneId {
    let note = dir.join("gate-note.md");
    std::fs::write(&note, initial).expect("seed gate note");
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(note)),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = *h.state().open_panes.last().expect("notes pane opened");
    h.run_frames(2);
    pane_id
}

// -- stint 0506: notes/editor UX regressions ------------------------------

/// Open a focused, settled text-editor note pane holding `body`, split into
/// the window with `layout` (e.g. `"split_h"` for side-by-side, constraining
/// width; `"split_below"` for stacked, constraining height). Returns its pane
/// id after the reconciler has granted the editor egui focus. Finds the new
/// pane by diffing the window's pane ids before/after the open, not
/// `h.state().open_panes[0]` — that index breaks once a sibling pane exists.
fn open_focused_note_with_layout(
    h: &mut HostHarness,
    dir: &std::path::Path,
    body: &str,
    layout: &str,
) -> PaneId {
    let note = dir.join("note.md");
    std::fs::write(&note, body).expect("seed note");
    let before: std::collections::HashSet<PaneId> =
        h.app.windows[0].panes.keys().copied().collect();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(note)),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.to_path_buf(),
        None,
        Some(layout),
        None,
    );
    let pane_id = *h.app.windows[0]
        .panes
        .keys()
        .find(|id| !before.contains(id))
        .expect("new note pane must have been inserted");
    h.focus_pane(pane_id);
    h.run_frames(3);
    pane_id
}

/// Open a focused, settled text-editor note pane holding `body`. Returns its
/// pane id after the reconciler has granted the editor egui focus.
fn open_focused_note(h: &mut HostHarness, dir: &std::path::Path, body: &str) -> PaneId {
    open_focused_note_with_layout(h, dir, body, "split_h")
}

fn note_semantics(h: &HostHarness, pane_id: PaneId) -> serde_json::Value {
    h.app.windows[0]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .expect("notes pane")
        .runtime
        .semantic_details()
        .expect("notes semantics")
}

// -- stint 0627: fullscreen terminal input -----------------------------------

fn zoom_focused_pane_through_shortcut(h: &mut HostHarness, pane_id: PaneId) {
    h.focus_pane(pane_id);
    h.run_frames(2);
    if h.pane_count() == 1 {
        h.app
            .split_focused(false, None, false, false, None)
            .expect("fullscreen input setup must create a sibling pane");
        h.focus_pane(pane_id);
        h.run_frames(2);
    }
    h.press_key(
        egui::Key::Enter,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    h.run_frames(2);

    let tile = h.app.windows[0]
        .tree
        .tiles
        .find_pane(&pane_id)
        .expect("focused pane must have a tile");
    assert_eq!(
        h.app.windows[0].zoomed_pane,
        Some(tile),
        "Cmd+Shift+Enter must fullscreen the focused pane through ToggleZoom"
    );
}

fn type_x_through_raw_input(h: &mut HostHarness) {
    let input =
        crate::app::key_str_to_egui_raw_input("x").expect("printable key must map to RawInput");
    h.frame(input);
}

fn python_pane_title(h: &HostHarness, pane_id: PaneId) -> Option<String> {
    h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| match &pane.runtime {
            ViewRuntime::Python(p) => Some(p.display_name()),
            _ => None,
        })
}

fn python_pane_error(h: &HostHarness, pane_id: PaneId) -> Option<String> {
    h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .and_then(|pane| match &pane.runtime {
            ViewRuntime::Python(p) => p.error().map(str::to_string),
            _ => None,
        })
}

/// Run `n` frames with the OS window blurred (`RawInput::focused = false`) —
/// how every CLI-driven session (`plexi pane key/send`, drive-host, the
/// babysitter tester) actually reaches the host. `Response::has_focus` is
/// OS-focus-gated and reads false for the whole blurred session, which is
/// exactly how the first 0545 fix passed the (default-focused) harness while
/// never firing in the real build.
fn run_blurred_frames(h: &mut HostHarness, n: u32) {
    for _ in 0..n {
        h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            focused: false,
            ..Default::default()
        });
    }
}

#[cfg(unix)]
pub(super) fn use_inert_agent_shell(
    dir: &std::path::Path,
) -> crate::host::shell::TestShellOverrideGuard {
    use std::os::unix::fs::PermissionsExt as _;

    let shell = dir.join("inert-agent-shell");
    std::fs::write(&shell, "#!/bin/sh\nexec /bin/cat > /dev/null\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::host::shell::set_test_shell_override(shell.to_string_lossy())
}

pub(super) fn assert_claude_memory_command(
    command: &str,
    memory: &std::path::Path,
    remaining_args: &str,
) {
    let (settings, args) = command
        .strip_prefix("claude --settings '")
        .and_then(|command| command.split_once('\''))
        .unwrap_or_else(|| panic!("expected inline Claude settings in {command}"));
    let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
    let bound = settings["autoMemoryDirectory"].as_str().unwrap();
    assert_eq!(
        std::path::Path::new(bound).canonicalize().unwrap(),
        memory.canonicalize().unwrap(),
    );
    assert_eq!(
        settings["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        crate::cli::agent::agent_state_script_path()
            .to_str()
            .unwrap()
    );
    assert!(settings.get("autoMemoryEnabled").is_none());
    assert_claude_question_permission_hook(&settings);
    assert_eq!(args, remaining_args);
}

pub(super) fn assert_claude_question_permission_hook(settings: &serde_json::Value) {
    let hook = serde_json::json!({
        "type": "command",
        "command": "plexi agent hook-event --agent claude-code-question",
        "timeout": crate::app::claude_question::HOOK_TIMEOUT_SECS,
    });
    assert!(settings["hooks"]["PermissionRequest"]
        .as_array()
        .expect("PermissionRequest hooks")
        .iter()
        .any(|entry| entry["matcher"] == "^AskUserQuestion$"
            && entry["hooks"] == serde_json::json!([hook])));
}

/// Stint 1117 fixture: a seeded profile with one `pi` agent (`researcher`) and
/// the real CLI resolver payloads for `agent start` / `agent spawn` from a
/// given caller pane. The harness command is swapped for `sleep 30` so no
/// model is ever called; everything else is the production payload.
pub(super) struct AgentFocusFixture {
    pub(super) home: tempfile::TempDir,
    _profile_guard: crate::config::TestProfileDirGuard,
    _experiments: crate::release::TestExperimentsGuard,
    pub(super) profile_dir: std::path::PathBuf,
    pub(super) proj_dir: std::path::PathBuf,
}

impl AgentFocusFixture {
    pub(super) fn new() -> Self {
        let home = tempfile::tempdir().expect("fake home");
        let profile_dir = home.path().join(".plexi-alpha");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let guard = crate::config::set_test_profile_dir(profile_dir.clone());
        let agent_dir = profile_dir.join("agents").join("researcher");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("AGENT.md"), "You are a researcher.\n").unwrap();
        std::fs::write(
            agent_dir.join("settings.toml"),
            "[agent]\nid = \"researcher\"\ndisplay_name = \"Researcher\"\n\n[harness]\ncli = \"pi\"\n",
        )
        .unwrap();
        let proj_dir = home.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        Self {
            home,
            _profile_guard: guard,
            _experiments: crate::release::set_test_experiments(&[
                crate::release::ReleaseFeature::AgentMesh,
            ]),
            profile_dir,
            proj_dir,
        }
    }

    pub(super) fn stops(&self) -> Vec<std::path::PathBuf> {
        vec![self.home.path().to_path_buf()]
    }

    pub(super) fn request(&self, mut payload: serde_json::Value) -> HostRequest {
        payload["harness"] = serde_json::json!("pi");
        payload["command"] = serde_json::Value::String("sleep 30".into());
        payload["response_file"] =
            serde_json::Value::String(crate::testing::reply::expect("agent-focus"));
        serde_json::from_value(payload).expect("valid AgentSpawn request")
    }

    pub(super) fn start(&self) -> HostRequest {
        self.request(
            crate::cli::agent::agent_start_payload(
                "researcher",
                &self.proj_dir,
                None,
                &self.stops(),
            )
            .expect("resolve agent start payload"),
        )
    }

    fn spawn(&self) -> HostRequest {
        self.request(
            crate::cli::agent::agent_spawn_payload(
                "researcher",
                &self.proj_dir,
                Some("background task"),
                None,
                None,
                &self.stops(),
            )
            .expect("resolve agent spawn payload"),
        )
    }
}

pub(super) fn agent_spawn_reply(req: &HostRequest) -> String {
    match req {
        HostRequest::AgentSpawn { response_file, .. } => response_file.clone(),
        _ => panic!("expected AgentSpawn"),
    }
}

/// Stint 1231: output the host provoked itself (a committed resize, a pane
/// focus change) must not read as agent activity. These drive real terminal
/// panes and simulate the PTY burst through `TerminalPane::record_pty_event`,
/// the stamp `drain_pty_events` applies to every PTY event.
/// Commit a real one-column resize stamped `at`, which is what opens or ends
/// a terminal's host-induced quiet window.
#[cfg(test)]
fn commit_resize_at(t: &mut crate::host::pane::TerminalPane, at: std::time::Instant) {
    let font = egui_term::Size {
        width: 8.0,
        height: 16.0,
    };
    let (cols, lines) = t.backend.committed_grid();
    t.backend.observe_layout(
        egui_term::Size {
            width: f32::from(cols + 1) * font.width,
            height: f32::from(lines) * font.height,
        },
        font,
        at,
    );
    assert!(
        t.backend.commit_held_resize(|| at),
        "a changed grid commits"
    );
}

/// Close any quiet window a test's start-up resize left open.
#[cfg(test)]
fn end_host_induced_window(t: &mut crate::host::pane::TerminalPane) {
    let long_ago = std::time::Instant::now() - crate::host::pane::HOST_INDUCED_QUIET * 2;
    commit_resize_at(t, long_ago);
}

// -- `agent open <name>` resolver (stint 1396) -----------------------------

/// A closed, resumable chat of `researcher` (the `AgentFocusFixture` agent,
/// harness `pi`) run in `cwd`, with a saved pi session so the harness can
/// still resume it.
pub(super) fn researcher_history_record(
    cwd: &std::path::Path,
    session_id: &str,
    harness: &str,
) -> crate::workspace::AgentHistoryRecord {
    crate::workspace::AgentHistoryRecord {
        fleet_seen: true,
        fleet_dismissed: false,
        chat_archived: false,
        run_id: format!("run-1396-{session_id}"),
        pane_id: 900_001,
        context_id: 1,
        context_name: "test".into(),
        parent_pane_id: None,
        spawned_by: Some("human".into()),
        pane_name: Some("researcher".into()),
        harness: harness.into(),
        config_name: Some("researcher".into()),
        claude_memory: None,
        definition_source: None,
        permission_posture: None,
        authority: None,
        session_id: Some(session_id.into()),
        cwd: cwd.to_path_buf(),
        ephemeral: false,
        last_state: plexi_protocol::AgentState::Idle,
        last_blocked_reason: None,
        last_detail: None,
        summary: None,
        result: None,
        tail_preview: None,
        slots: std::collections::HashMap::new(),
        closed_at: 1,
    }
}

pub(super) fn seed_pi_session(
    dir: &std::path::Path,
    session_id: &str,
) -> crate::cli::agent::TestPiSessionsDirGuard {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{session_id}.jsonl")), "{}\n").unwrap();
    crate::cli::agent::set_test_pi_sessions_dir(dir.to_path_buf())
}

pub(super) fn terminal_role(h: &HostHarness, pane_id: PaneId) -> Option<String> {
    h.app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane_id))
        .and_then(Pane::as_terminal)
        .and_then(|t| t.agent_role.clone())
}

pub(super) fn pane_total(h: &HostHarness) -> usize {
    h.app.windows.iter().map(|w| w.panes.len()).sum()
}

/// Force one 1 Hz activity tick (`tick_terminal_activity`) on the next frame.
fn activity_tick(h: &mut HostHarness) {
    h.app.last_notify_poll = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.run_frames(1);
}

fn terminal<'a>(h: &'a HostHarness, pane: PaneId) -> &'a crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter()
        .find_map(|w| w.panes.get(&pane))
        .and_then(Pane::as_terminal)
        .expect("terminal pane")
}

/// Tick until `done` holds for `pane`, failing after a load-aware deadline.
fn tick_until(
    h: &mut HostHarness,
    pane: PaneId,
    what: &str,
    done: impl Fn(&crate::host::pane::TerminalPane) -> bool,
) {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(15));
    while !done(terminal(h, pane)) {
        assert!(std::time::Instant::now() < deadline, "{what}: timed out");
        std::thread::sleep(std::time::Duration::from_millis(50));
        activity_tick(h);
    }
}

fn write_to_terminal(h: &mut HostHarness, pane: PaneId, text: &str) {
    h.terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(text.as_bytes().to_vec()));
}

/// Run frames until the worker's read has opened a text editor for `doc`.
fn wait_for_text_editor(h: &mut HostHarness, doc: &std::path::Path) -> PaneId {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    loop {
        if let Some(pane) = h.app.find_open_text_editor_pane_any_window(doc) {
            return pane;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{doc:?} never opened in a text editor"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    }
}
