//! Stint 1391: Cmd+P input ownership through the production `RawInput` path.
//! Each delivery is one egui pass holding the listed events in order.

use crate::host::pane::{Pane, ViewRuntime};
use plexi_host_model::picker::PickerId;
use crate::overlays::command_palette::palette_test_log;
use plexi_host_model::model::PaneId;
use crate::testing::HostHarness;
use egui::{Event, Key, Modifiers, RawInput};

const KEYBOARD_ROW: &str = "commands:cmd/toggle_shortcuts";

fn screen() -> Option<egui::Rect> {
    Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(1280.0, 800.0),
    ))
}

fn deliver(h: &mut HostHarness, events: Vec<Event>) {
    h.frame(RawInput {
        screen_rect: screen(),
        events,
        ..Default::default()
    });
}

fn press(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn release(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers,
    }
}

fn open_palette(h: &mut HostHarness) {
    deliver(
        h,
        vec![
            press(Key::P, Modifiers::COMMAND),
            release(Key::P, Modifiers::COMMAND),
        ],
    );
    h.run_frames(3);
    assert!(h.app.command_palette_open(), "Cmd+P opens the palette");
    palette_test_log::take_activations();
}

fn row_titles(h: &HostHarness) -> Vec<String> {
    h.app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker")
        .rows()
        .iter()
        .map(|row| row.title.clone())
        .collect()
}

#[test]
fn command_registry_regression_close_before_context_switch() {
    let mut h = HostHarness::new();
    let first_pane = h.add_test_pane();
    h.focus_pane(first_pane);
    let root = h.workspace_root().to_path_buf();
    let second_context = 100;
    h.app.router.push(crate::host::context::Context {
        name: "Context two".into(),
        root: root.clone(),
        description: None,
        context_id: second_context,
        parent_id: None,
        depth: 0,
        parked: false,
    });
    h.app.windows.push(crate::host::context::Window {
        name: "Context two".into(),
        path: root,
        tree: egui_tiles::Tree::empty("context-two"),
        panes: Default::default(),
        focused_pane: None,
        zoomed_pane: None,
        grid_x: 1,
        grid_y: 0,
        window_id: second_context,
        context_id: second_context,
        tree_history: Default::default(),
    });
    let second_pane = h.add_assistant_pane_in_window(1);
    h.run_frames(2);

    deliver(
        &mut h,
        vec![
            press(Key::W, Modifiers::COMMAND),
            release(Key::W, Modifiers::COMMAND),
            press(Key::Num2, Modifiers::COMMAND),
            release(Key::Num2, Modifiers::COMMAND),
        ],
    );

    assert_eq!(h.app.router.active().context_id, second_context);
    assert!(
        h.app.find_pane_in_any_window(first_pane).is_none(),
        "Cmd+W must close the pane in context one before switching"
    );
    assert!(h.app.find_pane_in_any_window(second_pane).is_some());
}

#[test]
fn command_registry_regression_deferred_enter_keeps_pane_authority() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let context = h.app.router.active().context_id;
    let original = tempfile::tempdir().unwrap();
    h.app
        .set_context_root(original.path().into(), Some(context));
    open_palette(&mut h);

    h.app
        .pending_pane_inputs
        .entry(pane)
        .or_default()
        .push(RawInput {
            events: vec![
                Event::Paste("set context root from pane directory".into()),
                press(Key::Enter, Modifiers::NONE),
            ],
            ..Default::default()
        });
    deliver(&mut h, vec![]);
    assert!(h.app.synthetic_input_frame);
    assert!(h.app.command_palette_open(), "Enter waits for the query");
    h.hidden_frame();
    assert!(!h.app.synthetic_input_frame);
    assert_eq!(
        palette_test_log::take_activations(),
        ["commands:cmd/set_context_root_from_cwd"]
    );
    assert_eq!(
        h.app.router.active().root,
        original.path(),
        "deferred synthetic Enter still needs the pane's root permit"
    );
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    assert!(monitor.host_records().pending().iter().any(|request| {
        request.actor_id == format!("pane:{pane}")
            && request.tool == "context.set_root"
            && request.context_id == Some(context)
    }));
}

#[test]
fn command_registry_regression_open_workspace_commands_uses_open_workspace() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let workspace_a = h.workspace_root().to_path_buf();
    let workspace_b = tempfile::tempdir().unwrap();
    let commands_path = |root: &std::path::Path| {
        root.join(crate::config::workspace_channel_dir())
            .join("commands.toml")
    };
    let path_a = commands_path(&workspace_a);
    let path_b = commands_path(workspace_b.path());
    for path in [&path_a, &path_b] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    h.run_frames(2);
    open_palette(&mut h);
    assert_eq!(
        h.app.palette_workspace_root.as_deref(),
        Some(workspace_a.as_path())
    );
    h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .as_view_mut()
        .unwrap()
        .workspace_root = workspace_b.path().to_path_buf();

    deliver(
        &mut h,
        vec![
            Event::Paste("open commands: this repo".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.hidden_frame();
    assert_eq!(
        palette_test_log::take_activations(),
        ["commands:cmd/open_workspace_commands"]
    );
    assert!(
        h.app
            .find_open_text_editor_pane_any_window(&path_a)
            .is_some(),
        "Open commands: this repo must open the commands file from workspace A"
    );
    assert!(
        !path_b.exists(),
        "workspace B must not gain a commands file"
    );
}

/// Stint 1391: an Enter waiting on its query's rows completes on a hidden
/// pass alone (`App::logic`), runs once, and the window never has to draw.
#[test]
fn command_palette_pending_enter_completes_on_a_hidden_pass() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("keyboard".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.hidden_frame();
    assert_eq!(
        palette_test_log::take_activations(),
        vec![KEYBOARD_ROW.to_owned()]
    );
    assert!(!h.app.command_palette_open());
    h.run_hidden_frames(3);
    h.run_frames(2);
    assert!(palette_test_log::take_activations().is_empty(), "runs once");
}

/// Stint 1391 review round 1: editing and drawing never ask the source for
/// rows; each logic pass answers the current query once.
#[test]
fn command_palette_source_runs_only_from_logic() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    open_palette(&mut h);
    palette_test_log::take_source_calls();
    deliver(&mut h, vec![Event::Paste("keyboard".into())]);
    assert_eq!(
        palette_test_log::take_source_calls(),
        1,
        "one logic answer per pass; the edit and the draw make none"
    );
    h.hidden_frame();
    assert_eq!(palette_test_log::take_source_calls(), 1);
    let picker = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker");
    assert_eq!(picker.query(), "keyboard");
    assert_eq!(
        picker.rows().first().map(|row| row.key.as_str()),
        Some(KEYBOARD_ROW),
        "the hidden pass answered the edited query"
    );
}

/// Stint 1391: the Cmd+P that opens the palette is the boundary of its
/// delivery; what follows it in the same delivery is the palette's, in order.
#[test]
fn command_palette_opening_chord_owns_the_rest_of_its_delivery() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    deliver(
        &mut h,
        vec![
            press(Key::P, Modifiers::COMMAND),
            Event::Paste("keyboard".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(3);
    assert_eq!(
        palette_test_log::take_activations(),
        vec![KEYBOARD_ROW.to_owned()],
        "the paste and Enter after Cmd+P ran in the palette it opened"
    );
}

/// Stint 1391: an Enter that completes in the next pass's logic closes the
/// session before that pass's input is routed. That input was the session's:
/// a host chord in it (Cmd+T) is consumed, never run against the pane that
/// regains focus.
#[test]
fn command_palette_session_closed_in_logic_consumes_its_delivery() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("reset text size".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    assert!(
        h.app.command_palette_open(),
        "the Enter waits for its answer"
    );
    let panes = h.pane_count();
    deliver(
        &mut h,
        vec![
            press(Key::T, Modifiers::COMMAND),
            release(Key::T, Modifiers::COMMAND),
        ],
    );
    h.run_frames(2);
    assert!(!h.app.command_palette_open());
    assert_eq!(palette_test_log::take_activations().len(), 1);
    assert_eq!(
        h.pane_count(),
        panes,
        "Cmd+T in the closing pass was consumed"
    );
}

/// Stint 1391 review round 1: text after Enter belongs to the closed
/// session, including the next delivery when the Enter completes in that
/// pass's logic. The terminal behind the palette receives none of it, and does
/// receive input once focus is back with it.
#[test]
fn command_palette_input_never_leaks_to_the_terminal_behind_it() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    h.terminal_backend(term).enable_input_tap();
    for (label, events) in [
        (
            "Enter, Paste",
            vec![
                press(Key::Enter, Modifiers::NONE),
                Event::Paste("keyboard".into()),
            ],
        ),
        (
            "Enter, IME commit",
            vec![
                press(Key::Enter, Modifiers::NONE),
                Event::Ime(egui::ImeEvent::Enabled),
                Event::Ime(egui::ImeEvent::Commit("keyboard".into())),
                Event::Ime(egui::ImeEvent::Disabled),
            ],
        ),
        // The Enter waits for its answer, which lands in the next pass's
        // logic; that pass's paste still belongs to the closing session.
        // The row opens no overlay, so focus is back on the terminal when
        // that paste is delivered.
        (
            "Paste, Enter | Paste",
            vec![
                Event::Paste("reset text size".into()),
                press(Key::Enter, Modifiers::NONE),
            ],
        ),
    ] {
        h.focus_pane(term);
        h.run_frames(2);
        open_palette(&mut h);
        h.terminal_backend(term).take_input_tap();
        let deferred = h.app.command_palette_open() && label.contains('|');
        deliver(&mut h, events);
        if deferred {
            deliver(&mut h, vec![Event::Paste("leak".into())]);
        }
        h.run_frames(3);
        assert!(!h.app.command_palette_open(), "{label}: Enter ran a row");
        assert_eq!(
            palette_test_log::take_activations().len(),
            1,
            "{label}: one activation"
        );
        assert_eq!(
            String::from_utf8_lossy(&h.terminal_backend(term).take_input_tap()),
            "",
            "{label}: the terminal behind the palette received nothing"
        );
        if h.app.show_shortcuts {
            deliver(&mut h, vec![press(Key::Escape, Modifiers::NONE)]);
            h.run_frames(2);
        }
    }
    h.focus_pane(term);
    h.run_frames(3);
    h.terminal_backend(term).take_input_tap();
    deliver(&mut h, vec![Event::Paste("control".into())]);
    h.run_frames(2);
    let tap = String::from_utf8_lossy(&h.terminal_backend(term).take_input_tap()).into_owned();
    assert!(
        tap.contains("control"),
        "the tap sees a paste once focus is back with the terminal: {tap:?}"
    );
}

#[cfg(unix)]
mod note_identity {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn open_editor(h: &mut HostHarness, path: &Path) -> PaneId {
        let pane_id = h.add_test_pane();
        let root = h.workspace_root();
        let Some(Pane::View(view)) = h.app.windows[0].panes.get_mut(&pane_id) else {
            panic!("test pane is a view pane");
        };
        view.runtime = ViewRuntime::Builtin(Box::new(
            crate::app::text_editor_view::TextEditorView::from_read(
                path.to_path_buf(),
                Some(root),
                std::fs::read_to_string(path),
            ),
        ));
        view.manifest_id = "text-editor".to_string();
        pane_id
    }

    /// `add_test_pane` attaches only the first pane to the tree; make every
    /// pane of window 0 a reachable tab so navigation can find it.
    fn attach_all_panes_as_tabs(h: &mut HostHarness) {
        let win = &mut h.app.windows[0];
        let tiles: Vec<_> = win
            .tree
            .tiles
            .iter()
            .filter(|(_, tile)| matches!(tile, egui_tiles::Tile::Pane(_)))
            .map(|(id, _)| *id)
            .collect();
        win.tree.root = Some(win.tree.tiles.insert_tab_tile(tiles));
    }

    fn all_panes(h: &HostHarness) -> Vec<PaneId> {
        h.app
            .windows
            .iter()
            .flat_map(|win| win.panes.keys().copied())
            .collect()
    }

    fn open_note_path_of(h: &HostHarness, pane: PaneId) -> Option<Vec<u8>> {
        h.app.windows.iter().find_map(|win| {
            let view = win.panes.get(&pane)?.as_view()?;
            let ViewRuntime::Builtin(builtin) = &view.runtime else {
                return None;
            };
            builtin
                .open_note_path()
                .map(|path| path.as_os_str().as_bytes().to_vec())
        })
    }

    fn focused_pane(h: &HostHarness) -> Option<PaneId> {
        let win = &h.app.windows[h.app.active_window];
        match win.tree.tiles.get(win.focused_pane?)? {
            egui_tiles::Tile::Pane(id) => Some(*id),
            egui_tiles::Tile::Container(_) => None,
        }
    }

    /// Select the row titled `title` with arrows, then press Enter.
    fn run_row_titled(h: &mut HostHarness, title: &str) {
        let index = row_titles(h)
            .iter()
            .position(|row| row.ends_with(title))
            .unwrap_or_else(|| panic!("no row titled {title:?}: {:?}", row_titles(h)));
        let mut events: Vec<Event> = (0..index)
            .map(|_| press(Key::ArrowDown, Modifiers::NONE))
            .collect();
        events.push(press(Key::Enter, Modifiers::NONE));
        deliver(h, events);
        h.run_frames(3);
    }

    /// Two note names a display string cannot tell apart. APFS refuses
    /// names that are not UTF-8 (EILSEQ), so on macOS the twins are two
    /// UTF-8 names and only the end-to-end path is exercised; the lossy-key
    /// collision itself is covered by the row-key unit tests.
    fn twin_note_paths(tier: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let lossy = tier.join("n\u{FFFD}.md");
        if cfg!(target_os = "macos") {
            (tier.join("n\u{FFFD}\u{FFFD}.md"), lossy)
        } else {
            (tier.join(OsStr::from_bytes(b"n\xff.md")), lossy)
        }
    }

    /// Stint 1391 review rounds 1 and 2: two notes whose names differ only
    /// in bytes a display string loses (`n\xff.md` and the literal `n\u{FFFD}.md`)
    /// stay two rows that each open their own file, whether the note is
    /// still open (navigate) or was closed after Cmd+P opened (launch).
    #[test]
    fn command_palette_note_rows_keep_native_path_identity() {
        let mut h = HostHarness::new();
        let tier = h.workspace_root().join(".plexi").join("notes");
        std::fs::create_dir_all(&tier).expect("notes tier");
        let (raw, lossy) = twin_note_paths(&tier);
        std::fs::write(&raw, "# raw bytes note\n\nraw body\n").expect("raw note");
        std::fs::write(&lossy, "# lossy twin note\n\nlossy body\n").expect("lossy note");
        let notes = [
            (raw.clone(), "raw bytes note", "raw body"),
            (lossy.clone(), "lossy twin note", "lossy body"),
        ];

        let raw_pane = open_editor(&mut h, &raw);
        let lossy_pane = open_editor(&mut h, &lossy);
        let start = h.add_test_pane();
        attach_all_panes_as_tabs(&mut h);
        h.focus_pane(start);
        h.run_frames(3);

        for ((path, title, _), pane) in notes.iter().zip([raw_pane, lossy_pane]) {
            open_palette(&mut h);
            run_row_titled(&mut h, title);
            assert_eq!(palette_test_log::take_activations().len(), 1, "{title}");
            assert_eq!(focused_pane(&h), Some(pane), "{title}: its live pane");
            assert_eq!(
                open_note_path_of(&h, pane),
                Some(path.as_os_str().as_bytes().to_vec()),
                "{title}: the live editor's native path"
            );
            h.focus_pane(start);
            h.run_frames(2);
        }

        for ((path, title, body), pane) in notes.iter().zip([raw_pane, lossy_pane]) {
            if !h
                .app
                .windows
                .iter()
                .any(|win| win.panes.contains_key(&pane))
            {
                open_editor(&mut h, path);
            }
            h.focus_pane(start);
            h.run_frames(2);
            open_palette(&mut h);
            // Closed after Cmd+P listed it; its colliding sibling stays open.
            h.app.close_pane_by_id(pane);
            h.focus_pane(start);
            h.run_frames(1);
            run_row_titled(&mut h, title);
            assert_eq!(palette_test_log::take_activations().len(), 1, "{title}");
            // The listed pane is gone, so the pane editing this exact path
            // is the one Enter opened.
            let target = path.as_os_str().as_bytes().to_vec();
            let editing: Vec<PaneId> = all_panes(&h)
                .into_iter()
                .filter(|id| open_note_path_of(&h, *id).as_ref() == Some(&target))
                .collect();
            assert_eq!(editing.len(), 1, "{title}: Enter opened its own note");
            assert!(!editing.contains(&pane), "{title}: in a new pane");
            let bytes = target;
            let content = std::fs::read_to_string(OsStr::from_bytes(&bytes)).expect("note content");
            assert!(content.contains(body), "{title}: its own file's content");
        }
    }
}

fn native_cmd(key: Key, extra: Modifiers) -> Event {
    let mut modifiers = extra;
    modifiers.command = true;
    if cfg!(target_os = "macos") {
        modifiers.mac_cmd = true;
    } else {
        modifiers.ctrl = true;
    }
    press(key, modifiers)
}

fn pointer_edges_left(h: &HostHarness) -> usize {
    h.app.ctx.input(|i| {
        i.events
            .iter()
            .filter(|e| matches!(e, Event::PointerButton { .. } | Event::MouseWheel { .. }))
            .count()
    })
}

/// Review round 3: a host chord resolves at its own position, while the
/// palette still owns input. Cmd+B (a Normal chord) before the Escape that
/// closes the palette never acts; Cmd+Option+P is not the palette's chord.
#[test]
fn command_palette_normal_chord_waits_for_no_close() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    open_palette(&mut h);
    deliver(&mut h, vec![native_cmd(Key::P, Modifiers::ALT)]);
    assert!(
        h.app.command_palette_open(),
        "Cmd+Option+P is not the palette's chord"
    );
    let sidebar = h.app.sidebar_visible;
    deliver(
        &mut h,
        vec![
            native_cmd(Key::B, Modifiers::NONE),
            press(Key::Escape, Modifiers::NONE),
        ],
    );
    assert!(!h.app.command_palette_open());
    assert_eq!(
        h.app.sidebar_visible, sidebar,
        "Cmd+B arrived while the palette owned input"
    );
}

/// Review round 3: closing consumes the rest of the session's delivery,
/// pointer edges included, whether Escape closes it or a deferred Enter
/// completes in logic.
#[test]
fn command_palette_closing_consumes_pointer_edges() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.run_frames(2);
    let at = egui::pos2(640.0, 400.0);
    let click = |pressed| Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            press(Key::Escape, Modifiers::NONE),
            click(true),
            click(false),
        ],
    );
    assert!(!h.app.command_palette_open());
    assert_eq!(
        pointer_edges_left(&h),
        0,
        "Escape: the clicks were the palette's"
    );

    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("reset text size".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    deliver(&mut h, vec![click(true), click(false)]);
    assert!(!h.app.command_palette_open());
    assert_eq!(
        pointer_edges_left(&h),
        0,
        "closed in logic: the clicks were still the palette's"
    );
}

/// Stint 1391: in one delivery, text before the Cmd+P that opens the palette
/// is the terminal's, and text after it is the palette's query. Neither the
/// opening nor the closing Escape lets a key reach the terminal behind it.
#[test]
fn command_palette_opening_splits_the_delivery_at_its_chord() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    h.terminal_backend(term).enable_input_tap();
    h.focus_pane(term);
    h.run_frames(3);
    h.terminal_backend(term).take_input_tap();
    deliver(
        &mut h,
        vec![
            Event::Text("a".into()),
            press(Key::P, Modifiers::COMMAND),
            Event::Text("b".into()),
        ],
    );
    h.run_frames(2);
    assert!(h.app.command_palette_open());
    let query = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker")
        .query()
        .to_owned();
    assert_eq!(query, "b", "the text after Cmd+P is the query");
    deliver(
        &mut h,
        vec![press(Key::Escape, Modifiers::NONE), Event::Text("c".into())],
    );
    h.run_frames(2);
    assert!(!h.app.command_palette_open());
    assert_eq!(
        String::from_utf8_lossy(&h.terminal_backend(term).take_input_tap()),
        "a",
        "only the text before Cmd+P reached the terminal"
    );
}

/// Stint 1393: a saved command whose steps take `$1` collects it in a field
/// under the query. Enter on the row moves into the field instead of running
/// the command with an empty argument; Enter on the last field runs it.
#[test]
fn command_palette_saved_command_collects_its_argument_before_running() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("greeted");
    h.write_saved_command_fixture(
        "greet",
        toml::Table::from_iter([(
            "steps".into(),
            vec![format!("printf %s $1 > '{}'", out.display())].into(),
        )]),
    );
    h.run_frames(2);
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("greet".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(3);
    assert!(
        palette_test_log::take_activations().is_empty(),
        "Enter on a command with an argument must not run it"
    );
    assert!(
        h.app.command_palette_open(),
        "the palette stays open on its field"
    );
    let picker = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker");
    let form = picker
        .form()
        .expect("Enter moved into the command's fields");
    assert_eq!(
        form.fields()
            .iter()
            .map(|field| field.label.as_str())
            .collect::<Vec<_>>(),
        ["Argument 1"]
    );
    assert_eq!(picker.query(), "greet", "the query is kept");

    deliver(
        &mut h,
        vec![
            Event::Paste("Ada Lovelace".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    assert!(
        !h.app.command_palette_open(),
        "Enter on the last field runs and closes"
    );
    let start = std::time::Instant::now();
    while !out.exists() || h.app.user_command_runs.len() > 0 {
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(std::time::Duration::from_secs(5)),
            "the command never ran"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "Ada Lovelace");
}

/// A single-line `run =` command gets the field value as `$1` too.
#[test]
fn command_palette_run_line_receives_its_field_value() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    h.write_saved_command_fixture(
        "echoarg",
        toml::Table::from_iter([
            (
                "run".into(),
                format!("printf '%s|' $1 > '{}'", out.display()).into(),
            ),
            ("args".into(), vec!["branch".to_string()].into()),
        ]),
    );
    h.run_frames(2);
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("echoarg".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    deliver(
        &mut h,
        vec![
            Event::Paste("feature/x".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    let start = std::time::Instant::now();
    while std::fs::read_to_string(&out).map_or(true, |text| !text.contains('|')) {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(15)),
            "the run line never wrote its output"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "feature/x|");
}

/// Stint 1393: named fields come from `args`, Enter walks them in order, and
/// Esc steps back to the results with the query kept.
#[test]
fn command_palette_argument_fields_step_forward_and_back() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.write_saved_command_fixture(
        "pair",
        toml::Table::from_iter([
            ("steps".into(), vec!["true $1 $2".to_string()].into()),
            (
                "args".into(),
                vec!["first".to_string(), "second".to_string()].into(),
            ),
        ]),
    );
    h.run_frames(2);
    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("pair".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    deliver(
        &mut h,
        vec![
            Event::Paste("one".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    {
        let picker = h
            .app
            .host
            .picker(PickerId::Palette)
            .expect("palette picker");
        let form = picker.form().expect("fields stay open until the last one");
        assert_eq!(
            form.fields()
                .iter()
                .map(|field| field.label.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(form.values(), ["one", ""]);
        assert_eq!(form.focused(), 1, "Enter moved to the next field");
    }
    deliver(&mut h, vec![press(Key::Escape, Modifiers::NONE)]);
    h.run_frames(2);
    assert!(
        h.app.command_palette_open(),
        "Esc steps back, it does not dismiss"
    );
    let picker = h
        .app
        .host
        .picker(PickerId::Palette)
        .expect("palette picker");
    assert!(picker.form().is_none(), "Esc left the fields");
    assert_eq!(picker.query(), "pair", "the query is kept");
    assert!(palette_test_log::take_activations().is_empty());
}

/// The PLEXI workspace's `worktree` command (stint 1393): one field, the
/// branch; it ends with the new worktree's pane focused. A saved command's
/// `pane new` keeps focus on the invoking pane, so the last step focuses the
/// new pane by the name the first step gave it.
const WORKTREE_COMMAND: &str = r#"
[commands.worktree]
description = "Create a wtp worktree from this checkout and open it in a new pane"
args = ["branch"]
steps = ["pane new --worktree $1 -n $1", "pane focus $1"]
"#;

/// Stint 1393: the `worktree` command run from the palette creates the
/// worktree, opens it in a new pane named for the branch, and leaves that
/// pane focused.
#[test]
fn command_palette_worktree_command_ends_on_the_new_worktree_pane() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let repo = h.workspace_root().to_path_buf();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "alpha"]);
    git(&["config", "user.email", "test@plexiapp.com"]);
    git(&["config", "user.name", "Plexi Test"]);
    // Worktrees land inside the test's own directory, as PLEXI's do.
    std::fs::write(
        repo.join(".wtp.yml"),
        "version: \"1.0\"\ndefaults:\n  base_dir: worktrees\n",
    )
    .unwrap();
    std::fs::write(repo.join(".gitignore"), "worktrees/\n.plexi*/\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "initial"]);
    let commands = repo
        .join(crate::config::workspace_channel_dir())
        .join("commands.toml");
    std::fs::create_dir_all(commands.parent().unwrap()).unwrap();
    std::fs::write(&commands, WORKTREE_COMMAND).unwrap();
    h.run_frames(2);

    open_palette(&mut h);
    deliver(
        &mut h,
        vec![
            Event::Paste("worktree".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    deliver(
        &mut h,
        vec![
            Event::Paste("feature/1393-poc".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    let start = std::time::Instant::now();
    while !h.app.user_command_runs.is_empty() || !h.app.pending_user_commands.is_empty() {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(60)),
            "the worktree command never finished"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    h.run_frames(2);
    let worktree = repo.join("worktrees").join("feature/1393-poc");
    assert!(worktree.is_dir(), "wtp created {}", worktree.display());
    let focused = h.app.focused_pane_id().expect("a pane is focused");
    assert_ne!(focused, pane, "focus left the invoking pane");
    let managed = h
        .app
        .pane_worktrees
        .get(&focused)
        .expect("the focused pane owns the new worktree");
    assert_eq!(managed.branch, "feature/1393-poc");
    let window = &h.app.windows[h.app.active_window];
    let terminal = window.panes[&focused]
        .as_terminal()
        .expect("a terminal pane");
    assert_eq!(
        terminal.display_name(),
        Some("feature/1393-poc"),
        "named for the branch"
    );
}

/// Stint 1958: bind `[keys] "cmd+shift+a" = "run:<name>"` the way config
/// load does, and return the chord's key events.
fn bind_saved_command_chord(h: &mut HostHarness, name: &str) -> Vec<Event> {
    let keys =
        std::collections::HashMap::from([("cmd+shift+a".to_string(), format!("run:{name}"))]);
    h.app.key_bindings.apply_user_keys(Some(&keys));
    h.app.binding_table = crate::host::keys::build_binding_table(&h.app.key_bindings);
    let chord = Modifiers::COMMAND | Modifiers::SHIFT;
    vec![press(Key::A, chord), release(Key::A, chord)]
}

/// Stint 1958: a saved command whose one step writes the pane it acts for,
/// then `|`, then `$1` when it takes an argument, to `out`. A step that
/// reads `$1` takes an argument even without `args`, so only one with
/// `args` reads it.
fn write_recording_command(h: &HostHarness, name: &str, out: &std::path::Path, args: &[&str]) {
    let first = if args.is_empty() { "" } else { "\"$1\"" };
    let mut definition = toml::Table::from_iter([(
        "steps".into(),
        vec![format!(
            "printf '%s|%s' \"$PLEXI_PANE_ID\" {first} > '{}'",
            out.display()
        )]
        .into(),
    )]);
    if !args.is_empty() {
        definition.insert("args".into(), args.to_vec().into());
    }
    h.write_saved_command_fixture(name, definition);
}

fn wait_for_output(h: &mut HostHarness, out: &std::path::Path) -> String {
    let start = std::time::Instant::now();
    while !out.exists() || !h.app.user_command_runs.is_empty() {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(10)),
            "the command never ran"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::fs::read_to_string(out).unwrap()
}

/// Run frames until no saved command is queued or running.
fn settle_commands(h: &mut HostHarness) {
    for _ in 0..20 {
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(h.app.pending_user_commands.is_empty() && h.app.user_command_runs.is_empty());
}

/// Stint 1958: a chord on a saved command with `args` opens the Cmd+P
/// fields form, alone (no query behind it), and Enter runs it with the typed
/// value for the pane the chord was pressed in. Before the fix the chord ran
/// the command at once with an empty `$1`.
#[test]
fn a_chord_on_a_command_with_args_opens_its_fields_and_runs_for_the_chord_pane() {
    let mut h = HostHarness::new();
    let chord_pane = h.add_test_pane();
    let _other = h.add_test_pane();
    h.focus_pane(chord_pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "greet", &out, &["name"]);
    let chord = bind_saved_command_chord(&mut h, "greet");
    h.run_frames(2);

    deliver(&mut h, chord);
    h.run_frames(3);
    assert!(
        !out.exists(),
        "the chord ran the command before its fields were filled"
    );
    assert!(h.app.command_palette_open(), "the chord opens the palette");
    {
        let picker = h
            .app
            .host
            .picker(PickerId::Palette)
            .expect("palette picker");
        let form = picker
            .form()
            .expect("the chord opened the command's fields");
        assert_eq!(
            form.fields()
                .iter()
                .map(|field| field.label.as_str())
                .collect::<Vec<_>>(),
            ["name"]
        );
        assert_eq!(picker.query(), "", "no query behind a chord-opened form");
    }

    deliver(
        &mut h,
        vec![
            Event::Paste("Ada".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
    assert!(
        !h.app.command_palette_open(),
        "Enter on the last field runs and closes"
    );
    assert_eq!(wait_for_output(&mut h, &out), format!("{chord_pane}|Ada"));
}

/// Stint 1958: the pane the chord was pressed in closes while its form is
/// open. Submitting refuses by name, with an info trace, and runs nothing on
/// the pane that took focus.
#[test]
fn a_chord_form_refuses_when_its_pane_closed_before_submit() {
    let capture = crate::testing::test_log::capture();
    let mut h = HostHarness::new();
    let chord_pane = h.add_test_pane();
    let survivor = h.add_test_pane();
    h.focus_pane(chord_pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "greet", &out, &["name"]);
    let chord = bind_saved_command_chord(&mut h, "greet");
    h.run_frames(2);
    deliver(&mut h, chord);
    h.run_frames(3);
    assert!(
        h.app
            .host
            .picker(PickerId::Palette)
            .and_then(|p| p.form())
            .is_some(),
        "the chord opened the command's fields"
    );

    h.app.close_pane_by_id(chord_pane);
    h.run_frames(2);
    assert!(h.app.windows[0].panes.contains_key(&survivor));
    assert!(
        h.app.command_palette_open(),
        "the form outlives the pane it acts for"
    );
    deliver(
        &mut h,
        vec![
            Event::Paste("Ada".into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    settle_commands(&mut h);
    assert!(!out.exists(), "nothing ran on any pane");
    let hint = h
        .app
        .attention_queue
        .transient_hint
        .as_ref()
        .map(|(hint, _)| hint.clone())
        .expect("a named refusal hint");
    assert_eq!(
        hint,
        "greet did not run because the pane its key chord was pressed in has closed; press the chord again."
    );
    assert!(
        capture
            .lines()
            .iter()
            .any(|line| line.starts_with("command: rejected id=run/greet")
                && line.contains(&format!("pane=Some({chord_pane})"))),
        "{:?}",
        capture.lines()
    );
}

/// Stint 1958: Esc on a chord-opened form closes the palette (there is no
/// query to go back to) and runs nothing.
#[test]
fn esc_on_a_chord_opened_form_closes_and_runs_nothing() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "greet", &out, &["name"]);
    let chord = bind_saved_command_chord(&mut h, "greet");
    h.run_frames(2);
    deliver(&mut h, chord);
    h.run_frames(3);
    assert!(
        h.app
            .host
            .picker(PickerId::Palette)
            .and_then(|p| p.form())
            .is_some(),
        "the chord opened the command's fields"
    );
    palette_test_log::take_activations();

    deliver(&mut h, vec![press(Key::Escape, Modifiers::NONE)]);
    h.run_frames(2);
    assert!(
        !h.app.command_palette_open(),
        "Esc closes a chord-opened form"
    );
    settle_commands(&mut h);
    assert!(palette_test_log::take_activations().is_empty());
    assert!(!out.exists(), "Esc ran nothing");
}

/// Stint 1958: a chord on a saved command with no arguments still runs at
/// once, for the pane the chord was pressed in, with no palette.
#[test]
fn a_chord_on_a_command_without_args_runs_immediately() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "hello", &out, &[]);
    let chord = bind_saved_command_chord(&mut h, "hello");
    h.run_frames(2);
    deliver(&mut h, chord);
    assert_eq!(wait_for_output(&mut h, &out), format!("{pane}|"));
    assert!(!h.app.command_palette_open(), "no fields, no palette");
}

/// Open `name`'s fields form with a chord pressed in `pane`, by a person.
fn open_chord_form(h: &mut HostHarness, name: &str, pane: PaneId) {
    let chord = bind_saved_command_chord(h, name);
    h.focus_pane(pane);
    h.run_frames(2);
    deliver(h, chord);
    h.run_frames(3);
    assert!(
        h.app
            .host
            .picker(PickerId::Palette)
            .and_then(|p| p.form())
            .is_some(),
        "the chord opened the command's fields"
    );
}

/// A view pane and a terminal split beside it, both in the window's tree.
fn two_panes(h: &mut HostHarness) -> (PaneId, PaneId) {
    let first = h.add_test_pane();
    h.focus_pane(first);
    let second = h.add_focused_terminal();
    (first, second)
}

fn pane_title(h: &HostHarness, pane: PaneId) -> Option<String> {
    match &h.app.windows[0].panes[&pane] {
        Pane::View(view) => Some(view.name.clone()),
        Pane::Terminal(terminal) => terminal.name.clone(),
        Pane::Portal(_) => None,
    }
}

fn submit_form(h: &mut HostHarness, value: &str) {
    deliver(
        h,
        vec![
            Event::Paste(value.into()),
            press(Key::Enter, Modifiers::NONE),
        ],
    );
    h.run_frames(2);
}

/// Review of PR 3495, finding 2: a form opened by input injected into a
/// pane keeps that input's restrictions when a person presses Enter. The
/// command's shell step is refused for injected input, as it was when the
/// injected chord ran the command directly before stint 1958.
#[test]
fn a_chord_form_opened_by_injected_input_does_not_gain_a_persons_authority() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "greet", &out, &["name"]);
    let chord = bind_saved_command_chord(&mut h, "greet");
    h.run_frames(2);
    h.app.pending_pane_inputs.entry(pane).or_default().push(RawInput {
        events: chord,
        ..Default::default()
    });
    deliver(&mut h, vec![]);
    h.run_frames(3);
    assert!(
        h.app
            .host
            .picker(PickerId::Palette)
            .and_then(|p| p.form())
            .is_some(),
        "the injected chord opened the command's fields"
    );

    submit_form(&mut h, "Ada");
    settle_commands(&mut h);
    assert!(!out.exists(), "a person's Enter ran the injected chord's shell step");
}

/// Review of PR 3495, finding 3: focus moving to another pane while the
/// form is open is not a refusal; the command runs for the chord's pane.
#[test]
fn a_chord_form_runs_for_its_pane_after_focus_moves_elsewhere() {
    let mut h = HostHarness::new();
    let (chord_pane, other) = two_panes(&mut h);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ran");
    write_recording_command(&h, "greet", &out, &["name"]);
    open_chord_form(&mut h, "greet", chord_pane);

    // Another terminal runs `plexi pane focus <other>`.
    h.inject_ipc(plexi_protocol::HostRequest::FocusPane { pane_id: other });
    h.run_frames(2);
    assert_eq!(h.app.focused_pane_id(), Some(other), "focus moved to the other pane");
    assert!(h.app.command_palette_open(), "the form is still open");
    submit_form(&mut h, "Ada");
    assert_eq!(wait_for_output(&mut h, &out), format!("{chord_pane}|Ada"));
}

/// Review of PR 3495, finding 4: a run started in pane A whose `on_load`
/// names "the pane" names A, even when focus moves to B while its shell
/// step runs.
#[test]
fn a_chord_runs_on_load_on_its_pane_not_the_one_focused_when_it_resumes() {
    let mut h = HostHarness::new();
    let (chord_pane, other) = two_panes(&mut h);
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    h.write_saved_command_fixture(
        "label",
        toml::Table::from_iter([
            ("args".into(), vec!["x"].into()),
            (
                "steps".into(),
                vec![format!(
                    "while [ ! -f '{}' ]; do sleep 0.02; done",
                    gate.display()
                )]
                .into(),
            ),
            ("on_load".into(), vec!["pane name Ready"].into()),
        ]),
    );
    open_chord_form(&mut h, "label", chord_pane);
    submit_form(&mut h, "v");
    for _ in 0..10 {
        h.run_frames(1);
    }
    assert_eq!(h.app.user_command_runs.len(), 1, "the shell step is running");

    h.inject_ipc(plexi_protocol::HostRequest::FocusPane { pane_id: other });
    h.run_frames(2);
    assert_eq!(h.app.focused_pane_id(), Some(other), "focus moved to the other pane");
    std::fs::write(&gate, "").unwrap();
    let start = std::time::Instant::now();
    while !h.app.user_command_runs.is_empty() {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(10)),
            "the run never finished"
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        pane_title(&h, chord_pane).as_deref(),
        Some("Ready"),
        "on_load acts for the chord's pane"
    );
    assert_ne!(
        pane_title(&h, other).as_deref(),
        Some("Ready"),
        "on_load renamed the pane focused later"
    );
}

/// Review of PR 3495, finding 5: the workspace command a form was opened
/// for is removed before Enter. The same-named global command never runs
/// in its place; the form refuses by name.
#[test]
fn a_chord_form_never_runs_a_same_named_command_from_another_scope() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    let dir = tempfile::tempdir().unwrap();
    let workspace_out = dir.path().join("workspace");
    let global_out = dir.path().join("global");
    write_recording_command(&h, "greet", &workspace_out, &["name"]);
    let global = toml::Table::from_iter([(
        "commands".into(),
        toml::Value::Table(toml::Table::from_iter([(
            "greet".into(),
            toml::Value::Table(toml::Table::from_iter([
                ("args".into(), vec!["name"].into()),
                (
                    "steps".into(),
                    vec![format!("printf global > '{}'", global_out.display())].into(),
                ),
            ])),
        )])),
    )]);
    std::fs::write(
        crate::config::config_dir().join("commands.toml"),
        toml::to_string(&global).unwrap(),
    )
    .unwrap();
    open_chord_form(&mut h, "greet", pane);

    std::fs::remove_file(
        h.workspace_root()
            .join(crate::config::workspace_channel_dir())
            .join("commands.toml"),
    )
    .unwrap();
    submit_form(&mut h, "Ada");
    settle_commands(&mut h);
    assert!(!global_out.exists(), "the global command ran in the workspace one's place");
    assert!(!workspace_out.exists());
    let hint = h
        .app
        .attention_queue
        .transient_hint
        .as_ref()
        .map(|(hint, _)| hint.clone())
        .expect("a named refusal");
    assert_eq!(
        hint,
        "greet did not run because its definition changed after its key chord was pressed; press the chord again."
    );
}

/// Which pane a matrix probe expects to be named.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Named {
    Invoker,
    B,
    /// The one pane the run opened.
    Opened,
}

/// How a probe reaches the runner: each saved-command run entry point,
/// named by the function that starts it.
#[derive(Clone, Copy, Debug)]
enum Entry {
    /// `run_palette_selection` -> `run_user_command_at`: a Cmd+P row.
    PaletteRow,
    /// `submit_palette_form` path: a Cmd+P row with `args`, its fields.
    PaletteForm,
    /// `queue_user_command` -> `drain_pending_user_commands`: a `[keys]` chord.
    Chord,
    /// `submit_chord_form`: a chord on a command with `args`.
    ChordForm,
    /// `start_on_load_run`: a shell `run = "..."` line with `on_load`.
    ShellRun,
    /// `HostStepOutcome::Nested` from a main `pane new --on-load` step.
    PaneNewOnLoad,
    /// `HostStepOutcome::Nested` from `pane new --on-load` inside `on_load`.
    NestedOnLoad,
    // Gap: `plexi run` (`cli::run::run_steps_with`) is a separate runner in
    // the CLI process, not `UserCommandRun`; main steps take PLEXI_PANE_ID
    // and the harness cannot drive the CLI process.
}

/// The three probes: (i) main-position `pane focus B` then `pane name`,
/// (ii) `on_load` `pane focus B` then `pane name`, (iii) `on_load` step that
/// moves no focus, then `pane name`. `None` where the entry has no such
/// position.
fn probe_definition(entry: Entry, probe: usize, b: PaneId) -> Option<toml::Table> {
    let focus_b = format!("pane focus {b}");
    let name = "pane name Ready".to_string();
    let main_probe = vec![focus_b.clone(), name.clone()];
    let on_load_probe = if probe == 2 {
        vec![focus_b.clone(), name.clone()]
    } else {
        vec!["true".to_string(), name.clone()]
    };
    let nested = |steps: &[String]| {
        let flags: String = steps.iter().map(|s| format!(" --on-load \"{s}\"")).collect();
        format!("pane new --tab --no-focus{flags}")
    };
    let (steps, on_load): (Option<Vec<String>>, Vec<String>) = match (entry, probe) {
        (Entry::ShellRun, 1) => return None,
        (Entry::PaneNewOnLoad, 1) => (
            Some(vec![nested(&[focus_b.clone()]), name.clone()]),
            Vec::new(),
        ),
        (Entry::PaneNewOnLoad, _) => (Some(vec![nested(&on_load_probe)]), Vec::new()),
        (Entry::NestedOnLoad, 1) => (
            Some(vec!["pane name Start".into()]),
            vec![nested(&[focus_b.clone()]), name.clone()],
        ),
        (Entry::NestedOnLoad, _) => (
            Some(vec!["pane name Start".into()]),
            vec![nested(&on_load_probe)],
        ),
        (Entry::ShellRun, _) => (None, on_load_probe),
        (_, 1) => (Some(main_probe), Vec::new()),
        (_, _) => (Some(vec!["pane name Start".into()]), on_load_probe),
    };
    let mut definition = match steps {
        Some(steps) => toml::Table::from_iter([("steps".into(), steps.into())]),
        None => toml::Table::from_iter([("run".into(), "echo ok".into())]),
    };
    if !on_load.is_empty() {
        definition.insert("on_load".into(), on_load.into());
    }
    if matches!(entry, Entry::PaletteForm | Entry::ChordForm) {
        definition.insert("args".into(), vec!["x"].into());
    }
    Some(definition)
}

fn expected(entry: Entry, probe: usize) -> Named {
    match (entry, probe) {
        (Entry::PaneNewOnLoad, 1) => Named::Invoker,
        (Entry::NestedOnLoad, 1) => Named::B,
        (Entry::PaneNewOnLoad | Entry::NestedOnLoad, 2) => Named::B,
        (Entry::PaneNewOnLoad | Entry::NestedOnLoad, _) => Named::Opened,
        (_, 1) => Named::Invoker,
        (_, 2) => Named::B,
        (_, _) => Named::Invoker,
    }
}

/// Run one probe through one entry point; returns which pane got named.
fn run_probe(entry: Entry, probe: usize) -> Option<Result<Named, String>> {
    let mut h = HostHarness::new();
    let (b, invoker) = {
        // ShellRun expects an idle invoker. A foreground job in a login
        // profile makes dispatch_single_line_user_command open a split.
        let _shell = matches!(entry, Entry::ShellRun)
            .then(|| crate::host::shell::set_test_shell_override("/bin/sh"));
        two_panes(&mut h)
    };
    let definition = probe_definition(entry, probe, b)?;
    h.write_saved_command_fixture("probe", definition);
    h.focus_pane(invoker);
    h.run_frames(3);
    let before: Vec<PaneId> = h.app.windows.iter().flat_map(|w| w.panes.keys().copied()).collect();
    match entry {
        Entry::PaletteRow | Entry::ShellRun | Entry::PaneNewOnLoad | Entry::NestedOnLoad => {
            open_palette(&mut h);
            deliver(&mut h, vec![Event::Paste("probe".into()), press(Key::Enter, Modifiers::NONE)]);
        }
        Entry::PaletteForm => {
            open_palette(&mut h);
            deliver(&mut h, vec![Event::Paste("probe".into()), press(Key::Enter, Modifiers::NONE)]);
            h.run_frames(2);
            submit_form(&mut h, "v");
        }
        Entry::Chord => {
            let chord = bind_saved_command_chord(&mut h, "probe");
            deliver(&mut h, chord);
        }
        Entry::ChordForm => {
            open_chord_form(&mut h, "probe", invoker);
            submit_form(&mut h, "v");
        }
    }
    let limit = crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    let start = std::time::Instant::now();
    loop {
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
        if h.app.pending_user_commands.is_empty()
            && h.app.user_command_runs.is_empty()
            && !h.app.command_palette_open()
            && start.elapsed() > std::time::Duration::from_millis(100)
        {
            break;
        }
        if start.elapsed() > limit {
            return Some(Err("the run never finished".into()));
        }
    }
    if let Some(failure) = h.app.command_toasts.get("probe") {
        return Some(Err(format!("{failure:?}")));
    }
    let panes: Vec<PaneId> = h.app.windows.iter().flat_map(|w| w.panes.keys().copied()).collect();
    let opened: Vec<PaneId> = panes.iter().copied().filter(|p| !before.contains(p)).collect();
    let ready: Vec<PaneId> = panes
        .iter()
        .copied()
        .filter(|&p| {
            h.app
                .windows
                .iter()
                .find_map(|w| w.panes.get(&p))
                .and_then(|pane| match pane {
                    Pane::View(view) => Some(view.name.clone()),
                    Pane::Terminal(terminal) => terminal.name.clone(),
                    Pane::Portal(_) => None,
                })
                .as_deref()
                == Some("Ready")
        })
        .collect();
    Some(match ready.as_slice() {
        [p] if *p == invoker => Ok(Named::Invoker),
        [p] if *p == b => Ok(Named::B),
        [p] if opened == [*p] => Ok(Named::Opened),
        other => Err(format!("named {other:?} (invoker {invoker}, b {b}, opened {opened:?})")),
    })
}

/// Review 4 of PR 3495: every entry point that starts a saved-command run,
/// one row each, through the same three probes. Main steps act for the
/// invoking pane; `on_load` acts for the pane the run's own steps last moved
/// focus to; a nested `--on-load` acts for the pane its step opened. A new
/// entry point needs a row in `Entry`.
#[test]
fn every_saved_command_entry_point_names_the_pane_the_rule_says() {
    let entries = [
        Entry::PaletteRow,
        Entry::PaletteForm,
        Entry::Chord,
        Entry::ChordForm,
        Entry::ShellRun,
        Entry::PaneNewOnLoad,
        Entry::NestedOnLoad,
    ];
    let mut failures = Vec::new();
    for entry in entries {
        for probe in 1..=3 {
            let Some(got) = run_probe(entry, probe) else {
                continue;
            };
            let want = expected(entry, probe);
            if got.as_ref() != Ok(&want) {
                failures.push(format!("{entry:?} probe {probe}: want {want:?}, got {got:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Review 4 of PR 3495, item 2: a nested `--on-load` frame whose steps move
/// no focus leaves its parent `on_load` frame on its own pane. From A, open
/// background tab B whose `--on-load` opens another background tab with
/// `--on-load true`, then names "the pane": that is B.
#[test]
fn a_nested_on_load_that_moves_no_focus_leaves_its_parent_on_its_pane() {
    let mut h = HostHarness::new();
    let (_, invoker) = two_panes(&mut h);
    h.write_saved_command_fixture(
        "probe",
        toml::Table::from_iter([(
            "steps".into(),
            vec![
                "pane new --tab --no-focus --on-load \"pane new --tab --no-focus --on-load true\" --on-load \"pane name Ready\"".to_string(),
            ]
            .into(),
        )]),
    );
    h.focus_pane(invoker);
    h.run_frames(3);
    let before: Vec<PaneId> = h.app.windows.iter().flat_map(|w| w.panes.keys().copied()).collect();
    h.app.queue_user_command("probe", None);
    h.app.drain_pending_user_commands();
    let start = std::time::Instant::now();
    while !h.app.user_command_runs.is_empty() {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "run unfinished");
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(h.app.command_toasts.get("probe").is_none(), "{:?}", h.app.command_toasts.get("probe"));
    let mut opened: Vec<PaneId> = h
        .app
        .windows
        .iter()
        .flat_map(|w| w.panes.keys().copied())
        .filter(|p| !before.contains(p))
        .collect();
    opened.sort_unstable();
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!(pane_title(&h, opened[0]).as_deref(), Some("Ready"), "B is named");
    assert_ne!(pane_title(&h, invoker).as_deref(), Some("Ready"), "A is not");
}

/// Review 4 of PR 3495, item 1: a shell `run = "..."` command's `on_load`
/// is an `on_load` frame: `pane focus B` then `pane name Ready` names B, as
/// on alpha.
#[test]
fn a_shell_run_commands_on_load_follows_the_focus_its_steps_move() {
    assert_eq!(run_probe(Entry::ShellRun, 2).unwrap(), Ok(Named::B));
}
