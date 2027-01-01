use super::super::*;
use crate::host::context::Window;

/// Stint 1224: a window resize dirties the workspace every frame; the save
/// waits for the gesture to settle, then lands on a logic-only pass that the
/// gesture itself scheduled, with no other input.
#[test]
fn live_resize_defers_workspace_flush_until_settled() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    let context = h.app.router.active().context_id;
    h.app.set_context_columns(context, vec![vec![pane]]);
    h.hidden_frame();
    let old_save = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.app.last_workspace_save = old_save;
    h.app.workspace_dirty = true;
    for frame in 0..60 {
        h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1276.0 - frame as f32 * 4.0, 800.0),
            )),
            ..Default::default()
        });
        assert_eq!(
            h.app.last_workspace_save, old_save,
            "workspace flush during live resize frame {frame}"
        );
        assert!(h.app.workspace_dirty);
    }
    // The occluded pass at a new size is the gesture's last resize frame.
    h.hidden_frame();
    assert_eq!(h.app.last_workspace_save, old_save);
    // A same-size pass inside the hold, as a deferring terminal's settle
    // repaint produces: it supersedes the resize frame's post-hold wake.
    h.hidden_frame();
    assert_eq!(h.app.last_workspace_save, old_save);
    // From here the host is idle: a pass runs only when one was scheduled.
    // The hold must still end and the deferred save land (Codex round 1).
    h.run_scheduled_hidden_frames(10);
    assert!(
        !h.app.workspace_dirty,
        "workspace still dirty after the host went idle"
    );
    assert!(h.app.last_workspace_save > old_save);
}

#[test]
fn failed_workspace_save_remains_dirty_for_retry() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    let context = h.app.router.active().context_id;
    h.app.set_context_columns(context, vec![vec![pane]]);
    let path = crate::workspace::workspace_path_in(h.profile_dir());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"invalid workspace").unwrap();
    h.app.workspace_dirty = true;
    h.app.last_workspace_save = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.hidden_frame();
    assert!(h.app.workspace_dirty, "a failed save must remain pending");
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid workspace");
    assert!(h.app.workspace_save_retry_at.is_some());

    std::fs::remove_file(&path).unwrap();
    h.app.last_workspace_save = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.app.workspace_save_retry_at =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
    h.hidden_frame();
    assert!(
        !h.app.workspace_dirty,
        "a successful retry clears the dirty flag"
    );
    assert!(h.app.workspace_save_retry_at.is_none());
    assert!(crate::workspace::WorkspaceFile::load_from(h.profile_dir()).is_ok());
}


/// Stint 1517: marking the workspace dirty with nothing changed does not
/// rewrite the file (every write replaces it by rename, so its inode would
/// change); a real change still writes.
#[cfg(unix)]
#[test]
fn unchanged_workspace_is_not_rewritten() {
    use std::os::unix::fs::MetadataExt;
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    let context = h.app.router.active().context_id;
    h.app.set_context_columns(context, vec![vec![pane]]);
    assert!(h.app.save_workspace_now());
    let path = crate::workspace::workspace_path_in(h.profile_dir());
    let inode = |path: &std::path::Path| std::fs::metadata(path).unwrap().ino();
    let written = inode(&path);
    let flush = |h: &mut crate::testing::HostHarness| {
        h.app.mark_workspace_dirty();
        h.app.last_workspace_save = std::time::Instant::now() - std::time::Duration::from_secs(2);
        h.hidden_frame();
        assert!(!h.app.workspace_dirty, "the flush completed");
    };

    flush(&mut h);
    assert_eq!(
        inode(&path),
        written,
        "an unchanged workspace was rewritten"
    );

    let second = h.add_test_pane();
    h.app
        .set_context_columns(context, vec![vec![pane], vec![second]]);
    flush(&mut h);
    assert_ne!(
        inode(&path),
        written,
        "a changed workspace must still be written"
    );
}

#[test]
fn deleting_context_preserves_workspace_save_and_restore() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    let root = h.app.router.active().context_id;
    h.app.set_context_columns(root, vec![vec![pane]]);
    let child = h.app.next_window_id;
    h.app.next_window_id += 1;
    let window = h.app.next_window_id;
    h.app.next_window_id += 1;
    let root_path = h.app.router.active().root.clone();
    h.app.router.push(crate::host::context::Context {
        name: "Disposable".to_string().into(),
        root: root_path.clone(),
        description: None,
        context_id: child,
        parked: false,
    });
    h.app.windows.push(Window {
        name: String::new(),
        path: root_path,
        tree: egui_tiles::Tree::empty("disposable"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 0,
        grid_y: 0,
        window_id: window,
        context_id: child,
    });
    h.app.context_active_window.insert(child, window);
    let index = h
        .app
        .router
        .position(|context| context.context_id == child)
        .unwrap();
    h.app.delete_context(index);
    h.app.save_workspace_now();
    let saved = crate::workspace::WorkspaceFile::load_from(h.profile_dir())
        .expect("workspace must remain saveable after deleting a context");
    assert!(!saved.context_active_window.contains_key(&child));
    assert!(saved.windows.iter().any(|window| {
        window.context_id == root && window.panes.iter().any(|saved_pane| saved_pane.id == pane)
    }));
}



















#[test]
fn context_rename_switches_between_custom_and_auto_name() {
    let ctx = egui::Context::default();
    let frame_tick = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

    app.rename_context(0, "Manual workspace");
    assert!(matches!(
        app.router.active().name,
        crate::host::context::ContextName::Custom(ref name) if name == "Manual workspace"
    ));

    app.rename_context(0, "  ");
    assert!(matches!(
        app.router.active().name,
        crate::host::context::ContextName::Auto(ref name) if !name.is_empty()
    ));
}









fn test_context(id: u64, _parent_id: u64, name: &str) -> crate::host::context::Context {
    crate::host::context::Context {
        name: name.to_string().into(),
        root: std::path::PathBuf::from(format!("/tmp/{name}")),
        description: None,
        context_id: id,
        parked: false,
    }
}





/// Cmd+R on a non-portal pane still opens the pane rename modal.
#[test]
fn rename_on_focused_pane_opens_pane_rename() {
    let ctx = egui::Context::default();
    let frame_tick = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

    let (pane_tile, pane_id) = app.add_test_pane();
    app.windows[0].focused_pane = Some(pane_tile);

    app.open_rename_for_focused();

    assert_eq!(app.renaming_pane, Some(pane_id));
    assert_eq!(app.context_rename, None);
}


/// Closing the last pane in a ROOT context must NOT delete the context —
/// the sole window stays alive so the welcome screen renders.
#[test]
fn closing_last_pane_in_root_context_keeps_context() {
    let ctx = egui::Context::default();
    let frame_tick = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mut app, _tx) = PlexiApp::new_for_test(ctx, frame_tick);

    let root_id = app.router.active().context_id;
    let (root_tile, _pane) = app.add_test_pane();
    app.windows[0].focused_pane = Some(root_tile);

    app.execute_close_pane();

    assert_eq!(
        app.router.active().context_id,
        root_id,
        "root context must survive closing its last pane"
    );
    assert!(
        app.windows.iter().any(|w| w.context_id == root_id),
        "root context must keep its welcome-screen window"
    );
}



/// `plexi context describe` sends the caller's PLEXI_CONTEXT_ID — the host
/// must set the description on THAT context, not the active one.
#[test]
fn set_context_description_ipc_targets_caller_context() {
    let mut h = crate::testing::HostHarness::new();
    let active_id = h.app.router.active().context_id;
    let other_id = active_id + 100;
    h.app
        .router
        .push(test_context(other_id, active_id, "background"));

    let payload = serde_json::json!({
        "type": "set_context_description",
        "description": "set from a background pane",
        "context_id": other_id,
    });
    let req: plexi_protocol::HostRequest =
        serde_json::from_value(payload).expect("CLI payload must deserialize");
    h.inject_ipc(req);
    h.app.drain_requests();

    let other_idx = h.app.router.position(|c| c.context_id == other_id).unwrap();
    assert_eq!(
        h.app.router.get(other_idx).description.as_deref(),
        Some("set from a background pane"),
        "description must land on the caller's context"
    );
    let active_idx = h
        .app
        .router
        .position(|c| c.context_id == active_id)
        .unwrap();
    assert_eq!(
        h.app.router.get(active_idx).description,
        None,
        "active context must be untouched"
    );
}








// ---------------------------------------------------------------------------
// stint 0568 — `plexi context sub`: one command, N agent panes, one subcontext.
//
// The four defects this route fixes, each with a guard below:
//   1. N commands produced N+1 panes (a spare seeded terminal).
//   2. Panes landed as sibling *pages*, not tiles in one window.
//   3. The root defaulted to the parent context's path, not the caller's cwd.
//   4. The parent was resolved by name, so duplicate names nested wrongly.
// ---------------------------------------------------------------------------








// ── Stint 0678 audit evidence ────────────────────────────────────────────────
// Part of the reproduction half of the context-scoped state persistence audit.
// The rest of the audit's evidence
// lives in `host::wasm_python::tests::audit_0678`, next to the function that
// computes a state address; that module's doc comment carries the assertion
// discipline every audit test follows.


// Q1's second half — a sub-context created from the keyboard inheriting the
// parent's stale `path` instead of its live `root` — documented a divergence
// between two separate fields on `Context`. Stints 0651/0652 collapsed
// `Context.path` into the single non-optional `root`, so the two fields this
// test existed to catch drifting apart can no longer diverge: there is only
// one field. The test was deleted rather than adapted; nothing here survives
// the fix to assert.

// ── Perf gate: long host operations off the UI thread (stint 0548) ────────
//
// `delete_context`/`delete_window` used to drop removed `Window`s (and their
// `WasmPythonRuntime` panes) synchronously on the UI thread, which blocks on
// `WasmPythonRuntime::drop`'s `thread.join()` shutdown handshake. The fix
// hands the doomed windows to a background thread and returns immediately.
// These gates lock that: the synchronous portion of each call must return in
// single-digit milliseconds regardless of how many windows/panes are queued
// for disposal. Timing assertions are inherently machine-dependent, so both
// are `#[ignore]`d — run explicitly on a quiet machine, not in CI.


// `perf_gate_context_transition_does_not_block_ui_thread` (the background-
// thread registry rescan gate from stint 0548) was removed in stint 0724
// Phase B: `RegistryViews` resolves per-root synchronously by design — a
// never-before-seen root must resolve correctly at the point of use (e.g.
// launching into a context nobody has visited yet), which a background
// load racing the caller cannot guarantee. The perf property this gate
// checked (context transitions don't stall the UI thread on a large
// registry scan) no longer holds as an architectural claim; the tradeoff is
// deliberate — see `crate::app::registry_views` module docs.

// ── Stint 0724 Phase B: per-context registry resolution ─────────────────────


















// Explicit CLI operations must acknowledge the context they actually targeted.
fn context_target_request(
    h: &mut crate::testing::HostHarness,
    mut payload: serde_json::Value,
) -> Option<serde_json::Value> {
    let file = crate::testing::reply::expect("context-target-reply");
    payload["response_file"] = serde_json::json!(file);
    let request = serde_json::from_value(payload.clone()).unwrap_or_else(|_| {
        payload.as_object_mut().unwrap().remove("response_file");
        serde_json::from_value(payload).unwrap()
    });
    h.app.handle_request(request);
    crate::testing::reply::read_to_string(&file)
        .ok()
        .map(|s| serde_json::from_str(&s).unwrap())
}

#[test]
fn context_targets_open_existing_acknowledges_and_selects_requested_root() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let a = h.app.router.active().root.clone();
    let a_id = h.app.router.active().context_id;
    let b = tempfile::tempdir().unwrap();
    let b_id = a_id + 100;
    let mut other = test_context(b_id, a_id, "B");
    other.root = b.path().to_path_buf();
    h.app.router.push(other);
    for (root, id) in [(b.path(), b_id), (a.as_path(), a_id)] {
        let reply = context_target_request(
            &mut h,
            serde_json::json!({"type":"focus_context", "root":root}),
        );
        assert_eq!(h.app.router.active().context_id, id);
        assert_eq!(reply.unwrap()["context_id"], id);
        assert_eq!(h.app.router.len(), 2);
    }
}

#[test]
#[ignore = "requires-pty: context open seeds a terminal"]
fn context_targets_open_new_acknowledges_created_root() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let root = tempfile::tempdir().unwrap();
    let reply = context_target_request(
        &mut h,
        serde_json::json!({"type":"focus_context", "root":root.path()}),
    );
    assert_eq!(
        h.app.router.active().root,
        root.path().canonicalize().unwrap()
    );
    assert_eq!(
        reply.unwrap()["context_id"],
        h.app.router.active().context_id
    );
    assert_eq!(h.app.router.len(), 2);
}

#[test]
fn context_targets_invalid_id_never_changes_active_context() {
    let mut h = crate::testing::HostHarness::new();
    let before = h.app.router.active().root.clone();
    let root = tempfile::tempdir().unwrap();
    let reply = context_target_request(
        &mut h,
        serde_json::json!({"type":"set_context_root", "root":root.path(), "context_id":u64::MAX}),
    );
    assert_eq!(h.app.router.active().root, before);
    assert!(reply.unwrap()["error"]
        .as_str()
        .unwrap()
        .contains("not found"));
    assert!(!root.path().join(".plexi").exists());
}


#[test]
fn context_targets_invalid_description_id_is_acknowledged_without_fallback() {
    let mut h = crate::testing::HostHarness::new();
    let before = h.app.router.active().description.clone();
    let reply = context_target_request(
        &mut h,
        serde_json::json!({"type":"set_context_description", "description":"wrong target", "context_id":u64::MAX}),
    );
    assert_eq!(h.app.router.active().description, before);
    assert!(reply.unwrap()["error"]
        .as_str()
        .unwrap()
        .contains("not found"));
}

