use super::*;

type PipeInbox = std::sync::Arc<std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>>;

/// Every answer to `request_id` in an inbox, in order: a request is
/// answered exactly once.
fn open_answers(
    inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
    request_id: &str,
) -> Vec<Result<u64, plexi_protocol::PipeOpenRefusal>> {
    inbox
        .lock()
        .expect("pipe test plugin event log")
        .iter()
        .filter_map(|event| match event {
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
        .collect()
}

/// `(pipe_id, generation, reason)` of every `PipeClosed` in an inbox.
fn pipe_closed_events(
    inbox: &std::sync::Mutex<Vec<plexi_protocol::PlexiEvent>>,
) -> Vec<(String, u64, plexi_protocol::PipeCloseReason)> {
    inbox
        .lock()
        .expect("pipe test plugin event log")
        .iter()
        .filter_map(|event| match event {
            plexi_protocol::PlexiEvent::PipeClosed {
                pipe_id,
                generation,
                reason,
            } => Some((pipe_id.clone(), *generation, *reason)),
            _ => None,
        })
        .collect()
}

/// Cover the occupant of slot `pane_id` in `windows[win_idx]` with a fresh
/// `PipeTestView` overlay, returning the overlay's inbox.
fn push_pipe_test_overlay(h: &mut HostHarness, win_idx: usize, pane_id: u64) -> PipeInbox {
    let (mut overlay, inbox) = pipe_test_view(pane_id);
    assert!(
        h.app.windows[win_idx].push_overlay(pane_id, move |occupant| {
            if let crate::host::pane::Pane::View(view) = &mut overlay {
                view.overlay_replaced = Some(Box::new(occupant));
            }
            overlay
        })
    );
    inbox
}

/// Falsifying regression (stint 0724 Phase D 2/2): an open from context A to
/// a pane in sibling context B is refused `out_of_reach` and nothing reaches
/// the target, while the same open inside one context succeeds and the target
/// is told of it.
#[test]
fn open_directed_pipe_rejects_cross_context_target() {
    use plexi_protocol::PipeOpenRefusal;
    let mut h = HostHarness::new();
    let context_a = h.app.windows[0].context_id;
    let context_b = context_a + 1_000;
    let root_b = tempfile::tempdir().expect("root b");
    let win_b_idx = push_secondary_context(&mut h, context_b, root_b.path());
    let (sender_a, sender_a_inbox) = add_pipe_test_pane(&mut h, 0);
    let (target_b, target_b_inbox) = add_pipe_test_pane(&mut h, win_b_idx);

    let request = request_directed_pipe(&mut h, sender_a, target_b, "cross-ctx");
    h.run_hidden_frames(1);
    assert_eq!(
        open_answer(&sender_a_inbox, &request),
        Some(Err(PipeOpenRefusal::OutOfReach))
    );
    assert_eq!(pipe_ends(&h, &(context_a, "cross-ctx".to_string())), None);
    assert_eq!(pipe_ends(&h, &(context_b, "cross-ctx".to_string())), None);
    assert!(target_b_inbox.lock().expect("event log").is_empty());

    let (sender_a2, sender_a2_inbox) = add_pipe_test_pane(&mut h, 0);
    let (target_a2, target_a2_inbox) = add_pipe_test_pane(&mut h, 0);
    let generation =
        open_directed_test_pipe(&mut h, sender_a2, &sender_a2_inbox, target_a2, "same-ctx");
    assert_eq!(
        pipe_ends(&h, &(context_a, "same-ctx".to_string())),
        Some((sender_a2, target_a2))
    );
    assert_eq!(
        pipe_incoming(&target_a2_inbox),
        vec![("same-ctx".to_string(), generation, sender_a2)]
    );
}

/// Falsifying regression (stint 0724 Phase D 2/2): two contexts may each
/// open the same name, as separate connections, and a send on one never
/// reaches the other.
#[test]
fn directed_pipe_id_does_not_collide_across_contexts() {
    let mut h = HostHarness::new();
    let context_a = h.app.windows[0].context_id;
    let context_b = context_a + 1_000;
    let root_b = tempfile::tempdir().expect("root b");
    let win_b_idx = push_secondary_context(&mut h, context_b, root_b.path());
    let (sender_a, sender_a_inbox) = add_pipe_test_pane(&mut h, 0);
    let (target_a, target_a_inbox) = add_pipe_test_pane(&mut h, 0);
    let (sender_b, sender_b_inbox) = add_pipe_test_pane(&mut h, win_b_idx);
    let (target_b, target_b_inbox) = add_pipe_test_pane(&mut h, win_b_idx);
    let generation_a =
        open_directed_test_pipe(&mut h, sender_a, &sender_a_inbox, target_a, "my-pipe");
    let generation_b =
        open_directed_test_pipe(&mut h, sender_b, &sender_b_inbox, target_b, "my-pipe");
    assert_ne!(generation_a, generation_b);

    send_on(
        &mut h,
        sender_a,
        generation_a,
        serde_json::json!({"from": "a"}),
    );
    send_on(
        &mut h,
        sender_b,
        generation_b,
        serde_json::json!({"from": "b"}),
    );
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(&target_a_inbox),
        vec![(generation_a, serde_json::json!({"from": "a"}))]
    );
    assert_eq!(
        pipe_messages(&target_b_inbox),
        vec![(generation_b, serde_json::json!({"from": "b"}))]
    );
}

/// Stint 1681: reopening a live connection from either end answers its
/// generation and tells nobody anything new; a view that is not an end cannot
/// send on it.
#[test]
fn reopening_a_live_pipe_answers_its_generation_and_strangers_cannot_send() {
    let mut h = HostHarness::new();
    let (a, a_inbox) = add_pipe_test_pane(&mut h, 0);
    let (b, b_inbox) = add_pipe_test_pane(&mut h, 0);
    let (stranger, _) = add_pipe_test_pane(&mut h, 0);
    let generation = open_directed_test_pipe(&mut h, a, &a_inbox, b, "pair");
    assert_eq!(
        open_directed_test_pipe(&mut h, b, &b_inbox, a, "pair"),
        generation
    );
    assert_eq!(
        open_directed_test_pipe(&mut h, a, &a_inbox, b, "pair"),
        generation
    );
    assert_eq!(pipe_incoming(&b_inbox).len(), 1, "the target is told once");

    send_on(
        &mut h,
        stranger,
        generation,
        serde_json::json!({"from": "stranger"}),
    );
    send_on(&mut h, a, generation, serde_json::json!({"from": "a"}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(&b_inbox),
        vec![(generation, serde_json::json!({"from": "a"}))]
    );
}

/// Stint 1681 (review finding 3, round 2 case b): an open of a name already
/// open between other views is refused `in_use` and the first connection
/// stays. An opener that is an end of that connection can still send on its
/// generation; the refused request never had one, so nothing it carried can
/// reach either view.
#[test]
fn opening_a_name_in_use_is_refused_and_the_first_connection_stays() {
    use plexi_protocol::{PipeCloseReason, PipeOpenRefusal};
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let key = (context_id, "shared-id".to_string());
    let (a, a_inbox) = add_pipe_test_pane(&mut h, 0);
    let (b, b_inbox) = add_pipe_test_pane(&mut h, 0);
    let (c, c_inbox) = add_pipe_test_pane(&mut h, 0);
    let generation = open_directed_test_pipe(&mut h, a, &a_inbox, b, "shared-id");

    let request = request_directed_pipe(&mut h, a, c, "shared-id");
    h.run_hidden_frames(1);
    assert_eq!(
        open_answer(&a_inbox, &request),
        Some(Err(PipeOpenRefusal::InUse))
    );
    assert_eq!(
        pipe_ends(&h, &key),
        Some((a, b)),
        "the first connection stays"
    );
    assert!(c_inbox.lock().expect("event log").is_empty());

    send_on(&mut h, a, generation, serde_json::json!({"to": "b"}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(&b_inbox),
        vec![(generation, serde_json::json!({"to": "b"}))]
    );
    assert!(pipe_messages(&c_inbox).is_empty());

    h.app.close_pane_by_id(a);
    assert_eq!(
        pipe_closed_events(&b_inbox),
        vec![(
            "shared-id".to_string(),
            generation,
            PipeCloseReason::PeerClosed
        )]
    );
}

/// Stint 1681: a Python peer learns its directed pipe closed through the SDK
/// (`events.PipeClosed`), and its own registry no longer holds the pipe.
#[test]
fn python_peer_receives_pipe_closed_when_the_other_end_closes() {
    const PIPE: &str = "stint1681.peer";
    let receiver_dir = tempfile::tempdir().expect("receiver dir");
    std::fs::write(
        receiver_dir.path().join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"pipe-closed-probe\"\nname = \"Pipe Closed Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 1681 directed pipe peer\"\n\n[plugin.capabilities]\ncapabilities = [\"pipe.open\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pipe-closed-probe.main\"\ndefault = true\n",
    )
    .expect("write receiver manifest.toml");
    std::fs::write(
        receiver_dir.path().join("main.py"),
        "from plexi_sdk.effects import SetTitle\n\
         from plexi_sdk.events import PipeClosed, PipeMessage\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle(\"receiver:ready\")]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeMessage):\n\
         \x20       return [SetTitle(f\"receiver:rx:{event.pipe_id}\")]\n\
         \x20   if isinstance(event, PipeClosed):\n\
         \x20       return [SetTitle(f\"receiver:closed:{event.pipe_id}:{event.reason}\")]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write receiver main.py");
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
    // Installed after the launch rebuilt the layout; hidden frames only, so
    // no render pass prunes the stub's tile.
    let win = h.app.active_window;
    let (sender, sender_inbox) = add_pipe_test_pane(&mut h, win);
    let wait_for_title = |h: &mut HostHarness, title: &str| {
        let start = std::time::Instant::now();
        while python_pane_title(h, receiver).as_deref() != Some(title) {
            h.run_hidden_frames(1);
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "receiver did not reach {title:?} (last: {:?}, error: {:?})",
                python_pane_title(h, receiver),
                python_pane_error(h, receiver)
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    let receiver_has_reader = |h: &HostHarness| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&receiver)
            .and_then(Pane::as_view)
            .is_some_and(|pane| pane.runtime.has_pipe_reader(PIPE))
    };
    wait_for_title(&mut h, "receiver:ready");
    let generation = open_directed_test_pipe(&mut h, sender, &sender_inbox, receiver, PIPE);
    send_on(&mut h, sender, generation, serde_json::json!({}));
    wait_for_title(&mut h, &format!("receiver:rx:{PIPE}"));
    assert!(receiver_has_reader(&h));

    h.app.close_pane_by_id(sender);

    assert!(
        !receiver_has_reader(&h),
        "the surviving end's registry must close the retired pipe"
    );
    wait_for_title(&mut h, &format!("receiver:closed:{PIPE}:peer_closed"));
}

/// Stint 1681 (review round 2 case b; moves stint 1686 forward): a Python
/// app opens a name already open between two other views and sends by that
/// name in the same update. The open is refused `in_use` through the SDK,
/// the waiting send is dropped so neither view receives it, the first
/// connection stays, and the opener's registry holds no entry for it.
#[test]
fn a_refused_python_open_drops_its_waiting_sends() {
    const PIPE: &str = "stint1681.shared";
    let opener_dir = tempfile::tempdir().expect("opener dir");
    std::fs::write(
        opener_dir.path().join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"pipe-refused-probe\"\nname = \"Pipe Refused Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 1681 refused directed pipe opener\"\n\n[plugin.capabilities]\ncapabilities = [\"pipe.open\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pipe-refused-probe.main\"\ndefault = true\n",
    )
    .expect("write opener manifest.toml");
    std::fs::write(
        opener_dir.path().join("main.py"),
        "from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle\n\
         from plexi_sdk.events import PipeOpenRefused\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [\n\
         \x20       PipeOpenDirected(\"stint1681.shared\", int(args[0])),\n\
         \x20       PipeSend(\"stint1681.shared\", {\"from\": \"refused opener\"}),\n\
         \x20   ]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeOpenRefused):\n\
         \x20       return [SetTitle(f\"opener:refused:{event.pipe_id}:{event.reason}\")]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write opener main.py");
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let key = (context_id, PIPE.to_string());
    let (a, a_inbox) = add_pipe_test_pane(&mut h, win);
    let (b, b_inbox) = add_pipe_test_pane(&mut h, win);
    open_directed_test_pipe(&mut h, a, &a_inbox, b, PIPE);
    h.app
        .trust_plugin_path_for_test(&opener_dir.path().to_string_lossy());

    let opener = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &opener_dir.path().to_string_lossy(),
            None,
            None,
            &[b.to_string()],
        )
        .expect("launch opener plugin")
        .expect("opener pane id");
    python_runtime_mut(&mut h, opener).remember_declared_for_test();
    let refused = format!("opener:refused:{PIPE}:in_use");
    let start = std::time::Instant::now();
    while python_pane_title(&h, opener).as_deref() != Some(refused.as_str()) {
        h.run_hidden_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "opener was not refused (title {:?}, error {:?})",
            python_pane_title(&h, opener),
            python_pane_error(&h, opener)
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    h.run_hidden_frames(2);

    assert_eq!(
        pipe_ends(&h, &key),
        Some((a, b)),
        "the first connection stays"
    );
    assert!(pipe_messages(&a_inbox).is_empty());
    assert!(
        pipe_messages(&b_inbox).is_empty(),
        "the waiting send went nowhere"
    );
    let opener_has_reader = h.app.windows[win]
        .panes
        .get(&opener)
        .and_then(Pane::as_view)
        .is_some_and(|pane| pane.runtime.has_pipe_reader(PIPE));
    assert!(
        !opener_has_reader,
        "the refused opener's registry holds nothing"
    );
}

// --- Stint 1681 review round 4: directed-pipe control delivery. ---

/// Write a Python app `id` with `capabilities` and `main_py` into `dir`.
fn write_pipe_probe_app(dir: &std::path::Path, id: &str, capabilities: &[&str], main_py: &str) {
    let capabilities = capabilities
        .iter()
        .map(|capability| format!("\"{capability}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.1.0\"\ndescription = \"stint 1681 control delivery probe\"\n\n[plugin.capabilities]\ncapabilities = [{capabilities}]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
        ),
    )
    .expect("write probe manifest.toml");
    std::fs::write(dir.join("main.py"), main_py).expect("write probe main.py");
}

/// Launch the probe with every capability it declares already allowed.
fn launch_pipe_probe(h: &mut HostHarness, dir: &std::path::Path, args: &[String]) -> u64 {
    h.app.trust_plugin_path_for_test(&dir.to_string_lossy());
    let pane = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(&dir.to_string_lossy(), None, None, args)
        .expect("launch probe plugin")
        .expect("probe pane id");
    python_runtime_mut(h, pane).remember_declared_for_test();
    pane
}

fn python_stdin(h: &mut HostHarness, pane: u64) -> crate::host::wasm_python::AppendableStdin {
    python_runtime_mut(h, pane).tool_event_sender()
}

/// Wait, running no frame, until `done`.
fn spin_until(what: &str, done: &mut dyn FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A guest timer event: the probes act on `TimerFired`, delivered here
/// straight into stdin so no host frame runs in between.
const PROBE_TRIGGER: &[u8] = b"{\"type\":\"timer\",\"timer_id\":\"1\"}\n";

/// An opener that, on its trigger, opens `stint1681.full` to the pane in
/// `args[0]` and sends on it in the same update, and titles itself with every
/// answer it gets.
const FULL_OPENER_PY: &str = "from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle\n\
from plexi_sdk.events import PipeOpenRefused, PipeOpened, TimerFired\n\
from plexi_sdk.ui import Column\n\n\
state = {}\n\
seen = []\n\n\
def init(size, args):\n\
\x20   state['target'] = int(args[0])\n\
\x20   return [SetTitle('opener:ready')]\n\n\
def update(event):\n\
\x20   if isinstance(event, TimerFired):\n\
\x20       return [PipeOpenDirected('stint1681.full', state['target']), PipeSend('stint1681.full', {'from': 'opener'})]\n\
\x20   if isinstance(event, PipeOpened):\n\
\x20       seen.append(f'opened:{event.handle}')\n\
\x20   elif isinstance(event, PipeOpenRefused):\n\
\x20       seen.append(f'refused:{event.reason}')\n\
\x20   else:\n\
\x20       return []\n\
\x20   return [SetTitle('opener:' + ','.join(seen))]\n\n\
def view():\n\
\x20   return Column([])\n";

/// Launch a `FULL_OPENER_PY` opener aimed at slot `target`, then run
/// `install` (the launch rebuilds the layout first). Let the SDK emit its
/// open and buffer its payload; then, with the guest reading nothing, fill
/// its stdin with ordinary bytes and dispatch the open. Reads resume and the
/// opener's settled title is returned.
fn open_from_a_full_python_stdin(
    h: &mut HostHarness,
    target: u64,
    capabilities: &[&str],
    install: impl FnOnce(&mut HostHarness),
) -> (u64, String) {
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(
        dir.path(),
        "full-stdin-opener",
        capabilities,
        FULL_OPENER_PY,
    );
    let opener = launch_pipe_probe(h, dir.path(), &[target.to_string()]);
    install(h);
    run_until(h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(h, opener);
    stdin.set_cap_for_test(256 * 1024);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    spin_until("the opener reads its trigger", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.hold_reads_for_test(true);
    // Intake only: the open is taken from the guest; no frame dispatches it.
    spin_until("the host takes the open", &mut || {
        python_runtime_mut(h, opener).poll_runtime_state();
        stdin.held_for_test().0 > 0 || stdin.buffered_bytes() > 0
    });
    assert!(
        stdin.fill_for_test() > 0,
        "ordinary bytes fill the opener's stdin"
    );
    h.run_hidden_frames(3);
    stdin.hold_reads_for_test(false);
    run_until(h, "the opener's answer", &|h| {
        python_pane_title(h, opener).is_some_and(|title| title != "opener:ready")
    });
    h.run_hidden_frames(5);
    (opener, python_pane_title(h, opener).expect("opener title"))
}

/// Install a `PipeTestView` in slot `pane_id` of `windows[win]`.
fn install_pipe_test_view(h: &mut HostHarness, win: usize, pane_id: u64) -> PipeInbox {
    let (pane, inbox) = pipe_test_view(pane_id);
    h.app.windows[win].panes.insert(pane_id, pane).unwrap();
    let _ = h.app.windows[win].tree.tiles.insert_pane(pane_id);
    inbox
}

/// An open the SDK emitted is answered though the opener's stdin filled
/// before the host dispatched it: the answer got room when the open was
/// taken. The opener sees exactly one `PipeOpened`, and the payload that
/// waited for it reaches the target once.
#[test]
fn a_full_python_opener_stdin_still_gets_its_one_opened() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let target = h.app.host.alloc_pane_id();
    let inbox = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = std::sync::Arc::clone(&inbox);
    let (_, title) = open_from_a_full_python_stdin(&mut h, target, &["pipe.open"], |h| {
        *slot.lock().unwrap() = Some(install_pipe_test_view(h, win, target));
    });
    let target_inbox = inbox.lock().unwrap().take().expect("target installed");
    let generation = pipe_incoming(&target_inbox)
        .first()
        .map(|(_, generation, _)| *generation)
        .expect("the target was told");
    assert_eq!(title, format!("opener:opened:{generation}"));
    run_until(&mut h, "the waiting payload", &|_| {
        !pipe_messages(&target_inbox).is_empty()
    });
    h.run_hidden_frames(3);
    assert_eq!(
        pipe_messages(&target_inbox),
        vec![(generation, serde_json::json!({"from": "opener"}))],
        "the payload reaches the target once"
    );
}

/// The same with a refused open: the opener sees one `PipeOpenRefused` and
/// its waiting payload goes nowhere.
#[test]
fn a_full_python_opener_stdin_still_gets_its_one_refusal() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (a, a_inbox) = add_pipe_test_pane(&mut h, win);
    let (b, b_inbox) = add_pipe_test_pane(&mut h, win);
    open_directed_test_pipe(&mut h, a, &a_inbox, b, "stint1681.full");
    let (_, title) = open_from_a_full_python_stdin(&mut h, b, &["pipe.open"], |_| {});
    assert_eq!(title, "opener:refused:in_use");
    assert_eq!(
        pipe_ends(&h, &(context_id, "stint1681.full".to_string())),
        Some((a, b))
    );
    assert!(pipe_messages(&a_inbox).is_empty());
    assert!(
        pipe_messages(&b_inbox).is_empty(),
        "the waiting payload went nowhere"
    );
}

/// The same with an opener that lacks `pipe.open`: the open is admitted,
/// holding room for its answer, before any capability check, and the denial
/// is given in that room. With less room free than the admission needs, no
/// denial is given at all until the guest reads; then it gets exactly one.
#[test]
fn a_full_python_opener_stdin_still_gets_its_one_denial() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let (target, target_inbox) = add_pipe_test_pane(&mut h, win);
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(dir.path(), "denied-opener", &[], FULL_OPENER_PY);
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(&mut h, opener);
    stdin.set_cap_for_test(256 * 1024);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    spin_until("the opener reads its trigger", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.hold_reads_for_test(true);
    // The SDK's first open request is `pipe-1`. Free one byte less than its
    // admission holds: room enough for the denial line itself, not for the
    // admission.
    let room = crate::host::wasm_python::open_room_for_test("pipe-1", "stint1681.full");
    assert!(stdin.fill_leaving_for_test(room - 1) > 0);
    spin_until("intake holds the open", &mut || {
        python_runtime_mut(&mut h, opener).poll_runtime_state();
        python_runtime_mut(&mut h, opener).has_held_intake_for_test()
    });
    assert!(
        !String::from_utf8_lossy(&stdin.queued_for_test()).contains("directed_pipe_open_refused"),
        "no denial without the admission's room"
    );
    stdin.hold_reads_for_test(false);
    run_until(&mut h, "the opener's answer", &|h| {
        python_pane_title(h, opener).is_some_and(|title| title != "opener:ready")
    });
    h.run_hidden_frames(5);
    assert_eq!(
        python_pane_title(&h, opener).as_deref(),
        Some("opener:refused:denied"),
        "exactly one denial"
    );
    assert_eq!(stdin.held_for_test(), (0, 0, 0));
    assert!(pipe_incoming(&target_inbox).is_empty());
    assert!(pipe_messages(&target_inbox).is_empty());
}

/// A target whose guest has exited, its pane still mounted, is no endpoint:
/// an open to it is refused `target_unavailable`, nothing is registered, and
/// the name is free for a live peer at once.
#[test]
fn an_open_to_an_exited_python_target_is_refused_and_frees_its_name() {
    const PIPE: &str = "stint1681.exited";
    let dir = tempfile::tempdir().expect("target dir");
    write_pipe_probe_app(
        dir.path(),
        "exiting-target",
        &["pipe.open"],
        "from plexi_sdk.effects import SetTitle\n\
         from plexi_sdk.events import TimerFired\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle('target:ready')]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, TimerFired):\n\
         \x20       raise SystemExit(0)\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    );
    let mut h = HostHarness::new();
    let target = launch_pipe_probe(&mut h, dir.path(), &[]);
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);
    let (peer, peer_inbox) = add_pipe_test_pane(&mut h, win);
    run_until(&mut h, "the target is ready", &|h| {
        python_pane_title(h, target).as_deref() == Some("target:ready")
    });
    python_stdin(&mut h, target)
        .push(PROBE_TRIGGER)
        .expect("trigger");
    // The guest thread finishes; no frame tears the runtime down, and the
    // pane stays mounted.
    spin_until("the target's guest thread exits", &mut || {
        h.app.windows[win]
            .panes
            .get(&target)
            .and_then(Pane::as_view)
            .is_some_and(|view| view.runtime.lifecycle().0 == "exited")
    });

    let refused = request_directed_pipe(&mut h, opener, target, PIPE);
    h.run_hidden_frames(3);
    assert_eq!(
        open_answers(&opener_inbox, &refused),
        vec![Err(plexi_protocol::PipeOpenRefusal::TargetUnavailable)],
        "exactly one refusal"
    );
    assert_eq!(pipe_ends(&h, &(context_id, PIPE.to_string())), None);
    let target_registered = h.app.windows[win]
        .panes
        .get(&target)
        .and_then(Pane::as_view)
        .is_some_and(|view| view.runtime.has_pipe_reader(PIPE));
    assert!(
        !target_registered,
        "nothing is registered on the exited target"
    );

    let accepted = request_directed_pipe(&mut h, opener, peer, PIPE);
    h.run_hidden_frames(3);
    let answers = open_answers(&opener_inbox, &accepted);
    let [Ok(generation)] = answers[..] else {
        panic!("the name is free for a live peer, answered once: {answers:?}");
    };
    assert_eq!(
        pipe_incoming(&peer_inbox),
        vec![(PIPE.to_string(), generation, opener)]
    );
}

/// A Python target is no endpoint until it has been sent `init`, and stops
/// being one when the host reports it failed though its thread lives on
/// (review round 5): an open to a failed target is refused once,
/// `target_unavailable`, with nothing told to the target or registered.
#[test]
fn a_python_target_is_an_endpoint_only_between_init_and_failure() {
    const PIPE: &str = "stint1681.failed";
    let dir = tempfile::tempdir().expect("target dir");
    write_pipe_probe_app(
        dir.path(),
        "failing-target",
        &["pipe.open"],
        "from plexi_sdk.effects import SetTitle\n\
         from plexi_sdk.events import PipeIncoming\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle('target:ready')]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeIncoming):\n\
         \x20       return [SetTitle('target:incoming')]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    );
    let mut h = HostHarness::new();
    let target = launch_pipe_probe(&mut h, dir.path(), &[]);
    assert!(
        !python_runtime_mut(&mut h, target).can_receive_host_events(),
        "a guest not yet sent init is no endpoint"
    );
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);
    run_until(&mut h, "the target is ready", &|h| {
        python_pane_title(h, target).as_deref() == Some("target:ready")
    });
    assert!(python_runtime_mut(&mut h, target).can_receive_host_events());

    python_runtime_mut(&mut h, target).fail_for_test("stint 1681 probe failure");
    let refused = request_directed_pipe(&mut h, opener, target, PIPE);
    h.run_hidden_frames(3);
    assert_eq!(
        open_answers(&opener_inbox, &refused),
        vec![Err(plexi_protocol::PipeOpenRefusal::TargetUnavailable)],
        "exactly one refusal"
    );
    assert_eq!(pipe_ends(&h, &(context_id, PIPE.to_string())), None);
    let stdin = python_stdin(&mut h, target);
    assert_eq!(stdin.held_for_test(), (0, 0, 0), "no room is held for it");
    std::thread::sleep(std::time::Duration::from_millis(200));
    h.run_hidden_frames(3);
    assert_eq!(
        python_pane_title(&h, target).as_deref(),
        Some("target:ready"),
        "the failed target is told of no connection"
    );
}

/// An opener that is no longer an endpoint when its open is dispatched is
/// given nothing (review round 5): its Python guest's open was admitted, then
/// the host reported it failed. No connection is prepared, so the target
/// hears neither `DirectedPipeIncoming` nor `PipeClosed`, the name stays
/// free, and the room held for the answer is released.
#[test]
fn an_opener_failed_before_dispatch_prepares_nothing_at_the_target() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (target, target_inbox) = add_pipe_test_pane(&mut h, win);
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(dir.path(), "failing-opener", &["pipe.open"], FULL_OPENER_PY);
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(&mut h, opener);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    // Intake only: the open is admitted; no frame dispatches it.
    spin_until("the host admits the open", &mut || {
        python_runtime_mut(&mut h, opener).poll_runtime_state();
        stdin.held_for_test().0 > 0
    });
    python_runtime_mut(&mut h, opener).fail_for_test("stint 1681 probe failure");
    h.run_hidden_frames(3);
    assert!(
        pipe_incoming(&target_inbox).is_empty(),
        "the target is told nothing"
    );
    assert!(pipe_closed_events(&target_inbox).is_empty());
    assert_eq!(
        pipe_ends(&h, &(context_id, "stint1681.full".to_string())),
        None
    );
    assert_eq!(
        stdin.held_for_test(),
        (0, 0, 0),
        "the answer's room is released"
    );
}

/// A pipe id over `MAX_PIPE_ID_BYTES` is refused `name_too_long`, exactly
/// once, and the target is told nothing; one at the limit opens (review
/// round 5).
#[test]
fn an_open_naming_a_pipe_over_the_limit_is_refused_name_too_long() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);
    let (target, target_inbox) = add_pipe_test_pane(&mut h, win);
    let long = "x".repeat(plexi_protocol::MAX_PIPE_ID_BYTES + 1);
    let refused = request_directed_pipe(&mut h, opener, target, &long);
    h.run_hidden_frames(3);
    assert_eq!(
        open_answers(&opener_inbox, &refused),
        vec![Err(plexi_protocol::PipeOpenRefusal::NameTooLong)]
    );
    assert!(pipe_incoming(&target_inbox).is_empty());

    let longest = "x".repeat(plexi_protocol::MAX_PIPE_ID_BYTES);
    let accepted = request_directed_pipe(&mut h, opener, target, &longest);
    h.run_hidden_frames(3);
    let answers = open_answers(&opener_inbox, &accepted);
    assert!(
        matches!(answers[..], [Ok(_)]),
        "a name at the limit opens once: {answers:?}"
    );
}

/// The Python SDK and the host share the pipe id limit (review round 5):
/// the SDK raises a clear error before it records a request for a longer
/// name, so no request is left waiting; a guest that bypasses the SDK gets a
/// correlated `name_too_long` refusal in its held answer room.
#[test]
fn the_python_sdk_and_host_share_the_pipe_id_limit() {
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(
        dir.path(),
        "long-name-opener",
        &["pipe.open"],
        "from plexi_sdk import effects\n\
         from plexi_sdk._v3_runtime import _emit\n\
         from plexi_sdk.effects import PipeOpenDirected, SetTitle\n\
         from plexi_sdk.events import PipeOpenRefused, TimerFired\n\
         from plexi_sdk.ui import Column\n\n\
         state = {}\n\n\
         def init(size, args):\n\
         \x20   state['target'] = int(args[0])\n\
         \x20   return [SetTitle('opener:ready')]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, TimerFired):\n\
         \x20       try:\n\
         \x20           PipeOpenDirected('x' * (effects.MAX_PIPE_ID_BYTES + 1), state['target'])\n\
         \x20           state['sdk'] = 'accepted'\n\
         \x20       except ValueError as error:\n\
         \x20           state['sdk'] = str(effects.MAX_PIPE_ID_BYTES) + ':' + str('MAX_PIPE_ID_BYTES (256)' in str(error))\n\
         \x20       _emit({'type': 'pipe_open_directed', 'request_id': 'raw-1', 'pipe_id': 'y' * 300, 'target_pane_id': state['target']})\n\
         \x20       return [SetTitle('opener:sdk=' + state['sdk'])]\n\
         \x20   if isinstance(event, PipeOpenRefused):\n\
         \x20       return [SetTitle('opener:sdk=' + state['sdk'] + ',raw=' + event.reason + ':' + str(len(event.pipe_id)))]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    );
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let (target, target_inbox) = add_pipe_test_pane(&mut h, win);
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    python_stdin(&mut h, opener)
        .push(PROBE_TRIGGER)
        .expect("trigger");
    run_until(&mut h, "the bypassing open is refused", &|h| {
        python_pane_title(h, opener).is_some_and(|title| title.contains("raw="))
    });
    h.run_hidden_frames(5);
    assert_eq!(
        python_pane_title(&h, opener),
        Some(format!(
            "opener:sdk={}:True,raw=name_too_long:300",
            plexi_protocol::MAX_PIPE_ID_BYTES
        )),
        "the SDK's limit is the host's, and the refusal names the request"
    );
    assert!(pipe_incoming(&target_inbox).is_empty());
    assert_eq!(python_stdin(&mut h, opener).held_for_test(), (0, 0, 0));
}

/// A production builtin that takes no pipe events, the File Explorer, is no
/// endpoint: an open to it is refused `target_unavailable` with no route,
/// and its name is reusable at once. An opted-in builtin is the control.
#[test]
fn an_open_to_a_builtin_that_takes_no_pipe_events_is_refused() {
    const PIPE: &str = "stint1681.builtin";
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let browser = h.state().open_panes[0];
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);
    let (receiver, receiver_inbox) = add_pipe_test_pane(&mut h, win);

    let refused = request_directed_pipe(&mut h, opener, browser, PIPE);
    h.run_hidden_frames(3);
    assert_eq!(
        open_answers(&opener_inbox, &refused),
        vec![Err(plexi_protocol::PipeOpenRefusal::TargetUnavailable)],
        "exactly one refusal"
    );
    assert_eq!(pipe_ends(&h, &(context_id, PIPE.to_string())), None);

    let accepted = request_directed_pipe(&mut h, opener, receiver, PIPE);
    h.run_hidden_frames(3);
    let answers = open_answers(&opener_inbox, &accepted);
    let [Ok(generation)] = answers[..] else {
        panic!("the name is reusable at once, answered once: {answers:?}");
    };
    assert_eq!(
        pipe_ends(&h, &(context_id, PIPE.to_string())),
        Some((opener, receiver))
    );
    assert_eq!(
        pipe_incoming(&receiver_inbox),
        vec![(PIPE.to_string(), generation, opener)]
    );
}

/// Opens beyond the answer room a Python opener's stdin has are not taken
/// from the guest: intake stops at the first one without room, and nothing
/// behind it is taken, while the guest reads nothing. When it reads again,
/// every open is answered.
#[test]
fn python_open_intake_waits_for_answer_room_and_resumes_when_the_guest_reads() {
    const OPENS: usize = 60;
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(
        dir.path(),
        "saturating-opener",
        &["pipe.open"],
        &format!(
            "from plexi_sdk.effects import PipeOpenDirected, SetTitle\n\
             from plexi_sdk.events import PipeOpened, TimerFired\n\
             from plexi_sdk.ui import Column\n\n\
             state = {{'opened': 0}}\n\n\
             def init(size, args):\n\
             \x20   state['target'] = int(args[0])\n\
             \x20   return [SetTitle('opener:ready')]\n\n\
             def update(event):\n\
             \x20   if isinstance(event, TimerFired):\n\
             \x20       return [PipeOpenDirected(f'stint1681.sat.{{i}}', state['target']) for i in range({OPENS})]\n\
             \x20   if isinstance(event, PipeOpened):\n\
             \x20       state['opened'] += 1\n\
             \x20       return [SetTitle(f\"opener:opened:{{state['opened']}}\")]\n\
             \x20   return []\n\n\
             def view():\n\
             \x20   return Column([])\n"
        ),
    );
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let target = h.app.host.alloc_pane_id();
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    let _target_inbox = install_pipe_test_view(&mut h, win, target);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(&mut h, opener);
    // Answer room is a sixteenth of the cap, fewer answers than opens; the
    // close room for this opener's connections is an eighth, enough for all.
    stdin.set_cap_for_test(64 * 1024);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    spin_until("the opener reads its trigger", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.hold_reads_for_test(true);
    spin_until("the host takes opens", &mut || {
        python_runtime_mut(&mut h, opener).poll_runtime_state();
        stdin.held_for_test().0 > 0
    });
    // Give the guest's whole output time to arrive, then take what fits.
    std::thread::sleep(std::time::Duration::from_millis(300));
    python_runtime_mut(&mut h, opener).poll_runtime_state();
    assert!(
        python_runtime_mut(&mut h, opener).has_held_intake_for_test(),
        "intake stops at the first open without answer room"
    );
    // Fill what is left, so answering frees no room for more opens.
    stdin.fill_for_test();
    h.run_hidden_frames(5);
    let connections = |h: &HostHarness| {
        (0..OPENS)
            .filter(|i| {
                pipe_ends(
                    h,
                    &(h.app.windows[win].context_id, format!("stint1681.sat.{i}")),
                )
                .is_some()
            })
            .count()
    };
    let bounded = connections(&h);
    assert!(
        bounded > 0 && bounded < OPENS,
        "intake stopped at the answer room: {bounded} of {OPENS} opens taken"
    );
    h.run_hidden_frames(5);
    assert_eq!(
        connections(&h),
        bounded,
        "nothing more is taken while the guest reads nothing"
    );
    assert!(
        !python_runtime_mut(&mut h, opener).needs_background_tick(),
        "waiting intake does not poll every frame"
    );

    stdin.hold_reads_for_test(false);
    run_until(&mut h, "every open answered", &|h| {
        python_pane_title(h, opener).as_deref() == Some(format!("opener:opened:{OPENS}").as_str())
    });
    assert_eq!(connections(&h), OPENS);
}

/// A guest read that lands just after intake finds no answer room still
/// wakes the held intake (review round 5): the wake is armed under the lock
/// that found stdin full, so no read can fall between the two.
#[test]
fn a_read_right_after_intake_finds_no_room_still_wakes_it() {
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let (target, _target_inbox) = add_pipe_test_pane(&mut h, win);
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(dir.path(), "racing-opener", &["pipe.open"], FULL_OPENER_PY);
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(&mut h, opener);
    stdin.set_cap_for_test(256 * 1024);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    spin_until("the opener reads its trigger", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.hold_reads_for_test(true);
    assert!(stdin.fill_for_test() > 0, "no room for the answer");
    // The guest reads everything the moment intake holds the open.
    let reader = stdin.clone();
    python_runtime_mut(&mut h, opener).on_intake_held_for_test(std::sync::Arc::new(move || {
        reader.hold_reads_for_test(false);
        let start = std::time::Instant::now();
        while reader.buffered_bytes() > 0 {
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "timed out waiting for the guest to read"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        reader.hold_reads_for_test(true);
    }));
    spin_until("intake holds the open", &mut || {
        python_runtime_mut(&mut h, opener).poll_runtime_state();
        python_runtime_mut(&mut h, opener).has_held_intake_for_test()
    });
    assert!(
        python_runtime_mut(&mut h, opener).intake_room_freed_for_test(),
        "the read that made room woke the held intake"
    );
    stdin.hold_reads_for_test(false);
    run_until(&mut h, "the opener's answer", &|h| {
        python_pane_title(h, opener).is_some_and(|title| title != "opener:ready")
    });
    assert!(python_pane_title(&h, opener).is_some_and(|title| title.starts_with("opener:opened:")));
}

/// A Python opener whose live connections hold all of its close room is not
/// stalled by it (review round 5). Opens beyond that room are admitted with
/// their answer room only: each fresh one is refused `opener_full`, and an
/// open of a name it already holds is answered with its connection, though
/// no close room is free. Every open gets exactly one answer.
#[test]
fn a_python_opener_with_its_close_room_held_is_refused_fresh_opens_and_answered_reopens() {
    const OPENS: usize = 120;
    let dir = tempfile::tempdir().expect("opener dir");
    write_pipe_probe_app(
        dir.path(),
        "close-pool-opener",
        &["pipe.open"],
        &format!(
            "from plexi_sdk.effects import PipeOpenDirected, SetTitle\n\
             from plexi_sdk.events import PipeOpenRefused, PipeOpened, TimerFired\n\
             from plexi_sdk.ui import Column\n\n\
             state = {{'triggers': 0, 'opened': {{}}, 'refused': [], 'reopened': []}}\n\n\
             def init(size, args):\n\
             \x20   state['target'] = int(args[0])\n\
             \x20   return [SetTitle('opener:ready')]\n\n\
             def update(event):\n\
             \x20   if isinstance(event, TimerFired):\n\
             \x20       state['triggers'] += 1\n\
             \x20       if state['triggers'] == 1:\n\
             \x20           return [PipeOpenDirected(f'stint1681.pool.{{i}}', state['target']) for i in range({OPENS})]\n\
             \x20       return [PipeOpenDirected('stint1681.pool.0', state['target'])]\n\
             \x20   if isinstance(event, PipeOpened):\n\
             \x20       if event.pipe_id in state['opened']:\n\
             \x20           state['reopened'].append(event.handle == state['opened'][event.pipe_id])\n\
             \x20       else:\n\
             \x20           state['opened'][event.pipe_id] = event.handle\n\
             \x20   elif isinstance(event, PipeOpenRefused):\n\
             \x20       state['refused'].append(event.reason)\n\
             \x20   else:\n\
             \x20       return []\n\
             \x20   reasons = ','.join(sorted(set(state['refused'])))\n\
             \x20   return [SetTitle(f\"opener:{{len(state['opened'])}}:{{len(state['refused'])}}:{{reasons}}:{{state['reopened']}}\")]\n\n\
             def view():\n\
             \x20   return Column([])\n"
        ),
    );
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let target = h.app.host.alloc_pane_id();
    let opener = launch_pipe_probe(&mut h, dir.path(), &[target.to_string()]);
    let _target_inbox = install_pipe_test_view(&mut h, win, target);
    run_until(&mut h, "the opener is ready", &|h| {
        python_pane_title(h, opener).as_deref() == Some("opener:ready")
    });
    let stdin = python_stdin(&mut h, opener);
    // The opener close pool, an eighth of the cap, holds fewer connections
    // than the guest opens.
    stdin.set_cap_for_test(64 * 1024);
    h.run_hidden_frames(2);
    spin_until("the opener reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.push(PROBE_TRIGGER).expect("trigger");
    let connections = |h: &HostHarness| {
        (0..OPENS)
            .filter(|i| pipe_ends(h, &(context_id, format!("stint1681.pool.{i}"))).is_some())
            .count()
    };
    run_until(&mut h, "every open answered", &|h| {
        python_pane_title(h, opener).is_some_and(|title| {
            let mut fields = title.split(':').skip(1);
            let opened: usize = fields.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            let refused: usize = fields.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            opened + refused == OPENS
        })
    });
    let held = connections(&h);
    assert!(
        held > 0 && held < OPENS,
        "the close pool bounds the connections: {held} of {OPENS}"
    );
    assert!(
        stdin.held_for_test().1 > 0,
        "live connections hold close room"
    );
    assert_eq!(
        python_pane_title(&h, opener).as_deref(),
        Some(format!("opener:{held}:{}:opener_full:[]", OPENS - held).as_str()),
        "each open beyond the close room is refused once, opener_full"
    );
    assert!(
        stdin
            .reserve(
                crate::host::wasm_python::control_room::ControlPool::OpenerCloses,
                512
            )
            .is_err(),
        "the close pool is exhausted"
    );

    stdin.push(PROBE_TRIGGER).expect("second trigger");
    run_until(&mut h, "the reopen answered", &|h| {
        python_pane_title(h, opener).is_some_and(|title| title.ends_with("[True]"))
    });
    h.run_hidden_frames(5);
    assert_eq!(
        python_pane_title(&h, opener).as_deref(),
        Some(format!("opener:{held}:{}:opener_full:[True]", OPENS - held).as_str()),
        "the reopen is answered once with its connection"
    );
    assert_eq!(connections(&h), held);
}

/// An opener that ends after its target was told, before its own answer,
/// retires the connection at once: the target, its stdin full by then, reads
/// `DirectedPipeIncoming` then exactly one `PipeClosed` for that generation,
/// both in held room. A reopen of the name is a new connection that inherits
/// no event of the old one.
#[test]
fn an_opener_ending_after_the_target_was_told_closes_it_once_through_a_full_stdin() {
    const PIPE: &str = "stint1681.race";
    let dir = tempfile::tempdir().expect("target dir");
    write_pipe_probe_app(
        dir.path(),
        "race-target",
        &["pipe.open"],
        "from plexi_sdk.effects import SetTitle\n\
         from plexi_sdk.events import PipeClosed, PipeIncoming, PipeMessage\n\
         from plexi_sdk.ui import Column\n\n\
         seen = []\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle('target:ready')]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeIncoming):\n\
         \x20       seen.append(f'in:{event.handle}')\n\
         \x20   elif isinstance(event, PipeClosed):\n\
         \x20       seen.append(f'closed:{event.handle}')\n\
         \x20   elif isinstance(event, PipeMessage):\n\
         \x20       seen.append(f'msg:{event.handle}')\n\
         \x20   else:\n\
         \x20       return []\n\
         \x20   return [SetTitle('target:' + ','.join(seen))]\n\n\
         def view():\n\
         \x20   return Column([])\n",
    );
    let mut h = HostHarness::new();
    let target = launch_pipe_probe(&mut h, dir.path(), &[]);
    let win = h.app.active_window;
    let context_id = h.app.windows[win].context_id;
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, win);
    let (replacement, replacement_inbox) = add_pipe_test_pane(&mut h, win);
    run_until(&mut h, "the target is ready", &|h| {
        python_pane_title(h, target).as_deref() == Some("target:ready")
    });
    let stdin = python_stdin(&mut h, target);
    stdin.set_cap_for_test(256 * 1024);
    h.run_hidden_frames(2);
    spin_until("the target reads what it was sent", &mut || {
        stdin.buffered_bytes() == 0
    });
    stdin.hold_reads_for_test(true);
    // The moment the target is told, the opener ends as an endpoint and the
    // target's stdin fills with ordinary bytes.
    let opener_endpoint = pipe_test_endpoint(&mut h, opener);
    let filled = stdin.clone();
    stdin.on_push_for_test(
        "directed_pipe_incoming",
        std::sync::Arc::new(move || {
            opener_endpoint.store(false, std::sync::atomic::Ordering::SeqCst);
            filled.fill_for_test();
        }),
    );
    let request = request_directed_pipe(&mut h, opener, target, PIPE);
    h.run_hidden_frames(1);
    assert_eq!(
        open_answer(&opener_inbox, &request),
        None,
        "the ended opener is told nothing"
    );
    assert_eq!(
        pipe_ends(&h, &(context_id, PIPE.to_string())),
        None,
        "the name is free"
    );
    assert_eq!(
        stdin.held_for_test(),
        (0, 0, 0),
        "the close used its held room"
    );

    stdin.hold_reads_for_test(false);
    run_until(
        &mut h,
        "the target hears of the connection and its close",
        &|h| python_pane_title(h, target).is_some_and(|title| title.contains("closed")),
    );
    let title = python_pane_title(&h, target).expect("title");
    let old: u64 = title
        .strip_prefix("target:in:")
        .and_then(|rest| rest.split(',').next())
        .and_then(|generation| generation.parse().ok())
        .expect("the target read the incoming first");
    assert_eq!(title, format!("target:in:{old},closed:{old}"));

    let generation = open_directed_test_pipe(&mut h, replacement, &replacement_inbox, target, PIPE);
    assert_ne!(generation, old);
    run_until(&mut h, "the target hears of the reopen", &|h| {
        python_pane_title(h, target)
            .is_some_and(|title| title.ends_with(&format!("in:{generation}")))
    });
    h.run_hidden_frames(10);
    assert_eq!(
        python_pane_title(&h, target).as_deref(),
        Some(format!("target:in:{old},closed:{old},in:{generation}").as_str()),
        "the reopen inherits no event of the old connection"
    );
}

/// The endpoint flag of the `PipeTestView` in `pane_id`.
fn pipe_test_endpoint(
    h: &mut HostHarness,
    pane_id: u64,
) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let view = h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane_id))
        .and_then(Pane::as_view_mut)
        .expect("pipe test pane");
    let ViewRuntime::Builtin(runtime) = &mut view.runtime else {
        panic!("pipe test pane must be builtin");
    };
    std::sync::Arc::clone(
        &runtime
            .as_any_mut()
            .downcast_mut::<PipeTestView>()
            .expect("PipeTestView")
            .endpoint,
    )
}

fn write_relaunching_pipe_sender_plugin(dir: &std::path::Path) {
    std::fs::write(
        dir.join("manifest.toml"),
        "schema_version = 2\n\n[plugin]\nid = \"pipe-relaunch-probe\"\nname = \"Pipe Relaunch Probe\"\nversion = \"0.1.0\"\ndescription = \"stint 1681 directed pipe sender that relaunches\"\n\n[plugin.capabilities]\ncapabilities = [\"pipe.open\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pipe-relaunch-probe.main\"\ndefault = true\n",
    )
    .expect("write relaunch sender manifest.toml");
    std::fs::write(
        dir.join("main.py"),
        "from plexi_sdk.effects import PipeOpenDirected, PipeSend, SetTitle\n\
         from plexi_sdk.events import PipeMessage\n\
         from plexi_sdk.ui import Column\n\n\
         PIPE_ID = \"stint1681.duplex\"\n\
         acks = []\n\n\
         def init(size, args):\n\
         \x20   return [\n\
         \x20       SetTitle(\"sender:opened\"),\n\
         \x20       PipeOpenDirected(PIPE_ID, int(args[0])),\n\
         \x20       PipeSend(PIPE_ID, {\"msg\": \"ping\"}),\n\
         \x20   ]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, PipeMessage):\n\
         \x20       acks.append(str(event.data.get(\"echo\", \"\")))\n\
         \x20       return [SetTitle(\"sender:acks:\" + \",\".join(acks))]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write relaunch sender main.py");
}

/// Stint 1681: a Python guest's hot reload retires the old guest's
/// connection. The peer is told with the old generation, and a send it makes
/// on that generation (here, after the reload and whether or not the new
/// guest has reopened yet) never reaches the new guest. The new guest's own
/// open is a new connection, carries its first message, and receives only
/// what is sent on it.
#[test]
fn python_relaunch_retires_the_old_guests_directed_pipes() {
    use plexi_protocol::{PipeCloseReason, PlexiEvent};
    const PIPE: &str = "stint1681.duplex";
    let sender_dir = tempfile::tempdir().expect("sender dir");
    write_relaunching_pipe_sender_plugin(sender_dir.path());
    let mut h = HostHarness::new();
    let win = h.app.active_window;
    // Installed after the launch rebuilt the layout; the guest boots
    // asynchronously so its open still finds the receiver. Hidden frames
    // only, so no render pass prunes the stub's tile.
    let receiver = h.app.host.alloc_pane_id();
    h.app
        .trust_plugin_path_for_test(&sender_dir.path().to_string_lossy());
    let sender = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &sender_dir.path().to_string_lossy(),
            None,
            None,
            &[receiver.to_string()],
        )
        .expect("launch sender plugin")
        .expect("sender pane id");
    python_runtime_mut(&mut h, sender).remember_declared_for_test();
    let (receiver_pane, receiver_inbox) = pipe_test_view(receiver);
    h.app.windows[win]
        .panes
        .insert(receiver, receiver_pane)
        .unwrap();
    let _ = h.app.windows[win].tree.tiles.insert_pane(receiver);
    let incoming = |inbox: &std::sync::Mutex<Vec<PlexiEvent>>| pipe_incoming(inbox);
    let wait = |h: &mut HostHarness, what: &str, done: &dyn Fn(&HostHarness) -> bool| {
        let start = std::time::Instant::now();
        while !done(h) {
            h.run_hidden_frames(1);
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "timed out waiting for {what} (sender title {:?}, error {:?})",
                python_pane_title(h, sender),
                python_pane_error(h, sender)
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };

    wait(&mut h, "the old guest's ping", &|_| {
        pipe_messages(&receiver_inbox).len() == 1
    });
    let old = incoming(&receiver_inbox)[0].1;
    assert_eq!(
        pipe_messages(&receiver_inbox),
        vec![(old, serde_json::json!({"msg": "ping"}))]
    );
    send_on(&mut h, receiver, old, serde_json::json!({"echo": "before"}));
    wait(&mut h, "the old guest's ack", &|h| {
        python_pane_title(h, sender).as_deref() == Some("sender:acks:before")
    });

    assert!(h.app.reload_view_pane(sender, "stint 1681 test"));
    assert!(h.app.directed_pipes.get(old).is_none());
    assert_eq!(
        pipe_closed_events(&receiver_inbox),
        vec![(PIPE.to_string(), old, PipeCloseReason::PeerReloaded)]
    );
    send_on(&mut h, receiver, old, serde_json::json!({"echo": "late"}));

    wait(&mut h, "the new guest's ping", &|_| {
        pipe_messages(&receiver_inbox).len() == 2
    });
    let new = incoming(&receiver_inbox)[1].1;
    assert_ne!(new, old);
    assert_eq!(
        pipe_messages(&receiver_inbox)[1],
        (new, serde_json::json!({"msg": "ping"})),
        "the new guest's first message rides its own connection"
    );
    send_on(&mut h, receiver, new, serde_json::json!({"echo": "fresh"}));
    wait(&mut h, "the new guest's ack", &|h| {
        python_pane_title(h, sender).is_some_and(|title| title.contains("fresh"))
    });
    assert_eq!(
        python_pane_title(&h, sender).as_deref(),
        Some("sender:acks:fresh"),
        "the new guest receives only what was sent on its own connection"
    );
}

/// Stint 1681: closing one end retires the connection. It is gone from the
/// host, the surviving end is told once with its generation, the event log
/// records it, and a send the survivor makes on it afterwards goes nowhere.
#[test]
fn pane_close_retires_directed_pipes_and_tells_the_peer() {
    use plexi_protocol::PipeCloseReason;
    crate::host::event_log::test_capture_events();
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let key = (context_id, "retire-on-close".to_string());
    let (sender, sender_inbox) = add_pipe_test_pane(&mut h, 0);
    let (target, target_inbox) = add_pipe_test_pane(&mut h, 0);
    let generation =
        open_directed_test_pipe(&mut h, sender, &sender_inbox, target, "retire-on-close");

    h.app.close_pane_by_id(sender);

    assert_eq!(pipe_ends(&h, &key), None);
    assert_eq!(
        pipe_closed_events(&target_inbox),
        vec![(
            "retire-on-close".to_string(),
            generation,
            PipeCloseReason::PeerClosed
        )]
    );
    let logged: Vec<_> = crate::host::event_log::test_take_events()
        .into_iter()
        .filter_map(|event| match event {
            crate::host::event_log::HostEvent::PipeClosed {
                from_plugin,
                channel,
                ..
            } => Some((from_plugin, channel)),
            _ => None,
        })
        .collect();
    assert_eq!(
        logged,
        vec![("pipe-test-app".to_string(), "retire-on-close".to_string())]
    );
    send_on(
        &mut h,
        target,
        generation,
        serde_json::json!({"late": true}),
    );
    h.run_hidden_frames(1);
    assert!(pipe_messages(&sender_inbox).is_empty());
}

/// Stint 1681: deleting a page drops its panes without `close_tile`; their
/// connections are retired the same way and an end on another page of the
/// same context is told.
#[test]
fn deleting_a_page_retires_directed_pipes_of_its_panes() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let page = push_test_page(&mut h, context_id, 1);
    let (survivor, survivor_inbox) = add_pipe_test_pane(&mut h, 0);
    let (doomed, _) = add_pipe_test_pane(&mut h, page);
    let generation =
        open_directed_test_pipe(&mut h, survivor, &survivor_inbox, doomed, "page-pipe");

    h.app.delete_window(page);

    assert_eq!(pipe_ends(&h, &(context_id, "page-pipe".to_string())), None);
    assert_eq!(
        pipe_closed_events(&survivor_inbox),
        vec![(
            "page-pipe".to_string(),
            generation,
            PipeCloseReason::PeerClosed
        )]
    );
}

/// Stint 1681: deleting a context retires the connections of its panes.
#[test]
fn deleting_a_context_retires_directed_pipes_of_its_panes() {
    let mut h = HostHarness::new();
    let context_b = h.app.windows[0].context_id + 1_000;
    let root_b = tempfile::tempdir().expect("root b");
    let win_b = push_secondary_context(&mut h, context_b, root_b.path());
    let (sender, sender_inbox) = add_pipe_test_pane(&mut h, win_b);
    let (target, _) = add_pipe_test_pane(&mut h, win_b);
    let generation = open_directed_test_pipe(&mut h, sender, &sender_inbox, target, "context-pipe");

    let router_index = h
        .app
        .router
        .position(|c| c.context_id == context_b)
        .expect("context b in router");
    h.app.delete_context(router_index);

    assert_eq!(
        pipe_ends(&h, &(context_b, "context-pipe".to_string())),
        None
    );
    assert!(h.app.directed_pipes.get(generation).is_none());
}

/// Stint 1681: dismissing an overlay retires the connections the overlay
/// opened. Its peer is told, and the view that gets the slot back (same pane
/// id, different instance) is not an end.
#[test]
fn overlay_dismissal_retires_the_overlays_directed_pipes() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let (peer, peer_inbox) = add_pipe_test_pane(&mut h, 0);
    let (slot, covered_inbox) = add_pipe_test_pane(&mut h, 0);
    let overlay_inbox = push_pipe_test_overlay(&mut h, 0, slot);
    let generation = open_directed_test_pipe(&mut h, slot, &overlay_inbox, peer, "overlay-pipe");

    assert!(h.app.restore_overlay_replacement(0, slot));

    assert!(h.app.directed_pipes.get(generation).is_none());
    assert_eq!(
        pipe_closed_events(&peer_inbox),
        vec![(
            "overlay-pipe".to_string(),
            generation,
            PipeCloseReason::PeerClosed
        )]
    );
    send_on(
        &mut h,
        peer,
        generation,
        serde_json::json!({"to": "overlay"}),
    );
    send_on(
        &mut h,
        slot,
        generation,
        serde_json::json!({"from": "restored"}),
    );
    h.run_hidden_frames(1);
    assert!(pipe_messages(&covered_inbox).is_empty());
    assert!(pipe_messages(&peer_inbox).is_empty());
}

/// Stint 1681: an end covered by an overlay is still the same instance:
/// sends reach it, not the overlay, and when the other end closes it, not
/// the overlay, is told.
#[test]
fn a_covered_pipe_end_is_reached_and_retired_as_itself() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let (opener, opener_inbox) = add_pipe_test_pane(&mut h, 0);
    let (slot, covered_inbox) = add_pipe_test_pane(&mut h, 0);
    let generation = open_directed_test_pipe(&mut h, opener, &opener_inbox, slot, "covered-pipe");
    let overlay_inbox = push_pipe_test_overlay(&mut h, 0, slot);

    send_on(&mut h, opener, generation, serde_json::json!({"n": 1}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(&covered_inbox),
        vec![(generation, serde_json::json!({"n": 1}))]
    );
    assert!(pipe_messages(&overlay_inbox).is_empty());

    h.app.close_pane_by_id(opener);
    assert_eq!(
        pipe_closed_events(&covered_inbox),
        vec![(
            "covered-pipe".to_string(),
            generation,
            PipeCloseReason::PeerClosed
        )]
    );
    assert!(pipe_closed_events(&overlay_inbox).is_empty());
}

/// Stint 1681 (review round 1 finding 4): a surviving peer's send written
/// for the old connection never reaches the view that reopens the name,
/// whichever is dispatched first: the replacement's reopen (its page drains
/// first) or the stale send (the peer's page drains first). Only a fresh
/// send on the new generation reaches the replacement.
#[test]
fn a_stale_send_never_reaches_a_reopened_connection_in_either_dispatch_order() {
    use plexi_protocol::PipeCloseReason;
    for reopen_first in [true, false] {
        let mut h = HostHarness::new();
        let context_id = h.app.windows[0].context_id;
        let page = push_test_page(&mut h, context_id, 1);
        let (slot_win, peer_win) = if reopen_first { (0, page) } else { (page, 0) };
        let (slot, replacement_inbox) = add_pipe_test_pane(&mut h, slot_win);
        let (peer, peer_inbox) = add_pipe_test_pane(&mut h, peer_win);
        let old_inbox = push_pipe_test_overlay(&mut h, slot_win, slot);
        let old = open_directed_test_pipe(&mut h, slot, &old_inbox, peer, "reopened");

        send_on(&mut h, peer, old, serde_json::json!({"stale": true}));
        assert!(h.app.restore_overlay_replacement(slot_win, slot));
        assert_eq!(
            pipe_closed_events(&peer_inbox),
            vec![("reopened".to_string(), old, PipeCloseReason::PeerClosed)]
        );
        let request = request_directed_pipe(&mut h, slot, peer, "reopened");
        h.run_hidden_frames(1);
        let new = open_answer(&replacement_inbox, &request)
            .expect("the reopen is answered")
            .expect("the reopen is accepted");
        assert_ne!(new, old, "a reopen is a new connection");
        assert!(
            pipe_messages(&replacement_inbox).is_empty(),
            "reopen_first={reopen_first}: the stale send reached the replacement"
        );
        assert!(pipe_messages(&old_inbox).is_empty());

        send_on(&mut h, peer, new, serde_json::json!({"fresh": true}));
        h.run_hidden_frames(1);
        assert_eq!(
            pipe_messages(&replacement_inbox),
            vec![(new, serde_json::json!({"fresh": true}))],
            "reopen_first={reopen_first}"
        );
    }
}

/// Stint 1681 (review round 2 case a): a peer's send already carries the
/// old generation when the peer is covered, so its queue waits. The old end
/// is replaced, the covered peer is told as itself, then revealed, and the
/// replacement reopens before the revealed peer's queue drains. The old send
/// is dropped; a fresh send on the new generation arrives.
#[test]
fn a_covered_peers_queued_send_is_dropped_after_reveal_and_reopen() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let page = push_test_page(&mut h, context_id, 1);
    let (slot, replacement_inbox) = add_pipe_test_pane(&mut h, 0);
    let (peer, peer_inbox) = add_pipe_test_pane(&mut h, page);
    let old_inbox = push_pipe_test_overlay(&mut h, 0, slot);
    let old = open_directed_test_pipe(&mut h, slot, &old_inbox, peer, "covered-peer");

    send_on(&mut h, peer, old, serde_json::json!({"stale": true}));
    let cover_inbox = push_pipe_test_overlay(&mut h, page, peer);
    h.run_hidden_frames(2);
    assert!(
        pipe_messages(&old_inbox).is_empty(),
        "fixture: a covered view's queue waits"
    );

    assert!(h.app.restore_overlay_replacement(0, slot));
    assert_eq!(
        pipe_closed_events(&peer_inbox),
        vec![("covered-peer".to_string(), old, PipeCloseReason::PeerClosed)]
    );
    assert!(pipe_closed_events(&cover_inbox).is_empty());
    assert!(h.app.restore_overlay_replacement(page, peer));
    let request = request_directed_pipe(&mut h, slot, peer, "covered-peer");
    h.run_hidden_frames(1);
    let new = open_answer(&replacement_inbox, &request)
        .expect("the reopen is answered")
        .expect("the reopen is accepted");
    assert_ne!(new, old);
    assert!(
        pipe_messages(&replacement_inbox).is_empty(),
        "the revealed peer's old send reached the replacement"
    );

    send_on(&mut h, peer, new, serde_json::json!({"fresh": true}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(&replacement_inbox),
        vec![(new, serde_json::json!({"fresh": true}))]
    );
}

/// Stint 1681: deleting a page retires the connections of every instance in
/// its slots, an overlay and the view it covers alike. Each end that lives on
/// is told once, with its generation; ends deleted together, and the
/// instances of the deleted slot, are told nothing.
#[test]
fn deleting_a_page_tells_each_surviving_end_once_and_no_deleted_end() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let page = push_test_page(&mut h, context_id, 1);
    let (q1, q1_inbox) = add_pipe_test_pane(&mut h, 0);
    let (q2, q2_inbox) = add_pipe_test_pane(&mut h, 0);
    let (slot, covered_inbox) = add_pipe_test_pane(&mut h, page);
    let (d1, d1_inbox) = add_pipe_test_pane(&mut h, page);
    let (d2, d2_inbox) = add_pipe_test_pane(&mut h, page);
    let covered = open_directed_test_pipe(&mut h, slot, &covered_inbox, q1, "covered");
    let overlay_inbox = push_pipe_test_overlay(&mut h, page, slot);
    let overlay = open_directed_test_pipe(&mut h, slot, &overlay_inbox, q2, "overlay");
    let doomed = open_directed_test_pipe(&mut h, d1, &d1_inbox, d2, "doomed");

    h.app.delete_window(page);

    for generation in [covered, overlay, doomed] {
        assert!(h.app.directed_pipes.get(generation).is_none());
    }
    assert_eq!(
        pipe_closed_events(&q1_inbox),
        vec![("covered".to_string(), covered, PipeCloseReason::PeerClosed)]
    );
    assert_eq!(
        pipe_closed_events(&q2_inbox),
        vec![("overlay".to_string(), overlay, PipeCloseReason::PeerClosed)]
    );
    for inbox in [&covered_inbox, &overlay_inbox, &d1_inbox, &d2_inbox] {
        assert!(
            pipe_closed_events(inbox).is_empty(),
            "a deleted end has no one to tell"
        );
    }
}

/// Lay out `n` pipe test views side by side as `windows[win_idx]`'s whole
/// tree, focusing the first, and return their slots and inboxes.
fn lay_out_pipe_test_views(h: &mut HostHarness, win_idx: usize, n: usize) -> Vec<(u64, PipeInbox)> {
    let mut tiles = egui_tiles::Tiles::default();
    let mut views = Vec::new();
    let mut panes = Vec::new();
    let mut tile_ids = Vec::new();
    for _ in 0..n {
        let pane_id = h.app.host.alloc_pane_id();
        let (pane, inbox) = pipe_test_view(pane_id);
        tile_ids.push(tiles.insert_pane(pane_id));
        panes.push((pane_id, pane));
        views.push((pane_id, inbox));
    }
    let root = tiles.insert_horizontal_tile(tile_ids.clone());
    let win = &mut h.app.windows[win_idx];
    win.tree = egui_tiles::Tree::new("stint1681_layout", root, tiles);
    win.panes = panes.into_iter().collect();
    win.focused_pane = Some(tile_ids[0]);
    views
}

/// Stint 1681: a connection lives in the context that admitted it. Wrapping
/// an end into a subcontext ends it and tells both ends (`moved`), as it
/// does a connection whose ends move together; a connection that stays put
/// lives on, and an open across the new boundary is out of reach. A
/// connection made inside the subcontext ends the same way when the
/// subcontext dissolves into its parent.
#[test]
fn moving_an_end_to_another_context_ends_its_connections() {
    use plexi_protocol::{PipeCloseReason, PipeOpenRefusal};
    let mut h = HostHarness::new();
    let parent = h.app.windows[0].context_id;
    let views = lay_out_pipe_test_views(&mut h, 0, 4);
    let [(a, a_inbox), (b, b_inbox), (c, c_inbox), (d, d_inbox)] = &views[..] else {
        unreachable!()
    };
    let (a, b, c, d) = (*a, *b, *c, *d);
    h.app
        .set_context_columns(parent, vec![vec![a], vec![b], vec![c], vec![d]]);
    let across = open_directed_test_pipe(&mut h, a, a_inbox, b, "across");
    let together = open_directed_test_pipe(&mut h, b, b_inbox, c, "together");
    let staying = open_directed_test_pipe(&mut h, a, a_inbox, d, "staying");

    assert!(h.app.wrap_panes_to_subcontext(&[b, c], b, None));

    let moved = |name: &str, generation| (name.to_string(), generation, PipeCloseReason::Moved);
    assert_eq!(pipe_closed_events(a_inbox), vec![moved("across", across)]);
    assert_eq!(
        pipe_closed_events(b_inbox),
        vec![moved("across", across), moved("together", together)]
    );
    assert_eq!(
        pipe_closed_events(c_inbox),
        vec![moved("together", together)]
    );
    assert!(pipe_closed_events(d_inbox).is_empty());
    assert!(h.app.directed_pipes.get(across).is_none());
    assert!(h.app.directed_pipes.get(together).is_none());
    send_on(&mut h, a, staying, serde_json::json!({"still": "open"}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(d_inbox),
        vec![(staying, serde_json::json!({"still": "open"}))]
    );
    let request = request_directed_pipe(&mut h, a, b, "across");
    h.run_hidden_frames(1);
    assert_eq!(
        open_answer(a_inbox, &request),
        Some(Err(PipeOpenRefusal::OutOfReach))
    );

    let child = h
        .app
        .router
        .iter()
        .find(|context| context.parent_id == Some(parent))
        .expect("wrap creates a child context")
        .context_id;
    let inside = open_directed_test_pipe(&mut h, b, b_inbox, c, "inside");
    assert_eq!(pipe_ends(&h, &(child, "inside".to_string())), Some((b, c)));
    h.app.dissolve_portal(child);

    assert!(h.app.directed_pipes.get(inside).is_none());
    assert_eq!(
        pipe_closed_events(b_inbox).last(),
        Some(&moved("inside", inside))
    );
    assert_eq!(
        pipe_closed_events(c_inbox).last(),
        Some(&moved("inside", inside))
    );
    assert!(
        h.app.directed_pipes.get(staying).is_some(),
        "a and d never moved"
    );
    assert!(pipe_closed_events(d_inbox).is_empty());
}

/// Stint 2131: moving an existing pane into a child context retires a
/// connection that now crosses the boundary, as a wrap does, and leaves the
/// connections that stay inside one context open.
#[test]
fn moving_a_pane_into_a_child_context_retires_the_connection_it_crossed() {
    use plexi_protocol::PipeCloseReason;
    let mut h = HostHarness::new();
    let parent = h.app.windows[0].context_id;
    let views = lay_out_pipe_test_views(&mut h, 0, 4);
    let [(a, _), (b, b_inbox), (c, c_inbox), (d, d_inbox)] = &views[..] else {
        unreachable!()
    };
    let (a, b, c, d) = (*a, *b, *c, *d);
    h.app
        .set_context_columns(parent, vec![vec![a], vec![b], vec![c], vec![d]]);
    let across = open_directed_test_pipe(&mut h, b, b_inbox, c, "across");
    let staying = open_directed_test_pipe(&mut h, c, c_inbox, d, "staying");
    assert!(h.app.wrap_panes_to_subcontext(&[a], a, None));
    let child = h
        .app
        .router
        .iter()
        .find(|context| context.parent_id == Some(parent))
        .expect("wrap creates a child context")
        .context_id;

    assert!(h.app.move_pane_into_child_context(b, child).is_ok());

    let moved = ("across".to_string(), across, PipeCloseReason::Moved);
    assert_eq!(pipe_closed_events(b_inbox), vec![moved.clone()]);
    assert_eq!(pipe_closed_events(c_inbox), vec![moved]);
    assert!(h.app.directed_pipes.get(across).is_none());
    assert!(
        h.app.directed_pipes.get(staying).is_some(),
        "c and d never changed context"
    );
    assert!(pipe_closed_events(d_inbox).is_empty());
}

/// Stint 1681: moving an end to another page of the same context keeps its
/// connections; the same instance is still the end.
#[test]
fn moving_an_end_to_another_page_of_its_context_keeps_its_connection() {
    let mut h = HostHarness::new();
    let context_id = h.app.windows[0].context_id;
    let views = lay_out_pipe_test_views(&mut h, 0, 2);
    let [(a, a_inbox), (b, b_inbox)] = &views[..] else {
        unreachable!()
    };
    let (a, b) = (*a, *b);
    let page = push_test_page(&mut h, context_id, 1);
    lay_out_pipe_test_views(&mut h, page, 1);
    h.app.active_window = 0;
    let generation = open_directed_test_pipe(&mut h, a, a_inbox, b, "page-move");

    assert!(h
        .app
        .move_focused_pane_to_adjacent_window(crate::host::keys::Direction::Right));
    let (moved_to, _) = h.app.find_pane_in_any_window(a).expect("a still exists");
    assert_ne!(moved_to, 0, "fixture: a left page 0");
    assert_eq!(h.app.windows[moved_to].context_id, context_id);

    assert!(pipe_closed_events(b_inbox).is_empty());
    send_on(&mut h, b, generation, serde_json::json!({"to": "a"}));
    h.run_hidden_frames(1);
    assert_eq!(
        pipe_messages(a_inbox),
        vec![(generation, serde_json::json!({"to": "a"}))]
    );
}
