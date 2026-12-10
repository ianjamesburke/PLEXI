use super::*;

/// The admission a runtime whose input never fills (WASM, an opted-in
/// builtin) gives an open at intake.
fn unbounded_open_admission() -> crate::host::pane::OpenAdmission {
    crate::host::pane::OpenAdmission {
        answer: crate::host::pane::ControlSlot::Unbounded,
        close: Some(crate::host::pane::ControlSlot::Unbounded),
    }
}

fn write_directed_pipe_receiver_plugin(dir: &std::path::Path) {
    std::fs::write(
        dir.join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"pipe-receiver-probe\"\nname = \"Pipe Receiver Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 0742 directed pipe receiver\"\n\n[plugin.capabilities]\ncapabilities = [\"pipe.open\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pipe-receiver-probe.main\"\ndefault = true\n",
    )
    .expect("write receiver manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        "from plexi_sdk.effects import PipeSend, SetTitle\n\
         from plexi_sdk.events import PipeMessage\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle(\"receiver:ready\")]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeMessage):\n\
         \x20       msg = event.data.get(\"msg\", \"\") if isinstance(event.data, dict) else \"\"\n\
         \x20       return [\n\
         \x20           SetTitle(f\"receiver:rx:{event.pipe_id}:{msg}\"),\n\
         \x20           PipeSend(event.handle, {\"echo\": msg, \"from\": \"receiver\"}),\n\
         \x20       ]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write receiver main.py");
}

fn write_directed_pipe_sender_plugin(dir: &std::path::Path) {
    write_directed_pipe_sender_plugin_with(dir, "[\"pipe.open\"]");
}

/// The directed-pipe sender fixture with `capabilities` as the manifest's
/// capability list (a TOML array literal).
fn write_directed_pipe_sender_plugin_with(dir: &std::path::Path, capabilities: &str) {
    std::fs::write(
        dir.join("manifest.toml"),
        format!("schema_version = 2\n\n[plugin]\nid = \"pipe-sender-probe\"\nname = \"Pipe Sender Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 0742 directed pipe sender\"\n\n[plugin.capabilities]\ncapabilities = {capabilities}\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pipe-sender-probe.main\"\ndefault = true\n"),
    )
    .expect("write sender manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        "from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle\n\
         from plexi_sdk.events import PipeMessage, PipeOpenRefused\n\
         from plexi_sdk.ui import Column\n\n\
         PIPE_ID = \"stint0742.duplex\"\n\n\
         def init(size, args):\n\
         \x20   target_pane_id = int(args[0])\n\
         \x20   return [\n\
         \x20       SetTitle(\"sender:opened\"),\n\
         \x20       PipeOpenDirected(PIPE_ID, target_pane_id),\n\
         \x20       PipeSend(PIPE_ID, {\"msg\": \"ping\"}),\n\
         \x20   ]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeMessage):\n\
         \x20       echo = event.data.get(\"echo\", \"\") if isinstance(event.data, dict) else \"\"\n\
         \x20       who = event.data.get(\"from\", \"\") if isinstance(event.data, dict) else \"\"\n\
         \x20       return [SetTitle(f\"sender:ack:{echo}:{who}\")]\n\
         \x20   if isinstance(event, PipeOpenRefused):\n\
         \x20       return [SetTitle(f\"sender:refused:{event.reason}\")]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write sender main.py");
}

/// Stint 1453: a Python plugin that does not declare `pipe.open` cannot open a
/// directed pipe to another pane or send on it. The same sender with
/// `pipe.open` declared completes the round trip in
/// `real_python_apps_open_and_exchange_directed_pipe_end_to_end`.
#[test]
fn python_plugin_without_pipe_open_cannot_open_or_send_a_directed_pipe() {
    let receiver_dir = tempfile::tempdir().expect("receiver dir");
    let sender_dir = tempfile::tempdir().expect("sender dir");
    write_directed_pipe_receiver_plugin(receiver_dir.path());
    write_directed_pipe_sender_plugin_with(sender_dir.path(), "[]");

    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&receiver_dir.path().to_string_lossy());
    let receiver_pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &receiver_dir.path().to_string_lossy(),
            None,
            None,
            &[],
        )
        .expect("launch receiver plugin")
        .expect("receiver pane id");
    let wait_for_title = |h: &mut HostHarness, pane: PaneId, title: &str| {
        let start = std::time::Instant::now();
        while python_pane_title(h, pane).as_deref() != Some(title) {
            h.run_frames(1);
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "pane {pane} did not reach title {title:?} (last: {:?}, error: {:?})",
                python_pane_title(h, pane),
                python_pane_error(h, pane)
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    wait_for_title(&mut h, receiver_pane_id, "receiver:ready");
    h.app
        .trust_plugin_path_for_test(&sender_dir.path().to_string_lossy());

    let sender_pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &sender_dir.path().to_string_lossy(),
            None,
            None,
            &[receiver_pane_id.to_string()],
        )
        .expect("launch sender plugin")
        .expect("sender pane id");
    // The open is a request, answered: refused for want of the capability,
    // and the send that waited on it is dropped (stint 1681).
    wait_for_title(&mut h, sender_pane_id, "sender:refused:denied");
    h.run_frames(5);

    let ctx_id = h.app.windows[h.app.active_window].context_id;
    assert_eq!(
        pipe_ends(&h, &(ctx_id, "stint0742.duplex".to_string())),
        None,
        "no directed pipe may open without pipe.open"
    );
    let sender_has_reader = h.app.windows[h.app.active_window]
        .panes
        .get(&sender_pane_id)
        .and_then(Pane::as_view)
        .is_some_and(|pane| pane.runtime.has_pipe_reader("stint0742.duplex"));
    assert!(!sender_has_reader, "the sender registered no pipe reader");
    assert_eq!(
        python_pane_title(&h, receiver_pane_id).as_deref(),
        Some("receiver:ready"),
        "the receiver got no message"
    );
}

/// Stint 0742: two real CPython-in-WASM plugins (not `PipeTestView` stubs) open a
/// directed pipe, register local pipe readers on both runtimes via
/// `register_directed_pipe_on`, and exchange duplex JSON messages
/// end-to-end.
#[test]
fn real_python_apps_open_and_exchange_directed_pipe_end_to_end() {
    let receiver_dir = tempfile::tempdir().expect("receiver dir");
    let sender_dir = tempfile::tempdir().expect("sender dir");
    write_directed_pipe_receiver_plugin(receiver_dir.path());
    write_directed_pipe_sender_plugin(sender_dir.path());

    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&receiver_dir.path().to_string_lossy());
    let receiver_pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &receiver_dir.path().to_string_lossy(),
            None,
            None,
            &[],
        )
        .expect("launch receiver plugin")
        .expect("receiver pane id");
    python_runtime_mut(&mut h, receiver_pane_id).remember_declared_for_test();

    let start = std::time::Instant::now();
    while python_pane_title(&h, receiver_pane_id).as_deref() != Some("receiver:ready") {
        h.run_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "receiver plugin did not reach ready title in time (last title: {:?}, error: {:?})",
            python_pane_title(&h, receiver_pane_id),
            python_pane_error(&h, receiver_pane_id)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let sender_args = vec![receiver_pane_id.to_string()];
    h.app
        .trust_plugin_path_for_test(&sender_dir.path().to_string_lossy());
    let sender_pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &sender_dir.path().to_string_lossy(),
            None,
            None,
            &sender_args,
        )
        .expect("launch sender plugin")
        .expect("sender pane id");
    python_runtime_mut(&mut h, sender_pane_id).remember_declared_for_test();

    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        if python_pane_title(&h, sender_pane_id).as_deref() == Some("sender:ack:ping:receiver")
            && python_pane_title(&h, receiver_pane_id).as_deref()
                == Some("receiver:rx:stint0742.duplex:ping")
        {
            break;
        }
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "directed pipe round-trip did not complete in time (sender={:?} err={:?}, receiver={:?} err={:?})",
            python_pane_title(&h, sender_pane_id),
            python_pane_error(&h, sender_pane_id),
            python_pane_title(&h, receiver_pane_id),
            python_pane_error(&h, receiver_pane_id)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let ctx_id = h.app.windows[h.app.active_window].context_id;
    assert_eq!(
        pipe_ends(&h, &(ctx_id, "stint0742.duplex".to_string())),
        Some((sender_pane_id, receiver_pane_id)),
        "directed_pipes must record the subscribed (sender, receiver) pair"
    );

    let sender_has_reader = h.app.windows[h.app.active_window]
        .panes
        .get(&sender_pane_id)
        .and_then(Pane::as_view)
        .is_some_and(|pane| pane.runtime.has_pipe_reader("stint0742.duplex"));
    let receiver_has_reader = h.app.windows[h.app.active_window]
        .panes
        .get(&receiver_pane_id)
        .and_then(Pane::as_view)
        .is_some_and(|pane| pane.runtime.has_pipe_reader("stint0742.duplex"));
    assert!(
        sender_has_reader,
        "sender Python runtime must have 'stint0742.duplex' registered on its local pipe registry"
    );
    assert!(
        receiver_has_reader,
        "target Python runtime must have 'stint0742.duplex' registered via register_directed_pipe_on"
    );
}

/// A real `ViewRuntime::Wasm` view built from the sysmon fixture, placed in
/// `windows[win_idx]`.
fn add_wasm_pipe_pane(h: &mut HostHarness, win_idx: usize) -> u64 {
    let pane_id = h.app.host.alloc_pane_id();
    insert_wasm_fixture_pane(h, win_idx, pane_id, "sysmon");
    pane_id
}

/// Install fixture `tests/wasm-fixtures/<fixture>.wasm`, with the state and
/// pipes imports linked, as a view in slot `pane_id` of `windows[win_idx]`.
fn insert_wasm_fixture_pane(h: &mut HostHarness, win_idx: usize, pane_id: u64, fixture: &str) {
    use crate::host::wasm_pane::{LiveWasmPane, SysinfoStats, WasmPane};
    use crate::host::wasm_state::StateStore;
    use crate::host::wasm_view::{Grants, WasmView};
    let wasm_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/wasm-fixtures/{fixture}.wasm"));
    let app = WasmView::load_with_grants_for_test(
        fixture,
        &wasm_path,
        StateStore::ephemeral(),
        Grants {
            state: true,
            pipes: true,
            ..Grants::default()
        },
    )
    .unwrap_or_else(|error| panic!("load {fixture} wasm fixture: {error}"));
    let pane = WasmPane::new(app, Box::new(SysinfoStats::new()));
    let mut live = LiveWasmPane::new(
        pane,
        fixture,
        StateStore::ephemeral().snapshot(),
        Vec::new(),
    );
    live.set_pane_id(pane_id);
    live.set_context_id(h.app.windows[win_idx].context_id);
    h.app.windows[win_idx]
        .panes
        .insert(
            pane_id,
            Pane::View(Box::new(crate::host::pane::ViewPane {
                incarnation: Default::default(),
                pip_status: None,
                id: pane_id,
                runtime: crate::host::pane::ViewRuntime::Wasm(Box::new(live)),
                workspace_root: std::env::temp_dir(),
                permissions: crate::app::permissions::PluginPermissions::default(),
                manifest_id: fixture.to_string(),
                name: fixture.to_string(),
                pane_group: None,
                linked_pane_id: None,
                overlay_replaced: None,
                agent: None,
                slots: std::collections::HashMap::new(),
                semantic_state: Default::default(),
            })),
        )
        .unwrap();
    let _ = h.app.windows[win_idx].tree.tiles.insert_pane(pane_id);
}

/// Stint 1238 slice 6: a native WASM view moved into a child context declares
/// and emits in the child, the context it lives in at the emit, never the
/// one it launched in.
#[test]
fn moved_native_wasm_view_publishes_in_its_current_context() {
    use crate::host::wasm_view::bindings::plexi::platform::types::{
        DeclareEventStreamsEffect, EmitEventEffect, EventStreamDecl,
    };
    use crate::host::wasm_view::Effect;
    let stream = "slice6.moved.tick";
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let parent = h.app.windows[win].context_id;
    let [a, b] = [h.add_test_pane(), h.add_test_pane()];
    let wasm = add_wasm_pipe_pane(&mut h, win);
    h.app
        .set_context_columns(parent, vec![vec![a], vec![b], vec![wasm]]);
    h.run_frames(2);
    assert!(h
        .app
        .wrap_panes_to_subcontext(&[a], a, Some("child".into())));
    let child = h.app.router.active().context_id;
    let idx = h.app.router.position(|c| c.context_id == parent).unwrap();
    h.app.switch_workspace(idx);
    h.app
        .move_pane_into_child_context(wasm, child)
        .expect("the WASM view moves into the child");

    let runtime = wasm_runtime(&mut h, wasm);
    runtime.exec_effect_for_test(Effect::DeclareEventStreams(DeclareEventStreamsEffect {
        streams: vec![EventStreamDecl {
            name: stream.to_string(),
            schema_json: r#"{"type":"object"}"#.to_string(),
            description: None,
        }],
    }));
    runtime.exec_effect_for_test(Effect::EmitEvent(EmitEventEffect {
        event: stream.to_string(),
        actor: "plugin".to_string(),
        actor_id: None,
        caused_by: None,
        summary: "moved".to_string(),
        resource_id: "r".to_string(),
        resource_scope: None,
        revision_after: "1".to_string(),
        payload_json: None,
        state_ref: None,
        revision_before: None,
        rollback_token: None,
        changed_resources: Vec::new(),
        suggested_trigger: None,
    }));
    let record = h
        .wait_for_view_event(stream, None, std::time::Duration::from_secs(5))
        .expect("the emit is recorded");
    assert_eq!(
        record.owner_context_id, child,
        "the event belongs to the context the view lives in now (parent was {parent})"
    );
}

fn wasm_runtime(h: &mut HostHarness, pane_id: u64) -> &mut crate::host::wasm_pane::LiveWasmPane {
    match h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane_id))
        .and_then(Pane::as_view_mut)
        .map(|view| &mut view.runtime)
    {
        Some(crate::host::pane::ViewRuntime::Wasm(live)) => live,
        _ => panic!("pane {pane_id} is not a WASM view"),
    }
}

/// Stint 0742, 1681: an open to a real WASM view binds the connection to a
/// fresh guest handle on the target before the opener is answered.
#[test]
fn open_directed_pipe_registers_on_real_wasm_target_runtime() {
    let mut h = HostHarness::new();
    let win_idx = h.app.active_window;
    let (sender, sender_inbox) = add_pipe_test_pane(&mut h, win_idx);
    let wasm = add_wasm_pipe_pane(&mut h, win_idx);
    let generation = open_directed_test_pipe(&mut h, sender, &sender_inbox, wasm, "wasm.directed");
    let target = wasm_runtime(&mut h, wasm);
    assert!(target.has_pipe_reader("wasm.directed"));
    assert!(target.directed_pipe_handle(generation).is_some());
}

/// Stint 1681: when the second end cannot register a connection (it uses the
/// name for a binary pipe), the open is refused `name_conflict`, the first
/// end's registration is undone, and no connection exists.
#[test]
fn an_open_one_end_cannot_register_is_refused_and_rolled_back() {
    let mut h = HostHarness::new();
    let win_idx = h.app.active_window;
    let context_id = h.app.windows[win_idx].context_id;
    let opener = add_wasm_pipe_pane(&mut h, win_idx);
    let target = add_wasm_pipe_pane(&mut h, win_idx);
    let binary = wasm_runtime(&mut h, target)
        .open_binary_pipe_for_test("shared")
        .expect("target opens a binary pipe");
    let opener_emitter = crate::app::view_trait::ViewEmitter {
        pane_id: opener,
        incarnation: h.app.windows[win_idx].panes[&opener]
            .as_view()
            .expect("view")
            .incarnation,
    };
    // The guests are not run here; hand the drained command to the
    // dispatcher the way the drain would.
    h.app.overlay_held_cmds = vec![crate::app::view_trait::ViewCommand::OpenDirectedPipe {
        sender_pane_id: opener,
        request_id: "rollback".to_string(),
        pipe_id: "shared".to_string(),
        target_pane_id: target,
        emitter: Some(opener_emitter),
        admission: Some(unbounded_open_admission()),
    }];
    h.run_hidden_frames(1);

    assert_eq!(pipe_ends(&h, &(context_id, "shared".to_string())), None);
    assert!(
        !wasm_runtime(&mut h, opener).has_pipe_reader("shared"),
        "the opener's registration is undone"
    );
    let target_runtime = wasm_runtime(&mut h, target);
    target_runtime
        .send_binary_for_test(binary, vec![9])
        .expect("the target's binary pipe still takes frames");
}

/// Stint 1681 (review round 3): when the target cannot be told of a new
/// connection (its Python stdin is closed), the open is undone on both ends
/// and refused `target_unavailable`; the opener is never told it opened.
#[test]
fn an_open_whose_target_cannot_be_told_is_undone_and_refused() {
    use plexi_protocol::PipeOpenRefusal;
    let receiver_dir = tempfile::tempdir().expect("receiver dir");
    write_directed_pipe_receiver_plugin(receiver_dir.path());
    let mut h = HostHarness::new();
    h.app
        .trust_plugin_path_for_test(&receiver_dir.path().to_string_lossy());
    let receiver = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &receiver_dir.path().to_string_lossy(),
            None,
            None,
            &[],
        )
        .expect("launch receiver plugin")
        .expect("receiver pane id");
    let start = std::time::Instant::now();
    while python_pane_title(&h, receiver).as_deref() != Some("receiver:ready") {
        h.run_hidden_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "receiver did not start (error {:?})",
            python_pane_error(&h, receiver)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    match &h.app.windows[win]
        .panes
        .get(&receiver)
        .and_then(Pane::as_view)
        .map(|v| &v.runtime)
    {
        Some(ViewRuntime::Python(python)) => python.tool_event_sender().close(),
        _ => panic!("receiver is a Python view"),
    }
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);

    let request = request_directed_pipe(&mut h, opener, receiver, "unheard");
    h.run_hidden_frames(1);

    assert_eq!(
        open_answer(&opener_inbox, &request),
        Some(Err(PipeOpenRefusal::TargetUnavailable))
    );
    assert_eq!(pipe_ends(&h, &(context_id, "unheard".to_string())), None);
    let receiver_has_reader = h.app.windows[win]
        .panes
        .get(&receiver)
        .and_then(Pane::as_view)
        .is_some_and(|pane| pane.runtime.has_pipe_reader("unheard"));
    assert!(!receiver_has_reader, "the target's registration is undone");
}

/// Stint 1681 (review round 3): an opener the host cannot place in a
/// context (a view in no tile) is answered `opener_unplaced`, not ignored.
#[test]
fn an_open_from_an_unplaced_view_is_refused() {
    use plexi_protocol::PipeOpenRefusal;
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let (target, _) = add_pipe_test_pane(&mut h, win);
    let opener = h.app.host.alloc_pane_id();
    let (pane, opener_inbox) = pipe_test_view(opener);
    h.app.windows[win].panes.insert(opener, pane).unwrap();

    let request = request_directed_pipe(&mut h, opener, target, "unplaced");
    h.run_hidden_frames(1);

    assert_eq!(
        open_answer(&opener_inbox, &request),
        Some(Err(PipeOpenRefusal::OpenerUnplaced))
    );
}

/// Stint 1681 (review round 3): an opener whose guest already opened a
/// plain JSON pipe of the name refuses the registration before making a
/// handle, so the refused open leaves no directed handle on either end.
#[test]
fn a_refused_open_leaves_no_directed_handle_on_an_end_with_a_guest_pipe_of_the_name() {
    let mut h = HostHarness::new();
    let win_idx = h.app.active_window;
    let context_id = h.app.windows[win_idx].context_id;
    let opener = add_wasm_pipe_pane(&mut h, win_idx);
    let target = add_wasm_pipe_pane(&mut h, win_idx);
    wasm_runtime(&mut h, opener)
        .open_json_pipe_for_test("shared")
        .expect("the opener's guest opens a plain JSON pipe");
    let binary = wasm_runtime(&mut h, target)
        .open_binary_pipe_for_test("shared")
        .expect("the target opens a binary pipe");
    let opener_emitter = crate::app::view_trait::ViewEmitter {
        pane_id: opener,
        incarnation: h.app.windows[win_idx].panes[&opener]
            .as_view()
            .expect("view")
            .incarnation,
    };
    h.app.overlay_held_cmds = vec![crate::app::view_trait::ViewCommand::OpenDirectedPipe {
        sender_pane_id: opener,
        request_id: "guest-pipe".to_string(),
        pipe_id: "shared".to_string(),
        target_pane_id: target,
        emitter: Some(opener_emitter),
        admission: Some(unbounded_open_admission()),
    }];
    h.run_hidden_frames(1);

    assert_eq!(pipe_ends(&h, &(context_id, "shared".to_string())), None);
    assert_eq!(
        wasm_runtime(&mut h, opener).directed_handle_count_for_test(),
        0
    );
    assert_eq!(
        wasm_runtime(&mut h, target).directed_handle_count_for_test(),
        0
    );
    wasm_runtime(&mut h, target)
        .send_binary_for_test(binary, vec![9])
        .expect("the target's binary pipe still takes frames");
}

/// A Python directed-pipe peer: it opens `py-to-wasm` to the pane in
/// `args[0]` and sends by name before the answer, echoes every message that
/// is not itself an echo on the handle it arrived on, and titles itself with
/// the last message it received.
fn write_python_pipe_peer_plugin(dir: &std::path::Path) {
    std::fs::write(
        dir.join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"py-pipe-peer\"\nname = \"Python Pipe Peer\"\nversion = \"0.1.0\"\ndescription = \"stint 1681 Python end of a Python-WASM directed pipe\"\n\n[plugin.capabilities]\ncapabilities = [\"pipe.open\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"py-pipe-peer.main\"\ndefault = true\n",
    )
    .expect("write python peer manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        "import json\n\
         from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle\n\
         from plexi_sdk.events import PipeMessage\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [\n\
         \x20       SetTitle(\"py:ready\"),\n\
         \x20       PipeOpenDirected(\"py-to-wasm\", int(args[0])),\n\
         \x20       PipeSend(\"py-to-wasm\", {\"msg\": \"from-py\"}),\n\
         \x20   ]\n\n\
         def update(event):\n\
         \x20   if not isinstance(event, PipeMessage):\n\
         \x20       return []\n\
         \x20   effects = [SetTitle(f\"rx:{event.pipe_id}:{json.dumps(event.data, sort_keys=True)}\")]\n\
         \x20   if not (isinstance(event.data, dict) and \"echo\" in event.data):\n\
         \x20       effects.append(PipeSend(event.handle, {\"echo\": event.data}))\n\
         \x20   return effects\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write python peer main.py");
}

/// Stint 1681 slice 4: a real Python view and a real WASM view
/// (`plugins/wasm-poc/pipe-peer`, driven over its `ctl` pipe) each open a
/// directed pipe to the other and exchange messages both ways, the first
/// Python message riding its open. The WASM guest is refused a name in use,
/// observes both connections close when the Python view closes, and after
/// reopening a name has a new handle while the old one is rejected.
#[test]
fn python_and_wasm_views_open_exchange_refuse_and_close_directed_pipes() {
    let python_dir = tempfile::tempdir().expect("python peer dir");
    write_python_pipe_peer_plugin(python_dir.path());
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let wasm = h.app.host.alloc_pane_id();
    h.app
        .trust_plugin_path_for_test(&python_dir.path().to_string_lossy());
    let python = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &python_dir.path().to_string_lossy(),
            None,
            None,
            &[wasm.to_string()],
        )
        .expect("launch python peer")
        .expect("python pane id");
    python_runtime_mut(&mut h, python).remember_declared_for_test();
    // Installed after the launch rebuilt the layout; hidden frames only, so
    // no render pass prunes these tiles.
    insert_wasm_fixture_pane(&mut h, win, wasm, "pipe-peer");
    wasm_runtime(&mut h, wasm).init_now_for_test();
    let (controller, controller_inbox) = add_pipe_test_pane(&mut h, win);
    let ctl = open_directed_test_pipe(&mut h, controller, &controller_inbox, wasm, "ctl");
    let logs = |inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>| -> Vec<String> {
        pipe_messages(inbox)
            .into_iter()
            .filter(|(generation, _)| *generation == ctl)
            .filter_map(|(_, payload)| payload.get("log")?.as_str().map(str::to_string))
            .collect()
    };
    let wait = |h: &mut HostHarness, what: &str, done: &dyn Fn(&HostHarness) -> bool| {
        let start = std::time::Instant::now();
        while !done(h) {
            h.run_hidden_frames(1);
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "timed out waiting for {what}: wasm logs {:?}, python title {:?}, error {:?}",
                logs(&controller_inbox),
                python_pane_title(h, python),
                python_pane_error(h, python)
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    let logged = |line: &str| {
        let line = line.to_string();
        let inbox = controller_inbox.clone();
        move |_: &HostHarness| logs(&inbox).contains(&line)
    };
    let ctl_command = |h: &mut HostHarness, command: serde_json::Value| {
        send_on(h, controller, ctl, command);
    };

    // Python opens to WASM; its first message rides the open.
    wait(
        &mut h,
        "the python open",
        &logged(&format!("incoming:py-to-wasm:{python}")),
    );
    wait(
        &mut h,
        "the python message",
        &logged(r#"rx:py-to-wasm:{"msg":"from-py"}"#),
    );
    wait(&mut h, "the wasm echo at python", &|h| {
        python_pane_title(h, python).as_deref()
            == Some(r#"rx:py-to-wasm:{"echo": {"msg": "from-py"}}"#)
    });

    // WASM opens to Python and sends on the handle the answer carries.
    ctl_command(
        &mut h,
        serde_json::json!({"open": "wasm-to-py", "target": python}),
    );
    wait(&mut h, "the wasm open", &logged("opened:wasm-to-py"));
    assert!(logs(&controller_inbox).contains(&"hello:wasm-to-py:ok".to_string()));
    wait(
        &mut h,
        "the python echo at wasm",
        &logged(r#"rx:wasm-to-py:{"echo":{"msg":"from-wasm"}}"#),
    );
    assert_eq!(
        python_pane_title(&h, python).as_deref(),
        Some(r#"rx:wasm-to-py:{"msg": "from-wasm"}"#)
    );

    // A name in use between other views is refused.
    ctl_command(
        &mut h,
        serde_json::json!({"open": "py-to-wasm", "target": controller}),
    );
    wait(&mut h, "the refusal", &logged("refused:py-to-wasm:in_use"));

    // The guest observes both connections close with the Python view.
    h.app.close_pane_by_id(python);
    wait(&mut h, "the first close", &logged("closed:py-to-wasm"));
    wait(&mut h, "the second close", &logged("closed:wasm-to-py"));

    // Reopening the name gives a new handle; the old one is rejected.
    ctl_command(
        &mut h,
        serde_json::json!({"open": "wasm-to-py", "target": controller}),
    );
    wait(&mut h, "the reopen", &|_| {
        logs(&controller_inbox)
            .iter()
            .filter(|line| *line == "opened:wasm-to-py")
            .count()
            == 2
    });
    let reopened = pipe_incoming(&controller_inbox)
        .into_iter()
        .find(|(name, _, _)| name == "wasm-to-py")
        .expect("the controller is told of the reopen")
        .1;
    wait(&mut h, "the hello on the reopened connection", &|_| {
        pipe_messages(&controller_inbox)
            .contains(&(reopened, serde_json::json!({"msg": "from-wasm"})))
    });
    ctl_command(&mut h, serde_json::json!({"send_old": "wasm-to-py"}));
    wait(&mut h, "the stale send's rejection", &|_| {
        logs(&controller_inbox)
            .iter()
            .any(|line| line.starts_with("send_old:wasm-to-py:err:unknown pipe handle"))
    });
    assert!(
        !pipe_messages(&controller_inbox)
            .iter()
            .any(|(_, payload)| payload == &serde_json::json!({"msg": "stale"})),
        "the old handle reached nobody"
    );
}
