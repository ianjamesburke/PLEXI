use super::*;

/// Pressing Enter on a text file in the File Explorer opens it in the builtin
/// text-editor as a split to the right of the explorer — never the OS opener
/// (stint 0506 item 5).
#[test]
fn explorer_enter_opens_text_file_in_text_editor_split() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let doc = tmp.path().join("readme.md");
    std::fs::write(&doc, "# hello").expect("seed doc");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let explorer = h.state().open_panes[0];
    h.focus_pane(explorer);
    h.run_frames(2);
    assert_eq!(h.pane_count(), 1);

    // The only entry (readme.md) is selected by default; Enter activates it.
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    wait_for_text_editor(&mut h, &doc);

    assert_eq!(
        h.pane_count(),
        2,
        "the text file opens a second pane, not the OS opener"
    );
    let opened = h.app.windows[0]
        .panes
        .iter()
        .find(|(id, _)| **id != explorer)
        .map(|(_, pane)| pane)
        .and_then(Pane::as_view)
        .expect("a new view pane");
    assert_eq!(opened.manifest_id, "text-editor");
}

#[test]
fn explorer_open_deduplicates_already_open_text_editor_pane() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let doc = tmp.path().join("readme.md");
    std::fs::write(&doc, "# hello").expect("seed doc");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let explorer = h.state().open_panes[0];
    h.focus_pane(explorer);
    h.run_frames(2);
    assert_eq!(h.pane_count(), 1);

    // First Enter opens `readme.md` in a new text-editor split.
    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    h.frame(egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });
    let editor_id = wait_for_text_editor(&mut h, &doc);
    assert_eq!(h.pane_count(), 2);
    let focused_id = |h: &HostHarness| {
        let win = &h.app.windows[0];
        win.focused_pane.and_then(|t| match win.tree.tiles.get(t) {
            Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
            _ => None,
        })
    };
    assert_eq!(focused_id(&h), Some(editor_id));

    // Focus the explorer again and press Enter on the same `readme.md`: must
    // focus the existing editor pane rather than spawning a third pane.
    h.focus_pane(explorer);
    h.run_frames(1);
    assert_eq!(focused_id(&h), Some(explorer));

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    h.run_frames(2);
    h.app.wait_for_file_opens_for_test();
    assert_eq!(
        h.pane_count(),
        2,
        "opening an already-open text file from File Explorer must not spawn a duplicate split"
    );
    assert_eq!(
        focused_id(&h),
        Some(editor_id),
        "opening an already-open text file from File Explorer must focus the existing editor pane"
    );
}

/// Opening a file from the File Explorer must split the editor next to the
/// explorer that requested it. The explorer emits `sender_pane_id: 0`; the
/// drain has to stamp the real pane id. Without that stamp the host logs
/// "anchor pane 0 not found" and splits whichever pane happens to be focused.
#[test]
fn explorer_open_anchors_text_editor_on_the_requesting_pane() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let doc = tmp.path().join("large");
    let contents = "A large Explorer document.\n".repeat(36_000);
    std::fs::write(&doc, &contents).expect("seed doc");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let browser = h.state().open_panes[0];
    let before: std::collections::HashSet<PaneId> =
        h.app.windows[0].panes.keys().copied().collect();
    // A second pane, focused, so a missing anchor would split THIS pane
    // rather than the explorer.
    h.app.open_builtin_view_pane(
        Box::new(crate::file_browser::FileBrowserView::new(
            tmp.path().to_path_buf(),
        )),
        crate::app::permissions::PluginPermissions::builtin(),
        tmp.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let decoy = *h.app.windows[0]
        .panes
        .keys()
        .find(|id| !before.contains(id))
        .expect("decoy pane");
    h.focus_pane(decoy);
    h.run_frames(1);

    {
        let pane = h.app.windows[0]
            .panes
            .get_mut(&browser)
            .and_then(Pane::as_view_mut)
            .expect("file browser pane");
        let crate::host::pane::ViewRuntime::Builtin(app) = &mut pane.runtime else {
            panic!("file browser is a builtin");
        };
        app.as_any_mut()
            .downcast_mut::<crate::file_browser::FileBrowserView>()
            .expect("file browser")
            .request_open_for_test(&doc);
    }
    let doc = doc.canonicalize().expect("canonical doc");
    let editor = wait_for_text_editor(&mut h, &doc);
    let threads = crate::app::file_open::prepared_on::threads(&doc);
    assert!(!threads.is_empty(), "the target was classified");
    assert!(
        threads
            .iter()
            .all(|thread| *thread != std::thread::current().id()),
        "Explorer classified the target on the host thread: {threads:?}"
    );
    let readers = crate::app::file_open::prepared_on::body_reads(&doc);
    assert_eq!(readers.len(), 1, "the editor body was read once");
    assert_ne!(
        readers[0],
        std::thread::current().id(),
        "the body read ran on the host thread"
    );
    assert_eq!(h.app.focused_pane_id(), Some(editor));
    let buffer = h.app.windows[0].panes[&editor]
        .as_view()
        .and_then(|view| view.runtime.editor_buffer())
        .expect("open text buffer");
    assert_eq!(buffer.text, contents);
    let order = split_row_panes(&h.app.windows[0], editor);
    let browser_at = order
        .iter()
        .position(|id| *id == browser)
        .unwrap_or_else(|| panic!("browser missing from the editor's split row, order={order:?}"));
    let editor_at = order
        .iter()
        .position(|id| *id == editor)
        .expect("editor in its own split row");
    assert_eq!(
        editor_at,
        browser_at + 1,
        "the editor must be the pane immediately to the right of the file browser \
         that opened it, order={order:?} decoy={decoy}"
    );
    assert_ne!(
        order.get(editor_at.wrapping_sub(1)).copied(),
        Some(decoy),
        "the editor must not split the focused decoy, order={order:?}"
    );
}

/// Panes in the editor's split row, left to right.
///
/// A frame can wrap each pane in a single-child container, so the editor's
/// immediate parent is not the row. Walk up to the first container with more
/// than one child and read one pane from each child, in order.
fn split_row_panes(window: &crate::host::context::Window, pane_id: PaneId) -> Vec<PaneId> {
    use egui_tiles::Tile;
    let mut current = window.tree.tiles.find_pane(&pane_id).expect("editor tile");
    let row = loop {
        let parent = window
            .tree
            .tiles
            .parent_of(current)
            .expect("editor split parent");
        let Tile::Container(container) = window.tree.tiles.get(parent).expect("parent tile") else {
            panic!("editor parent is not a container");
        };
        if container.children().count() > 1 {
            break parent;
        }
        current = parent;
    };
    let Tile::Container(container) = window.tree.tiles.get(row).expect("split row") else {
        panic!("split row is not a container");
    };
    container
        .children()
        .filter_map(|child| first_pane_in_tile(window, *child))
        .collect()
}

fn first_pane_in_tile(
    window: &crate::host::context::Window,
    tile_id: egui_tiles::TileId,
) -> Option<PaneId> {
    use egui_tiles::Tile;
    match window.tree.tiles.get(tile_id)? {
        Tile::Pane(id) => Some(*id),
        Tile::Container(container) => container
            .children()
            .find_map(|child| first_pane_in_tile(window, *child)),
    }
}
