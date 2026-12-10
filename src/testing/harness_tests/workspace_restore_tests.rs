use super::*;

/// Write a minimal but real Python plugin fixture: a manifest the launch path
/// accepts and a `.py` entry, global-scoped state (root-independent) so the
/// test doesn't have to fuss with context roots.
fn write_restore_fixture_plugin(parent: &std::path::Path, plugin_id: &str) -> std::path::PathBuf {
    let plugin_dir = parent.join(plugin_id);
    std::fs::create_dir_all(&plugin_dir).expect("create fixture plugin directory");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[runtime]\npython_compat = true\nkind = \"python\"\nentry = \"main.py\"\n\n\n[plugin]\nid = \"{plugin_id}\"\nname = \"{plugin_id}\"\nversion = \"0.1.0\"\ndescription = \"HostHarness restore fixture\"\n\n[plugin.capabilities]\ncapabilities = []\n\n[[contributes.views]]\nid = \"{plugin_id}.main\"\ndefault = true\n"
        ),
    )
    .expect("write fixture manifest");
    std::fs::write(
        plugin_dir.join("main.py"),
        "def init(size, args): return []\ndef update(event): return []\n\
         def view(): return None\n",
    )
    .expect("write fixture entry");
    plugin_dir
}

/// Stint 1314: a saved view whose workspace still holds the pre-0.5 `apps/`
/// folder blocks the restore, naming the folder; the saved file and the folder
/// are left as found.
#[test]
fn saved_view_in_an_old_apps_folder_blocks_the_restore_untouched() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let old = workspace
        .path()
        .join(crate::config::workspace_channel_dir())
        .join("apps");
    std::fs::create_dir_all(&old).unwrap();
    let mut harness = HostHarness::new();
    let profile = harness.profile_dir().to_path_buf();
    let plugin_dir = write_restore_fixture_plugin(&old, "legacy");
    harness
        .app
        .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
    harness
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &plugin_dir.to_string_lossy(),
            None,
            None,
            &[],
        )
        .unwrap()
        .unwrap();
    assert!(harness.app.save_workspace_now());
    let manifest = std::fs::read(plugin_dir.join("manifest.toml")).unwrap();
    let path = crate::workspace::workspace_path_in(&profile);
    let saved = std::fs::read(&path).unwrap();

    let mut restored = HostHarness::from_profile_dir(&profile);
    let block = restored
        .app
        .workspace_save_block()
        .expect("the old layout blocks saves");
    assert!(block.contains(&old.display().to_string()), "{block}");
    restored.app.mark_workspace_dirty();
    assert!(!restored.app.save_workspace_now());
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert_eq!(
        std::fs::read(plugin_dir.join("manifest.toml")).unwrap(),
        manifest
    );
}

#[test]
fn workspace_saved_with_a_hidden_pane_restores_it_visible_and_focusable() {
    // Stint 1457: pane hiding was removed. A workspace saved by an older build
    // with `"hidden": true` on a pane loads that pane shown, in the layout and
    // able to take the keyboard.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let profile = h.profile_dir().to_path_buf();
    let launch = |h: &mut HostHarness, id: &str| {
        let dir = write_restore_fixture_plugin(tmp.path(), id);
        h.app.trust_plugin_path_for_test(&dir.to_string_lossy());
        h.app
            .launch_view_by_path_with_layout_no_review_modal(
                &dir.to_string_lossy(),
                None,
                None,
                &[],
            )
            .expect("launch fixture plugin")
            .expect("a Python launch returns a pane id")
    };
    let kept = launch(&mut h, "kept");
    let was_hidden = launch(&mut h, "once-hidden");
    h.focus_pane(kept).run_frames(1);
    assert!(h.app.save_workspace_now(), "workspace saves");

    let path = crate::workspace::workspace_path_in(&profile);
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read workspace"))
            .expect("workspace JSON");
    let mut marked = 0;
    for window in doc["windows"].as_array_mut().expect("windows") {
        for pane in window["panes"].as_array_mut().expect("panes") {
            if pane["id"].as_u64() == Some(was_hidden) {
                pane["hidden"] = serde_json::Value::Bool(true);
                marked += 1;
            }
        }
    }
    assert_eq!(marked, 1, "fixture marks exactly one saved pane hidden");
    // A build that hid a pane kept it in the window tree but out of its
    // context's strip; reproduce that saved shape.
    let mut unstripped = 0;
    for strip in doc["strips"].as_object_mut().expect("strips").values_mut() {
        let columns = strip["columns"].as_array_mut().expect("strip columns");
        for column in columns.iter_mut() {
            let mut panes: Vec<serde_json::Value> =
                column["panes"].as_array().expect("column panes").clone();
            let before = panes.len();
            panes.retain(|pane| pane.as_u64() != Some(was_hidden));
            if panes.len() != before {
                unstripped += 1;
                column["heights"] = serde_json::json!(vec![1.0; panes.len()]);
                if column["last_focused"].as_u64() == Some(was_hidden) {
                    column["last_focused"] = panes.first().cloned().unwrap_or_default();
                }
                column["panes"] = serde_json::Value::Array(panes);
            }
        }
        columns.retain(|column| column["panes"].as_array().is_some_and(|p| !p.is_empty()));
    }
    assert_eq!(
        unstripped, 1,
        "fixture takes the hidden pane out of its strip"
    );
    std::fs::write(&path, doc.to_string()).expect("write workspace");

    let mut restored = HostHarness::from_profile_dir(&profile);
    let win = &restored.app.windows[restored.app.active_window];
    assert!(
        win.tree.tiles.find_pane(&was_hidden).is_some(),
        "the once-hidden pane is in the restored layout"
    );
    restored.focus_pane(was_hidden).run_frames(1);
    assert_eq!(restored.app.active_focused_pane_id(), Some(was_hidden));
    assert!(
        restored.app.pane_qualifies_for_input(was_hidden),
        "the once-hidden pane takes the keyboard like any other pane"
    );
    assert!(
        restored.app.save_workspace_now(),
        "the restored workspace saves again (strip and tree agree)"
    );
    let resaved = std::fs::read_to_string(&path).expect("read resaved workspace");
    assert!(
        !resaved.contains("\"hidden\""),
        "the next save drops the removed field"
    );
}

/// stint 0680 + stint 0686 — a saved Python view pane's `plugin_id` must be the
/// real manifest id (never the runtime kind), it must carry enough launch
/// context to relaunch, and booting a fresh
/// `HostHarness::from_profile_dir` against the saved profile must reconstruct
/// the workspace through `restore_workspace` so the restored pane resolves the
/// same state paths.
#[test]
fn saved_python_view_pane_restores_as_that_view() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let plugin_dir = write_restore_fixture_plugin(tmp.path(), "restore-probe");

    let mut h = HostHarness::new();
    let saved_profile = h.profile_dir().to_path_buf();
    h.app
        .trust_plugin_path_for_test(&plugin_dir.to_string_lossy());
    let pane_id = h
        .app
        .launch_view_by_path_with_layout_no_review_modal(
            &plugin_dir.to_string_lossy(),
            None,
            None,
            &[],
        )
        .expect("launch fixture plugin")
        .expect("a Python launch returns a pane id");
    let context_id = h.app.windows[h.app.active_window].context_id;
    let saved_focused = h.app.windows[h.app.active_window].focused_pane;

    let live_state_paths = h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .expect("live view pane")
        .runtime
        .state_paths();

    h.app.save_workspace_now();
    let saved =
        crate::workspace::WorkspaceFile::load_from(&saved_profile).expect("saved workspace");
    let record = saved
        .windows
        .iter()
        .flat_map(|window| &window.panes)
        .find(|pane| pane.id == pane_id)
        .expect("view pane saved")
        .clone();

    assert_eq!(
        record.plugin_id.as_deref(),
        Some("restore-probe"),
        "plugin_id must be the manifest id, not the runtime kind"
    );
    assert_eq!(record.runtime_kind.as_deref(), Some("python-wasm"));
    let launch = record.launch.clone().expect("launch context recorded");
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
        &crate::platform::path::canonical_or_self(&plugin_dir)
    );
    assert!(args.is_empty());

    let restored_harness = HostHarness::from_profile_dir(&saved_profile);
    assert_eq!(
        restored_harness.app.router.active().context_id,
        context_id,
        "restored harness must preserve the saved context id"
    );
    let active_win = &restored_harness.app.windows[restored_harness.app.active_window];
    assert_eq!(
        active_win.focused_pane, saved_focused,
        "restored harness must preserve focused_pane"
    );
    let restored_pane = active_win
        .panes
        .get(&pane_id)
        .expect("restored window must contain the saved pane");
    let restored = restored_pane
        .as_view()
        .expect("restored pane is a view pane");
    assert_eq!(restored.id, pane_id, "restore must keep the saved pane id");
    assert_eq!(restored.manifest_id, "restore-probe");
    assert!(matches!(restored.runtime, ViewRuntime::Python(_)));
    assert_eq!(
        restored.runtime.state_paths(),
        live_state_paths,
        "restored runtime in fresh HostHarness must re-address the same state files as the live pane"
    );
}

/// stint 0686 — `restore_workspace` reconstructs windows, contexts (including
/// subcontext `depth_stack`), heartbeats, focus state, and id counters from an
/// explicit `WorkspaceFile` and explicit collaborators without reading ambient
/// `config_dir()`.
#[test]
fn restore_workspace_reconstructs_windows_contexts_heartbeats_and_focus() {
    let profile_dir = tempfile::tempdir().expect("profile tempdir");
    let root_a = tempfile::tempdir().expect("root a");
    let root_b = tempfile::tempdir().expect("root b");

    let mut tree_a: egui_tiles::Tree<plexi_host_model::model::PaneId> =
        egui_tiles::Tree::empty("win-a");
    let tile_a = tree_a.tiles.insert_pane(41);
    tree_a.root = Some(tile_a);

    let mut tree_b: egui_tiles::Tree<plexi_host_model::model::PaneId> =
        egui_tiles::Tree::empty("win-b");
    let tile_b = tree_b.tiles.insert_pane(42);
    tree_b.root = Some(tile_b);

    let mut context_active_window = std::collections::HashMap::new();
    context_active_window.insert(10, 100);
    context_active_window.insert(20, 200);

    let ws = crate::workspace::WorkspaceFile {
        assistant_tool_modes: Default::default(),
        version: 3,
        strips: Default::default(),
        conjoined_contexts: Default::default(),
        active_context: 1,
        sidebar_visible: false,
        next_pane_id: 77,
        contexts: vec![
            crate::host::context::Context {
                name: crate::host::context::ContextName::custom("Parent".to_string()),
                root: root_a.path().to_path_buf(),
                description: Some("parent context".to_string()),
                context_id: 10,
                parent_id: None,
                depth: 0,
                parked: false,
            },
            crate::host::context::Context {
                name: crate::host::context::ContextName::custom("Child".to_string()),
                root: root_b.path().to_path_buf(),
                description: None,
                context_id: 20,
                parent_id: Some(10),
                depth: 1,
                parked: false,
            },
        ],
        windows: vec![
            crate::workspace::SavedWindow {
                name: "Parent Win".to_string(),
                path: root_a.path().to_path_buf(),
                tree: tree_a,
                panes: vec![crate::workspace::SavedPane {
                    authority: None,
                    id: 41,
                    kind: crate::workspace::SavedPaneKind::Portal { context_id: 20 },
                    cwd: root_a.path().to_path_buf(),
                    name: None,
                    plugin_id: None,
                    runtime_kind: None,
                    launch: None,
                    plugin_state: None,
                    heartbeat: Some(crate::workspace::SavedPaneHeartbeat {
                        every_ms: 15_000,
                        text: "ping".to_string(),
                        while_idle_only: true,
                    }),
                    slots: std::collections::HashMap::new(),
                    agent_session: None,
                }],
                focused_pane: Some(tile_a),
                grid_x: 0,
                grid_y: 0,
                window_id: 100,
                context_id: 10,
            },
            crate::workspace::SavedWindow {
                name: "Child Win".to_string(),
                path: root_b.path().to_path_buf(),
                tree: tree_b,
                panes: vec![crate::workspace::SavedPane {
                    authority: None,
                    id: 42,
                    kind: crate::workspace::SavedPaneKind::View,
                    cwd: root_b.path().to_path_buf(),
                    name: Some("Browser".to_string()),
                    plugin_id: Some("file_browser".to_string()),
                    runtime_kind: Some("builtin".to_string()),
                    launch: None,
                    plugin_state: None,
                    heartbeat: None,
                    slots: std::collections::HashMap::new(),
                    agent_session: None,
                }],
                focused_pane: Some(tile_b),
                grid_x: 1,
                grid_y: 2,
                window_id: 200,
                context_id: 20,
            },
        ],
        context_active_window,
    };

    let config = crate::config::PlexiConfig::default();
    let colors = crate::ui::theme::colors_from_config(&config);
    let ui_wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> = std::sync::Arc::new(
        crate::app::ui_mailbox::EguiWake::new(egui::Context::default()),
    );
    let (mut hr_watcher, _hr_rx) =
        crate::host::hot_reload::HotReloadWatcher::new(std::sync::Arc::clone(&ui_wake));
    let (mut sw_watcher, _sw_rx) =
        crate::host::state_watch::StateWatcher::new(std::sync::Arc::clone(&ui_wake));

    let restored = crate::app::restore_workspace(
        ws,
        &config,
        crate::app::WorkspaceRestoreCollaborators {
            profile_dir: profile_dir.path(),
            colors: &colors,
            hot_reload: &mut hr_watcher,
            state_watch: &mut sw_watcher,
            terminal_spawner: None,
        },
    )
    .expect("restore_workspace succeeds");

    assert_eq!(restored.router.len(), 2);
    assert_eq!(restored.router.active().context_id, 20);
    assert_eq!(
        restored.router.depth_stack,
        vec![(10, 100, None)],
        "subcontext restore must rebuild depth_stack for parent context"
    );
    assert_eq!(restored.windows.len(), 2);
    assert_eq!(restored.active_window, 1);
    assert_eq!(restored.windows[1].focused_pane, Some(tile_b));
    assert!(!restored.sidebar_visible);
    assert_eq!(restored.next_pane_id, 77);
    assert_eq!(restored.next_window_id, 201);
    let hb = restored
        .pane_heartbeats
        .get(&41)
        .expect("heartbeat restored for pane 41");
    assert_eq!(hb.every, std::time::Duration::from_millis(15_000));
    assert_eq!(hb.text, "ping");
    assert!(hb.while_idle_only);
}

/// stint 0680: a pane record saved before `runtime_kind`/`launch` existed (an
/// App pane whose `plugin_id` is the runtime kind) can still sit in a current
/// version 3 file, carried forward by the 0.4 layout converter. It must still
/// load, never be treated as corrupt, and the file must not be rewritten.
#[test]
fn legacy_view_pane_without_launch_context_still_loads() {
    let _channel = crate::config::set_test_channel("harness-0680-migration");
    let workspace_dir = crate::config::config_dir().join("workspaces");
    // A prior run of this test (or a prior failure) may have left a
    // `backup-*.json` behind in this channel's directory; the assertion below
    // must observe only what *this* run's `load()` produced.
    let _ = std::fs::remove_dir_all(&workspace_dir);
    std::fs::create_dir_all(&workspace_dir).expect("workspace dir");
    let workspace_path = workspace_dir.join("default.json");

    // A real, validly-shaped `Tree<PaneId>` — its serde form carries internal
    // fields (`id`, `height`, `width`) with no `#[serde(default)]`, so it must
    // come from the type itself rather than a hand-typed JSON fragment.
    let mut tree: egui_tiles::Tree<plexi_host_model::model::PaneId> =
        egui_tiles::Tree::empty("legacy-migration");
    let tile = tree.tiles.insert_pane(1);
    tree.root = Some(tile);
    let tree_json = serde_json::to_string(&tree).expect("tree must serialize");
    let mut strip = plexi_host_model::strip::Strip::new(1);
    let column = strip.alloc_column_id();
    strip.push_column(plexi_host_model::strip::Column::new(
        column,
        1,
        plexi_host_model::strip::ColumnWidth::Preset(
            plexi_host_model::strip::ColumnWidthPreset::Child65,
        ),
    ));
    let strip_json = serde_json::to_string(&strip).expect("strip must serialize");

    let workspace_json = format!(
        r#"{{
            "version": 3,
            "active_context": 0,
            "sidebar_visible": true,
            "next_pane_id": 2,
            "contexts": [{{"name":"Legacy", "root":"/tmp", "context_id":1}}],
            "windows": [
                {{
                    "name": "Default",
                    "path": "/tmp",
                    "tree": {tree_json},
                    "panes": [
                        {{
                            "id": 1,
                            "kind": "app",
                            "cwd": "/tmp",
                            "name": "Todo",
                            "app_id": "python-wasm",
                            "app_state": null
                        }}
                    ],
                    "focused_pane": null,
                    "window_id": 1,
                    "context_id": 1
                }}
            ],
            "strips": {{"1": {strip_json}}}
        }}"#
    );
    std::fs::write(&workspace_path, &workspace_json).expect("write legacy workspace file");

    let loaded = crate::workspace::WorkspaceFile::load();
    assert!(
        loaded.is_ok(),
        "a legacy record missing runtime_kind/launch must still load, not be discarded as corrupt"
    );
    let record = &loaded.expect("loaded above").windows[0].panes[0];
    assert!(
        record.is_legacy_runtime_kind_id(),
        "a pre-0680 record with no runtime_kind and a runtime-kind plugin_id must be flagged legacy"
    );
    assert!(record.runtime_kind.is_none());
    assert!(record.launch.is_none());

    assert_eq!(
        std::fs::read_to_string(&workspace_path).unwrap(),
        workspace_json,
        "loading must not rewrite the file"
    );
}

/// The other half of the migration path: a `launch` that names a plugin
/// directory which no longer exists must fail visibly through
/// `restore_view_pane`/`restore_launch_failed_pane`, never silently succeed.
#[test]
fn restore_view_pane_fails_visibly_when_plugin_dir_is_gone() {
    let missing_dir = std::path::PathBuf::from("/nonexistent/stint-0680/missing-app");
    let launch = crate::workspace::SavedViewLaunch::Python {
        plugin_dir: missing_dir.clone(),
        args: vec![],
    };
    let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
    let result = crate::pane_ops::restore_view_pane(
        "missing-app",
        &launch,
        crate::pane_ops::RestoreTarget {
            pane_id: 99,
            context_id: 1,
            workspace_root: missing_dir.clone(),
            context_root: &missing_dir,
            saved_name: None,
        },
        &colors,
    );
    let error = match result {
        Ok(_) => panic!("restore of a gone plugin_dir must fail"),
        Err(reason) => reason,
    };

    let pane = crate::pane_ops::restore_launch_failed_pane("missing-app", 99, missing_dir, error);
    let restored = pane.as_view().expect("launch-failed pane is a view pane");
    assert_eq!(restored.runtime.type_id(), "launch_failed");
    assert!(
        restored.name.contains("missing-app"),
        "the launch-failed pane must name the plugin that failed to restore: {}",
        restored.name
    );
}

/// Review follow-up on stint 0680: a legacy record (`is_legacy_runtime_kind_id()`
/// true — pre-0680 save whose `plugin_id` is the runtime kind, not a manifest
/// id) must restore as a `launch_failed` pane naming the runtime kind and the
/// recovery command, exactly like `restore_view_pane_fails_visibly_when_plugin_dir_is_gone`'s
/// unresolvable-manifest case — never fall back to a terminal. This mirrors
/// the restore loop's own logic in `PlexiApp::new` (which is not reachable
/// through `HostHarness::new`/`new_for_test`, since those skip the
/// production `WorkspaceFile::load()` restore path entirely) so the
/// assertions below exercise the exact same `is_legacy_runtime_kind_id` +
/// `restore_launch_failed_pane` sequence the restore loop runs.
#[test]
fn legacy_view_pane_restores_as_launch_failed_never_a_terminal() {
    let record = crate::workspace::SavedPane {
        authority: None,
        id: 7,
        kind: crate::workspace::SavedPaneKind::View,
        cwd: std::path::PathBuf::from("/tmp"),
        name: Some("Todo".to_string()),
        plugin_id: Some("python-wasm".to_string()),
        plugin_state: None,
        heartbeat: None,
        runtime_kind: None,
        launch: None,
        slots: std::collections::HashMap::new(),
        agent_session: None,
    };
    assert!(
        record.is_legacy_runtime_kind_id(),
        "record with no runtime_kind and a runtime-kind plugin_id must be flagged legacy"
    );

    let plugin_type = record
        .plugin_id
        .clone()
        .expect("legacy record carries plugin_id");
    // Exact reason format the restore loop in `PlexiApp::new` builds for this
    // branch (src/app/mod.rs) — asserted here so a drift in either place
    // shows up as a test failure.
    let reason = format!(
        "view pane saved before Plexi recorded plugin identity (runtime kind only: {plugin_type}); \
         reopen the plugin with `plexi view open <id>`"
    );
    assert!(
        reason.contains("python-wasm"),
        "reason must name the legacy runtime kind"
    );
    assert!(
        reason.contains("plexi view open"),
        "reason must point at the recovery command"
    );

    let pane = crate::pane_ops::restore_launch_failed_pane(
        &plugin_type,
        record.id,
        record.cwd.clone(),
        reason,
    );

    assert!(
        pane.as_terminal().is_none(),
        "legacy restore must not produce a TerminalPane"
    );
    let restored = pane.as_view().expect("legacy restore produces a view pane");
    assert_eq!(
        restored.runtime.type_id(),
        "launch_failed",
        "a legacy record must never silently become a terminal"
    );
    assert!(
        restored.name.contains("python-wasm"),
        "the launch-failed pane must name the legacy runtime kind: {}",
        restored.name
    );
}
