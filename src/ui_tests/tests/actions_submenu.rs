//! Stint 1959: a view command may declare a group; the host actions menu
//! draws the group as one row that breaks out into a submenu. The Explorer's
//! seven Sort commands share the group "Sort by". Right or Enter opens it,
//! Left or Esc closes only it, hovering opens it after a short delay and it
//! survives the pointer travelling diagonally into it.

use super::actions_menu::{ctrl_enter, menu_ids, press};
use super::*;
use crate::app::actions_menu::ActionsMenu;
use crate::host::keys::CommandMark;

const GROUP: &str = "Sort by";

fn with_menu<T>(h: &mut PlexiUiHarness, read: impl FnOnce(&ActionsMenu) -> T) -> Option<T> {
    h.with_app(|app| app.actions_menu.as_ref().map(read))
}

/// An Explorer over an empty folder, focused, with its Actions menu open
/// (Ctrl+Enter with nothing selected opens the Actions menu).
fn open_actions(h: &mut PlexiUiHarness) -> u64 {
    let dir = tempfile::tempdir().expect("tempdir");
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    // The folder lives as long as the harness; leak it so the Explorer keeps
    // a real cwd for the whole test.
    std::mem::forget(dir);
    let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
    ctrl_enter(h);
    assert!(menu_ids(h).is_some(), "the Actions menu opened");
    pane
}

fn group_index(h: &mut PlexiUiHarness) -> usize {
    with_menu(h, |menu| {
        menu.entries
            .iter()
            .position(|entry| entry.title == GROUP)
            .expect("a Sort by row")
    })
    .expect("an open menu")
}

fn cursor_title(h: &mut PlexiUiHarness) -> Option<String> {
    with_menu(h, |menu| Some(menu.entries[menu.cursor?].title.clone())).flatten()
}

/// `(group row, highlighted child)` while a submenu is open.
fn submenu(h: &mut PlexiUiHarness) -> Option<(usize, Option<usize>)> {
    with_menu(h, |menu| {
        menu.submenu.as_ref().map(|sub| (sub.parent, sub.cursor))
    })
    .flatten()
}

fn child_id(h: &mut PlexiUiHarness, index: usize) -> String {
    with_menu(h, |menu| {
        menu.entries[menu.submenu.as_ref().expect("a submenu").parent].children[index]
            .command_id
            .clone()
    })
    .expect("an open menu")
}

/// Down until the Sort by row is highlighted.
fn down_to_group(h: &mut PlexiUiHarness) {
    for _ in 0..32 {
        if cursor_title(h).as_deref() == Some(GROUP) {
            return;
        }
        press(h, egui::Key::ArrowDown);
    }
    panic!("Sort by is not an enabled row");
}

/// Open Sort by from the keyboard and run `id` from it.
fn run_sort_from_keyboard(h: &mut PlexiUiHarness, id: &str) {
    ctrl_enter(h);
    down_to_group(h);
    press(h, egui::Key::ArrowRight);
    for _ in 0..16 {
        let current = submenu(h)
            .and_then(|(_, cursor)| cursor)
            .map(|at| child_id(h, at));
        if current.as_deref() == Some(id) {
            press(h, egui::Key::Enter);
            return;
        }
        press(h, egui::Key::ArrowDown);
    }
    panic!("{id} is not an enabled row of Sort by");
}

/// The marks of the Sort by children, by command id.
fn marks(h: &mut PlexiUiHarness) -> Vec<(String, Option<CommandMark>)> {
    with_menu(h, |menu| {
        menu.entries[group_index_in(menu)]
            .children
            .iter()
            .map(|child| (child.command_id.clone(), child.mark))
            .collect()
    })
    .expect("an open menu")
}

fn group_index_in(menu: &ActionsMenu) -> usize {
    menu.entries
        .iter()
        .position(|entry| entry.title == GROUP)
        .expect("a Sort by row")
}

fn move_pointer(h: &mut PlexiUiHarness, at: egui::Pos2) {
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(at));
    h.run_steps(3);
}

fn row_rect(h: &mut PlexiUiHarness, index: usize) -> egui::Rect {
    with_menu(h, |menu| menu.shown.rows[index]).expect("an open menu")
}

fn sub_rect(h: &mut PlexiUiHarness) -> Option<egui::Rect> {
    with_menu(h, |menu| menu.shown.sub).flatten()
}

/// The seven Sort commands are one "Sort by" row in the Actions menu; the
/// ids stay the registry ids, and nothing else in the menu changed.
#[test]
fn sort_commands_render_as_one_sort_by_row() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    open_actions(&mut h);
    let (top, children): (Vec<String>, Vec<String>) = with_menu(&mut h, |menu| {
        let top = menu
            .entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect();
        let children = menu.entries[group_index_in(menu)]
            .children
            .iter()
            .map(|child| child.command_id.clone())
            .collect();
        (top, children)
    })
    .expect("an open menu");
    assert_eq!(top.iter().filter(|title| *title == GROUP).count(), 1);
    assert!(
        !top.iter().any(|title| title.starts_with("Sort by ")),
        "no Sort by ... row at the top level: {top:?}"
    );
    assert_eq!(
        children,
        [
            "explorer/sort-by-name",
            "explorer/sort-by-kind",
            "explorer/sort-by-size",
            "explorer/sort-by-modified",
            "explorer/sort-by-created",
            "explorer/sort-by-extension",
            "explorer/sort-by-permissions",
        ]
    );
    assert!(
        h.harness().query_by_label(GROUP).is_some(),
        "the row is drawn"
    );
    assert_eq!(submenu(&mut h), None, "closed until asked for");
}

/// Right opens the submenu on its first enabled row, Down then Enter runs
/// that sort on the captured Explorer; Left returns to the group row with
/// the menu open; Esc closes one level at a time.
#[test]
fn keyboard_opens_runs_and_closes_one_level_at_a_time() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let pane = open_actions(&mut h);
    let group = {
        down_to_group(&mut h);
        group_index(&mut h)
    };

    let logs = crate::testing::test_log::capture();
    press(&mut h, egui::Key::ArrowRight);
    assert_eq!(submenu(&mut h), Some((group, Some(0))), "first enabled row");
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: submenu opened group=Sort by")
        && line.contains("by=keyboard")));

    press(&mut h, egui::Key::ArrowLeft);
    assert_eq!(submenu(&mut h), None);
    assert_eq!(
        cursor_title(&mut h).as_deref(),
        Some(GROUP),
        "back on the group row"
    );

    press(&mut h, egui::Key::Enter);
    assert_eq!(
        submenu(&mut h),
        Some((group, Some(0))),
        "Enter opens it too"
    );
    press(&mut h, egui::Key::Escape);
    assert_eq!(submenu(&mut h), None, "Esc closed only the submenu");
    assert_eq!(cursor_title(&mut h).as_deref(), Some(GROUP));
    press(&mut h, egui::Key::Escape);
    assert_eq!(menu_ids(&mut h), None, "the second Esc closes the menu");

    // Up and Down stay inside the open submenu; Enter runs the sort on the
    // Explorer the menu was opened on.
    ctrl_enter(&mut h);
    down_to_group(&mut h);
    press(&mut h, egui::Key::ArrowRight);
    press(&mut h, egui::Key::ArrowDown);
    assert_eq!(submenu(&mut h), Some((group, Some(1))));
    assert_eq!(
        cursor_title(&mut h).as_deref(),
        Some(GROUP),
        "the parent stayed"
    );
    press(&mut h, egui::Key::ArrowUp);
    press(&mut h, egui::Key::ArrowUp);
    assert_eq!(
        submenu(&mut h),
        Some((group, Some(0))),
        "stops at the first row"
    );
    press(&mut h, egui::Key::ArrowDown);
    let logs = crate::testing::test_log::capture();
    press(&mut h, egui::Key::Enter);
    assert_eq!(menu_ids(&mut h), None, "running a command closes the menu");
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: run id=explorer/sort-by-kind")
        && line.contains(&format!("pane={pane}"))));
    ctrl_enter(&mut h);
    assert_eq!(
        marks(&mut h)
            .iter()
            .find(|(_, mark)| mark.is_some())
            .map(|(id, _)| id.as_str()),
        Some("explorer/sort-by-kind")
    );
}

/// Hovering the group row opens the submenu after a short delay, it survives
/// the pointer moving diagonally across a sibling row into it, and hovering
/// a sibling row away from it closes it.
#[test]
fn hover_opens_survives_a_diagonal_and_closes_on_a_sibling() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    open_actions(&mut h);
    let group = group_index(&mut h);
    let row = row_rect(&mut h, group);

    let logs = crate::testing::test_log::capture();
    move_pointer(&mut h, row.center());
    assert!(submenu(&mut h).is_some_and(|(parent, _)| parent == group));
    assert!(logs.lines().iter().any(|line| line
        .contains("actions_menu: submenu opened group=Sort by")
        && line.contains("by=mouse")));
    let sub = sub_rect(&mut h).expect("the submenu was drawn");
    // The Actions menu sits at the window's right edge: it flips left.
    let flipped = sub.right() <= row.left() + 1.0;
    assert!(
        flipped || sub.left() >= row.right() - 1.0,
        "it breaks out beside the menu: {sub:?} vs {row:?}"
    );

    // Diagonal: across the next sibling row, still inside the triangle from
    // where the pointer left the group row to the submenu's near edge.
    let edge = if flipped {
        row.left() + 6.0
    } else {
        row.right() - 6.0
    };
    let below = egui::pos2(edge, row.bottom() + row.height() * 0.5);
    move_pointer(&mut h, below);
    assert!(
        submenu(&mut h).is_some_and(|(parent, _)| parent == group),
        "still open while travelling"
    );
    let first_child = with_menu(&mut h, |menu| menu.shown.sub_rows[2]).expect("a submenu row");
    move_pointer(&mut h, first_child.center());
    assert_eq!(submenu(&mut h), Some((group, Some(2))));

    // A sibling row on the far side of the menu closes it.
    let sibling = row_rect(&mut h, 0);
    move_pointer(&mut h, sibling.center());
    assert_eq!(submenu(&mut h), None, "a sibling row closed it");
    assert!(menu_ids(&mut h).is_some(), "the menu stays open");

    // Click opens it at once.
    move_pointer(&mut h, row.center());
    move_pointer(&mut h, sibling.center());
    assert_eq!(submenu(&mut h), None);
    let input = h.harness().input_mut();
    for pressed in [true, false] {
        input.events.push(egui::Event::PointerButton {
            pos: row.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    h.run_steps(1);
    assert!(submenu(&mut h).is_some(), "a click opens it");
}

/// The active sort carries a mark with its direction; running the same sort
/// again reverses it and the mark follows.
#[test]
fn the_active_sort_is_marked_and_the_mark_follows() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    open_actions(&mut h);
    let marked = |h: &mut PlexiUiHarness| -> Vec<(String, CommandMark)> {
        marks(h)
            .into_iter()
            .filter_map(|(id, mark)| Some((id, mark?)))
            .collect()
    };
    assert_eq!(
        marked(&mut h),
        [(
            "explorer/sort-by-modified".to_string(),
            CommandMark::Descending
        )],
        "the default sort is newest first"
    );
    press(&mut h, egui::Key::Escape);

    run_sort_from_keyboard(&mut h, "explorer/sort-by-modified");
    ctrl_enter(&mut h);
    assert_eq!(
        marked(&mut h),
        [(
            "explorer/sort-by-modified".to_string(),
            CommandMark::Ascending
        )],
        "the same sort again reverses"
    );
    press(&mut h, egui::Key::Escape);

    run_sort_from_keyboard(&mut h, "explorer/sort-by-name");
    ctrl_enter(&mut h);
    assert_eq!(
        marked(&mut h),
        [("explorer/sort-by-name".to_string(), CommandMark::Ascending)],
        "the mark moved to Name"
    );
}

/// The Actions menu lists the folder's commands before the selection's, each
/// side in the order the Explorer declared; unavailable commands stay listed
/// with their reason. Cmd+P keeps its order.
#[test]
fn actions_lists_folder_commands_before_selection_commands() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let pane = open_actions(&mut h);
    // Cmd+P's list is the declared order: the selection's commands, then the
    // folder's.
    let palette: Vec<(String, bool)> = h.with_app_mut(|app| {
        app.pane_view_commands(pane, crate::host::keys::ViewCommandSet::All)
            .iter()
            .map(|command| {
                (
                    command.action.command_id().into_owned(),
                    command.on_selection,
                )
            })
            .collect()
    });
    assert_eq!(
        palette[0].0, "explorer/copy",
        "Cmd+P keeps the declared order"
    );
    let side = |on_selection: bool| -> Vec<String> {
        palette
            .iter()
            .filter(|(_, selection)| *selection == on_selection)
            .map(|(id, _)| id.clone())
            .collect()
    };
    let (folder, selection) = (side(false), side(true));
    for id in ["explorer/paste", "explorer/sort-by-name"] {
        assert!(
            folder.iter().any(|folder_id| folder_id == id),
            "{id} is a folder command: {folder:?}"
        );
    }
    assert_eq!(
        selection.first().map(String::as_str),
        Some("explorer/copy"),
        "Copy is a selection command"
    );
    let listed = menu_ids(&mut h).expect("an open menu");
    assert_eq!(
        listed,
        [folder, selection].concat(),
        "folder commands first, each side in its declared order"
    );
    let reason = with_menu(&mut h, |menu| {
        menu.entries
            .iter()
            .find(|entry| entry.command_id == "explorer/paste")
            .expect("a Paste row")
            .unavailable
    })
    .flatten();
    assert_eq!(
        reason,
        Some("Copy or cut an item first"),
        "Paste keeps its reason"
    );
}

/// Right-click on empty space opens the Actions menu, Sort by among its
/// folder commands, and leaves the selection alone.
#[test]
fn right_click_on_empty_space_offers_sort_by() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("only.txt"), b"x").expect("write fixture");
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
    let rect = h.with_app(|app| app.visible_pane_rect(pane).expect("pane rect"));
    super::actions_menu::right_click(&mut h, rect.center());
    let titles = with_menu(&mut h, |menu| {
        menu.entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect::<Vec<_>>()
    })
    .expect("the menu opened on empty space");
    assert!(titles.iter().any(|title| title == GROUP), "{titles:?}");
}

/// Visual review: the open Sort by submenu beside the row menu (right of
/// it), beside the Actions menu at the window's edge (flipped left), and at
/// a narrow width.
// layout-surface: src/ui/actions_menu.rs
#[test]
fn screenshot_sort_by_submenu() {
    for (width, suffix) in [(1168.0, "normal"), (520.0, "narrow")] {
        // Row menu: opens at the selected row, the submenu to its right.
        let mut h = PlexiUiHarness::new_sized(width, 720.0);
        let (_dir, _file, pane) = super::view_commands::open_explorer(&mut h, "alpha.txt");
        h.focus_pane(pane).unwrap();
        h.run_steps(2);
        ctrl_enter(&mut h);
        down_to_group(&mut h);
        press(&mut h, egui::Key::ArrowRight);
        assert!(sub_rect(&mut h).is_some());
        h.save_screenshot(&evidence_png!(format!("_row_{suffix}")))
            .expect("render failed");

        // Actions menu: right-aligned to its button, so the submenu flips.
        let mut h = PlexiUiHarness::new_sized(width, 720.0);
        open_actions(&mut h);
        down_to_group(&mut h);
        press(&mut h, egui::Key::ArrowRight);
        press(&mut h, egui::Key::ArrowDown);
        let sub = sub_rect(&mut h).expect("the submenu was drawn");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 720.0));
        assert!(
            screen.contains_rect(sub),
            "{sub:?} stays on screen at {width}"
        );
        h.save_screenshot(&evidence_png!(format!("_actions_{suffix}")))
            .expect("render failed");
    }
}
