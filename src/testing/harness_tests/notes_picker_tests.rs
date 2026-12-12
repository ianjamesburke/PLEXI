use super::*;

#[test]
fn notes_picker_tab_filters_current_project_and_restores_all() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.app.open_notes_picker();
    let mk = |title: &str, label: Option<&str>, seconds| crate::notes::NotePickerEntry {
        path: std::path::PathBuf::from(format!("/test/{title}.md")),
        title: title.to_string(),
        preview: String::new(),
        search_text: title.to_string(),
        tier_label: label.map(str::to_string),
        modified: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
    };
    h.app.notes_picker_entries = vec![
        mk("project", None, 1),
        mk("global", Some("global"), 2),
        mk("nested", Some("nested"), 3),
    ];
    let root = std::path::Path::new("/test/project");
    let global = std::path::Path::new("/test/global-notes");
    let chip = |entry| crate::overlays::notes_picker::notes_picker_chip_label(entry, root, global);
    assert_eq!(chip(&h.app.notes_picker_entries[0]), "project");
    assert_eq!(chip(&h.app.notes_picker_entries[1]), "global");
    assert_eq!(chip(&h.app.notes_picker_entries[2]), "nested");
    assert_eq!(h.app.notes_picker_filtered(), [2, 1, 0]);
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    assert!(h.app.notes_picker_current_project_only);
    assert_eq!(h.app.notes_picker_filtered(), [0]);
    h.app.notes_picker_query = "global".into();
    assert!(h.app.notes_picker_filtered().is_empty());
    h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    assert!(!h.app.notes_picker_current_project_only);
    assert_eq!(h.app.notes_picker_filtered(), [1]);
}

#[test]
fn notes_picker_invocation_shortcut_toggles_and_preserves_notes() {
    use crate::app::input_owner::{InputOwner, OverlaySurface};
    use crate::app::FocusKind;

    for (query, key) in [
        ("", egui::Key::O),
        ("search", egui::Key::O),
        ("search", egui::Key::F8),
    ] {
        let mut h = HostHarness::new();
        h.app.key_bindings.open_notes_picker = (egui::Modifiers::COMMAND, key);
        h.app.binding_table = crate::host::keys::build_binding_table(&h.app.key_bindings);
        let pane = h.add_test_pane();
        h.focus_pane(pane);
        h.run_frames(1);
        let ctx = h.app.ctx.clone();
        let dir = tempfile::tempdir().expect("note directory");
        let path = dir.path().join("note.md");
        std::fs::write(&path, "original note").expect("seed note");

        h.press_key(key, egui::Modifiers::COMMAND);
        assert_eq!(
            h.app
                .focus_stack
                .kinds()
                .filter(|k| *k == FocusKind::NotesPicker)
                .count(),
            1
        );
        assert_eq!(
            h.app.input_owner(&ctx),
            InputOwner::Overlay(OverlaySurface::Layer(FocusKind::NotesPicker))
        );
        h.frame(egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        });
        h.app.notes_picker_query = query.into();
        h.press_key(key, egui::Modifiers::COMMAND);
        assert!(
            !h.app.focus_stack.contains(&FocusKind::NotesPicker),
            "second shortcut must close picker for query={query:?}"
        );
        assert_eq!(h.app.input_owner(&ctx), InputOwner::Pane(pane));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original note");
        assert!(h.app.claimed_host_key_releases.contains(&key));
        h.frame(egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        });
        assert!(!h.app.claimed_host_key_releases.contains(&key));
    }
}

#[test]
fn notes_picker_copy_closes_and_restores_pane_input_owner() {
    use crate::app::input_owner::{InputOwner, OverlaySurface};
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(1);

    let ctx = h.app.ctx.clone();
    assert_eq!(h.app.input_owner(&ctx), InputOwner::Pane(pane));

    let note_path =
        std::env::temp_dir().join(format!("plexi-harness-copy-note-{}.md", std::process::id()));
    std::fs::write(&note_path, "harness note text").expect("seed note");
    h.app.notes_picker_entries = vec![crate::notes::NotePickerEntry {
        title: "harness note".to_string(),
        preview: "harness note text".to_string(),
        search_text: "harness note".to_string(),
        path: note_path.clone(),
        tier_label: None,
        modified: None,
    }];
    h.app.notes_picker_selected = 0;
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(1);

    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Overlay(OverlaySurface::Layer(crate::app::FocusKind::NotesPicker)),
        "notes picker owns input when open"
    );

    let mut input = egui::RawInput::default();
    input.events.push(egui::Event::Key {
        key: egui::Key::C,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    });
    h.frame(input);

    assert!(
        !h.app
            .focus_stack
            .contains(&crate::app::FocusKind::NotesPicker),
        "notes picker must close after Cmd+C"
    );
    assert_eq!(
        h.app.input_owner(&ctx),
        InputOwner::Pane(pane),
        "focus must return to originating pane"
    );
    let copied = pump_notes_until(&mut h, "copy reaches the clipboard", |h| {
        h.app.notes_picker_last_copied.is_some()
    });
    assert_eq!(
        copied,
        vec!["harness note text".to_string()],
        "clipboard command must receive full note contents"
    );
    let _ = std::fs::remove_file(&note_path);
}

#[test]
fn notes_picker_delete_immediately_removes_index_entry_and_cmd_z_restores() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    std::fs::write(&path, b"original\nbytes\n").unwrap();
    h.app.notes_picker_entries = vec![crate::notes::NotePickerEntry {
        title: "note".into(),
        preview: "original".into(),
        search_text: "note".into(),
        path: path.clone(),
        tier_label: None,
        modified: None,
    }];
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(1);
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    assert!(
        !path.exists(),
        "delete must immediately move the note to trash"
    );
    assert!(h.app.notes_picker_entries.is_empty());
    h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
    assert_eq!(h.app.notes_picker_entries[0].path, path);
}

fn notes_delete_fixture(h: &mut HostHarness, dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("note.md");
    std::fs::write(&path, b"original\nbytes\n").unwrap();
    h.app.notes_picker_entries = vec![crate::notes::NotePickerEntry {
        title: "note".into(),
        preview: "original".into(),
        search_text: "note".into(),
        path: path.clone(),
        tier_label: None,
        modified: None,
    }];
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(2);
    path
}

#[test]
fn notes_picker_dirty_editor_refuses_delete_and_cut() {
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let pane = open_gate_note(&mut h, dir.path(), "saved note");
    h.text_editor_mut(pane).test_set_unsaved("unsaved draft");
    let path = dir.path().join("gate-note.md");
    h.app.notes_picker_entries = vec![crate::notes::NotePickerEntry {
        title: "gate note".into(),
        preview: "saved note".into(),
        search_text: "gate".into(),
        path: path.clone(),
        tier_label: None,
        modified: None,
    }];
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(2);
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    assert!(path.exists());
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert!(h
        .app
        .notes_picker_status
        .as_deref()
        .unwrap()
        .contains("unsaved edits"));
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert!(path.exists());
    assert!(h.app.notes_picker_last_copied.is_none());
    assert!(h
        .app
        .notes_picker_status
        .as_deref()
        .unwrap()
        .contains("unsaved edits"));
    assert!(
        h.app
            .focus_stack
            .contains(&crate::app::FocusKind::NotesPicker),
        "a refused cut keeps the picker open with its message"
    );
}

/// Pump frames until `done` holds, returning every clipboard write egui was
/// handed on the way. The notes picker finishes copy and cut off the UI
/// thread, so their effects land on a later frame than the key press.
fn pump_notes_until(
    h: &mut HostHarness,
    what: &str,
    done: impl Fn(&HostHarness) -> bool,
) -> Vec<String> {
    pump_notes_frames(h, what, done, |h| {
        h.run_frames(1);
    })
}

fn finish_hidden_cut(h: &mut HostHarness) -> Vec<String> {
    pump_notes_frames(
        h,
        "cut finishes without App::ui",
        |h| h.app.notes_clip_jobs.is_empty(),
        |h| {
            assert!(!eframe::App::wants_hidden_ui_pass(&h.app));
            h.hidden_frame();
        },
    )
}

fn pump_notes_frames(
    h: &mut HostHarness,
    what: &str,
    done: impl Fn(&HostHarness) -> bool,
    frame: impl Fn(&mut HostHarness),
) -> Vec<String> {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    let mut copied = Vec::new();
    loop {
        frame(h);
        copied.extend(
            h.last_platform_output
                .commands
                .iter()
                .filter_map(|command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                }),
        );
        if done(h) {
            return copied;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "notes picker background work did not finish: {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn notes_picker_cut_closes_at_once_then_copies_and_trashes_in_background() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert!(
        !h.app
            .focus_stack
            .contains(&crate::app::FocusKind::NotesPicker),
        "Cmd+X must close the picker in the frame it is pressed"
    );
    assert!(
        path.exists() && h.app.notes_picker_last_copied.is_none(),
        "copy and trash finish off the UI thread, after the picker is gone"
    );

    let copied = pump_notes_until(&mut h, "cut trashes the note", |h| {
        !path.exists() && h.app.notes_picker_undo.is_some()
    });
    assert_eq!(copied, vec!["original\nbytes\n".to_string()]);
    assert_eq!(
        h.app.notes_picker_last_copied.as_deref(),
        Some("original\nbytes\n")
    );
    assert!(h.app.notes_picker_entries.is_empty());

    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(1);
    h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
}

#[test]
fn notes_picker_cut_copies_while_hidden() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert_eq!(h.app.notes_clip_jobs.len(), 1);
    assert!(h.app.notes_picker_last_copied.is_none());
    assert_eq!(finish_hidden_cut(&mut h), ["original\nbytes\n"]);
    assert!(!path.exists());
    assert!(h.app.notes_picker_undo.is_some());
}

fn start_editor_cut(h: &mut HostHarness, dir: &std::path::Path) -> PaneId {
    let pane = open_gate_note(h, dir, "saved note");
    h.add_test_pane();
    h.app.notes_picker_entries = vec![crate::notes::NotePickerEntry {
        title: "gate note".into(),
        preview: "saved note".into(),
        search_text: "gate".into(),
        path: dir.join("gate-note.md"),
        tier_label: None,
        modified: None,
    }];
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert_eq!(h.app.notes_clip_jobs.len(), 1);
    assert!(h.app.windows[0].panes.contains_key(&pane));
    pane
}

#[test]
fn notes_picker_cut_preserves_editor_dirtied_after_read() {
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let pane = start_editor_cut(&mut h, dir.path());
    let release = h.app.notes_clip_jobs[0].hold_read();
    h.text_editor_mut(pane).test_set_unsaved("unsaved draft");
    release();
    assert_eq!(finish_hidden_cut(&mut h), ["saved note"]);
    let path = dir.path().join("gate-note.md");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved note");
    assert!(h.app.windows[0].panes.contains_key(&pane));
    assert!(h.app.open_text_editor_pane_is_dirty(&path));
    assert!(h.app.notes_picker_undo.is_none());
    assert!(h
        .app
        .notes_picker_notice
        .as_ref()
        .unwrap()
        .0
        .contains("unsaved edits"));
}

#[test]
fn notes_picker_cut_closes_clean_editor_and_undo_restores_bytes() {
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let pane = start_editor_cut(&mut h, dir.path());
    assert_eq!(finish_hidden_cut(&mut h), ["saved note"]);
    let path = dir.path().join("gate-note.md");
    assert!(!h.app.windows[0].panes.contains_key(&pane));
    assert!(!path.exists());
    h.app.notes_picker_undo_delete();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "saved note");
    assert!(h
        .app
        .notes_picker_notice
        .as_ref()
        .unwrap()
        .0
        .contains("editor was closed"));
}

#[test]
fn notes_picker_two_cuts_finish_in_reverse_order() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let first = notes_delete_fixture(&mut h, dir.path());
    let second = dir.path().join("second.md");
    std::fs::write(&second, "second").unwrap();
    let mut entry = h.app.notes_picker_entries[0].clone();
    entry.path = second.clone();
    entry.title = "second".into();
    h.app.notes_picker_entries.push(entry);
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    let release = h.app.notes_clip_jobs[0].hold_read();
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.app.notes_picker_selected = 1;
    h.frame(egui::RawInput {
        events: vec![egui::Event::Cut],
        ..Default::default()
    });
    assert_eq!(h.app.notes_clip_jobs.len(), 2);
    let copied = pump_notes_until(&mut h, "second cut finishes first", |h| {
        h.app.notes_clip_jobs.len() == 1 && h.app.notes_picker_undo.is_some()
    });
    assert_eq!(copied, ["second"]);
    assert!(!second.exists());
    assert_eq!(h.app.notes_picker_entries.len(), 1);
    assert_eq!(h.app.notes_picker_entries[0].path, first);
    release();
    assert_eq!(finish_hidden_cut(&mut h), ["original\nbytes\n"]);
    assert!(!first.exists());
    assert!(h.app.notes_picker_entries.is_empty());
    h.app.notes_picker_undo_delete();
    assert_eq!(std::fs::read(first).unwrap(), b"original\nbytes\n");
    assert!(!second.exists());
}

#[test]
fn notes_picker_cut_keeps_original_context_across_switch() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    h.app.set_context_root(first.path().to_path_buf(), None);
    let path = notes_delete_fixture(&mut h, first.path());
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert_eq!(h.app.notes_clip_jobs.len(), 1);
    h.app.create_context_without_pty("Other", None);
    h.app.set_context_root(second.path().to_path_buf(), None);
    let other = second.path().join("note.md");
    std::fs::write(&other, "other").unwrap();
    h.app.notes_picker_entries[0].path = other.clone();
    assert_eq!(finish_hidden_cut(&mut h), ["original\nbytes\n"]);
    assert!(!path.exists());
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "other");
    h.app.notes_picker_undo_delete();
    assert_eq!(std::fs::read(path).unwrap(), b"original\nbytes\n");
    assert_eq!(h.app.notes_picker_entries.len(), 1);
    assert_eq!(h.app.notes_picker_entries[0].path, other);
}

#[test]
fn notes_picker_copy_closes_at_once_then_copies_in_background() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::C, egui::Modifiers::COMMAND);
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::NotesPicker));
    assert!(
        h.app.notes_picker_last_copied.is_none(),
        "the read finishes off the UI thread, after the picker is gone"
    );
    let copied = pump_notes_until(&mut h, "copy reaches the clipboard", |h| {
        h.app.notes_picker_last_copied.is_some()
    });
    assert_eq!(copied, vec!["original\nbytes\n".to_string()]);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
}

#[test]
fn notes_picker_cut_read_failure_leaves_the_note_and_shows_a_notice() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    // Not UTF-8, so the read fails while the file stays exactly where it is.
    let unreadable = [0xff_u8, 0xfe, b'n', b'o', b't', b'e'];
    std::fs::write(&path, unreadable).unwrap();
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::NotesPicker));
    let copied = pump_notes_until(&mut h, "failed cut reports", |h| {
        h.app.notes_picker_notice.is_some()
    });
    assert!(copied.is_empty(), "nothing reaches the clipboard");
    assert_eq!(std::fs::read(&path).unwrap(), unreadable);
    assert!(h.app.notes_picker_last_copied.is_none());
    assert!(h.app.notes_picker_undo.is_none());
    let (notice, _) = h.app.notes_picker_notice.as_ref().unwrap();
    assert!(notice.contains("Can't cut"), "{notice}");
}

#[test]
fn notes_picker_cut_trash_failure_keeps_the_copy_and_the_note() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    let mut fake = crate::overlays::notes_picker::FakeNotesTrash::new();
    fake.fail = true;
    h.app.notes_trash = std::sync::Arc::new(fake);
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::NotesPicker));
    let copied = pump_notes_until(&mut h, "failed trash reports", |h| {
        h.app.notes_picker_notice.is_some()
    });
    assert_eq!(copied, vec!["original\nbytes\n".to_string()]);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
    assert!(h.app.notes_picker_undo.is_none());
    let (notice, _) = h.app.notes_picker_notice.as_ref().unwrap();
    assert!(
        notice.contains("could not move it to Trash") && notice.contains("injected trash failure"),
        "{notice}"
    );
}

#[test]
fn notes_picker_cut_close_does_not_leak_keys_to_the_terminal() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::X, egui::Modifiers::COMMAND);
    assert!(!h
        .app
        .focus_stack
        .contains(&crate::app::FocusKind::NotesPicker));
    h.terminal_backend(term).enable_input_tap();
    h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::X,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
        ..Default::default()
    });
    pump_notes_until(&mut h, "cut trashes the note", |h| {
        !path.exists() && h.app.notes_picker_undo.is_some()
    });
    assert!(
        h.terminal_backend(term).take_input_tap().is_empty(),
        "the cut's key-up must not reach the terminal"
    );
    h.frame(egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("v".into()),
        ],
        ..Default::default()
    });
    assert_eq!(
        h.terminal_backend(term).take_input_tap(),
        b"v",
        "after the optimistic close, plain typing reaches the terminal unmodified"
    );
}

#[test]
fn notes_picker_trash_failure_preserves_note_and_shows_error() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    let mut fake = crate::overlays::notes_picker::FakeNotesTrash::new();
    fake.fail = true;
    h.app.notes_trash = std::sync::Arc::new(fake);
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
    assert_eq!(h.app.notes_picker_entries[0].path, path);
    assert!(h
        .app
        .notes_picker_status
        .as_deref()
        .unwrap()
        .contains("injected trash failure"));
}

#[test]
fn notes_picker_undo_never_overwrites_a_replacement_file() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    std::fs::write(&path, b"replacement").unwrap();
    h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    assert!(h.app.notes_picker_undo.is_some());
    assert!(h
        .app
        .notes_picker_status
        .as_deref()
        .unwrap()
        .contains("undo"));
    std::fs::remove_file(&path).unwrap();
    h.press_key(egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
}

#[test]
fn notes_picker_undo_in_another_context_does_not_insert_foreign_row() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let first = tempfile::tempdir().unwrap();
    h.app.set_context_root(first.path().to_path_buf(), None);
    let path = notes_delete_fixture(&mut h, first.path());
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    let second = tempfile::tempdir().unwrap();
    h.app.set_context_root(second.path().to_path_buf(), None);
    h.app.notes_picker_entries.clear();
    h.app.notes_picker_undo_delete();
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
    assert!(h
        .app
        .notes_picker_entries
        .iter()
        .all(|entry| entry.path != path));
}

#[test]
fn notes_picker_toast_undo_restores_original_bytes_and_position() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    let other = dir.path().join("other.md");
    std::fs::write(&other, b"other").unwrap();
    h.app.notes_picker_entries.insert(
        0,
        crate::notes::NotePickerEntry {
            title: "other".into(),
            preview: "other".into(),
            search_text: "other".into(),
            path: other.clone(),
            tier_label: None,
            modified: None,
        },
    );
    h.app.notes_picker_selected = 1;
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    h.app.notes_picker_shown_paths.clear();
    h.run_frames(2);
    let rect: egui::Rect = h
        .ctx
        .data(|data| data.get_temp(egui::Id::new("notes_delete_undo_rect")))
        .expect("toast undo rect");
    let pos = rect.center();
    for pressed in [true, false] {
        h.frame(egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        });
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"original\nbytes\n");
    assert_eq!(h.app.notes_picker_entries[0].path, other);
    assert_eq!(h.app.notes_picker_entries[1].path, path);
}

#[test]
fn notes_picker_delete_close_then_plain_v_does_not_paste() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let dir = tempfile::tempdir().unwrap();
    let path = notes_delete_fixture(&mut h, dir.path());
    h.press_key(egui::Key::Backspace, egui::Modifiers::COMMAND);
    assert!(!path.exists());
    h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h
        .app
        .claimed_host_key_releases
        .contains(&egui::Key::Backspace));
    h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Backspace,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });
    assert!(!h
        .app
        .claimed_host_key_releases
        .contains(&egui::Key::Backspace));
    h.run_frames(2);
    h.terminal_backend(term).enable_input_tap();
    h.frame(egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("v".into()),
        ],
        ..Default::default()
    });
    assert_eq!(h.terminal_backend(term).take_input_tap(), b"v");
}

#[test]
fn notes_picker_keyboard_selection_stays_visible_and_wheel_does_not_snap() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(1);

    h.app.notes_picker_entries = (0..30)
        .map(|i| crate::notes::NotePickerEntry {
            title: format!("note {i:02}"),
            preview: format!("preview {i:02}"),
            search_text: format!("note {i:02}"),
            path: std::path::PathBuf::from(format!("/tmp/harness-note-{i}.md")),
            tier_label: None,
            modified: None,
        })
        .collect();
    h.app.notes_picker_selected = 0;
    h.app.push_focus_layer(crate::app::FocusKind::NotesPicker);
    h.run_frames(1);

    let id = egui::Id::new("notes_picker")
        .with("overlay")
        .with(egui::Id::from("child"))
        .with(egui::Id::new("modal_content"))
        .with(egui::Id::new("notes_picker_halves"))
        .with(egui::Id::new("notes_picker_list_half"))
        .with(egui::Id::new("notes_picker_list"));

    let initial_offset = egui::scroll_area::State::load(&h.app.ctx, id)
        .expect("notes picker list scroll state loaded")
        .offset
        .y;
    assert_eq!(initial_offset, 0.0);

    for _ in 0..18 {
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::J,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        h.frame(input);
    }

    assert_eq!(h.app.notes_picker_selected, 18);
    let offset_down = egui::scroll_area::State::load(&h.app.ctx, id)
        .expect("scroll state after down")
        .offset
        .y;
    assert!(
        offset_down > 0.0,
        "selection at row 18 must scroll the viewport down; offset={offset_down}"
    );

    // Navigate to the very last row (29)
    for _ in 18..29 {
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.frame(input);
    }
    assert_eq!(h.app.notes_picker_selected, 29);
    let offset_last = egui::scroll_area::State::load(&h.app.ctx, id)
        .expect("scroll state at last row")
        .offset
        .y;
    assert!(
        offset_last > offset_down,
        "last row 29 must scroll further down than row 18; last={offset_last} down={offset_down}"
    );

    // Simulate wheel scrolling away from the selection towards the top
    let mut state = egui::scroll_area::State::load(&h.app.ctx, id).unwrap();
    state.offset.y = 0.0;
    state.store(&h.app.ctx, id);

    // Run an idle frame without key events
    h.frame(egui::RawInput::default());

    // Selection must remain at row 29 and the wheel-scrolled offset must NOT be snapped back
    assert_eq!(h.app.notes_picker_selected, 29);
    let offset_after_wheel = egui::scroll_area::State::load(&h.app.ctx, id)
        .expect("scroll state after wheel")
        .offset
        .y;
    assert_eq!(
        offset_after_wheel, 0.0,
        "wheel scrolling away from selection must not snap back on an unchanged selection"
    );

    // Navigate all the way back up to row 0 with Cmd+K
    for _ in 0..29 {
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::K,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        h.frame(input);
    }
    assert_eq!(h.app.notes_picker_selected, 0);
    let offset_top = egui::scroll_area::State::load(&h.app.ctx, id)
        .expect("scroll state at top")
        .offset
        .y;
    assert_eq!(
        offset_top, 0.0,
        "navigating back to row 0 must keep selection visible at the top"
    );
}
