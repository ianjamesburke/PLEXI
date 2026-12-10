use super::*;

#[test]
fn palette_check_for_updates_is_always_listed_and_starts_a_check() {
    for query in ["check for updates", "update", "upgrade"] {
        assert!(
            palette_command_matches(query).contains(&PaletteCommand::CheckForUpdates),
            "missing {query}"
        );
    }
    assert!(
        !palette_command_matches("").contains(&PaletteCommand::RestartToUpdate),
        "Restart to update is listed only through the ready row"
    );
    let mut h = crate::testing::HostHarness::new();
    crate::app::update_check::test_launcher::take();
    h.app.run_palette_command(PaletteCommand::CheckForUpdates);
    let launched = crate::app::update_check::test_launcher::take();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].0, crate::host::update_status::CheckMode::Manual);
    assert_eq!(
        h.app.update_status.line(),
        crate::host::update_status::UpdateLine::Checking
    );
    assert!(
        h.app.show_changelog,
        "the result shows in the changelog view"
    );
    // Running it again while the check is in flight launches nothing
    // and keeps the changelog open.
    h.app.run_palette_command(PaletteCommand::CheckForUpdates);
    assert!(crate::app::update_check::test_launcher::take().is_empty());
    assert!(h.app.show_changelog);
}

#[test]
fn palette_update_ready_row_only_when_ready_and_restarts() {
    assert!(update_ready_entry(None, "").is_none());
    let entry = update_ready_entry(Some("0.5.1"), "").expect("ready row on empty query");
    assert_eq!(entry.row_id(), CommandRowId::UpdateReady("0.5.1".into()));
    for query in ["restart", "update", "0.5.1"] {
        assert!(
            update_ready_entry(Some("0.5.1"), query).is_some(),
            "missing {query}"
        );
    }
    assert!(update_ready_entry(Some("0.5.1"), "zzqx").is_none());
    let (row, _) = entry.into_row("", None);
    assert!(row.pinned, "the ready row leads the list");
    assert_eq!(row.actions[0].id, "run");

    let mut h = crate::testing::HostHarness::new();
    h.app.run_palette_command(PaletteCommand::RestartToUpdate);
    assert!(!h.app.show_changelog, "nothing ready, nothing offered");
    assert!(!h.app.update_confirm_prompt);
    assert!(!h.app.quit_coordinator.update_restart_queued());
}

fn harness_with_ready_update() -> crate::testing::HostHarness {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    h.app.update_status.begin_check();
    h.app
        .update_status
        .apply(crate::host::update_status::UpdateEvent::Ready {
            version: "0.5.1".into(),
        });
    h.run_frames(1);
    h
}

fn open_palette_and_press_enter(h: &mut crate::testing::HostHarness) {
    h.app.open_command_palette("");
    h.run_frames(1);
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
}

/// Cmd+P then Enter on the ready row only asks; a second Enter restarts.
/// The harness's restart scheduler only records, so the frames run the
/// real quit path without touching an installed channel.
#[test]
fn palette_update_ready_enter_asks_then_second_enter_restarts() {
    crate::app::quit::test_restart_scheduler::take();
    let mut h = harness_with_ready_update();
    open_palette_and_press_enter(&mut h);
    assert!(!h.app.command_palette_open());
    assert!(h.app.show_changelog, "the restart confirm opens");
    assert!(h.app.update_confirm_prompt);
    assert!(
        !h.app.quit_coordinator.update_restart_queued(),
        "the first Enter must never restart"
    );
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&crate::app::FocusKind::Changelog)
    );

    // The second Enter confirms; the logic pass it requests takes the
    // restart. A frame after the window hides would reach `exit_host`,
    // so the test stops after that logic-only pass.
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    h.hidden_frame();
    assert_eq!(crate::app::quit::test_restart_scheduler::take(), 1);
    assert!(!h.app.update_confirm_prompt);
    assert!(!h.app.quit_coordinator.update_restart_queued());
    assert_eq!(
        h.app.quit_coordinator.reason(),
        Some(crate::app::quit::ExitReason::UpdateRestart)
    );
}

#[test]
fn palette_update_ready_confirm_esc_cancels() {
    let mut h = harness_with_ready_update();
    open_palette_and_press_enter(&mut h);
    assert!(h.app.update_confirm_prompt);
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.update_confirm_prompt);
    assert!(!h.app.show_changelog);
    h.run_frames(2);
    assert!(!h.app.quit_coordinator.update_restart_queued());
    assert!(!h.app.quit_coordinator.is_active());
    assert_eq!(h.app.update_status.ready(), Some("0.5.1"));
}

#[test]
fn palette_changelog_search_and_open_are_idempotent() {
    use crate::host::keys::Action;
    let command = Action::OpenChangelog;
    for query in ["changelog", "release notes", "what's new", "version"] {
        assert!(
            palette_command_matches(query).contains(&command),
            "missing {query}"
        );
    }
    let mut h = crate::testing::HostHarness::new();
    h.app.run_palette_command(command.clone());
    assert!(h.app.show_changelog);
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&crate::app::FocusKind::Changelog)
    );
    h.app.run_palette_command(command);
    assert!(h.app.show_changelog);
    assert_eq!(
        h.app.focus_stack.kinds().collect::<Vec<_>>(),
        [crate::app::FocusKind::Changelog]
    );
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_changelog);
    assert!(h.app.focus_stack.is_empty());
}

#[test]
fn palette_searchable_text_is_cached_lowercase() {
    assert_eq!(
        searchable_text(&["Open Config", "Settings", "CONFIG.toml"]),
        "open config settings config.toml"
    );
    for entry in palette_commands() {
        assert_eq!(
            entry.search_text,
            entry.search_text.to_lowercase(),
            "palette command search text must be pre-lowercased"
        );
    }
}

#[test]
fn palette_assignment_opens_config_and_reload_updates_invocation_and_label() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    h.app.open_command_palette("changelog");
    h.run_frames(3);
    h.app.apply_palette_command(PickerCommand::ShowActions);
    let picker = h.app.host.picker(PickerId::Palette).unwrap();
    assert_eq!(picker.selected_row().unwrap().title, "Changelog");
    assert!(picker
        .visible_actions()
        .iter()
        .any(|action| action.id == ASSIGN_SHORTCUT.id));
    h.app.apply_palette_command(PickerCommand::Accept(
        Some(ASSIGN_SHORTCUT.id),
        Default::default(),
    ));
    assert!(!h.app.command_palette_open());
    h.run_frames(2);
    let editor = h.app.focused_pane_id().unwrap();
    assert_eq!(
        h.app.windows[h.app.active_window].panes[&editor]
            .as_view()
            .unwrap()
            .manifest_id,
        "text-editor"
    );

    std::fs::write(
        crate::config::config_path(),
        "[keybindings]\nopen_changelog = 'cmd+alt+c'\n",
    )
    .unwrap();
    h.app.reload_config();
    let chord = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
    assert_eq!(
        h.app.palette_shortcut(&PaletteCommand::OpenChangelog),
        Some(shortcut_label((chord, egui::Key::C)))
    );
    // The newly mapped command uses the same action while focus sits
    // in a regular host pane.
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    h.press_key(egui::Key::C, chord);
    assert!(h.app.show_changelog);
}

#[test]
fn palette_rejects_a_disappeared_invoking_pane() {
    let mut h = crate::testing::HostHarness::new();
    let captured = h.add_test_pane();
    let replacement = h.add_test_pane();
    let context = h.app.router.active().context_id;
    h.app
        .set_context_columns(context, vec![vec![captured], vec![replacement]]);
    h.focus_pane(captured).run_frames(2);
    h.app.open_command_palette("rename pane");
    let invocation = h.app.palette_sources.invocation.clone();
    h.app.close_command_palette();
    h.app.close_pane_by_id(captured);
    h.focus_pane(replacement).run_frames(2);
    crate::app::HOST_ACTION_PROBE.with(|probe| *probe.borrow_mut() = Some(Vec::new()));
    h.app.run_palette_target(
        PaletteTarget::Command(CommandRowId::Command(PaletteCommand::RenamePane)),
        invocation.as_ref(),
        PaletteOpener::Palette,
        Default::default(),
    );
    let actions = crate::app::HOST_ACTION_PROBE.with(|probe| probe.borrow_mut().take().unwrap());
    assert!(
        actions.is_empty(),
        "stale row must not dispatch on the replacement pane"
    );
    assert!(h
        .app
        .attention_queue
        .transient_hint
        .as_ref()
        .unwrap()
        .0
        .contains("changed"));
}

#[test]
fn palette_reports_why_a_command_is_unavailable() {
    let mut h = crate::testing::HostHarness::new();
    h.app.open_command_palette("close selected panes");
    h.run_frames(3);
    let picker = h.app.host.picker(PickerId::Palette).unwrap();
    let row = picker
        .rows()
        .iter()
        .find(|row| row.title == "Close selected panes")
        .unwrap();
    assert_eq!(
        row.unavailable.as_deref(),
        Some("Select at least two panes")
    );
    h.app
        .apply_palette_command(PickerCommand::Accept(None, Default::default()));
    assert!(
        h.app.command_palette_open(),
        "disabled activation must leave the palette open"
    );
}

/// Stint 2158: every view that belongs to an off experiment gets the
/// CLI's experiment text from one check, with an info trace; turning the
/// experiment on clears it.
#[test]
fn experiment_gated_view_commands_share_the_experiment_off_text() {
    use crate::release::ReleaseFeature;
    let h = crate::testing::HostHarness::new();
    let daw = PaletteCommand::LaunchApp(
        "com.plexi.daw-engine-poc".into(),
        crate::app::registry::RegistrySource::Global,
    );
    for (command, feature) in [
        (PaletteCommand::OpenAssistant, ReleaseFeature::Assistant),
        (daw, ReleaseFeature::Daw),
    ] {
        let _off = crate::release::set_test_experiments(&[]);
        let logs = crate::testing::test_log::capture();
        assert_eq!(
            h.app
                .command_unavailability(&command, None, None)
                .as_deref(),
            Some(crate::release::feature_unavailable_short_text(feature).as_str())
        );
        assert!(logs.lines().iter().any(|line| line.starts_with("palette: ")
            && line.contains(&format!("needs experiment {}, which is off", feature.key()))));
        let _on = crate::release::set_test_experiments(&[feature]);
        assert_eq!(h.app.command_unavailability(&command, None, None), None);
    }
}

#[test]
fn palette_shortcut_label_uses_platform_command_name_and_configured_key() {
    let configured = (
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::F,
    );
    let expected = if cfg!(target_os = "macos") {
        "⌘⇧F"
    } else {
        "Ctrl+Shift+F"
    };
    assert_eq!(shortcut_label(configured), expected);
}

#[test]
fn reset_ranking_forgets_the_row() {
    use crate::host::picker_sources::{
        files::file_key,
        usage::{load_usage, usage_path, UsageBook},
    };
    use std::time::{Duration, Instant, SystemTime};

    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let root = h.workspace_root().canonicalize().expect("workspace root");
    let file = root.join("reset-me.txt");
    let other = root.join("keep-me.txt");
    std::fs::write(&file, "reset this ranking").expect("seed file");
    std::fs::write(&other, "keep this ranking").expect("seed other file");
    let key = file_key(&file).expect("file key");
    let other_key = file_key(&other).expect("other key");
    let path = usage_path();
    let mut seeded = UsageBook::default();
    seeded.record(key.as_str(), SystemTime::now());
    seeded.record(other_key.as_str(), SystemTime::now());
    std::fs::create_dir_all(path.parent().expect("shared dir")).expect("create shared dir");
    std::fs::write(&path, seeded.to_json().expect("serialize usage")).expect("seed usage");

    h.app.open_command_palette("reset-me");
    let deadline = Instant::now() + Duration::from_secs(10);
    while h
        .app
        .palette_sources
        .usage
        .book()
        .get(key.as_str())
        .is_none()
    {
        assert!(Instant::now() < deadline, "usage did not load");
        h.run_frames(1);
        std::thread::sleep(Duration::from_millis(5));
    }
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    loop {
        h.run_frames(1);
        let picker = h.app.host.picker(PickerId::Palette).expect("palette");
        if !picker.is_loading() && picker.selected() == Some(&key) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the Files row was never selected"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    h.press_key(egui::Key::Enter, egui::Modifiers::COMMAND);
    let picker = h.app.host.picker(PickerId::Palette).expect("palette");
    assert_eq!(
        picker
            .visible_actions()
            .iter()
            .map(|action| action.label)
            .collect::<Vec<_>>(),
        ["open", "Reset ranking"]
    );
    h.press_key(egui::Key::ArrowDown, egui::Modifiers::NONE);
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(!h.app.command_palette_open());
    let book = h.app.palette_sources.usage.book();
    assert_eq!(book.get(key.as_str()), None);
    assert_eq!(book.get(other_key.as_str()), seeded.get(other_key.as_str()));
    assert!(h.app.palette_sources.queued_opens.is_empty());
    assert!(h.app.palette_sources.preparing.is_empty());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let saved = load_usage(&path).expect("read saved usage");
        if saved.get(key.as_str()).is_none() {
            assert_eq!(
                saved.get(other_key.as_str()),
                seeded.get(other_key.as_str())
            );
            break;
        }
        assert!(Instant::now() < deadline, "reset never reached disk");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const DEFERRED_AGENT: &str = "agents:definition/deferred-reviewer";

fn hold_first_agents_visit(
    h: &mut crate::testing::HostHarness,
    query: &str,
) -> std::sync::mpsc::Sender<Result<(), String>> {
    let definition = h.profile_dir().join("agents/deferred-reviewer");
    std::fs::create_dir_all(&definition).expect("create test agent directory");
    std::fs::write(definition.join("AGENT.md"), "Review the release.")
        .expect("write test agent prompt");
    std::fs::write(
            definition.join("settings.toml"),
            "[agent]\nid = 'deferred-reviewer'\ndisplay_name = 'Deferred Reviewer'\n[harness]\ncli = 'pi'\n",
        )
        .expect("write test agent settings");
    h.app.open_command_palette("");
    let release = h.app.hold_palette_agents_load();
    h.app
        .apply_palette_command(PickerCommand::SetStop(AGENTS_SOURCE));
    h.app.set_palette_query(query);
    h.run_frames(2);
    palette_test_log::take_activations();
    release
}

fn run_agents_logic_until(
    h: &mut crate::testing::HostHarness,
    finished: impl Fn(&PlexiApp) -> bool,
) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    while !finished(&h.app) {
        assert!(
            Instant::now() < deadline,
            "the Agents worker did not finish"
        );
        h.hidden_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
    h.run_hidden_frames(3);
}

#[test]
fn palette_agents_enter_waits_for_definition() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let release = hold_first_agents_visit(&mut h, "deferred-reviewer");

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    h.run_hidden_frames(3);
    assert!(h.app.command_palette_open());
    assert!(h.app.palette_agent_activation.is_none());
    assert!(palette_test_log::take_activations().is_empty());

    release.send(Ok(())).expect("release the Agents loader");
    run_agents_logic_until(&mut h, |app| {
        !app.command_palette_open() || app.palette_agents_load_thread().is_some()
    });
    assert_eq!(
        palette_test_log::take_activations(),
        [DEFERRED_AGENT],
        "deferred Enter must activate the definition exactly once after loading"
    );
    assert!(!h.app.command_palette_open());
    assert!(h.app.palette_agent_activation.is_none());
}

#[test]
fn palette_agents_cmd_enter_waits_for_definition_actions() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let release = hold_first_agents_visit(&mut h, "deferred-reviewer");

    h.press_key(egui::Key::Enter, egui::Modifiers::COMMAND);
    h.run_hidden_frames(3);
    let picker = h.app.host.picker(PickerId::Palette).expect("palette");
    assert_eq!(picker.actions_opening(), None);
    assert!(h.app.palette_agent_activation.is_none());
    assert!(palette_test_log::take_activations().is_empty());

    release.send(Ok(())).expect("release the Agents loader");
    run_agents_logic_until(&mut h, |app| app.palette_agents_load_thread().is_some());
    let picker = h.app.host.picker(PickerId::Palette).expect("palette");
    let opening = picker
        .actions_opening()
        .expect("deferred Cmd+Enter must open Actions after loading");
    assert_eq!(picker.selected().map(RowKey::as_str), Some(DEFERRED_AGENT));
    assert_eq!(picker.rows()[0].chips, ["not running"]);
    assert_eq!(
        picker.visible_actions(),
        [
            &RowAction {
                id: "focus",
                label: "Focus",
                chord: Some("Enter"),
            },
            &RowAction {
                id: "new-chat",
                label: "New chat",
                chord: None,
            },
        ]
    );
    assert!(palette_test_log::take_activations().is_empty());
    h.run_hidden_frames(3);
    assert_eq!(
        h.app
            .host
            .picker(PickerId::Palette)
            .expect("palette")
            .actions_opening(),
        Some(opening),
    );

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    h.run_hidden_frames(3);
    assert_eq!(palette_test_log::take_activations(), [DEFERRED_AGENT]);
    assert!(!h.app.command_palette_open());
    assert!(h.app.palette_agent_activation.is_none());
}

#[test]
fn palette_agents_failed_load_finishes_with_live_rows() {
    let mut h = crate::testing::HostHarness::new();
    h.app.notifications_enabled = true;
    let id = h.app.host.alloc_pane_id();
    let mut terminal = crate::host::pane::TerminalPane::fixture(
        id,
        h.app.ctx.clone(),
        h.app.pty_event_tx.clone(),
        egui_term::BackendSettings {
            shell: "/bin/sh".into(),
            ..Default::default()
        },
        14.0,
    )
    .expect("live agent fixture");
    terminal.agent_role = Some("live reviewer".into());
    terminal.agent_harness = Some("pi".into());
    let win = &mut h.app.windows[0];
    win.panes
        .insert(id, Pane::Terminal(Box::new(terminal)))
        .expect("insert live agent fixture");
    win.tree.root = Some(win.tree.tiles.insert_pane(id));
    let release = hold_first_agents_visit(&mut h, "");
    let picker = h.app.host.picker(PickerId::Palette).expect("palette");
    assert!(picker.is_partial(), "live rows are partial during the load");
    assert_eq!(picker.rows().len(), 1);

    release
        .send(Err("test load failure".into()))
        .expect("fail the Agents loader");
    run_agents_logic_until(&mut h, |app| {
        app.host
            .picker(PickerId::Palette)
            .is_some_and(|picker| !picker.is_loading())
    });
    let picker = h.app.host.picker(PickerId::Palette).expect("palette");
    assert_eq!(picker.rows().len(), 1);
    assert_eq!(
        picker.rows()[0].key,
        RowKey::new(AGENTS_SOURCE, &format!("pane/{id}"))
    );
    assert_eq!(
        h.app
            .pending_notifications
            .iter()
            .filter(|notice| notice.body == "test load failure")
            .count(),
        1,
        "the load failure is reported once"
    );
}

/// Sources run in \`App::logic\`: an edit only starts a new generation,
/// and a logic-only pass (a hidden window skips \`ui\`) answers it.
#[test]
fn palette_query_is_answered_in_logic_not_on_the_draw_path() {
    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    h.app.open_command_palette("");
    h.run_frames(1);
    h.app.set_palette_query("keyboard");
    let picker = |h: &crate::testing::HostHarness| {
        let picker = h.app.host.picker(PickerId::Palette).expect("palette");
        (
            picker.is_loading(),
            picker.rows().first().map(|row| row.title.clone()),
        )
    };
    assert!(picker(&h).0, "the edit ran no source on the draw path");
    h.hidden_frame();
    assert_eq!(
        picker(&h),
        (false, Some("Keyboard shortcuts".to_string())),
        "the logic pass answered the edited query"
    );
}
