use super::*;

fn palette_agent_fixture(
    h: &mut HostHarness,
    role: &str,
    interaction: u64,
    state_change: u64,
) -> u64 {
    palette_agent_fixture_running(h, role, interaction, state_change, Vec::new())
}

/// An agent pane whose shell runs `script` and then stays alive, after its
/// last line (`script-done`) reached the terminal.
fn palette_agent_printing(h: &mut HostHarness, role: &str, interaction: u64, script: &str) -> u64 {
    let args = vec![
        "-c".into(),
        format!("{script}; printf 'script-done\\n'; sleep 300"),
    ];
    let id = palette_agent_fixture_running(h, role, interaction, interaction, args);
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    loop {
        let printed = h.app.windows[0]
            .panes
            .get(&id)
            .and_then(|pane| pane.as_terminal())
            .is_some_and(|term| {
                term.backend
                    .capture_lines(usize::MAX)
                    .iter()
                    .any(|line| line.contains("script-done"))
            });
        if printed {
            return id;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent fixture {role} did not print its output"
        );
        h.run_hidden_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn palette_agent_fixture_running(
    h: &mut HostHarness,
    role: &str,
    interaction: u64,
    state_change: u64,
    args: Vec<String>,
) -> u64 {
    let id = h.app.host.alloc_pane_id();
    let mut terminal = crate::host::pane::TerminalPane::fixture(
        id,
        h.app.ctx.clone(),
        h.app.pty_event_tx.clone(),
        egui_term::BackendSettings {
            shell: "/bin/sh".into(),
            args,
            ..Default::default()
        },
        14.0,
    )
    .expect("agent terminal fixture");
    terminal.agent_harness = Some("codex".into());
    terminal.agent_role = Some(role.into());
    terminal.last_interaction_at = interaction;
    terminal.fleet_since = state_change;
    let win = &mut h.app.windows[0];
    win.panes
        .insert(id, crate::host::pane::Pane::Terminal(Box::new(terminal)))
        .unwrap();
    let tile = win.tree.tiles.insert_pane(id);
    if let Some(root) = win.tree.root {
        win.tree.root = Some(win.tree.tiles.insert_horizontal_tile(vec![root, tile]));
    } else {
        win.tree.root = Some(tile);
    }
    id
}

fn open_agents_stop(h: &mut HostHarness) {
    use plexi_host_model::picker::PickerCommand;
    h.app.open_command_palette("");
    h.app.apply_palette_command(PickerCommand::NextStop);
    h.app.apply_palette_command(PickerCommand::NextStop);
    h.app.refresh_command_palette();
}

#[test]
fn agents_sort_by_last_interaction_not_state_change() {
    let mut h = HostHarness::new();
    let recent = palette_agent_fixture(&mut h, "reviewer", 200, 10);
    palette_agent_fixture(&mut h, "builder", 100, 300);
    open_agents_stop(&mut h);
    assert_eq!(
        h.app.palette_selected_key(),
        Some(format!("agents:pane/{recent}"))
    );
}

#[test]
fn answer_opens_the_decision_overlay_and_never_resolves_in_the_palette() {
    use crate::broker::gate::{NeedsYouFile, NeedsYouKind, PermissionMonitor};
    use plexi_host_model::picker::PickerCommand;
    let mut h = HostHarness::new();
    let pane = palette_agent_fixture(&mut h, "reviewer", 200, 10);
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let ask = monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::PermissionRequest,
            actor: crate::broker::principal::RecordOwner::Host("palette-fixture".into()),
            resource: format!("pane:{pane}"),
            summary: "Approve the review?".into(),
            expires_at: None,
            run_tag: None,
        })
        .unwrap();
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    h.app
        .apply_palette_command(PickerCommand::Accept(None, Default::default()));
    h.app.refresh_command_palette();
    assert!(!h.app.command_palette_open());
    assert!(h.app.attention_queue.decision_overlay.is_some());
    assert!(monitor
        .host_records()
        .question(&ask)
        .unwrap()
        .resolution
        .is_none());
}

#[test]
fn agents_snapshot_loads_off_thread_and_arrives_through_logic() {
    let mut h = HostHarness::new();
    let pane = palette_agent_fixture(&mut h, "reviewer", 200, 10);
    let definition = h.profile_dir().join("agents").join("snapshot-builder");
    std::fs::create_dir_all(&definition).unwrap();
    std::fs::write(definition.join("AGENT.md"), "Build the fixture.\n").unwrap();
    std::fs::write(
        definition.join("settings.toml"),
        "[agent]\nid = \"snapshot-builder\"\ndisplay_name = \"Snapshot Builder\"\n\n[harness]\ncli = \"pi\"\n",
    )
    .unwrap();
    open_agents_stop(&mut h);
    let expected_key = Some(format!("agents:pane/{pane}"));
    assert_eq!(h.app.palette_selected_key(), expected_key);
    let loads_before_drain = h.app.palette_agents_load_count();
    let has_definition = |h: &HostHarness| {
        h.app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .unwrap()
            .rows()
            .iter()
            .any(|row| row.key.as_str() == "agents:definition/snapshot-builder")
    };
    let definition_before_drain = has_definition(&h);

    wait_for_palette_agents_load(&mut h);

    assert_ne!(
        h.app.palette_agents_load_thread().expect("loader thread"),
        std::thread::current().id(),
        "Agents disk load must run off the calling thread"
    );
    assert_eq!(
        loads_before_drain, 0,
        "the first refresh only starts the worker"
    );
    assert!(!definition_before_drain);
    assert!(
        has_definition(&h),
        "the worker's definition reached the picker"
    );
    assert_eq!(h.app.palette_selected_key(), expected_key);
}

fn wait_for_palette_agents_load(h: &mut HostHarness) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while h.app.palette_agents_load_count() == 0 && std::time::Instant::now() < deadline {
        h.run_hidden_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        h.app.palette_agents_load_count(),
        1,
        "snapshot drained through logic"
    );
}

fn palette_agent_order(h: &mut HostHarness, query: &str) -> Vec<String> {
    use plexi_host_model::picker::PickerCommand;
    h.app
        .apply_palette_command(PickerCommand::QueryEdited(query.into()));
    h.app.refresh_command_palette();
    h.app
        .host
        .picker(plexi_host_model::picker::PickerId::Palette)
        .unwrap()
        .rows()
        .iter()
        .map(|row| row.key.as_str().to_owned())
        .collect()
}

#[test]
fn agents_query_matches_what_the_agent_printed() {
    let mut h = HostHarness::new();
    let lead = palette_agent_printing(
        &mut h,
        "stint-lead",
        200,
        "printf 'Opened PR #3485 for review\\n'",
    );
    palette_agent_fixture(&mut h, "reviewer", 100, 10);
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    assert_eq!(
        palette_agent_order(&mut h, "3485"),
        [format!("agents:pane/{lead}")]
    );
    let picker = h
        .app
        .host
        .picker(plexi_host_model::picker::PickerId::Palette)
        .unwrap();
    let preview = picker.selected_row().unwrap().inline_preview.clone();
    assert!(
        matches!(&preview, Some(plexi_host_model::picker::PreviewBody::Text { text, .. }) if text.contains("Opened PR #3485")),
        "the preview shows the matched line: {preview:?}"
    );
}

#[test]
fn agents_name_match_ranks_above_printed_match() {
    let mut h = HostHarness::new();
    let named = palette_agent_fixture(&mut h, "pr-3485-lead", 100, 10);
    let printed = palette_agent_printing(&mut h, "builder", 300, "printf 'PR #3485\\n'");
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    assert_eq!(
        palette_agent_order(&mut h, "3485"),
        [
            format!("agents:pane/{named}"),
            format!("agents:pane/{printed}")
        ]
    );
}

#[test]
fn agents_more_printed_rows_rank_first() {
    let mut h = HostHarness::new();
    let once = palette_agent_printing(&mut h, "builder", 300, "printf 'PR #3485\\n'");
    let often = palette_agent_printing(
        &mut h,
        "planner",
        100,
        "printf 'PR #3485\\nmerged 3485\\nnothing\\n3485 closed\\n'",
    );
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    assert_eq!(
        palette_agent_order(&mut h, "3485"),
        [
            format!("agents:pane/{often}"),
            format!("agents:pane/{once}")
        ]
    );
}

#[test]
fn agents_query_never_takes_the_terminal_lock() {
    let mut h = HostHarness::new();
    let lead = palette_agent_printing(&mut h, "stint-lead", 200, "printf 'PR #3485\\n'");
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    let copies = h.app.palette_agents_terminal_copies();
    assert_eq!(copies, 1, "the snapshot copied the live pane's text once");
    for query in ["3", "34", "348", "3485", "", "missing", "3485"] {
        palette_agent_order(&mut h, query);
        assert_eq!(
            h.app.palette_agents_terminal_copies(),
            copies,
            "query {query:?} read the terminal"
        );
    }
    assert_eq!(
        palette_agent_order(&mut h, "3485"),
        [format!("agents:pane/{lead}")]
    );
}

#[test]
fn agents_source_does_not_read_disk_per_query() {
    use plexi_host_model::picker::PickerCommand;
    let mut h = HostHarness::new();
    let pane = palette_agent_fixture(&mut h, "reviewer", 200, 10);
    open_agents_stop(&mut h);
    wait_for_palette_agents_load(&mut h);
    for query in ["rev", "review", "", "missing"] {
        h.app
            .apply_palette_command(PickerCommand::QueryEdited(query.into()));
        h.app.refresh_command_palette();
        assert_eq!(h.app.palette_agents_load_count(), 1);
    }
    use crate::broker::gate::{NeedsYouFile, NeedsYouKind, PermissionMonitor};
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::PermissionRequest,
            actor: crate::broker::principal::RecordOwner::Host("palette-fixture".into()),
            resource: format!("pane:{pane}"),
            summary: "New approval".into(),
            expires_at: None,
            run_tag: None,
        })
        .unwrap();
    h.app
        .apply_palette_command(PickerCommand::QueryEdited("reviewer".into()));
    h.app.refresh_command_palette();
    assert_eq!(h.app.palette_agents_load_count(), 1);
    let picker = h
        .app
        .host
        .picker(plexi_host_model::picker::PickerId::Palette)
        .unwrap();
    assert_eq!(picker.selected_row().unwrap().actions[0].id, "answer");
}
