//! Stint 1975: a folder asked for stays pending while the Explorer keeps
//! showing the folder it has, and commits when its listing lands.

use super::{ExplorerPrefs, FileBrowserView};

fn state(view: &FileBrowserView) -> serde_json::Value {
    crate::app::view_trait::View::semantic_state(view).expect("the Explorer reports state")
}

fn names(view: &FileBrowserView) -> Vec<String> {
    let mut names: Vec<String> = view
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    names.sort();
    names
}

/// `root/{sub/inner.txt, other/deep/, top.txt}`, listed.
fn fixture() -> (FileBrowserView, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("sub")).expect("mkdir sub");
    std::fs::create_dir_all(root.join("other/deep")).expect("mkdir deep");
    std::fs::write(root.join("sub/inner.txt"), b"x").expect("write inner");
    std::fs::write(root.join("top.txt"), b"x").expect("write top");
    let mut view = FileBrowserView::new(root.to_path_buf());
    view.settle();
    (view, dir)
}

#[test]
fn the_folder_shown_stays_until_the_next_one_is_read() {
    let (mut view, dir) = fixture();
    let root = dir.path().to_path_buf();
    view.hold_listing_for_test(true);

    view.navigate_into(root.join("sub"));
    assert_eq!(view.cwd, root, "the breadcrumb stays on the folder shown");
    assert_eq!(names(&view), ["other", "sub", "top.txt"]);
    let pending = state(&view);
    assert_eq!(pending["loading"], true);
    assert_eq!(
        pending["pending_folder"],
        root.join("sub").to_string_lossy().as_ref()
    );
    assert_eq!(pending["folder"], root.to_string_lossy().as_ref());

    view.hold_listing_for_test(false);
    view.settle();
    assert_eq!(
        view.cwd,
        root.join("sub"),
        "rows and folder switch together"
    );
    assert_eq!(names(&view), ["inner.txt"]);
    let landed = state(&view);
    assert_eq!(landed["loading"], false);
    assert_eq!(landed["pending_folder"], serde_json::Value::Null);
}

#[test]
fn back_pressed_twice_lands_on_the_second_target() {
    let (mut view, dir) = fixture();
    let root = dir.path().to_path_buf();
    view.navigate_into(root.join("sub"));
    view.settle();
    view.navigate_into(root.join("sub"));
    view.settle();
    view.navigate_up();
    view.settle();
    view.navigate_into(root.join("other"));
    view.settle();
    view.navigate_into(root.join("other/deep"));
    view.settle();

    assert!(view.go_back());
    assert!(view.go_back());
    assert_eq!(view.cwd, root.join("other/deep"), "nothing switched yet");
    view.settle();
    assert_eq!(view.cwd, root, "the second Back wins");
    assert!(view.listing_error.is_none());
    assert_eq!(state(&view)["loading"], false);

    assert!(view.go_forward());
    view.settle();
    assert_eq!(view.cwd, root.join("other"));
}

#[test]
fn a_refresh_of_the_folder_shown_does_not_replace_the_pending_one() {
    let (mut view, dir) = fixture();
    let root = dir.path().to_path_buf();
    view.hold_listing_for_test(true);
    view.navigate_into(root.join("sub"));

    view.refresh_after_external_change();
    view.refresh();
    view.hold_listing_for_test(false);
    view.settle();

    assert_eq!(view.cwd, root.join("sub"), "the pending folder won");
    assert_eq!(names(&view), ["inner.txt"]);
    assert!(!view.is_loading());
}

#[test]
fn a_folder_that_cannot_be_read_commits_with_its_error() {
    let (mut view, dir) = fixture();
    let missing = dir.path().join("gone");
    view.navigate_into(missing.clone());
    view.settle();

    assert_eq!(view.cwd, missing);
    assert!(view.listing_error.is_some(), "the error shows as before");
    assert_eq!(state(&view)["loading"], false, "not stuck pending");
}

#[test]
fn esc_up_still_selects_the_folder_it_came_from() {
    let (mut view, dir) = fixture();
    let root = dir.path().to_path_buf();
    view.select_path(&root.join("sub"));
    view.navigate_into(root.join("sub"));
    view.settle();
    view.navigate_up();
    view.settle();

    assert_eq!(view.cwd, root);
    assert_eq!(view.selected_paths(), [root.join("sub")]);
}

#[test]
fn the_first_listing_shows_no_loading_text_and_a_pending_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let view = FileBrowserView::with_prefs(dir.path().to_path_buf(), &ExplorerPrefs::default());
    assert!(view.is_loading());
    assert_eq!(
        state(&view)["pending_folder"],
        dir.path().to_string_lossy().as_ref()
    );
    assert!(view.entries.is_empty() && view.listed_dir.is_none());
}
