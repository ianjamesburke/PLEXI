//! Stint 1940: Ctrl+Enter is the keyboard right-click. Both open one
//! host-drawn actions menu of the view's registry commands, bound to the view
//! and selection captured when it opened; Up, Down, Enter and Esc drive it.

use super::view_commands::{explorer, open_explorer};
use super::*;
use crate::app::FocusKind;

pub(super) fn ctrl_enter(h: &mut PlexiUiHarness) {
    h.harness()
        .key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Enter);
    h.run_steps(3);
}

pub(super) fn press(h: &mut PlexiUiHarness, key: egui::Key) {
    h.harness().key_press(key);
    h.run_steps(3);
}

pub(super) fn menu_ids(h: &mut PlexiUiHarness) -> Option<Vec<String>> {
    h.with_app(|app| app.actions_menu.as_ref().map(|menu| menu.command_ids()))
}

/// Right-click at `at` through the real pointer path.
pub(super) fn right_click(h: &mut PlexiUiHarness, at: egui::Pos2) {
    let input = h.harness().input_mut();
    input.events.push(egui::Event::PointerMoved(at));
    for pressed in [true, false] {
        input.events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    h.run_steps(3);
}

pub(super) fn selected_row_center(h: &mut PlexiUiHarness, pane: u64) -> egui::Pos2 {
    h.with_app_mut(|app| {
        let (anchor, _) = crate::app::view_trait::View::keyboard_actions_menu(explorer(app, pane))
            .expect("the selected row was drawn");
        // The anchor sits on the row's bottom edge; aim inside the row.
        anchor - egui::vec2(0.0, crate::ui::style::SPACE_SM)
    })
}

/// Ctrl+Enter and right-click on the same selected row open the same menu
/// with the same command ids, every one a registry id from stint 1937.
#[test]
fn ctrl_enter_and_right_click_open_the_same_menu() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    let expected: Vec<String> = h.with_app_mut(|app| {
        app.pane_view_commands(pane, crate::host::keys::ViewCommandSet::Selection)
            .iter()
            .map(|command| command.action.command_id().into_owned())
            .collect()
    });

    let logs = crate::testing::test_log::capture();
    ctrl_enter(&mut h);
    assert_eq!(menu_ids(&mut h).as_ref(), Some(&expected));
    assert_eq!(
        h.with_app(|app| app.focus_stack.top()),
        Some(FocusKind::ActionsMenu)
    );
    assert!(
        h.harness().query_by_label("Move to Trash").is_some(),
        "the menu is drawn"
    );
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: opened view=file_browser")
        && line.contains("route=keyboard")));
    press(&mut h, egui::Key::Escape);
    assert_eq!(menu_ids(&mut h), None);

    let at = selected_row_center(&mut h, pane);
    right_click(&mut h, at);
    assert_eq!(menu_ids(&mut h).as_ref(), Some(&expected));
    assert!(logs
        .lines()
        .iter()
        .any(|line| line.contains("actions_menu: opened") && line.contains("route=pointer")));
}

/// Down moves past disabled rows; Enter runs the highlighted command on the
/// Explorer captured when the menu opened, even after focus moved away.
#[test]
fn down_then_enter_runs_the_highlighted_command_on_the_captured_target() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_a_dir, a_file, a) = open_explorer(&mut h, "alpha.txt");
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    ctrl_enter(&mut h);
    let cursor_id = |h: &mut PlexiUiHarness| {
        h.with_app(|app| {
            let menu = app.actions_menu.as_ref()?;
            Some(menu.entries[menu.cursor?].command_id.clone())
        })
    };
    assert_eq!(cursor_id(&mut h).as_deref(), Some("explorer/copy"));
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(cursor_id(&mut h).as_deref(), Some("explorer/cut"));
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(
        cursor_id(&mut h).as_deref(),
        Some("explorer/copy-path"),
        "Paste acts on the folder, so the row menu does not list it"
    );

    let logs = crate::testing::test_log::capture();
    h.focus_pane(b).unwrap();
    press(&mut h, egui::Key::Enter);
    let copied = |h: &mut PlexiUiHarness, pane| {
        h.with_app_mut(|app| explorer(app, pane).last_copied_path.clone())
    };
    assert_eq!(copied(&mut h, a), Some(a_file.display().to_string()));
    assert_eq!(
        copied(&mut h, b),
        None,
        "no retarget to the focused Explorer"
    );
    assert_eq!(menu_ids(&mut h), None, "running a command closes the menu");
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: run id=explorer/copy-path")
        && line.contains(&format!("pane={a}"))));
}

/// Esc closes the menu and hands input back to the Explorer with its
/// focus and selection as they were; the keys the menu took never moved
/// the Explorer's selection.
#[test]
fn esc_restores_focus_and_selection() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.path().join(name), b"x").expect("write fixture");
    }
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
    let selection =
        |h: &mut PlexiUiHarness| h.with_app_mut(|app| explorer(app, pane).selected_paths());
    let before = selection(&mut h);
    assert_eq!(before.len(), 1);

    ctrl_enter(&mut h);
    press(&mut h, egui::Key::ArrowDown);
    press(&mut h, egui::Key::ArrowDown);
    press(&mut h, egui::Key::Escape);
    assert_eq!(menu_ids(&mut h), None);
    assert_eq!(h.with_app(|app| app.focus_stack.top()), None);
    assert_eq!(h.with_app(|app| app.active_focused_pane_id()), Some(pane));
    assert_eq!(
        selection(&mut h),
        before,
        "the menu's keys never reached the list"
    );

    // Input is the Explorer's again: Down now moves its selection.
    press(&mut h, egui::Key::ArrowDown);
    assert_ne!(selection(&mut h), before);
}

/// Closing the menu's target before Enter refuses by name; nothing runs.
#[test]
fn closing_the_target_before_enter_is_a_named_refusal() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_b_dir, _b_file, b) = open_explorer(&mut h, "bravo.txt");
    let (_a_dir, _a_file, a) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(a).unwrap();
    h.run_steps(2);

    ctrl_enter(&mut h);
    press(&mut h, egui::Key::ArrowDown);
    press(&mut h, egui::Key::ArrowDown);
    assert!(menu_ids(&mut h).is_some());
    h.with_app_mut(|app| app.close_pane_by_id(a));
    h.run_steps(2);
    press(&mut h, egui::Key::Enter);
    let hint = h.with_app(|app| {
        app.attention_queue
            .transient_hint
            .as_ref()
            .map(|(hint, _)| hint.clone())
    });
    assert_eq!(
        hint.as_deref(),
        Some("Copy Path is unavailable: its Explorer closed.")
    );
    assert_eq!(
        h.with_app_mut(|app| explorer(app, b).last_copied_path.clone()),
        None,
        "the other Explorer ran nothing"
    );
}

/// A view that records every key it receives.
struct KeyRecorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl crate::app::view_trait::View for KeyRecorder {
    fn type_id(&self) -> &'static str {
        "key-recorder"
    }

    fn display_name(&self) -> String {
        "Palette Spell".to_string()
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &crate::app::view_trait::ViewRenderContext<'_>) {}

    fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        let mut seen = self.0.lock().expect("recorded keys");
        for event in input.events() {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            {
                seen.push(format!("{modifiers:?}+{key:?}"));
            }
        }
        crate::app::view_trait::KeyDisposition::Passthrough
    }

    fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        if let plexi_protocol::PlexiEvent::Action { action, .. } = event {
            self.0
                .lock()
                .expect("recorded keys")
                .push(format!("action:{action}"));
        }
    }
}

/// A plugin view gets the menu from its manifest commands with no plugin
/// code, never sees Ctrl+Enter itself, and Enter runs the manifest handler.
#[test]
fn plugin_view_gets_the_menu_from_its_manifest_commands() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let root = super::palette::root_context_in_workspace(&mut h)
        .canonicalize()
        .unwrap();
    super::palette::install_spell_plugin(&root);
    add_focused_pane(&mut h);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let pane =
        super::palette::open_spell_view_with(&mut h, &root, Box::new(KeyRecorder(seen.clone())));
    h.run_steps(2);

    ctrl_enter(&mut h);
    assert_eq!(
        menu_ids(&mut h),
        Some(vec!["plugin/palette-spell.check".to_string()])
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|key| !key.ends_with("+Enter")),
        "the host owns Ctrl+Enter in a plugin view: {:?}",
        seen.lock().unwrap()
    );
    press(&mut h, egui::Key::Enter);
    assert!(
        seen.lock()
            .unwrap()
            .contains(&"action:check_document".to_string()),
        "Enter ran the manifest handler on pane {pane}: {:?}",
        seen.lock().unwrap()
    );
}

/// Ctrl+Enter is host-reserved: a `[keys]` binding of it is a named error.
#[test]
fn ctrl_enter_is_reserved_against_user_bindings() {
    let bindings = crate::host::keys::build_key_bindings(None);
    let keys =
        std::collections::HashMap::from([("ctrl+enter".to_string(), "run:deploy".to_string())]);
    let errors = crate::host::keys::validate_user_keys(&keys, &bindings);
    assert_eq!(
        errors,
        vec![
            "[keys] `ctrl+enter` (\"run:deploy\") conflicts with reserved shortcut `show_actions`"
        ]
    );
}

/// Visual review: the menu on an Explorer row, wide and narrow.
// layout-surface: src/ui/actions_menu.rs
#[test]
fn screenshot_actions_menu_on_explorer_row() {
    for (width, suffix) in [(1168.0, "_normal"), (520.0, "_narrow")] {
        let mut h = PlexiUiHarness::new_sized(width, 720.0);
        let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
        h.focus_pane(pane).unwrap();
        h.run_steps(2);
        ctrl_enter(&mut h);
        press(&mut h, egui::Key::ArrowDown);
        assert!(h.harness().query_by_label("Copy Path").is_some());
        h.save_screenshot(&evidence_png!(suffix))
            .expect("render failed");
    }
}

/// The Actions button's full menu shows every row when the screen has room
/// below it (stint 1965 item 5), also after the shorter row menu was open:
/// it is not cut to the size an earlier menu had.
#[test]
fn screenshot_actions_button_menu_shows_every_row_when_there_is_room() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 900.0);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    ctrl_enter(&mut h);
    assert!(menu_ids(&mut h).is_some(), "the row menu opened");
    press(&mut h, egui::Key::Escape);
    assert_eq!(menu_ids(&mut h), None);
    h.harness().get_by_label("Actions \u{2304}").click();
    h.run_steps(4);
    let titles: Vec<String> = h.with_app(|app| {
        app.actions_menu
            .as_ref()
            .expect("the Actions button opened the menu")
            .entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect()
    });
    assert!(
        titles.len() > 8,
        "the full menu has more than 8 rows: {titles:?}"
    );
    h.save_screenshot(&evidence_png!())
        .expect("render the Actions menu");
    for title in &titles {
        let whole = h.harness().output().shapes.iter().any(|clipped| {
            matches!(&clipped.shape, egui::Shape::Text(text)
                if text.galley.text() == title
                    && clipped.clip_rect.contains_rect(text.visual_bounding_rect()))
        });
        assert!(whole, "{title:?} must be on screen, unclipped");
    }
}

/// Stint 1966: in a window too short for the full Actions menu it scrolls;
/// Down reaches the last row, and the selected row is always painted whole.
#[test]
fn actions_menu_scrolls_to_keep_the_selected_row_in_view_in_a_short_window() {
    let scale = 1.3;
    let mut h = PlexiUiHarness::new_sized_scaled(1168.0 * scale, 330.0 * scale, scale);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    h.harness().get_by_label("Actions \u{2304}").click();
    h.run_steps(4);
    let titles: Vec<String> = h.with_app(|app| {
        app.actions_menu
            .as_ref()
            .expect("the Actions button opened the menu")
            .entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect()
    });
    let screen = h.harness().ctx.content_rect();
    let painted_whole = |h: &mut PlexiUiHarness, title: &str| {
        h.harness().output().shapes.iter().any(|clipped| {
            matches!(&clipped.shape, egui::Shape::Text(text)
                if text.galley.text() == title
                    && clipped.clip_rect.contains_rect(text.visual_bounding_rect())
                    && screen.contains_rect(clipped.clip_rect))
        })
    };
    let mut reached_last = false;
    for _ in 0..titles.len() + 2 {
        press(&mut h, egui::Key::ArrowDown);
        let selected = h.with_app(|app| {
            let menu = app.actions_menu.as_ref()?;
            Some(menu.entries[menu.cursor?].title.clone())
        });
        let selected = selected.expect("a row is selected");
        assert!(
            painted_whole(&mut h, &selected),
            "selected row {selected:?} must be painted whole inside the menu"
        );
        reached_last |= selected == "Move to Trash";
    }
    assert!(reached_last, "Down must reach Move to Trash: {titles:?}");
    h.save_screenshot(&evidence_png!())
        .expect("render the scrolled Actions menu");
}

/// Stint 1976: the menu's rows keep one width whether or not the list
/// scrolls. The full Actions menu fits a tall window and scrolls in a short
/// one; the right-aligned chord of its first row must not move between them.
fn first_row_right_edge(window_height: f32, screenshot: Option<&str>) -> f32 {
    let mut h = PlexiUiHarness::new_sized(1168.0, window_height);
    let (_dir, _file, pane) = open_explorer(&mut h, "alpha.txt");
    h.focus_pane(pane).unwrap();
    h.run_steps(2);
    h.harness().get_by_label("Actions \u{2304}").click();
    h.run_steps(4);
    let first = h.with_app(|app| {
        app.actions_menu
            .as_ref()
            .expect("the Actions button opened the menu")
            .entries[0]
            .title
            .clone()
    });
    let texts: Vec<(egui::Pos2, f32, String, egui::Rect)> = h
        .harness()
        .output()
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some((
                text.pos,
                text.visual_bounding_rect().max.x,
                text.galley.text().to_owned(),
                shape.clip_rect,
            )),
            _ => None,
        })
        .collect();
    let title = texts
        .iter()
        .filter(|(_, _, text, _)| *text == first)
        .max_by(|a, b| a.0.x.total_cmp(&b.0.x))
        .expect("the first row is painted");
    // The right edge of everything on the first row's lines inside the menu.
    let edge = texts
        .iter()
        .filter(|(pos, _, _, clip)| *clip == title.3 && (-6.0..30.0).contains(&(pos.y - title.0.y)))
        .map(|(_, right, _, _)| *right)
        .fold(f32::MIN, f32::max);
    if let Some(path) = screenshot {
        h.save_screenshot(path).expect("render the Actions menu");
    }
    edge
}

#[test]
fn actions_menu_rows_do_not_shift_when_the_list_starts_to_scroll() {
    let fits = first_row_right_edge(900.0, None);
    let scrolls = first_row_right_edge(330.0, None);
    assert_eq!(fits, scrolls, "menu rows moved with overflow");
}

#[test]
fn screenshot_actions_menu_with_and_without_overflow() {
    first_row_right_edge(900.0, Some(&evidence_png!("_fits")));
    first_row_right_edge(330.0, Some(&evidence_png!("_scrolls")));
}

/// An Explorer over a folder of three files, focused.
fn open_explorer_with_three_files(h: &mut PlexiUiHarness) -> (tempfile::TempDir, u64) {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.path().join(name), b"x").expect("write fixture");
    }
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
    (dir, pane)
}

fn cursor_command(h: &mut PlexiUiHarness) -> Option<String> {
    h.with_app(|app| {
        let menu = app.actions_menu.as_ref()?;
        Some(menu.entries[menu.cursor?].command_id.clone())
    })
}

fn submenu_cursor(h: &mut PlexiUiHarness) -> Option<usize> {
    h.with_app(|app| app.actions_menu.as_ref()?.submenu.as_ref()?.cursor)
}

/// Stint 1974: bare J and K are Down and Up in the actions menu. Opened by
/// right-click on an Explorer row: J twice then K moves down two enabled rows
/// and back one, and neither key reaches the Explorer behind the menu.
#[test]
fn j_and_k_move_the_highlight_as_down_and_up_do() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, pane) = open_explorer_with_three_files(&mut h);
    let selected_before = h.with_app_mut(|app| explorer(app, pane).selected_paths());
    let at = selected_row_center(&mut h, pane);
    right_click(&mut h, at);
    assert_eq!(cursor_command(&mut h).as_deref(), Some("explorer/copy"));

    press(&mut h, egui::Key::J);
    assert_eq!(cursor_command(&mut h).as_deref(), Some("explorer/cut"));
    press(&mut h, egui::Key::J);
    assert_eq!(
        cursor_command(&mut h).as_deref(),
        Some("explorer/copy-path")
    );
    press(&mut h, egui::Key::K);
    assert_eq!(cursor_command(&mut h).as_deref(), Some("explorer/cut"));

    assert!(menu_ids(&mut h).is_some(), "J and K leave the menu open");
    assert_eq!(
        h.with_app_mut(|app| explorer(app, pane).selected_paths()),
        selected_before,
        "J and K never reach the Explorer list behind the menu"
    );
}

/// The Actions menu of an empty folder has disabled rows (Paste, Back,
/// Forward) and a Sort by submenu: J and K walk the same cursors Down and Up
/// do, skipping the disabled rows, at the top level and inside the submenu.
#[test]
fn j_and_k_follow_down_and_up_past_disabled_rows_and_in_a_submenu() {
    let walk = |down: egui::Key, up: egui::Key| {
        let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
        let dir = tempfile::tempdir().expect("tempdir");
        h.open_file_browser(dir.path().to_path_buf());
        h.run_steps(3);
        ctrl_enter(&mut h);
        let mut trace = Vec::new();
        // Past the disabled rows to Sort by, then back up once, then down.
        for key in [up, up, down, down, down, down, down] {
            press(&mut h, key);
            trace.push((cursor_command(&mut h), submenu_cursor(&mut h)));
        }
        for _ in 0..30 {
            let on_group = h.with_app(|app| {
                let menu = app.actions_menu.as_ref().expect("an open menu");
                menu.cursor.is_some_and(|row| menu.entries[row].is_group())
            });
            if on_group {
                break;
            }
            press(&mut h, down);
        }
        press(&mut h, egui::Key::ArrowRight);
        for key in [down, down, up, down, up, up, up] {
            press(&mut h, key);
            trace.push((cursor_command(&mut h), submenu_cursor(&mut h)));
        }
        assert!(
            trace.iter().any(|(_, sub)| sub.is_some_and(|row| row > 0)),
            "the walk moved inside the submenu: {trace:?}"
        );
        trace
    };
    assert_eq!(
        walk(egui::Key::J, egui::Key::K),
        walk(egui::Key::ArrowDown, egui::Key::ArrowUp)
    );
}

/// J with Cmd or Ctrl held is not a menu key.
#[test]
fn j_with_a_command_modifier_does_not_move_the_highlight() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, pane) = open_explorer_with_three_files(&mut h);
    let at = selected_row_center(&mut h, pane);
    right_click(&mut h, at);
    let before = cursor_command(&mut h);
    for modifiers in [egui::Modifiers::CTRL, egui::Modifiers::COMMAND] {
        h.harness().key_press_modifiers(modifiers, egui::Key::J);
        h.run_steps(3);
        h.harness().key_press_modifiers(modifiers, egui::Key::K);
        h.run_steps(3);
        assert_eq!(cursor_command(&mut h), before, "{modifiers:?}+J/K moved it");
    }
}

/// Visual review: the highlight after J on the Explorer's row menu.
#[test]
fn screenshot_actions_menu_after_j() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let (_dir, pane) = open_explorer_with_three_files(&mut h);
    let at = selected_row_center(&mut h, pane);
    right_click(&mut h, at);
    press(&mut h, egui::Key::J);
    press(&mut h, egui::Key::J);
    assert_eq!(
        cursor_command(&mut h).as_deref(),
        Some("explorer/copy-path")
    );
    h.save_screenshot(&evidence_png!())
        .expect("render the menu after J");
}
