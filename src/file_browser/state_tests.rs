//! Stint 1936: `plexi pane state` shows what the person sees in the Explorer.

use super::{ExplorerPrefs, FileBrowserView, FileOperation, FileOperationClipboard};
use std::path::PathBuf;

fn state(view: &FileBrowserView) -> serde_json::Value {
    crate::app::view_trait::View::semantic_state(view).expect("the Explorer reports state")
}

fn paths(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list of paths")
        .iter()
        .map(|p| p.as_str().expect("path string").to_string())
        .collect()
}

fn opened(dir: &std::path::Path, names: &[&str]) -> FileBrowserView {
    for name in names {
        std::fs::write(dir.join(name), b"x").expect("write");
    }
    let mut view = FileBrowserView::new(dir.to_path_buf());
    view.settle();
    view
}

#[test]
fn pane_state_reports_explorer_selection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    let mut view = opened(&root, &["a.txt", "b.txt", "c.txt"]);

    let one = state(&view);
    assert_eq!(one["kind"], "file_browser");
    assert_eq!(one["folder"], root.to_string_lossy().as_ref());
    assert_eq!(one["mode"], "browsing");
    assert_eq!(one["loading"], false);
    assert_eq!(one["entry_count"], 3);
    let first = view.entries[0].path.clone();
    assert_eq!(paths(&one["selected_paths"]), vec![first.to_string_lossy()]);

    let picked: Vec<PathBuf> = view.entries[1..].iter().map(|e| e.path.clone()).collect();
    view.multi_selected = picked.iter().cloned().collect();
    let many = state(&view);
    let mut want: Vec<String> = picked.iter().map(|p| p.to_string_lossy().into()).collect();
    want.sort();
    let mut got = paths(&many["selected_paths"]);
    got.sort();
    assert_eq!(got, want);
    assert_eq!(many["selected_count"], 2);

    let empty_dir = tempfile::tempdir().expect("tempdir");
    let mut empty = FileBrowserView::new(empty_dir.path().to_path_buf());
    empty.settle();
    let none = state(&empty);
    assert_eq!(none["entry_count"], 0);
    assert_eq!(none["selected_paths"], serde_json::json!([]));
    assert_eq!(none["selected_count"], 0);
    assert_eq!(none["loading"], false);
}

#[test]
fn pane_state_reports_loading_and_the_listing_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut view = FileBrowserView::with_prefs(dir.path().to_path_buf(), &ExplorerPrefs::default());
    let loading = state(&view);
    assert_eq!(loading["loading"], true);
    assert_eq!(loading["selected_paths"], serde_json::json!([]));
    view.settle();
    assert_eq!(state(&view)["loading"], false);

    let missing = dir.path().join("gone");
    let mut broken = FileBrowserView::with_prefs(missing, &ExplorerPrefs::default());
    broken.settle();
    let failed = state(&broken);
    assert_eq!(failed["loading"], false);
    assert!(failed["error"].is_string(), "{failed}");
}

#[test]
fn pane_state_reports_modes_and_the_pending_operation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    let mut view = opened(&root, &["a.txt", "b.txt"]);

    view.request_move_selected_to_trash();
    let confirm = state(&view);
    assert_eq!(confirm["mode"], "confirm_trash");
    assert_eq!(
        paths(&confirm["pending_trash"]),
        vec![view.entries[view.selected].path.to_string_lossy()]
    );
    view.pending_operation = None;

    view.open_rename_modal();
    assert_eq!(state(&view)["mode"], "rename");
    view.rename_path = None;

    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Copy,
        paths: vec![root.join("a.txt")],
    });
    let target = tempfile::tempdir().expect("target");
    view.navigate_into(PathBuf::from(target.path()));
    view.settle();
    view.start_paste().expect("paste starts");
    let running = state(&view);
    assert_eq!(running["operation"]["running"], "copy");
    assert_eq!(running["operation"]["items"], 1);
    view.settle();
    let done = state(&view);
    assert_eq!(done["operation"]["running"], serde_json::Value::Null);
    assert!(done["operation"]["note"].is_string(), "{done}");
}
