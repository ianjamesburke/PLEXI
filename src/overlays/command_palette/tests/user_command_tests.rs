use super::*;

#[test]
fn saved_palette_row_uses_the_resolved_keyboard_binding() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let path = h.profile_dir().join("commands.toml");
    std::fs::write(&path, "[commands]\nbuild = 'echo build'\n").unwrap();
    let config = h.profile_dir().join("config.toml");
    std::fs::write(
        &config,
        "config_version = 1\n[keys]\n'cmd+shift+y' = 'run:build'\n",
    )
    .unwrap();
    h.app.reload_config();
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);

    let key = RowKey::new(COMMANDS_SOURCE, "run/global/build");
    let (rows, _, targets) = h.app.palette_command_rows("build");
    let row = rows
        .iter()
        .find(|row| row.key == key)
        .expect("saved command row");
    let chord = crate::host::keys::parse_chord("cmd+shift+y").unwrap();
    assert!(
        row.secondary.contains(&shortcut_label(chord)),
        "{:?}",
        row.secondary
    );
    let action = targets[&key].registered_command().unwrap();
    assert_eq!(h.app.key_bindings.chord_for_action(action), Some(chord));
    assert!(h.app.binding_table.iter().any(|binding| {
        (binding.modifiers, binding.key) == chord
            && binding.action == PaletteCommand::RunUserCommand("build".into(), None)
    }));
}

#[test]
fn saved_palette_row_refuses_a_definition_replaced_by_a_global_one() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.app.notifications_enabled = true;
    let name = "scope-check";
    h.write_saved_command_fixture(
        name,
        toml::Table::from_iter([("run".into(), "pane name Workspace".into())]),
    );
    std::fs::write(
        h.profile_dir().join("commands.toml"),
        "[commands]\nscope-check = 'pane name Global'\n",
    )
    .unwrap();
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.app
        .apply_palette_command(PickerCommand::QueryEdited(name.into()));
    h.app.refresh_command_palette();
    assert_eq!(
        h.app.host.picker(PickerId::Palette).unwrap().selected(),
        Some(&RowKey::new(COMMANDS_SOURCE, "run/workspace/scope-check")),
    );
    std::fs::remove_file(h.workspace_root().join(crate::cli::commands_file())).unwrap();

    h.app
        .apply_palette_command(PickerCommand::Accept(None, Default::default()));
    h.app.drain_pending_user_commands();
    let view = h.app.windows[0].panes[&pane].as_view().unwrap();
    assert_eq!(view.name, "Test App");
    assert!(h
        .app
        .pending_notifications
        .iter()
        .any(|notice| { notice.body == "The command is no longer defined in the invoking scope" }));
}

#[test]
fn two_step_play_command_opens_two_panes_via_cli_palette_and_bound_key_and_shows_in_pane_list() {
    use crate::testing::HostHarness;
    use std::io::BufRead;

    let mut h = HostHarness::new();
    let invoker = h.add_test_pane();
    let initial_count = h.pane_count();
    assert_eq!(initial_count, 1);

    let ws_commands = h
        .workspace_root()
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(ws_commands.parent().unwrap()).unwrap();
    std::fs::write(
        &ws_commands,
        r#"
[commands.play]
description = "Open mixing terminal + editor"
steps = [
  "pane new --right --name mixer -- echo mix",
  "view open text-editor --split down",
]
"#,
    )
    .unwrap();

    let ws_root = h.workspace_root().to_path_buf();
    h.app.palette_workspace_root = Some(ws_root.clone());

    // 1. Trigger `plexi run play` via CLI over a real Unix socket serviced by the harness.
    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("notify.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _sg = crate::cli::test_env::socket_env_guard();
    crate::cli::set_command_socket_override(sock_path.clone());

    let ws_for_cli = ws_root.clone();
    let cli_handle = std::thread::spawn(move || {
        crate::cli::run_command_for_root_from_pane(
            Some(&ws_for_cli),
            &ws_for_cli,
            "play",
            &[],
            Some(invoker),
            crate::cli::OutputMode::Text,
        )
    });

    while !cli_handle.is_finished() {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(&stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(req) = serde_json::from_str::<plexi_protocol::HostRequest>(line.trim()) {
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    crate::cli::test_env::hold_reply_stream(&frame, stream);
                    // Classify the peer the way the socket entry does: the
                    // CLI runs on a thread of this test process.
                    let origin = h.app.socket_origin_for_pids(&[std::process::id()]);
                    h.app.handle_pane_ipc_request(origin, req);
                }
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    let report = cli_handle.join().unwrap();
    assert_eq!(report.exit_code, 0, "plexi run play must exit 0");
    assert_eq!(
        h.pane_count(),
        initial_count + 2,
        "two-step command must open two panes in one call via plexi run play"
    );

    // Verify `plexi pane list --json` (`ListPanes`) shows both new panes.
    let list_file = crate::testing::reply::expect("pane-list");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        plexi_protocol::HostRequest::ListPanes {
            response_file: list_file.clone(),
            context_id: None,
        },
    );
    let list_json = crate::testing::reply::json(&list_file);
    let panes_arr = list_json.as_array().expect("pane list JSON array");
    assert_eq!(panes_arr.len(), 3, "pane list --json must show all 3 panes");
    assert!(
        panes_arr
            .iter()
            .any(|p| p["type"] == "terminal" && p["title"] == "mixer"),
        "pane list --json must include the mixer terminal pane: {panes_arr:?}"
    );
    assert!(
        panes_arr
            .iter()
            .any(|p| p["type"] == "view"
                && p["title"].as_str().is_some_and(|t| t.starts_with("note-"))),
        "pane list --json must include the text-editor view pane: {panes_arr:?}"
    );

    // 2. Trigger `play` from the Command Palette and verify it also opens two panes.
    let before_palette = h.pane_count();
    h.app.palette_workspace_root = Some(ws_root.clone());
    h.app.palette_commands = crate::cli::resolve_user_commands(Some(&ws_root));
    h.app
        .run_palette_selection(CommandRowId::Command(PaletteCommand::RunUserCommand(
            "play".into(),
            Some(crate::cli::UserCommandScope::Workspace),
        )));
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        before_palette + 2,
        "selecting play in the command palette must open two panes"
    );

    // 3. Bind `[keys] "cmd+shift+p" = "run:play"` in config.toml and press Cmd+Shift+P.
    let cfg_path = h.profile_dir().join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"
config_version = 1

[keys]
"cmd+shift+p" = "run:play"
"#,
    )
    .unwrap();
    h.app.reload_config();
    let before_key = h.pane_count();
    h.press_key(
        egui::Key::P,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        before_key + 2,
        "pressing bound key cmd+shift+p (run:play) must trigger the two-step command"
    );
}

#[test]
fn pane_new_on_load_reuses_step_runner() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    h.add_test_pane();
    let ws_commands = h
        .workspace_root()
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(ws_commands.parent().unwrap()).unwrap();
    std::fs::write(
        &ws_commands,
        r#"
[commands.boot]
steps = [
  "pane new --right --on-load 'pane name ReadyPane'",
]
"#,
    )
    .unwrap();

    let ws_root = h.workspace_root().to_path_buf();
    h.app.palette_workspace_root = Some(ws_root);
    h.app.queue_user_command("boot", None);
    h.hidden_frame();

    let list_file = crate::testing::reply::expect("pane-list-onload");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        plexi_protocol::HostRequest::ListPanes {
            response_file: list_file.clone(),
            context_id: None,
        },
    );
    let list_json = crate::testing::reply::json(&list_file);
    let panes_arr = list_json.as_array().unwrap();
    assert!(
            panes_arr.iter().any(|p| p["title"] == "ReadyPane"),
            "pane new --on-load must run through the step runner and rename the new pane: {panes_arr:?}"
        );
}

#[test]
fn open_commands_shows_scope_and_path_switches_scope_in_place_and_saves_reloads() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let first_pane = h.add_test_pane();
    h.focus_pane(first_pane);
    let ws_root = h.workspace_root().to_path_buf();
    let ws_channel_dir = ws_root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&ws_channel_dir).unwrap();
    let ws_commands_path = ws_channel_dir.join("commands.toml");
    let global_commands_path = h.profile_dir().join("commands.toml");

    // Open commands: this repo opens workspace commands.toml with `[workspace]` scope.
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    click_row(
        &mut h,
        CommandRowId::Command(PaletteCommand::OpenWorkspaceCommands),
    );
    assert_eq!(h.pane_count(), 2);

    let editor_pane_id = h
        .app
        .find_open_text_editor_pane_any_window(&ws_commands_path)
        .expect("workspace commands.toml open in editor");
    assert_eq!(
        h.text_editor_mut(editor_pane_id).commands_scope(),
        Some(crate::cli::UserCommandScope::Workspace)
    );
    assert_eq!(
        h.app.windows[0].panes[&editor_pane_id]
            .as_view()
            .unwrap()
            .name,
        "commands.toml [workspace]"
    );

    // Switch scope via `PaletteCommand::SwitchCommandsScope`: switches in-place to global
    // commands.toml without opening a second editor pane.
    h.focus_pane(editor_pane_id);
    h.app
        .run_palette_selection(CommandRowId::Command(PaletteCommand::SwitchCommandsScope));
    assert_eq!(
        h.pane_count(),
        2,
        "switching commands scope must replace the buffer in-place, not open a third pane"
    );
    assert!(
        global_commands_path.exists(),
        "switching to global scope must ensure global commands.toml exists"
    );
    assert_eq!(
        h.text_editor_mut(editor_pane_id).commands_scope(),
        Some(crate::cli::UserCommandScope::Global)
    );
    assert_eq!(
        h.app.windows[0].panes[&editor_pane_id]
            .as_view()
            .unwrap()
            .name,
        "commands.toml [global]"
    );

    // Save an edit to global commands.toml via Cmd+S: `take_config_saved()` triggers `reload_config()`
    // and the new global command is immediately available.
    h.text_editor_mut(editor_pane_id)
        .test_set_unsaved("[commands]\nglobal_hi = \"echo from_global\"\n");
    h.press_key(egui::Key::S, egui::Modifiers::COMMAND);
    h.run_frames(1);

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    let global_cmd = h
        .app
        .palette_commands
        .iter()
        .find(|c| c.name == "global_hi")
        .expect("saved global commands.toml must immediately populate palette_commands");
    assert_eq!(global_cmd.scope, crate::cli::UserCommandScope::Global);
    assert_eq!(global_cmd.run.as_deref(), Some("echo from_global"));
    h.app.close_command_palette();

    // Switch back to workspace scope in-place.
    assert!(h
        .text_editor_mut(editor_pane_id)
        .switch_commands_scope_in_place());
    assert_eq!(
        h.text_editor_mut(editor_pane_id).commands_scope(),
        Some(crate::cli::UserCommandScope::Workspace)
    );
}

#[test]
fn single_line_user_command_runs_in_focused_idle_shell_and_splits_when_busy_agent_view_or_split_true(
) {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let view_pane = *h.app.windows[0]
        .panes
        .keys()
        .find(|&&id| id != term)
        .expect("initial view pane");

    let ws_root = h.workspace_root().to_path_buf();
    let ws_commands = ws_root
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(ws_commands.parent().unwrap()).unwrap();
    std::fs::write(
        &ws_commands,
        r#"
[commands]
in_place = "echo IN_PLACE_0879"

[commands.forced_split]
run = "echo SPLIT_0879"
split = true
"#,
    )
    .unwrap();
    h.app.palette_workspace_root = Some(ws_root.clone());
    h.app.palette_commands = crate::cli::resolve_user_commands(Some(&ws_root));

    // 1. Focused pane is an idle shell terminal: `in_place` runs in the current pane (no split).
    h.focus_pane(term).run_frames(2);
    assert_eq!(
        h.app.idle_shell_pane_id(term),
        Some(term),
        "settled terminal pane with no child process must be recognized as an idle shell"
    );
    let count_before = h.pane_count();
    h.terminal_backend(term).enable_input_tap();
    h.app
        .run_palette_selection(CommandRowId::Command(PaletteCommand::RunUserCommand(
            "in_place".into(),
            Some(crate::cli::UserCommandScope::Workspace),
        )));
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        count_before,
        "single-line user command on an idle shell pane must NOT open a split pane"
    );
    let tapped = h.terminal_backend(term).take_input_tap();
    let tapped_str = String::from_utf8_lossy(&tapped).into_owned();
    assert!(
        tapped_str.contains("echo IN_PLACE_0879"),
        "idle shell pane must receive the command text directly; got: {tapped_str:?}"
    );

    // Wait for the submitted newline / in-flight submit to clear, then verify `split = true` splits.
    h.app.pending_submits.clear();
    let count_before_forced = h.pane_count();
    h.app.queue_user_command("forced_split", None);
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        count_before_forced + 1,
        "`split = true` on a command definition must open a new split pane even from an idle shell"
    );

    // 2. When the focused terminal pane is busy (activity = Working) or an agent pane,
    //    running `in_place` falls back to splitting so we never type into a running program.
    h.focus_pane(term);
    h.app.windows[0]
        .panes
        .get_mut(&term)
        .unwrap()
        .as_terminal_mut()
        .unwrap()
        .activity = Some(plexi_protocol::AgentState::Working);
    assert_eq!(
        h.app.idle_shell_pane_id(term),
        None,
        "busy terminal must not be treated as an idle shell"
    );
    let count_before_busy = h.pane_count();
    h.app.queue_user_command("in_place", None);
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        count_before_busy + 1,
        "running a user command while focused on a busy terminal must fall back to a split pane"
    );

    // 3. When the focused pane is a view pane, running `in_place` also falls back to splitting.
    h.focus_pane(view_pane);
    assert_eq!(h.app.idle_shell_pane_id(view_pane), None);
    let count_before_plugin = h.pane_count();
    h.app.queue_user_command("in_place", None);
    h.hidden_frame();
    assert_eq!(
        h.pane_count(),
        count_before_plugin + 1,
        "running a user command while focused on a view pane must fall back to a split pane"
    );
}

#[test]
fn open_panes_pick_up_newly_added_edited_and_removed_commands_without_restart() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    h.focus_pane(pane_id);
    let ws_root = h.workspace_root().to_path_buf();
    let ws_commands = ws_root
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(ws_commands.parent().unwrap()).unwrap();
    std::fs::write(&ws_commands, "[commands]\nalpha = \"pane name AlphaV1\"\n").unwrap();

    // Deliberately leave `palette_workspace_root = None` to prove `[keys]` `run:<name>`
    // resolves from the focused pane's workspace rather than host process cwd.
    h.app.palette_workspace_root = None;
    h.app.queue_user_command("alpha", None);
    h.hidden_frame();
    assert_eq!(
        h.app.windows[0].panes[&pane_id].as_view().unwrap().name,
        "AlphaV1"
    );

    // While the pane stays open, add `beta` and edit `alpha` on disk.
    std::fs::write(
        &ws_commands,
        "[commands]\nalpha = \"pane name AlphaV2\"\nbeta = \"pane name BetaAdded\"\n",
    )
    .unwrap();

    // 1. Command Palette open (`Cmd+P`) picks up `beta` and updated `alpha`.
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(h
        .app
        .palette_commands
        .iter()
        .any(|c| c.name == "alpha" && c.run.as_deref() == Some("pane name AlphaV2")));
    assert!(h
        .app
        .palette_commands
        .iter()
        .any(|c| c.name == "beta" && c.run.as_deref() == Some("pane name BetaAdded")));
    h.app.close_command_palette();
    h.app.palette_workspace_root = None;

    // 2. `[keys]` `run:<name>` (`queue_user_command`) executes updated `alpha` and new `beta`.
    h.app.queue_user_command("alpha", None);
    h.hidden_frame();
    assert_eq!(
        h.app.windows[0].panes[&pane_id].as_view().unwrap().name,
        "AlphaV2"
    );
    h.app.queue_user_command("beta", None);
    h.hidden_frame();
    assert_eq!(
        h.app.windows[0].panes[&pane_id].as_view().unwrap().name,
        "BetaAdded"
    );

    // 3. Remove `beta` from `commands.toml` while the pane stays open:
    //    palette, `queue_user_command`, and `plexi run` all stop resolving `beta`.
    std::fs::write(&ws_commands, "[commands]\nalpha = \"pane name AlphaV2\"\n").unwrap();
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(!h.app.palette_commands.iter().any(|c| c.name == "beta"));
    h.app.close_command_palette();
    h.app.palette_workspace_root = None;
    h.app.queue_user_command("beta", None);
    h.hidden_frame();
    assert_eq!(
        h.app.windows[0].panes[&pane_id].as_view().unwrap().name,
        "BetaAdded"
    );
    let cli_removed = crate::cli::run_command_for_root(
        Some(&ws_root),
        &ws_root,
        "beta",
        &[],
        crate::cli::OutputMode::Text,
    );
    assert_eq!(cli_removed.exit_code, 1);
    assert_eq!(cli_removed.total_steps, 0);
}

#[test]
fn stepped_command_splits_anchor_to_invoking_pane_on_every_trigger_unless_explicit_from() {
    use crate::testing::HostHarness;
    use std::io::BufRead;

    let mut h = HostHarness::new();
    let invoker = h.add_test_pane();
    h.focus_pane(invoker);

    let ws_root = h.workspace_root().to_path_buf();
    let ws_commands = ws_root
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(ws_commands.parent().unwrap()).unwrap();
    std::fs::write(
        &ws_commands,
        r#"
[commands.layout2]
steps = [
  "pane new --right --name step-right -- echo r",
  "pane new --down --name step-down -- echo d",
]
"#,
    )
    .unwrap();
    h.app.palette_workspace_root = Some(ws_root.clone());

    // Trigger 1 via host step runner (palette / hotkey):
    // Step 1 splits right of `invoker` (creating a Horizontal container [invoker, step-right]).
    // Step 2 splits down from `invoker` (anchoring to `invoker`, NOT `step-right`!).
    // Therefore `invoker` and `step-down` share a Vertical container, while `step-right` is the
    // right sibling of that Vertical container!
    h.app.queue_user_command("layout2", None);
    h.hidden_frame();
    assert_eq!(h.pane_count(), 3);

    let step_down_id = *h.app.windows[0]
        .panes
        .iter()
        .find_map(|(id, p)| {
            (p.as_terminal().and_then(|t| t.name.as_deref()) == Some("step-down")).then_some(id)
        })
        .expect("step-down pane");
    let step_right_id = *h.app.windows[0]
        .panes
        .iter()
        .find_map(|(id, p)| {
            (p.as_terminal().and_then(|t| t.name.as_deref()) == Some("step-right")).then_some(id)
        })
        .expect("step-right pane");

    // The split container holding a pane. A settled tree wraps each pane
    // in its own Tabs container (stints 1440, 1511), so the split sits one
    // level above that Tabs.
    let split_parent = |pane: u64, what: &str| {
        let window = &h.app.windows[0];
        let tile = window.tree.tiles.find_pane(&pane).unwrap();
        let held = window
            .find_ancestor_tabs(tile)
            .map_or(tile, |(tabs, _)| tabs);
        window
            .tree
            .tiles
            .parent_of(held)
            .unwrap_or_else(|| panic!("{what} split container"))
    };
    let invoker_parent = split_parent(invoker, "invoker");
    let down_parent = split_parent(step_down_id, "step-down");
    let right_parent = split_parent(step_right_id, "step-right");
    assert_eq!(
            invoker_parent, down_parent,
            "step 2 (--down) must anchor to the invoking pane on the first trigger, not chain off step 1 (--right)"
        );
    assert_ne!(
        right_parent, down_parent,
        "step-right must not be the split anchor for step-down"
    );

    // Trigger 2 via CLI (`run_command_for_root_from_pane`) from `step_right_id` with an explicit
    // `--from` override on step 2: verify step 1 anchors to `step_right_id` and step 2 honors `--from`.
    std::fs::write(
        &ws_commands,
        format!(
            r#"
[commands.cli_anchor]
steps = [
  "pane new --right --name cli-s1 -- echo 1",
  "pane new --down --from {invoker} --name cli-s2 -- echo 2",
]
"#
        ),
    )
    .unwrap();

    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("notify.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _sg = crate::cli::test_env::socket_env_guard();
    crate::cli::set_command_socket_override(sock_path.clone());

    let ws_for_cli = ws_root.clone();
    let cli_handle = std::thread::spawn(move || {
        crate::cli::run_command_for_root_from_pane(
            Some(&ws_for_cli),
            &ws_for_cli,
            "cli_anchor",
            &[],
            Some(step_right_id),
            crate::cli::OutputMode::Text,
        )
    });

    let mut seen_from_ids = Vec::new();
    while !cli_handle.is_finished() {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(&stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(req) = serde_json::from_str::<plexi_protocol::HostRequest>(line.trim()) {
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    crate::cli::test_env::hold_reply_stream(&frame, stream);
                    if let plexi_protocol::HostRequest::SpawnPane { from_pane_id, .. } = &req {
                        seen_from_ids.push(*from_pane_id);
                    }
                    // Classify the peer the way the socket entry does: the
                    // CLI runs on a thread of this test process.
                    let origin = h.app.socket_origin_for_pids(&[std::process::id()]);
                    h.app.handle_pane_ipc_request(origin, req);
                }
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    let cli_report = cli_handle.join().unwrap();
    crate::cli::clear_command_socket_override();
    assert_eq!(cli_report.exit_code, 0);
    assert_eq!(
            seen_from_ids,
            vec![Some(step_right_id), Some(invoker)],
            "step 1 must default to invoking pane ({step_right_id}) and step 2 must honor explicit --from ({invoker})"
        );
}
