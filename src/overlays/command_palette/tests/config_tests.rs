use super::*;

#[test]
fn palette_global_state_preset_save_reports_only_its_workspace_override() {
    let mut h = crate::testing::HostHarness::new();
    let root = tempfile::tempdir().unwrap();
    h.app.set_context_root(root.path().to_path_buf(), None);
    std::fs::write(
        crate::config::config_path(),
        "[theme]\nstate_preset = \"mono\"\n",
    )
    .unwrap();
    let path = crate::config::workspace_config_path(root.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "[theme]\nstate_preset = \"mono\"\n").unwrap();
    h.app
        .run_palette_command(PaletteCommand::StatePreset("mono"));
    let notice = &h
        .app
        .config_notice
        .as_ref()
        .expect("workspace key shadows global save")
        .0;
    assert!(
        notice.contains("Saved globally")
            && notice.contains("theme.state_preset")
            && notice.contains("mono"),
        "{notice}"
    );
    std::fs::write(path, "[theme]\npreset = \"plexi-night\"\n").unwrap();
    h.app
        .run_palette_command(PaletteCommand::StatePreset("default"));
    assert!(h.app.config_notice.is_none());
}

#[test]
fn palette_reload_config_workspace_theme_shadows_global_and_reports_it() {
    let mut h = crate::testing::HostHarness::new();
    let root = tempfile::tempdir().unwrap();
    h.app.set_context_root(root.path().to_path_buf(), None);
    std::fs::write(
        crate::config::config_path(),
        "[theme]\npreset = \"plexi-dusk\"\n",
    )
    .unwrap();
    let path = crate::config::workspace_config_path(root.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "[theme]\npreset = \"plexi-night\"\n").unwrap();
    h.app
        .run_palette_command(crate::host::keys::Action::ReloadConfig);
    let notice = &h
        .app
        .config_notice
        .as_ref()
        .expect("reload must report shadow")
        .0;
    assert!(
        notice.contains("theme.preset") && notice.contains("plexi-night"),
        "{notice}"
    );
    // An omitted global preset still has an effective default.
    std::fs::write(crate::config::config_path(), "").unwrap();
    h.app.config_notice = None;
    h.app
        .run_palette_command(crate::host::keys::Action::ReloadConfig);
    assert!(
        h.app
            .config_notice
            .as_ref()
            .is_some_and(|(text, _)| text.contains("theme.preset")),
        "implicit global default must be compared"
    );
}

#[test]
fn reload_reports_workspace_font_override_of_implicit_global_default() {
    let mut h = crate::testing::HostHarness::new();
    let root = tempfile::tempdir().unwrap();
    h.app.set_context_root(root.path().to_path_buf(), None);
    std::fs::write(crate::config::config_path(), "").unwrap();
    let path = crate::config::workspace_config_path(root.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "font_size = 19.0\n").unwrap();
    h.app.reload_config_for_workspace(Some(root.path()));
    assert!(h
        .app
        .config_notice
        .as_ref()
        .is_some_and(|(text, _)| text.contains("font_size") && text.contains("19")));
    std::fs::write(path, "font_size = 14.0\n").unwrap();
    h.app.reload_config_for_workspace(Some(root.path()));
    assert!(
        h.app.config_notice.is_none(),
        "equal effective values should not produce a shadow notice"
    );
}

#[test]
fn repo_config_row_opens_the_active_context_config_not_nested_pane_repo() {
    let mut h = crate::testing::HostHarness::new();
    let outer = tempfile::tempdir().unwrap();
    h.app.set_context_root(outer.path().to_path_buf(), None);
    let nested = outer.path().join("nested");
    std::fs::create_dir_all(nested.join(crate::config::workspace_channel_dir())).unwrap();
    let pane = h.add_test_pane();
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .as_view_mut()
        .unwrap()
        .workspace_root = nested.clone();
    h.focus_pane(pane);
    h.press_key(egui::Key::Comma, egui::Modifiers::COMMAND);
    let active_path = crate::config::workspace_config_path(outer.path());
    let nested_path = crate::config::workspace_config_path(&nested);
    assert!(
        !active_path.exists() && !nested_path.exists(),
        "viewing the chooser must not create a file"
    );
    h.app
        .run_palette_command(PaletteCommand::OpenWorkspaceConfig);
    assert!(
        active_path.exists(),
        "the row must open the file used by active-context reload"
    );
    assert!(
        !nested_path.exists(),
        "a nested pane repo must not receive a config the host will not load"
    );
}

#[test]
fn repo_config_row_creates_template_in_plain_repo_without_channel_dir() {
    let mut h = crate::testing::HostHarness::new();
    let root = tempfile::tempdir().unwrap();
    h.app.set_context_root(root.path().to_path_buf(), None);
    let channel_dir = root.path().join(crate::config::workspace_channel_dir());
    let _ = std::fs::remove_dir_all(&channel_dir);
    assert!(!channel_dir.exists());
    assert_eq!(
        h.app.active_config_workspace_root().as_deref(),
        Some(root.path())
    );
    let before = crate::config::PlexiConfig::load_with_workspace(Some(root.path()));
    h.app
        .run_palette_command(PaletteCommand::OpenWorkspaceConfig);
    let path = crate::config::workspace_config_path(root.path());
    assert!(path.exists(), "choosing the row must create the template");
    let after = crate::config::PlexiConfig::load_with_workspace(Some(root.path()));
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
}

#[test]
fn repo_config_row_hidden_when_workspace_path_is_the_global_config() {
    let mut h = crate::testing::HostHarness::new();
    let home = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(
        home.path().join(crate::config::workspace_channel_dir()),
    );
    h.app.set_context_root(home.path().to_path_buf(), None);
    assert_eq!(
        crate::config::workspace_config_path(home.path()),
        crate::config::config_path()
    );
    assert!(h.app.active_config_workspace_root().is_none());
    let global_before = std::fs::read(crate::config::config_path()).ok();
    h.app
        .run_palette_command(PaletteCommand::OpenWorkspaceConfig);
    assert_eq!(
        std::fs::read(crate::config::config_path()).ok(),
        global_before,
        "must not create or rewrite the global file as a repo config"
    );
}

#[test]
fn palette_workspace_config_open_preserves_global_effective_theme() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let root = h.app.windows[0]
        .panes
        .get(&pane)
        .unwrap()
        .as_view()
        .unwrap()
        .workspace_root
        .clone();
    std::fs::create_dir_all(root.join(crate::config::workspace_channel_dir())).unwrap();
    std::fs::write(
        crate::config::config_path(),
        "[theme]\npreset = \"plexi-night\"\n",
    )
    .unwrap();
    let before = crate::config::PlexiConfig::load_with_workspace(Some(&root));
    h.app
        .run_palette_command(PaletteCommand::OpenWorkspaceConfig);
    let path = crate::config::workspace_config_path(&root);
    let first = std::fs::read_to_string(&path).unwrap();
    let after = crate::config::PlexiConfig::load_with_workspace(Some(&root));
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
    h.app
        .run_palette_command(PaletteCommand::OpenWorkspaceConfig);
    assert_eq!(first, std::fs::read_to_string(path).unwrap());
}

#[test]
fn palette_ui_upcycle_launches_curated_cli_descriptors() {
    let mut h = crate::testing::HostHarness::new();
    for binary in ["git", "cargo", "gh"] {
        let commands = palette_command_matches(&format!("ui upcycle {binary}"));
        assert_eq!(commands.len(), 1, "UI upcycle entry for {binary}");
        h.app.run_palette_command(commands[0].clone());
        assert!(
            h.app
                .windows
                .iter()
                .flat_map(|w| w.panes.values())
                .any(|pane| { pane.as_view().is_some_and(|app| app.name == binary) }),
            "{binary} renderer opened"
        );
    }
}

#[test]
fn palette_exposes_both_commands_files() {
    let both = vec![
        PaletteCommand::OpenGlobalCommands,
        PaletteCommand::OpenWorkspaceCommands,
    ];
    assert_eq!(palette_command_matches("open commands"), both);
    assert_eq!(palette_command_matches("commands.toml"), both);
    assert_eq!(palette_command_matches("edit commands"), both);
}

/// Stint 1970: inside a workspace both rows are available and each opens
/// its own file, created from the template when missing.
#[test]
fn palette_commands_rows_in_workspace_open_their_own_files() {
    let mut h = crate::testing::HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let ws_commands = h
        .workspace_root()
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    let global_commands = h.profile_dir().join("commands.toml");
    assert!(!ws_commands.exists() && !global_commands.exists());

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    for command in [
        PaletteCommand::OpenGlobalCommands,
        PaletteCommand::OpenWorkspaceCommands,
    ] {
        assert_eq!(h.app.registered_command_unavailable(&command), None);
    }
    click_row(
        &mut h,
        CommandRowId::Command(PaletteCommand::OpenWorkspaceCommands),
    );
    assert_eq!(
        std::fs::read_to_string(&ws_commands).expect("workspace commands.toml created"),
        crate::cli::COMMANDS_TEMPLATE
    );
    assert!(
        !global_commands.exists(),
        "this repo must not touch the global file"
    );

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    click_row(
        &mut h,
        CommandRowId::Command(PaletteCommand::OpenGlobalCommands),
    );
    assert_eq!(
        std::fs::read_to_string(&global_commands).expect("global commands.toml created"),
        crate::cli::COMMANDS_TEMPLATE
    );
    for path in [&ws_commands, &global_commands] {
        assert!(
            h.app.find_open_text_editor_pane_any_window(path).is_some(),
            "{} must be open in a text-editor pane",
            path.display()
        );
    }
}

#[test]
fn palette_open_workspace_commands_creates_template_opens_split_and_hot_reloads_on_save() {
    use crate::testing::HostHarness;

    let mut h = HostHarness::new();
    let first_pane = h.add_test_pane();
    h.focus_pane(first_pane);
    let ws_root = h.app.windows[0]
        .panes
        .get(&first_pane)
        .and_then(|p| p.as_view())
        .expect("test view pane")
        .workspace_root
        .clone();
    let channel_dir = ws_root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&channel_dir).expect("create workspace channel dir");
    let commands_path = channel_dir.join("commands.toml");
    assert!(
        !commands_path.exists(),
        "commands.toml starts absent before Open commands: this repo"
    );

    // Open the palette in this workspace via Cmd+P: no user commands yet.
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(h.app.command_palette_open());
    assert_eq!(
        h.app.palette_workspace_root.as_deref(),
        Some(ws_root.as_path())
    );
    assert!(
        !h.app.palette_commands.iter().any(|c| c.name == "hello"),
        "hello must not exist before editing commands.toml"
    );

    // Select "Open commands: this repo": creates commands.toml from template and opens a split editor.
    click_row(
        &mut h,
        CommandRowId::Command(PaletteCommand::OpenWorkspaceCommands),
    );
    assert!(!h.app.command_palette_open());
    assert!(
        commands_path.exists(),
        "Open commands: this repo must create commands.toml from template when absent"
    );
    let template_disk =
        std::fs::read_to_string(&commands_path).expect("read created commands.toml");
    assert_eq!(template_disk, crate::cli::COMMANDS_TEMPLATE);
    assert_eq!(
        h.app.windows[0].panes.len(),
        2,
        "Open commands: this repo must open text-editor in a split pane"
    );

    let editor_pane_id = h
        .app
        .find_open_text_editor_pane_any_window(&commands_path)
        .expect("commands.toml open in text-editor pane");

    // Add `hello = "echo hi"` in the open editor and save with Cmd+S.
    h.text_editor_mut(editor_pane_id)
        .test_set_unsaved("[commands]\nhello = \"echo hi\"\n");
    h.press_key(egui::Key::S, egui::Modifiers::COMMAND);

    let saved_disk = std::fs::read_to_string(&commands_path).expect("read saved commands.toml");
    assert!(
        saved_disk.contains("hello = \"echo hi\""),
        "Cmd+S must persist commands.toml edit to disk"
    );

    // Reopen the palette via Cmd+P: `hello` hot-reloads into `palette_commands`.
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert!(h.app.command_palette_open());
    let hello = h
        .app
        .palette_commands
        .iter()
        .find(|c| c.name == "hello")
        .expect("reopened palette must hot-reload hello from saved commands.toml");
    assert_eq!(hello.run.as_deref(), Some("echo hi"));
    assert_eq!(hello.scope, crate::cli::UserCommandScope::Workspace);

    // `plexi run` and `plexi run --json` list it with scope.
    let human =
        crate::cli::format_list_commands_for_root(Some(&ws_root), false).expect("human list");
    assert!(human.contains("hello") && human.contains("[workspace]"));
    let json = crate::cli::format_list_commands_for_root(Some(&ws_root), true).expect("json list");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    let arr = parsed.as_array().expect("json array");
    assert!(arr.iter().any(|item| {
        item["name"] == "hello" && item["scope"] == "workspace" && item["run"] == "echo hi"
    }));
}

/// Stint 1970: outside a workspace only "everywhere" is available; it
/// creates the global file from the template.
#[test]
fn palette_commands_outside_workspace_offers_only_everywhere() {
    let mut h = crate::testing::HostHarness::new();
    let root = h.workspace_root().join("does-not-exist");
    let index = h.app.router.active_idx();
    h.app.router.get_mut(index).root = root.clone();
    let global_commands = h.profile_dir().join("commands.toml");
    assert!(!global_commands.exists());

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    assert_eq!(h.app.palette_config_workspace_root, None);
    assert_eq!(
        h.app
            .registered_command_unavailable(&PaletteCommand::OpenWorkspaceCommands)
            .as_deref(),
        Some("Open a workspace first")
    );
    assert_eq!(
        h.app
            .registered_command_unavailable(&PaletteCommand::OpenGlobalCommands),
        None
    );
    click_row(
        &mut h,
        CommandRowId::Command(PaletteCommand::OpenGlobalCommands),
    );
    assert_eq!(
        std::fs::read_to_string(&global_commands).expect("global commands.toml created"),
        crate::cli::COMMANDS_TEMPLATE
    );
    assert!(
        h.app
            .find_open_text_editor_pane_any_window(&global_commands)
            .is_some(),
        "global commands.toml must be opened in a text-editor split"
    );
    assert!(
        !root.exists(),
        "no repo commands file is created outside a workspace"
    );
}
