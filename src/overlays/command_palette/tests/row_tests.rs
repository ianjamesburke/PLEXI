use super::*;

#[test]
fn plugin_metadata_chips_add_workspace_scope_without_secondary_text() {
    assert_eq!(plugin_metadata_chips(false), &["view"]);
    assert_eq!(plugin_metadata_chips(true), &["view", "ws"]);
}

#[test]
fn palette_command_aliases_match_starter_synonyms() {
    assert_eq!(
        palette_command_matches("shell"),
        vec![
            crate::host::keys::Action::SplitRight,
            crate::host::keys::Action::SplitDown,
        ]
    );
    assert_eq!(
        palette_command_matches("console"),
        vec![
            crate::host::keys::Action::SplitRight,
            crate::host::keys::Action::SplitDown,
        ]
    );
    assert_eq!(
        palette_command_matches("hsplit"),
        vec![crate::host::keys::Action::SplitDown]
    );
    let config = palette_command_matches("config");
    for action in [
        PaletteCommand::OpenGlobalConfig,
        PaletteCommand::OpenWorkspaceConfig,
        PaletteCommand::ReloadConfig,
        PaletteCommand::OpenConfig,
    ] {
        assert!(config.contains(&action));
    }
    assert_eq!(
        palette_command_matches("notification"),
        vec![crate::host::keys::Action::ToggleAttentionQueue]
    );
    assert_eq!(
        palette_command_matches("picker"),
        vec![crate::host::keys::Action::OpenNotesPicker]
    );
    assert_eq!(
        palette_command_matches("scratchpad"),
        vec![crate::host::keys::Action::OpenScratchpad]
    );
    assert_eq!(
        palette_command_matches("scratch pad"),
        vec![crate::host::keys::Action::OpenScratchpad]
    );
}

/// The native file surface is reachable from Cmd+P like every other host
/// action: the registry must carry a File Explorer entry whose aliases
/// cover the words a user types, and its shortcut label must follow the
/// configured binding (never a hardcoded chord).
#[test]
fn palette_registers_file_explorer_with_search_aliases_and_configured_shortcut() {
    use crate::host::keys::{Action, KeyBindings};
    let command = Action::OpenFileBrowser;

    for query in [
        "file explorer",
        "file browser",
        "file",
        "browse",
        "directory",
        "tree",
        "open",
    ] {
        assert!(
            palette_command_matches(query).contains(&command),
            "palette search '{query}' must surface File Explorer"
        );
    }

    let entry = palette_commands()
        .find(|entry| entry.command == command)
        .expect("File Explorer must be registered");
    assert_eq!(entry.name, "File Explorer");

    let mut bindings = KeyBindings::default();
    assert_eq!(
        palette_host_binding(&bindings, &command),
        Some(bindings.open_file_browser),
        "File Explorer must show its configured shortcut"
    );

    // A user override renders the override, not the default chord.
    bindings.open_file_browser = (
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::F,
    );
    let overridden = palette_host_binding(&bindings, &command)
        .expect("overridden binding must still render a label");
    assert_eq!(overridden, bindings.open_file_browser);
    assert_eq!(
        shortcut_label(overridden),
        shortcut_label(bindings.open_file_browser)
    );
}

#[test]
fn empty_palette_puts_commands_after_apps() {
    let entries = vec![
        test_command_entry(
            PaletteCommand::OpenConfig,
            "Open config",
            "Edit config",
            "open config",
            "cmd",
        ),
        test_app_entry("balls", "Balls", "Demo", "balls demo"),
        PaletteEntry::Context {
            target: PaletteFocusTarget {
                context_id: 1,
                window_id: 1,
                pane_id: None,
            },
            name: "Workspace".to_string(),
            workspace_name: String::new(),
            metadata_chips: vec!["ctx"],
            pane_pips: None,
            search_text: "workspace".to_string(),
        },
    ];

    let entries = ranked(entries, "");

    assert_eq!(row_kind(&entries[0]), "focus");
    assert_eq!(row_kind(&entries[1]), "view");
    assert_eq!(row_kind(&entries[2]), "cmd");
}

#[test]
fn parked_and_windowless_context_entries_remain_searchable() {
    let parked = PaletteEntry::Context {
        target: PaletteFocusTarget {
            context_id: 7,
            window_id: 70,
            pane_id: None,
        },
        name: "parked release work".to_string(),
        workspace_name: "Parked".to_string(),
        metadata_chips: vec!["ctx", "parked"],
        pane_pips: None,
        search_text: "parked release work".to_string(),
    };
    let unavailable = PaletteEntry::UnavailableContext {
        name: "parked without window".to_string(),
        search_text: "parked without window unavailable".to_string(),
    };

    assert!(parked.matches_query("release"));
    assert!(unavailable.matches_query("window"));
    assert_eq!(parked.group().1, 0);
    assert_eq!(unavailable.group().1, 0);
}

/// The results painter prints CONTEXTS when the row group changes to it,
/// so every Context row must land in one contiguous leading block on an
/// empty query, and no CONTEXTS group exists without a Context row.
#[test]
fn contexts_header_shows_once_for_a_leading_context_block_and_never_without_one() {
    let with_contexts = vec![
        test_app_entry("balls", "Balls", "Demo", "balls demo"),
        PaletteEntry::Context {
            target: PaletteFocusTarget {
                context_id: 1,
                window_id: 1,
                pane_id: None,
            },
            name: "Workspace A".to_string(),
            workspace_name: String::new(),
            metadata_chips: vec!["ctx"],
            pane_pips: None,
            search_text: "workspace a".to_string(),
        },
        PaletteEntry::Context {
            target: PaletteFocusTarget {
                context_id: 2,
                window_id: 2,
                pane_id: None,
            },
            name: "Workspace B".to_string(),
            workspace_name: String::new(),
            metadata_chips: vec!["ctx"],
            pane_pips: None,
            search_text: "workspace b".to_string(),
        },
    ];
    let with_contexts = ranked(with_contexts, "");

    // Both Context rows land in one leading block under one header.
    assert_eq!(row_kind(&with_contexts[0]), "focus");
    assert_eq!(row_kind(&with_contexts[1]), "focus");
    assert_eq!(row_kind(&with_contexts[2]), "view");

    let without_contexts = vec![test_app_entry("balls", "Balls", "Demo", "balls demo")];
    assert!(
        !ranked(without_contexts, "")
            .iter()
            .any(|row| row.group == "CONTEXTS"),
        "no Context row means CONTEXTS never renders"
    );
}

/// Rank `entries` through the picker reducer exactly as the Commands
/// stop does, and return the rows in display order.
fn ranked(entries: Vec<PaletteEntry>, query: &str) -> Vec<PickerRow> {
    ranked_state(entries, query).rows().to_vec()
}

fn ranked_state(
    entries: Vec<PaletteEntry>,
    query: &str,
) -> PickerState<crate::host::context::PaneCwd> {
    let mut state = PickerState::new(PALETTE_STOPS);
    state.apply(PickerCommand::Open {
        stop: PALETTE_STOPS[0].id,
        query: query.to_string(),
    });
    answer(&mut state, entries, query);
    state
}

fn answer(
    state: &mut PickerState<crate::host::context::PaneCwd>,
    entries: Vec<PaletteEntry>,
    query: &str,
) {
    let normalized = normalized_palette_query(query);
    let rows = entries
        .into_iter()
        .map(|entry| entry.into_row(&normalized, None).0)
        .collect();
    let generation = state.generation();
    state.apply(PickerCommand::Rows {
        generation,
        rows,
        coverage: plexi_host_model::picker::Coverage::Complete,
    });
}

/// The row's kind, the stable id up to its first \`/\`.
fn row_kind(row: &PickerRow) -> &str {
    row.key.stable_id().split('/').next().unwrap_or_default()
}

/// Click a listed row of the open palette, the pointer's path to
/// activation.
pub(super) fn click_row(h: &mut crate::testing::HostHarness, id: CommandRowId) {
    // Rows are answered on the next logic pass.
    h.run_frames(1);
    let key = id.key();
    assert!(
        h.app
            .host
            .picker(PickerId::Palette)
            .is_some_and(|picker| picker.rows().iter().any(|row| row.key == key)),
        "{id:?} must be listed in the open palette"
    );
    let stamp = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker")
        .rows_stamp();
    h.app.apply_palette_command(PickerCommand::Click(
        plexi_host_model::picker::Hit { stamp, key },
        Default::default(),
    ));
}

/// The results painter prints a section header each time the group
/// changes, so a group split into two runs would attach its later rows
/// to another group's header. Returns the group of each run.
fn palette_group_runs(rows: &[PickerRow]) -> Vec<u32> {
    let mut runs: Vec<u32> = Vec::new();
    for row in rows {
        if runs.last() != Some(&row.group_rank) {
            runs.push(row.group_rank);
        }
    }
    runs
}

fn assert_each_group_is_one_run(rows: &[PickerRow]) {
    let runs = palette_group_runs(rows);
    let mut seen = runs.clone();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen.len(),
        runs.len(),
        "every palette group must render as one contiguous run under its header, got runs {runs:?}"
    );
}

fn todo_view_entry() -> PaletteEntry {
    // A Todo-style description that mentions a file, which
    // is incidental to a "file" query.
    let description = "Context-scoped todo list, backed by a markdown checklist file a human or agent can edit directly.";
    test_app_entry(
        "todo",
        "Todo",
        description,
        &searchable_text(&["Todo", "todo", description]),
    )
}

fn registered_command_entry(command: PaletteCommand) -> PaletteEntry {
    let entry = palette_commands()
        .find(|entry| entry.command == command)
        .expect("palette command must be registered");
    PaletteEntry::Command(entry.into(), vec!["cmd"])
}

fn file_explorer_command() -> PaletteCommand {
    crate::host::keys::Action::OpenFileBrowser
}

#[test]
fn typed_query_selects_direct_title_match_above_incidental_description_match_across_groups() {
    for query in ["file", "file explorer"] {
        let state = ranked_state(
            vec![
                todo_view_entry(),
                registered_command_entry(file_explorer_command()),
            ],
            query,
        );
        let rows = state.rows();
        assert_eq!(
            rows[0].key,
            CommandRowId::Command(file_explorer_command()).key(),
            "query {query:?} must rank File Explorer's title match first"
        );
        // A fresh query selects the first displayed row, and Enter acts on it.
        assert_eq!(state.selected(), Some(&rows[0].key));
        assert_each_group_is_one_run(rows);
    }

    // Description-only discovery survives: Todo still matches "file",
    // just below the direct title match.
    let todo = todo_view_entry();
    assert!(todo.matches_query("file"));
    let rows = ranked(
        vec![todo, registered_command_entry(file_explorer_command())],
        "file",
    );
    assert_eq!(rows[1].key, test_app_row_id("todo").key());
}

#[test]
fn typed_palette_query_keeps_groups_contiguous_for_their_headers() {
    let view =
        |id: &str, name: &str, search_text: &str| test_app_entry(id, name, "Demo", search_text);
    let entries = vec![
        // Weak app: "open" only in its description text.
        view("viewer", "Viewer", "viewer demo open anything"),
        test_command_entry(
            PaletteCommand::OpenConfig,
            "Open config",
            "Edit config",
            "open config settings preferences",
            "cmd",
        ),
        // Second app: mid-word title substring, weaker than the
        // command's title prefix but stronger than any description hit.
        view("reopen", "Reopen", "reopen demo"),
        test_command_entry(
            PaletteCommand::OpenQuickNote,
            "Quick Note",
            "Capture a note",
            "quick note capture open inbox",
            "cmd",
        ),
    ];

    let entries = ranked(entries, "open");

    // The group holding the strongest match leads; each group stays one
    // run, so every header sits above its own rows.
    assert_each_group_is_one_run(&entries);
    assert_eq!(palette_group_runs(&entries), vec![4, 3]);
    assert_eq!(entries[0].title, "Open config");
    assert_eq!(entries[1].title, "Quick Note");
    assert_eq!(entries[2].title, "Reopen");
    assert_eq!(entries[3].title, "Viewer");
}

#[test]
fn typed_query_with_equal_relevance_keeps_default_group_order() {
    let entries = vec![
        test_command_entry(
            PaletteCommand::OpenChangelog,
            "Changelog",
            "Show what changed",
            "changelog",
            "cmd",
        ),
        test_app_entry("changelog", "Changelog", "Demo", "changelog"),
    ];

    let entries = ranked(entries, "changelog");

    assert_eq!(row_kind(&entries[0]), "view");
    assert_eq!(row_kind(&entries[1]), "cmd");
}

#[test]
fn palette_selection_follows_its_target_when_relevance_reorders_groups() {
    let mut state = ranked_state(
        vec![
            todo_view_entry(),
            registered_command_entry(file_explorer_command()),
        ],
        "file",
    );
    // The user moves to the incidental Todo row.
    state.apply(PickerCommand::Move(plexi_host_model::picker::Step::Down));
    // A rebuild with the same query, collected in a different order.
    answer(
        &mut state,
        vec![
            registered_command_entry(file_explorer_command()),
            todo_view_entry(),
        ],
        "file",
    );
    let selected = state.selected().expect("selection kept");
    assert_eq!(*selected, test_app_row_id("todo").key());
}

#[test]
fn empty_palette_puts_user_commands_below_host_commands() {
    let entries = vec![
        test_command_entry(
            PaletteCommand::RunUserCommand(
                "build".into(),
                Some(crate::cli::UserCommandScope::Workspace),
            ),
            "build",
            "cargo build",
            "build cargo build run workspace ws",
            "run",
        ),
        test_command_entry(
            PaletteCommand::OpenConfig,
            "Open config",
            "Edit config",
            "open config",
            "cmd",
        ),
        test_app_entry("balls", "Balls", "Demo", "balls demo"),
    ];

    let entries = ranked(entries, "");

    assert_eq!(row_kind(&entries[0]), "view");
    assert_eq!(row_kind(&entries[1]), "cmd");
    assert_eq!(row_kind(&entries[2]), "run");
}

#[test]
fn typed_query_surfaces_user_command_by_name() {
    let entries = vec![
        test_app_entry("fastest", "Fastest", "Demo", "fastest demo loader"),
        test_command_entry(
            PaletteCommand::RunUserCommand(
                "test".into(),
                Some(crate::cli::UserCommandScope::Workspace),
            ),
            "test",
            "cargo test",
            "test cargo test run workspace ws",
            "run",
        ),
    ];

    // The exact-name user command outranks the app's mid-word substring,
    // so its group leads; each group stays one contiguous run.
    let entries = ranked(entries, "test");
    assert_eq!(row_kind(&entries[0]), "run");
    assert_eq!(row_kind(&entries[1]), "view");
}

#[test]
fn inactive_context_name_query_stays_collapsed_but_pane_name_pierces() {
    assert!(
        !inactive_pane_matches_query("build log", "squad-alpha"),
        "a context-name match must leave its inactive context collapsed"
    );
    assert!(inactive_pane_matches_query("build log", "build log"));
}

#[test]
fn palette_query_trims_outer_whitespace() {
    assert_eq!(normalized_palette_query("  Blocked  "), "blocked");
}

#[test]
fn palette_exposes_review_notifications() {
    assert_eq!(
        palette_command_matches("review notifications"),
        vec![crate::host::keys::Action::ToggleAttentionQueue]
    );
}

#[test]
fn palette_exposes_open_secrets() {
    assert_eq!(
        palette_command_matches("open secrets"),
        vec![crate::host::keys::Action::OpenSecretsManager]
    );
    assert_eq!(
        palette_host_binding(
            &crate::host::keys::KeyBindings::default(),
            &crate::host::keys::Action::OpenSecretsManager
        ),
        Some(crate::host::keys::KeyBindings::default().open_secrets_manager)
    );
}

/// Every row kind has its own key, and the Commands answer maps each key
/// to the owned target activation runs.
#[test]
fn command_row_keys_are_distinct_and_answer_their_targets() {
    let ids = [
        CommandRowId::Command(file_explorer_command()),
        CommandRowId::Command(PaletteCommand::StatePreset("okabe-ito")),
        CommandRowId::Focus(PaletteFocusTarget {
            context_id: 7,
            window_id: 70,
            pane_id: Some(42),
        }),
        CommandRowId::Focus(PaletteFocusTarget {
            context_id: 7,
            window_id: 70,
            pane_id: None,
        }),
        CommandRowId::Unavailable("parked/work".into()),
        test_app_row_id("todo"),
        CommandRowId::Command(PaletteCommand::OpenAssistant),
        CommandRowId::Note(std::path::PathBuf::from("/tmp/notes/a:b.md")),
        CommandRowId::Command(PaletteCommand::RunUserCommand(
            "deploy/all".into(),
            Some(crate::cli::UserCommandScope::Global),
        )),
        CommandRowId::UpdateReady("0.5.1".into()),
    ];
    let keys: std::collections::HashSet<_> = ids.iter().map(CommandRowId::key).collect();
    assert_eq!(keys.len(), ids.len());

    let mut h = crate::testing::HostHarness::new();
    h.add_test_pane();
    let note = std::path::PathBuf::from("/tmp/notes/a:b.md");
    h.app.palette_notes = vec![note_entry(note.clone())];
    h.app.open_command_palette("");
    h.run_frames(1);
    let answer = h.app.palette_answer.as_ref().expect("an installed answer");
    let rows = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette")
        .rows();
    assert!(rows.iter().all(|row| answer.targets.contains_key(&row.key)));
    assert_eq!(
        answer.targets.get(&CommandRowId::Note(note.clone()).key()),
        Some(&PaletteTarget::Command(CommandRowId::Note(note)))
    );
}

fn note_entry(path: std::path::PathBuf) -> crate::notes::NotePickerEntry {
    crate::notes::NotePickerEntry {
        title: path.display().to_string(),
        path,
        preview: String::new(),
        search_text: String::new(),
        tier_label: None,
        modified: None,
    }
}

/// Round 1 and 2: a note key is the native path, never its display.
/// `n\xff.md` and the literal `n\u{FFFD}.md` display the same and are two
/// keys. Restoring a `display()`-based key fails this.
#[cfg(unix)]
#[test]
fn note_keys_never_collide_on_display_lossy_paths() {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/notes/n\xff.md"));
    let lossy = std::path::PathBuf::from("/tmp/notes/n\u{FFFD}.md");
    assert_eq!(raw.display().to_string(), lossy.display().to_string());
    assert_ne!(
        CommandRowId::Note(raw).key(),
        CommandRowId::Note(lossy).key()
    );
}

#[test]
fn palette_command_names_are_unique_row_ids() {
    let mut names: Vec<_> = palette_commands().map(|entry| entry.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), palette_commands().count());
}

#[test]
fn shell_single_quote_escapes_embedded_quotes() {
    assert_eq!(shell_single_quote("test"), "'test'");
    assert_eq!(shell_single_quote("my command"), "'my command'");
    assert_eq!(shell_single_quote("it's"), r"'it'\''s'");
}

#[test]
fn palette_pips_include_the_focused_pane() {
    let win = test_window(1, 1, 0, 0, &[10, 20, 30], 1);
    let context_active_window = std::collections::HashMap::from([(1, 1)]);
    let windows = vec![win];
    let pips = palette_pips_for_context(&windows, &context_active_window, 1, None);

    assert_eq!(
        pips,
        Some(ListRowPips {
            count: 3,
            focused_idx: Some(1),
            activities: vec![None, None, None],
            static_health_pips: Vec::new(),
        })
    );
}

#[test]
fn palette_pips_cover_every_window_in_the_context() {
    let first = test_window(1, 1, 0, 0, &[10, 20, 30], 0);
    let second = test_window(1, 2, 1, 0, &[40, 50, 60], 2);
    let context_active_window = std::collections::HashMap::from([(1, 2)]);
    let windows = vec![first, second];
    let pips = palette_pips_for_context(&windows, &context_active_window, 1, None);

    assert_eq!(
        pips,
        Some(ListRowPips {
            count: 6,
            focused_idx: Some(5),
            activities: vec![None, None, None, None, None, None],
            static_health_pips: Vec::new(),
        })
    );
}

pub(super) fn test_pane(id: u64) -> Pane {
    Pane::Portal(Box::new(PortalPane {
        pane_id: id,
        target_context_id: id + 1000,
        context_state: None,
    }))
}

#[test]
fn pane_rows_unpack_each_pane_with_a_single_pip() {
    let win = test_window(1, 1, 0, 0, &[10, 20, 30], 1);
    let context_active_window = std::collections::HashMap::from([(1, 1)]);
    let windows = vec![win];
    let names = vec![(1010, "child-a".to_string())];

    let rows =
        palette_pane_rows_for_context(&windows, &context_active_window, &names, 1, 999, None, &[]);

    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row.pips.count, 1);
        assert_eq!(row.chip, "ctx"); // test panes are portals
    }
    // Portal target 1010 resolves to its context name; unknown targets fall back.
    assert_eq!(rows[0].name, "child-a");
    assert_eq!(rows[1].name, "sub-context");
    // Focused pane (idx 1) carries the focus pip.
    assert_eq!(rows[0].pips.focused_idx, None);
    assert_eq!(rows[1].pips.focused_idx, Some(0));
}

#[test]
fn pane_rows_cover_every_window_in_the_context() {
    // Regression: panes must unpack from ALL windows of a context, not
    // just the first one.
    let first = test_window(1, 1, 0, 0, &[10], 0);
    let second = test_window(1, 2, 1, 0, &[40, 50], 1);
    let context_active_window = std::collections::HashMap::from([(1, 2)]);
    let windows = vec![first, second];

    let rows =
        palette_pane_rows_for_context(&windows, &context_active_window, &[], 1, 999, None, &[]);

    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter().map(|r| r.window_id).collect::<Vec<_>>(),
        vec![1, 2, 2]
    );
    assert_eq!(
        rows.iter().map(|r| r.pane_id).collect::<Vec<_>>(),
        vec![10, 40, 50]
    );
    // Focus follows the context's active window (window 2, pane 50).
    assert_eq!(rows[2].pips.focused_idx, Some(0));
    assert_eq!(rows[0].pips.focused_idx, None);
}

#[test]
fn pane_rows_sort_current_focus_then_reverse_history_before_spatial_fallback() {
    let win = test_window(1, 1, 0, 0, &[10, 20, 30], 0);
    let current_tile = win.focused_pane.expect("focused tile");
    let older_tile = win.tree.tiles.find_pane(&20).expect("older tile");
    let newer_tile = win.tree.tiles.find_pane(&30).expect("newer tile");
    let context_active_window = std::collections::HashMap::from([(1, 1)]);
    let windows = vec![win];

    let rows = palette_pane_rows_for_context(
        &windows,
        &context_active_window,
        &[],
        1,
        1,
        Some(current_tile),
        &[(1, older_tile), (1, newer_tile)],
    );

    assert_eq!(
        rows.iter().map(|r| r.pane_id).collect::<Vec<_>>(),
        vec![10, 30, 20]
    );
}

#[test]
fn pane_row_identity_chips_apps_and_text_editors() {
    use crate::app::permissions::PluginPermissions;
    use crate::host::pane::{ViewPane, ViewRuntime};

    let make_app = |manifest_id: &str, name: &str| {
        Pane::View(Box::new(ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: 99,
            runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
                std::env::temp_dir(),
            ))),
            workspace_root: std::env::temp_dir(),
            permissions: PluginPermissions::builtin(),
            manifest_id: manifest_id.to_string(),
            name: name.to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        }))
    };

    let (name, chip) = pane_row_identity(&make_app("notes", "My Notes"), &[]);
    assert_eq!((name.as_str(), chip), ("My Notes", "view"));

    let (name, chip) = pane_row_identity(&make_app("text-editor", "todo.md"), &[]);
    assert_eq!((name.as_str(), chip), ("todo.md", "text"));

    // Empty pane name falls back to the runtime display name.
    let (name, _) = pane_row_identity(&make_app("notes", ""), &[]);
    assert!(!name.is_empty());

    // User-renamed view pane uses the assigned name in palette search.
    let (name, chip) = pane_row_identity(&make_app("assistant", "chad"), &[]);
    assert_eq!((name.as_str(), chip), ("chad", "view"));
    let search = searchable_text(&[name.as_str(), "work"]);
    assert!(
        search.contains("chad"),
        "renamed pane title must appear in palette search_text; got: {search:?}"
    );
}
