use super::*;

/// Stint 1392: with no Explorer anywhere, Cmd+P, Tab, a typed name and Enter
/// open the file through the host's one open resolver (the builtin text
/// editor for Markdown). The file comes from the palette's own index of the
/// active context root.
#[test]
fn palette_opens_a_file_with_no_explorer_open() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    std::fs::create_dir_all(root.join("docs")).expect("mkdir");
    std::fs::write(root.join("docs/readme.md"), "# hello").expect("seed doc");
    std::fs::write(root.join("other.txt"), "x").expect("seed other");
    let doc = root
        .join("docs/readme.md")
        .canonicalize()
        .expect("canonical doc");
    let explorers = |h: &HostHarness| {
        h.app
            .windows
            .iter()
            .flat_map(|win| win.panes.values())
            .filter_map(Pane::as_view)
            .filter(|view| view.runtime.type_id() == "file_browser")
            .count()
    };
    h.run_frames(2);
    assert_eq!(explorers(&h), 0);

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.run_frames(2);
    assert!(h.app.command_palette_open());
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    h.run_frames(1);
    frame_with_events(&mut h, vec![egui::Event::Text("readme".into())]);
    let want = format!("files:{}", doc.display());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.app.palette_selected_key().as_deref() != Some(want.as_str()) {
        assert!(
            std::time::Instant::now() < deadline,
            "the Files stop never selected {want}: {:?}",
            h.app.palette_selected_key()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    }

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(
        !h.app.command_palette_open(),
        "Enter ran the row and closed"
    );
    wait_for_text_editor(&mut h, &doc);
    assert_eq!(explorers(&h), 0, "no Explorer was opened to reach it");
}

/// Stint 1802: Assign shortcut is validated on the pass that activated it,
/// so a focus change before `App::logic` drains the queued edit still opens
/// the config file.
#[test]
fn palette_assign_shortcut_survives_a_focus_change_after_enter() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    // Two real panes, split by the production placement path.
    for _ in 0..2 {
        h.app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(root.clone())),
            crate::app::permissions::PluginPermissions::builtin(),
            root.clone(),
            None,
            Some("split_h"),
            None,
        );
        h.run_frames(1);
    }
    let (left, right) = match h.state().open_panes[..] {
        [left, right] => (left, right),
        ref panes => panic!("expected two panes, got {panes:?}"),
    };
    h.focus_pane(right);
    h.run_frames(2);
    let editors = |h: &HostHarness| {
        h.app
            .windows
            .iter()
            .flat_map(|win| win.panes.values())
            .filter_map(Pane::as_view)
            .filter(|view| view.manifest_id == "text-editor")
            .count()
    };

    assert_eq!(h.app.focused_pane_id(), Some(right));
    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.run_frames(2);
    frame_with_events(&mut h, vec![egui::Event::Text("changelog".into())]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h
        .app
        .palette_selected_key()
        .is_some_and(|key| key.contains("changelog"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "Changelog never selected: {:?}",
            h.app.palette_selected_key()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    }
    h.press_key(egui::Key::Enter, egui::Modifiers::COMMAND);
    let assign = |h: &HostHarness| {
        h.app
            .host
            .picker(plexi_host_model::picker::PickerId::Palette)
            .and_then(|picker| picker.selected_action().map(|action| action.id))
    };
    for _ in 0..4 {
        if assign(&h) == Some("assign_shortcut") {
            break;
        }
        h.press_key(egui::Key::ArrowDown, egui::Modifiers::NONE);
    }
    assert_eq!(assign(&h), Some("assign_shortcut"));

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(!h.app.command_palette_open(), "Enter ran the action");
    assert_eq!(editors(&h), 0, "the edit is drained by App::logic");
    // Focus moves before the drain; the activation was already validated.
    h.focus_pane(left);
    assert_eq!(h.app.focused_pane_id(), Some(left));
    h.run_frames(2);
    assert_eq!(
        editors(&h),
        1,
        "the config never opened for the binding edit"
    );
}

/// Stint 1392 review: activating a file reads nothing on the pass that
/// activated it. The open is prepared on a worker from `App::logic` and lands
/// to the right of the pane focused at activation, even if focus has moved
/// by the time the read finishes.
#[test]
fn palette_file_open_reads_off_the_ui_pass_beside_the_activating_pane() {
    palette_open_lands_beside_the_activating_pane("plan.md", b"# plan");
}

/// Stint 1392 review round 2: an image opens beside the pane focused at
/// activation too, not beside whatever is focused when its read lands.
#[test]
fn palette_image_open_lands_beside_the_activating_pane() {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(4, 3)
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("encode png");
    palette_open_lands_beside_the_activating_pane("plan.png", &png.into_inner());
}

/// Stint 1392 review round 2: reopening a file a text editor already holds
/// only focuses that editor, so its body is never read.
#[test]
fn reopening_an_open_text_file_reads_no_body() {
    let dir = tempfile::tempdir().expect("dir");
    let doc = dir.path().join("big.md");
    std::fs::write(&doc, "# big").expect("seed doc");
    let prepare = |editor_open| {
        crate::app::file_open::prepare_open(crate::app::file_open::OpenRequest {
            target: doc.clone(),
            associations: Default::default(),
            cwd: dir.path().to_path_buf(),
            editor_open,
            creating: false,
            pane_only: false,
        })
    };
    assert!(prepare(false).text.is_some(), "a new editor needs the body");
    assert!(
        prepare(true).text.is_none(),
        "an open editor is only focused"
    );
}

fn palette_open_lands_beside_the_activating_pane(name: &str, contents: &[u8]) {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    std::fs::write(root.join(name), contents).expect("seed file");
    let doc = root.join(name).canonicalize().expect("canonical file");
    // Two real panes, split by the production placement path.
    for _ in 0..2 {
        h.app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(root.clone())),
            crate::app::permissions::PluginPermissions::builtin(),
            root.clone(),
            None,
            Some("split_h"),
            None,
        );
        h.run_frames(1);
    }
    let (left, right) = match h.state().open_panes[..] {
        [left, right] => (left, right),
        ref panes => panic!("expected two panes, got {panes:?}"),
    };
    h.focus_pane(right);
    h.run_frames(2);

    h.press_key(egui::Key::P, egui::Modifiers::COMMAND);
    h.run_frames(2);
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);
    h.run_frames(1);
    frame_with_events(&mut h, vec![egui::Event::Text("plan".into())]);

    let want = format!("files:{}", doc.display());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.app.palette_selected_key().as_deref() != Some(want.as_str()) {
        assert!(
            std::time::Instant::now() < deadline,
            "{name} never selected"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    }

    h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(!h.app.command_palette_open());
    assert!(
        crate::app::file_open::prepared_on::threads(&doc).is_empty(),
        "the activating pass read the file"
    );
    assert_eq!(
        h.state().open_panes.len(),
        2,
        "nothing opened on the activating pass"
    );
    // Focus moves before the read lands; the open keeps its anchor.
    h.focus_pane(left);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let opened = loop {
        let new = h.app.windows[0]
            .panes
            .keys()
            .copied()
            .find(|pane| *pane != left && *pane != right);
        if let Some(pane) = new {
            break pane;
        }
        assert!(std::time::Instant::now() < deadline, "{name} never opened");
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    };

    let threads = crate::app::file_open::prepared_on::threads(&doc);
    assert_eq!(threads.len(), 1, "prepared once: {threads:?}");
    assert_ne!(
        threads[0],
        std::thread::current().id(),
        "read on the UI thread"
    );
    let tree = &h.app.windows[0].tree;
    // A pane sits in its own tab group; the split holds the groups.
    let in_split = |pane: PaneId| {
        let tile = tree.tiles.find_pane(&pane).expect("pane tile");
        match tree.tiles.parent_of(tile).map(|p| (p, tree.tiles.get(p))) {
            Some((group, Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(_))))) => {
                group
            }
            _ => tile,
        }
    };
    let editor_tile = in_split(opened);
    let right_tile = in_split(right);
    let parent = tree.tiles.parent_of(editor_tile).expect("editor parent");
    let Some(egui_tiles::Tile::Container(egui_tiles::Container::Linear(linear))) =
        tree.tiles.get(parent)
    else {
        panic!("the editor is not in a split");
    };
    let at = linear
        .children
        .iter()
        .position(|tile| *tile == editor_tile)
        .expect("editor in its parent");
    assert_eq!(
        (linear.dir, at.checked_sub(1).map(|i| linear.children[i])),
        (egui_tiles::LinearDir::Horizontal, Some(right_tile)),
        "the editor lands right of the pane focused at activation"
    );
}
