use super::*;

#[cfg(unix)]
#[test]
fn file_browser_shift_down_clears_open_refusal() {
    check_shift_down_open_refusal(None);
}

#[cfg(unix)]
#[test]
fn screenshot_file_browser_shift_down_clears_open_refusal() {
    check_shift_down_open_refusal(Some(&evidence_png!()));
}

#[cfg(unix)]
fn check_shift_down_open_refusal(screenshot: Option<&str>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical fixture path");
    let folder = root.join("explorer");
    std::fs::create_dir(&folder).expect("create Explorer folder");
    let outside = root.join("outside.md");
    std::fs::write(&outside, "# Outside\n").expect("write outside file");
    std::os::unix::fs::symlink(&outside, folder.join("a-link.md")).expect("create outgoing link");
    // Explorer sorts by newest first by default.
    std::fs::File::create(folder.join("b-local.md"))
        .expect("create local file")
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .expect("sort the local file below the link");

    let mut h = PlexiUiHarness::new_sized(720.0, 520.0);
    h.with_app_mut(|app| app.set_context_root(folder.clone(), None));
    h.open_file_browser(folder);
    h.run_steps(3);

    let warning = "The selected file is outside this context";
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    let paints = |h: &mut PlexiUiHarness, label| {
        h.harness().output().shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == label)
        })
    };
    assert!(paints(&mut h, warning), "the outgoing link must be refused");

    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
    h.run_steps(2);

    assert!(
        paints(&mut h, "2 items · selected:   2"),
        "Shift+Down must extend the selection"
    );
    assert!(
        !paints(&mut h, warning),
        "the refusal must clear when Shift+Down moves to the local file"
    );
    if let Some(path) = screenshot {
        h.save_screenshot(path)
            .expect("render Explorer after Shift+Down");
    }
}

#[test]
fn screenshot_file_browser_middle_elision_distinguishes_suffixes() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = "Q3 Board Deck — FINAL (revised) v12 [approved by legal]";
    for suffix in ["-signed.pdf", "-draft.HEIC"] {
        std::fs::write(dir.path().join(format!("{prefix}{suffix}")), "fixture").unwrap();
    }
    let mut h = PlexiUiHarness::new_sized(520.0, 420.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let mut labels = Vec::new();
    for shape in &h.harness().output().shapes {
        if let egui::Shape::Text(text) = &shape.shape {
            if text.galley.text().starts_with("Q3") {
                labels.push(text.galley.text().to_owned());
            }
        }
    }
    assert!(
        labels
            .iter()
            .any(|s| s.contains('…') && s.ends_with("-signed.pdf")),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|s| s.contains('…') && s.ends_with("-draft.HEIC")),
        "{labels:?}"
    );
    h.save_screenshot(&evidence_png!())
        .expect("filename screenshot");
}

#[test]
fn screenshot_file_browser_external_mutation_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.txt"), "first file").unwrap();
    std::fs::write(dir.path().join("bravo.txt"), "second file").unwrap();
    std::fs::write(dir.path().join("charlie.txt"), "third file").unwrap();

    let mut h = PlexiUiHarness::new_sized(680.0, 480.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);

    // External mutations: create, rename, delete
    std::fs::write(dir.path().join("0-from-agent.txt"), "agent content").unwrap();
    std::fs::rename(dir.path().join("charlie.txt"), dir.path().join("echo.txt")).unwrap();
    std::fs::remove_file(dir.path().join("alpha.txt")).unwrap();

    std::thread::sleep(crate::testing::load_aware_timeout(
        std::time::Duration::from_millis(300),
    ));
    h.run_steps(10);

    let shot_path = std::env::temp_dir().join("plexi-evidence-file-browser-mutation.png");
    h.save_screenshot(shot_path.to_str().unwrap())
        .expect("save screenshot of file browser after external mutation");

    assert!(shot_path.exists(), "screenshot PNG must exist");
    let bytes = std::fs::read(&shot_path).expect("read screenshot PNG");
    assert!(bytes.len() > 100, "screenshot PNG must be non-empty");
    assert_eq!(&bytes[1..4], b"PNG", "file must have PNG magic bytes");

    let _ = std::fs::remove_file(&shot_path);
}

/// Regression for stint 0351: `HostRequest::KeyPane` (the `plexi pane key`
/// socket path) must drive a native view pane through its real
/// `App::handle_key` — not the PGAP event queue, which native plugins never
/// read. Enter on the File Explorer's selected directory must run the
/// plugin's own Activate flow (navigate_into), and the response file must
/// report the disposition so driving agents can detect ignored keys.
#[test]
fn pane_key_ipc_drives_native_file_browser_handle_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("inner")).expect("mkdir");

    let mut h = PlexiUiHarness::new();
    h.open_file_browser(dir.path().to_path_buf());
    h.step();

    let pane_id = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .iter()
            .find_map(|(id, p)| p.as_view().map(|_| *id))
            .expect("file browser pane must exist after open_file_browser")
    });

    let rf = crate::testing::reply::expect("key-response");
    h.with_app_mut(|app| {
        app.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::KeyPane {
            pane_id,
            key: "enter".to_string(),
            response_file: Some(rf.clone()),
        })
    });

    let content = crate::testing::reply::read_to_string(&rf).expect("KeyPane must write a response file");
    let v: serde_json::Value = serde_json::from_str(&content).expect("response must be JSON");
    assert_eq!(v["ok"], true, "response must be ok; got {content}");
    assert_eq!(
        v["disposition"], "consumed",
        "File Explorer must consume Enter; got {content}"
    );

    // Enter on the selected directory (dirs sort first, selected=0) runs
    // the plugin's real Activate flow — cwd must now be the subdirectory.
    let read_cwd = |h: &PlexiUiHarness| {
        h.with_app(|app| {
            app.windows[app.active_window]
                .panes
                .get(&pane_id)
                .and_then(|p| p.as_view())
                .and_then(|a| a.runtime.serialize_state())
                .and_then(|s| s["cwd"].as_str().map(str::to_string))
                .expect("file browser must serialize cwd")
        })
    };
    // The folder shown changes when its listing lands, off the UI thread.
    let mut cwd = read_cwd(&h);
    for _ in 0..200 {
        if cwd.ends_with("inner") {
            break;
        }
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
        cwd = read_cwd(&h);
    }
    assert!(
        cwd.ends_with("inner"),
        "Enter must navigate into the selected directory; cwd={cwd}"
    );
}

#[test]
fn file_browser_rename_text_field_commits_on_enter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let original = dir.path().join("original.txt");
    let renamed = dir.path().join("renamed.txt");
    std::fs::write(&original, b"contents").expect("write fixture");

    let mut h = PlexiUiHarness::new_sized(720.0, 520.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(2);
    h.harness()
        .key_down_modifiers(egui::Modifiers::NONE, egui::Key::F2);
    h.step();
    h.harness()
        .key_up_modifiers(egui::Modifiers::NONE, egui::Key::F2);
    h.step();
    h.run_steps(3);

    h.harness()
        .key_down_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.step();
    h.harness()
        .key_up_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.step();
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("renamed.txt".to_string()));
    h.step();
    h.harness()
        .key_down_modifiers(egui::Modifiers::NONE, egui::Key::Enter);
    h.step();
    h.harness()
        .key_up_modifiers(egui::Modifiers::NONE, egui::Key::Enter);
    h.step();
    h.run_steps(2);

    assert!(!original.exists(), "Enter must rename the original path");
    assert!(renamed.exists(), "Enter must create the renamed path");
    assert_eq!(
        std::fs::read(&renamed).expect("read renamed file"),
        b"contents"
    );
}

// ── Explorer dialogs on the kit (stint 1557) ───────────────────────────────

/// An Explorer over a fresh directory holding one uniquely named file
/// (unique so a copy left in the real Trash is never mistaken for this
/// run's), with that file selected. Returns the harness, the directory,
/// the file and the Explorer's pane id.
fn explorer_with_one_file(
    width: f32,
    height: f32,
) -> (
    PlexiUiHarness,
    tempfile::TempDir,
    std::path::PathBuf,
    plexi_host_model::model::PaneId,
) {
    explorer_with_one_file_after(width, height, |_| {})
}

/// [`explorer_with_one_file`], running `before` on the harness before the
/// Explorer opens.
fn explorer_with_one_file_after(
    width: f32,
    height: f32,
    before: impl FnOnce(&mut PlexiUiHarness),
) -> (
    PlexiUiHarness,
    tempfile::TempDir,
    std::path::PathBuf,
    plexi_host_model::model::PaneId,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join(format!(
        "plexi-1557-{}.txt",
        crate::platform::clock::now_nanos()
    ));
    std::fs::write(&file, b"contents").expect("write fixture");
    let mut h = PlexiUiHarness::new_sized(width, height);
    before(&mut h);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    let pane = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .iter()
            .find_map(|(id, p)| p.as_view().map(|_| *id))
            .expect("the Explorer pane")
    });
    (h, dir, file, pane)
}

fn open_explorer_trash(h: &mut PlexiUiHarness) {
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Backspace);
    h.run_steps(3);
    assert!(
        h.harness().query_by_label("Cancel").is_some(),
        "Cmd+Backspace opens Move to Trash"
    );
}

fn open_explorer_rename(h: &mut PlexiUiHarness) {
    h.harness().key_press(egui::Key::F2);
    h.run_steps(3);
    assert!(
        h.harness().query_by_label("Cancel").is_some(),
        "F2 opens Rename"
    );
}

/// Remove `file`'s copy from the real Trash after a test trashed it.
fn clear_from_trash(file: &std::path::Path) {
    #[cfg(target_os = "macos")]
    if let (Some(home), Some(name)) = (dirs::home_dir(), file.file_name()) {
        let _ = std::fs::remove_file(home.join(".Trash").join(name));
    }
}

/// Stint 1557: Move to Trash is destructive, so it takes only a fresh,
/// real Enter: not an Enter held from before the dialog, an injected Enter
/// or click, or Shift+Enter. A fresh Enter trashes and closes the dialog.
#[test]
fn explorer_trash_takes_only_a_fresh_real_enter() {
    // Enter goes down before the Explorer opens (in the Explorer it would
    // open the file), so the dialog sees only its repeats.
    let (mut h, _dir, file, _pane) = explorer_with_one_file_after(900.0, 600.0, |h| {
        h.harness().key_down(egui::Key::Enter);
        h.run_steps(1);
    });
    let open = |h: &mut PlexiUiHarness| h.harness().query_by_label("Cancel").is_some();
    open_explorer_trash(&mut h);
    for _ in 0..3 {
        h.harness().key_down(egui::Key::Enter);
        h.step();
    }
    h.run_steps(2);
    assert!(file.exists(), "a held Enter trashed the file");
    assert!(open(&mut h), "a held Enter closed the dialog");
    h.harness().key_up(egui::Key::Enter);
    h.run_steps(1);
    injected(&mut h, key_tap(egui::Key::Enter));
    assert!(file.exists(), "an injected Enter trashed the file");
    let trash = h
        .harness()
        .query_all_by_label("Move to Trash")
        .last()
        .expect("the Move to Trash button")
        .rect();
    let click = injected_click(&h, trash);
    injected(&mut h, click);
    assert!(file.exists(), "an injected click trashed the file");
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(3);
    assert!(file.exists(), "Shift+Enter trashed the file");
    assert!(open(&mut h));
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(!file.exists(), "a fresh real Enter trashes the file");
    assert!(!open(&mut h), "the dialog closes once the file is trashed");
    clear_from_trash(&file);
}

/// Stint 1557: Esc and Cancel close Move to Trash and keep the file.
#[test]
fn explorer_trash_esc_and_cancel_keep_the_file() {
    let (mut h, _dir, file, _pane) = explorer_with_one_file(900.0, 600.0);
    for by_button in [false, true] {
        open_explorer_trash(&mut h);
        if by_button {
            h.harness().get_by_label("Cancel").click();
        } else {
            h.harness().key_press(egui::Key::Escape);
        }
        h.run_steps(3);
        assert!(
            h.harness().query_by_label("Cancel").is_none(),
            "by_button={by_button}: the dialog closes"
        );
        assert!(file.exists(), "by_button={by_button}: the file stays");
    }
}

/// The label of the focused dialog button. A dialog's title can repeat
/// its action's label ("Move to Trash", "Rename"), so only buttons count.
fn focused_button(h: &mut PlexiUiHarness, labels: &[&str]) -> Option<String> {
    let focused = h.with_app(|app| {
        app.ctx
            .memory(|m| m.focused())
            .and_then(|id| app.ctx.read_response(id))
            .map(|r| r.rect)
    })?;
    labels
        .iter()
        .find(|label| {
            h.harness()
                .query_all_by(|node| {
                    node.role() == egui::accesskit::Role::Button
                        && node.label().as_deref() == Some(**label)
                })
                .any(|node| node.rect().intersects(focused))
        })
        .map(|label| label.to_string())
}

/// Stints 1493, 1505, 1514 on Move to Trash: Tab enters at Cancel (the
/// safe action), steps to Move to Trash and wraps both ways; Enter on the
/// focused Cancel cancels.
#[test]
fn explorer_trash_tab_enters_at_cancel_and_wraps() {
    let labels = ["Cancel", "Move to Trash"];
    let (mut h, _dir, file, _pane) = explorer_with_one_file(900.0, 600.0);
    open_explorer_trash(&mut h);
    let mut seen = Vec::new();
    for _ in 0..3 {
        tab(&mut h, false);
        seen.push(focused_button(&mut h, &labels));
    }
    assert_eq!(
        seen,
        ["Cancel", "Move to Trash", "Cancel"].map(|l| Some(l.to_string())),
        "Tab enters at Cancel and wraps"
    );
    tab(&mut h, true);
    assert_eq!(
        focused_button(&mut h, &labels).as_deref(),
        Some("Move to Trash"),
        "Shift+Tab from Cancel wraps to Move to Trash"
    );
    tab(&mut h, true);
    assert_eq!(focused_button(&mut h, &labels).as_deref(), Some("Cancel"));
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        file.exists(),
        "Enter on the focused Cancel trashed the file"
    );
    assert!(h.harness().query_by_label("Cancel").is_none());
}

/// Stint 1557 on Rename: the field takes focus on open; Tab walks Rename,
/// Cancel, and wraps to the field; Enter on the focused Cancel cancels.
#[test]
fn explorer_rename_tab_walks_field_then_buttons() {
    let (mut h, dir, file, pane) = explorer_with_one_file(900.0, 600.0);
    open_explorer_rename(&mut h);
    let field = egui::Id::new(("file_browser_rename_input", pane));
    let focused = |h: &mut PlexiUiHarness| h.with_app(|app| app.ctx.memory(|m| m.focused()));
    assert_eq!(focused(&mut h), Some(field), "the field takes focus");
    let labels = ["Rename", "Cancel"];
    tab(&mut h, false);
    assert_eq!(focused_button(&mut h, &labels).as_deref(), Some("Rename"));
    tab(&mut h, false);
    assert_eq!(focused_button(&mut h, &labels).as_deref(), Some("Cancel"));
    tab(&mut h, false);
    assert_eq!(focused(&mut h), Some(field), "Tab wraps back to the field");
    tab(&mut h, true);
    assert_eq!(focused_button(&mut h, &labels).as_deref(), Some("Cancel"));
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(h.harness().query_by_label("Cancel").is_none());
    assert!(
        file.exists(),
        "Enter on the focused Cancel renamed the file"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// Stint 1557: the Rename button commits the typed name; Esc cancels.
#[test]
fn explorer_rename_button_commits_and_esc_cancels() {
    let (mut h, dir, file, _pane) = explorer_with_one_file(900.0, 600.0);
    open_explorer_rename(&mut h);
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.harness().query_by_label("Cancel").is_none());
    assert!(file.exists(), "Esc kept the name");
    open_explorer_rename(&mut h);
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("renamed.txt".to_string()));
    h.step();
    h.harness()
        .query_all_by_label("Rename")
        .last()
        .expect("the Rename button")
        .click();
    h.run_steps(3);
    assert!(!file.exists(), "the Rename button renamed the file");
    assert!(dir.path().join("renamed.txt").exists());
}

/// Stint 1894, moved to the palette by stint 1394: New File with a taken
/// name keeps its form open with the refusal under the field; the file list
/// stays visible behind it and no editor opens.
#[test]
fn screenshot_explorer_new_file_name_taken() {
    for (width, tag) in [(900.0, "wide"), (360.0, "narrow")] {
        // New File refuses outside the context root, so the root is the folder.
        let (mut h, dir, file, _pane) = explorer_with_one_file(width, 560.0);
        let root = dir.path().to_path_buf();
        h.with_app_mut(|app| app.set_context_root(root, None));
        let name = file.file_name().unwrap().to_str().unwrap().to_owned();
        let panes = |h: &mut PlexiUiHarness| {
            h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>())
        };
        let before = panes(&mut h);
        super::view_commands::open_palette_with_query(&mut h, "new file");
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(2);
        h.harness().event(egui::Event::Text(name.clone()));
        h.run_steps(2);
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(3);
        h.with_app_mut(|app| app.wait_for_file_opens_for_test());
        h.run_steps(3);
        h.save_screenshot(&evidence_png!(format!("_{tag}")))
            .expect("refusal screenshot");
        assert!(
            h.harness().output().shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text)
                    if text.galley.text().contains(&name)
                        && text.galley.text().contains("already exists"))
            }),
            "{tag}: the refusal must be visible"
        );
        assert!(
            h.with_app(|app| app.command_palette_open()),
            "{tag}: the form stays open"
        );
        assert_eq!(panes(&mut h), before, "{tag}: no editor may open");
        assert_eq!(std::fs::read(&file).unwrap(), b"contents");
    }
}

/// Walkthrough step 3 (stint 1904): the browsing footer names no letter keys,
/// typing `rea` filters with no dialog, and Cmd+Shift+. shows hidden files
/// with the filter kept.
#[test]
fn screenshot_explorer_typed_filter_and_hidden_files() {
    for (width, tag) in [(900.0, "wide"), (360.0, "narrow")] {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in [".realm", "README.md", "other.txt", "area.md"] {
            std::fs::write(dir.path().join(name), b"x").expect("write fixture");
        }
        let mut h = PlexiUiHarness::new_sized(width, 560.0);
        h.open_file_browser(dir.path().to_path_buf());
        h.run_steps(3);
        let paints = |h: &mut PlexiUiHarness, label: &str| {
            h.harness().output().shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == label)
            })
        };
        for gone in ["sort", "inspector", "cd terminal"] {
            assert!(!paints(&mut h, gone), "{tag}: footer hint {gone:?}");
        }
        assert!(paints(&mut h, "back"), "{tag}: the footer reads Esc back");
        assert!(!paints(&mut h, "close"), "{tag}: no Esc close hint");
        h.save_screenshot(&evidence_png!(format!("_{tag}_browsing")))
            .expect("browsing screenshot");

        // Stint 1991: Cmd+F opens the folder filter; letters then type.
        let mode = |h: &mut PlexiUiHarness| {
            h.with_app_mut(|app| {
                let pane = app.active_focused_pane_id().expect("focused Explorer");
                let browser = super::view_commands::explorer(app, pane);
                crate::app::view_trait::View::semantic_state(browser).expect("state")["mode"]
                    .clone()
            })
        };
        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        h.run_steps(3);
        assert_eq!(mode(&mut h), "filtering", "{tag}");
        for (key, text) in [
            (egui::Key::R, "r"),
            (egui::Key::E, "e"),
            (egui::Key::A, "a"),
        ] {
            h.harness().key_press(key);
            h.harness().event(egui::Event::Text(text.into()));
            h.run_steps(2);
        }
        h.run_steps(3);
        assert!(paints(&mut h, "rea"), "{tag}: the field reads rea");
        assert!(paints(&mut h, "README.md"), "{tag}");
        assert!(!paints(&mut h, "other.txt"), "{tag}");
        assert!(!paints(&mut h, ".realm"), "{tag}");
        assert!(
            h.harness().query_by_label("Cancel").is_none(),
            "{tag}: typing opens no dialog"
        );
        h.save_screenshot(&evidence_png!(format!("_{tag}_rea")))
            .expect("filter screenshot");

        h.harness().key_press_modifiers(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::Period,
        );
        h.run_steps(3);
        assert!(paints(&mut h, "rea"), "{tag}: the filter stays");
        assert!(paints(&mut h, ".realm"), "{tag}: hidden files show");
        h.save_screenshot(&evidence_png!(format!("_{tag}_hidden")))
            .expect("hidden-files screenshot");
        if tag == "wide" {
            assert!(
                paints(&mut h, "\u{2318}F for subfolders and contents"),
                "{tag}: the folder filter names the second Cmd+F"
            );
        }

        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        h.run_steps(3);
        assert_eq!(mode(&mut h), "searching", "{tag}");
        assert!(paints(&mut h, "rea"), "{tag}: the query carries over");
        h.run_steps(6);
        h.save_screenshot(&evidence_png!(format!("_{tag}_deep")))
            .expect("deep search screenshot");
    }
}

/// The folder filter's trailing hint sits in a status slot that is its hit
/// target: the hint stays inside the pane at a wide and a narrow window, and a
/// click in the slot widens to deep search with the query kept.
// layout-surface: src/ui/search_bar.rs
#[test]
fn explorer_filter_hint_slot_click_widens_to_deep_search() {
    const HINT: &str = "\u{2318}F for subfolders and contents";
    for (width, tag) in [(900.0, "wide"), (360.0, "narrow")] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("README.md"), b"x").expect("write fixture");
        let mut h = PlexiUiHarness::new_sized(width, 560.0);
        h.open_file_browser(dir.path().to_path_buf());
        h.run_steps(3);
        let pane = h.with_app(|app| app.active_focused_pane_id().expect("focused Explorer"));
        let state = |h: &mut PlexiUiHarness| {
            h.with_app_mut(|app| {
                let browser = super::view_commands::explorer(app, pane);
                crate::app::view_trait::View::semantic_state(browser).expect("state")
            })
        };
        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        h.run_steps(3);
        h.harness().key_press(egui::Key::R);
        h.harness().event(egui::Event::Text("r".into()));
        h.run_steps(3);
        assert_eq!(state(&mut h)["mode"], "filtering", "{tag}");

        let hint = h
            .harness()
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == HINT => {
                    // A right-aligned galley hangs left of its anchor.
                    Some(text.galley.rect.translate(text.pos.to_vec2()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{tag}: the hint is painted"));
        let bounds = h.with_app(|app| app.visible_pane_rect(pane).expect("pane rect"));
        assert!(
            bounds.contains_rect(hint),
            "{tag}: hint {hint:?} escapes pane {bounds:?}"
        );
        // The slot is the row's height; click it in the band above the text.
        let at = egui::pos2(hint.center().x, hint.top() - 4.0);
        h.harness().input_mut().events.extend([
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        h.run_steps(3);
        let after = state(&mut h);
        assert_eq!(after["mode"], "searching", "{tag}: the click widens");
        assert_eq!(after["search_query"], "r", "{tag}: the query carries over");
    }
}

/// Visual review (stint 1557): Move to Trash and Rename are `ActionModal`s
/// ("Cancel Esc" with "Move to Trash ↵" / "Rename ↵"), at a roomy and a
/// narrow window. Reviewed against "Unsaved changes".
#[test]
fn screenshot_explorer_dialogs() {
    for (width, tag) in [(900.0, "wide"), (360.0, "narrow")] {
        let (mut h, _dir, _file, _pane) = explorer_with_one_file(width, 560.0);
        open_explorer_trash(&mut h);
        h.save_screenshot(&evidence_png!(format!("_trash_{tag}")))
            .expect("trash screenshot");
        h.harness().key_press(egui::Key::Escape);
        h.run_steps(3);
        open_explorer_rename(&mut h);
        h.save_screenshot(&evidence_png!(format!("_rename_{tag}")))
            .expect("rename screenshot");
    }
}

/// Stint 0528 evidence: file browser rows + preview panel at ppp 2.0 —
/// integer point sizes only (was 9.5/10.5).
#[test]
fn screenshot_file_browser_typography_ppp2() {
    let dir = tempfile::tempdir().expect("seed dir");
    for name in ["notes.md", "render.rs", "todo.txt"] {
        std::fs::write(
            dir.path().join(name),
            "alpha\nbravo\ncharlie\ndelta\necho\n",
        )
        .expect("seed file");
    }
    std::fs::create_dir(dir.path().join("assets")).expect("seed subdir");

    let mut h = PlexiUiHarness::new_sized_ppp(900.0, 560.0, 2.0);
    h.step();
    h.with_app_mut(|app| {
        let pane_id = app.host.alloc_pane_id();
        let view_pane = ViewPane {
            incarnation: Default::default(),
            pip_status: None,
            id: pane_id,
            runtime: ViewRuntime::Builtin(Box::new(crate::file_browser::FileBrowserView::new(
                dir.path().to_path_buf(),
            ))),
            workspace_root: dir.path().to_path_buf(),
            permissions: PluginPermissions::builtin(),
            manifest_id: "file-browser".to_string(),
            name: "Files".to_string(),
            pane_group: None,
            linked_pane_id: None,
            overlay_replaced: None,
            agent: None,
            slots: std::collections::HashMap::new(),
            semantic_state: Default::default(),
        };
        let win = &mut app.windows[app.active_window];
        win.panes
            .insert(pane_id, Pane::View(Box::new(view_pane)))
            .unwrap();
        let tile_id = win.tree.tiles.insert_pane(pane_id);
        if win.tree.root.is_none() {
            win.tree.root = Some(tile_id);
        }
        win.focused_pane = Some(tile_id);
    });
    h.run_steps(3);
    // Fractional point sizes land glyphs between physical pixels at 2x;
    // every row name must paint at an integer size.
    fn font_sizes(shape: &egui::Shape, out: &mut Vec<(String, f32)>) {
        match shape {
            egui::Shape::Text(text) => {
                for section in &text.galley.job.sections {
                    out.push((text.galley.text().to_owned(), section.format.font_id.size));
                }
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    font_sizes(shape, out);
                }
            }
            _ => {}
        }
    }
    let mut sizes = Vec::new();
    for shape in &h.harness().output().shapes {
        font_sizes(&shape.shape, &mut sizes);
    }
    let rows: Vec<_> = sizes
        .iter()
        .filter(|(text, _)| {
            ["notes.md", "render.rs", "todo.txt"]
                .iter()
                .any(|name| text.contains(name))
        })
        .collect();
    assert!(!rows.is_empty(), "file rows must paint: {sizes:?}");
    for (text, size) in rows {
        assert_eq!(size.fract(), 0.0, "{text:?} paints at {size}pt");
    }
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

#[test]
fn file_browser_responsive_table_and_font_scaling_screenshots() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let parent_dir = tmp.path().join("workspace-parent");
    let leaf_dir = parent_dir.join("active-leaf");
    std::fs::create_dir_all(&leaf_dir).expect("create dirs");
    std::fs::write(leaf_dir.join("README.md"), b"# Project\nOverview").expect("write");
    std::fs::write(
        leaf_dir
            .join("very_long_component_filename_that_must_elide_cleanly_in_narrow_columns.rs"),
        b"fn main() {}",
    )
    .expect("write");
    std::fs::create_dir_all(leaf_dir.join("subfolder")).expect("mkdir");
    std::fs::write(parent_dir.join("root-file.toml"), b"[package]").expect("write");

    let mut h = PlexiUiHarness::new_sized_ppp(440.0, 520.0, 2.0);
    let leaf_clone = leaf_dir.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                leaf_clone.clone(),
            )),
            PluginPermissions::builtin(),
            leaf_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(3);
    assert!(
        !h.host_has_label("compact") && !h.host_has_label("details"),
        "stray mode label must not be rendered in toolbar"
    );
    h.save_screenshot(&evidence_png!("narrow"))
        .expect("render narrow file_browser");

    // Resize to wide width and verify unified table renders with breadcrumbs.
    h.harness().set_size(egui::vec2(880.0, 520.0));
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("wide"))
        .expect("render wide file_browser");

    // Scale font size up via adjust_focused_pane_font_size and verify render.
    h.with_app_mut(|app| {
        app.adjust_focused_pane_font_size(4.0);
    });
    h.run_steps(3);
    h.save_screenshot(&evidence_png!("scaled"))
        .expect("render scaled file_browser");

    // Click ancestor breadcrumb "workspace-parent" (converting from kittest's
    // 2x physical-pixel rect to points) and verify navigation to parent_dir.
    let crumb_pos = h.harness().get_by_label("workspace-parent").rect().center() / 2.0;
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(crumb_pos));
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerButton {
            pos: crumb_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::PointerButton {
            pos: crumb_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
    h.run_steps(3);
    h.with_app_mut(|app| {
        let fb = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .expect("FileBrowserView pane");
        assert_eq!(
            fb.cwd, parent_dir,
            "clicking breadcrumb must navigate to ancestor"
        );
    });
}

#[test]
fn screenshot_file_browser_deep_search_narrow_and_wide() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("workspace-root");
    let src_dir = root.join("src").join("search");
    let docs_dir = root.join("docs");
    std::fs::create_dir_all(&src_dir).expect("mkdir src/search");
    std::fs::create_dir_all(&docs_dir).expect("mkdir docs");
    std::fs::write(
        src_dir.join("search_session.rs"),
        b"pub struct SearchSession;\n",
    )
    .expect("write search_session.rs");
    std::fs::write(
        src_dir.join("search_bar_widget.rs"),
        b"pub struct SearchBar;\n",
    )
    .expect("write search_bar_widget.rs");
    std::fs::write(
        docs_dir.join("architecture.md"),
        b"# Architecture\nUnified upstream search primitive for path and content discovery.\n",
    )
    .expect("write architecture.md");

    let mut h = PlexiUiHarness::new_sized_ppp(440.0, 480.0, 2.0);
    let root_clone = root.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                root_clone.clone(),
            )),
            PluginPermissions::builtin(),
            root_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(2);

    // Press Cmd+F twice to open deep search and focus its TextInput (stint
    // 1991), then type "search".
    for _ in 0..2 {
        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        h.run_steps(2);
    }
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("search".to_string()));
    h.run_steps(2);

    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
    let mut found_all = false;
    while std::time::Instant::now() < deadline {
        h.step();
        let done = h.with_app_mut(|app| {
            app.windows[app.active_window]
                .panes
                .values_mut()
                .find_map(|p| {
                    let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                        return None;
                    };
                    b.as_any_mut()
                        .downcast_mut::<crate::file_browser::FileBrowserView>()
                })
                .is_some_and(|fb| fb.search_result_count() >= 3)
        });
        if done {
            found_all = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(
        found_all,
        "Cmd+F + typing 'search' must enter search mode and populate deep path + content hits"
    );

    h.run_steps(2);
    h.save_screenshot(&evidence_png!("narrow"))
        .expect("render narrow deep search");

    h.harness().set_size(egui::vec2(880.0, 480.0));
    h.run_steps(2);
    h.save_screenshot(&evidence_png!("wide"))
        .expect("render wide deep search");
}

#[test]
fn file_browser_search_discoverable_and_interactive_in_harness() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("workspace-root");
    std::fs::create_dir_all(&root).expect("mkdir root");
    std::fs::write(root.join("alpha.rs"), b"fn alpha() {}\n").expect("write alpha");
    std::fs::write(root.join("beta.md"), b"# Beta\n").expect("write beta");

    let mut h = PlexiUiHarness::new_sized_ppp(640.0, 480.0, 2.0);
    let root_clone = root.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.set_context_root(root_clone.clone(), None);
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                root_clone.clone(),
            )),
            PluginPermissions::builtin(),
            root_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(2);

    let pane_id = h
        .with_app(|app| app.windows[app.active_window].panes.keys().copied().next())
        .expect("opened pane id");

    // 1. SearchBar affordance is visible on initial open
    assert!(
        h.pane_has_label(pane_id, "Filter this folder…"),
        "SearchBar affordance must be visible on initial File Explorer open"
    );

    // 2. Cmd+F enters search mode and requests text focus
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::F,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    });
    h.run_steps(2);

    let in_search_cmdf = h.with_app_mut(|app| {
        app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .map(|fb| fb.search_open())
    });
    assert_eq!(in_search_cmdf, Some(true), "Cmd+F must enter search mode");

    // Escape exits search mode back to normal browsing
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    h.run_steps(2);

    let exited_search = h.with_app_mut(|app| {
        app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .map(|fb| fb.search_open())
    });
    assert_eq!(exited_search, Some(false), "Escape must exit search mode");

    // 3. Pointer click on SearchBar enters search mode
    let search_pos = h
        .harness()
        .get_by_label("Filter this folder…")
        .rect()
        .center()
        / 2.0;
    h.harness().input_mut().events.extend([
        egui::Event::PointerMoved(search_pos),
        egui::Event::PointerButton {
            pos: search_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: search_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run_steps(2);

    let in_search_click = h.with_app_mut(|app| {
        app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .map(|fb| fb.search_open())
    });
    assert_eq!(
        in_search_click,
        Some(true),
        "clicking SearchBar must enter search mode"
    );

    // Escape exits search mode back to normal browsing
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    h.run_steps(2);

    // 4. Cmd+F twice opens deep search; typing "alp" then finds alpha.rs
    for _ in 0..2 {
        h.harness()
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        h.run_steps(2);
    }
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("alp".to_string()));
    h.run_steps(2);

    let filtered_count = h.with_app_mut(|app| {
        app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .map(|fb| (fb.search_open(), fb.search_result_count()))
    });
    assert_eq!(
        filtered_count,
        Some((true, 1)),
        "typing in deep search must filter entries"
    );

    // 5. Activating result (Enter) opens alpha.rs and exits search mode
    h.harness().input_mut().events.push(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    h.run_steps(2);
    h.with_app_mut(|app| app.wait_for_file_opens_for_test());

    let search_state = h.with_app_mut(|app| {
        app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .map(|fb| (fb.search_open(), fb.opened_files.len()))
    });
    assert_eq!(
        search_state,
        Some((false, 1)),
        "activating search hit must open the file and exit search mode back to browsing"
    );
}

#[test]
fn screenshot_file_browser_status_bar_shortcuts_wide_and_narrow() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("workspace-root");
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::create_dir_all(root.join("docs")).expect("mkdir docs");
    std::fs::write(root.join("Cargo.toml"), b"[package]\nname = \"plexi\"\n")
        .expect("write Cargo.toml");
    std::fs::write(root.join("README.md"), b"# Plexi\n").expect("write README.md");

    let mut h = PlexiUiHarness::new_sized_ppp(1100.0, 720.0, 2.0);
    let root_clone = root.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                root_clone.clone(),
            )),
            PluginPermissions::builtin(),
            root_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(3);
    h.with_app_mut(|app| {
        let fb = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .expect("FileBrowserView pane");
        let layout = fb
            .last_status_bar_layout
            .as_ref()
            .expect("wide status bar layout");
        assert_eq!(
            layout.label_rects.len(),
            3,
            "wide 1100x720 pane must fit every status bar hint group"
        );
        for label_rect in &layout.label_rects {
            assert!(
                (label_rect.max.y - layout.item_count_rect.max.y).abs() <= 0.5,
                "wide hint label baseline must match item count baseline"
            );
        }
        for chip_rect in &layout.chip_rects {
            assert!(
                (chip_rect.center().y - layout.item_count_rect.center().y).abs() <= 0.5,
                "wide chip vertical center must match item count vertical center"
            );
        }
        let last_label = layout.label_rects.last().unwrap();
        assert!(
            (layout.row_rect.max.x - last_label.max.x).abs() <= 2.0,
            "wide rightmost hint label must sit flush with status bar right edge"
        );
    });
    h.save_screenshot(&evidence_png!("_wide_1100x720"))
        .expect("render wide 1100x720 status bar");

    h.harness().set_size(egui::vec2(760.0, 520.0));
    h.run_steps(3);
    h.with_app_mut(|app| {
        let fb = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .expect("FileBrowserView pane");
        let layout = fb
            .last_status_bar_layout
            .as_ref()
            .expect("medium 760 status bar layout");
        assert!(
            !layout.label_rects.is_empty(),
            "medium 760x520 pane must fit status bar hints"
        );
        let last_label = layout.label_rects.last().unwrap();
        assert!(
            (layout.row_rect.max.x - last_label.max.x).abs() <= 2.0,
            "medium 760 rightmost hint label must sit flush with status bar right edge"
        );
    });
    h.save_screenshot(&evidence_png!("_medium_760x520"))
        .expect("render medium 760x520 status bar");

    h.harness().set_size(egui::vec2(400.0, 520.0));
    h.run_steps(3);
    h.with_app_mut(|app| {
        let fb = app.windows[app.active_window]
            .panes
            .values_mut()
            .find_map(|p| {
                let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                    return None;
                };
                b.as_any_mut()
                    .downcast_mut::<crate::file_browser::FileBrowserView>()
            })
            .expect("FileBrowserView pane");
        let layout = fb
            .last_status_bar_layout
            .as_ref()
            .expect("narrow status bar layout");
        assert!(
            !layout.label_rects.is_empty() && layout.label_rects.len() < 3,
            "narrow 400x520 pane must drop leading low-priority hints to fit cleanly"
        );
        for label_rect in &layout.label_rects {
            assert!(
                (label_rect.max.y - layout.item_count_rect.max.y).abs() <= 0.5,
                "narrow hint label baseline must match item count baseline"
            );
        }
        for chip_rect in &layout.chip_rects {
            assert!(
                (chip_rect.center().y - layout.item_count_rect.center().y).abs() <= 0.5,
                "narrow chip vertical center must match item count vertical center"
            );
        }
        let first_chip = layout.chip_rects.first().unwrap();
        let last_label = layout.label_rects.last().unwrap();
        assert!(
            first_chip.min.x >= layout.item_count_rect.max.x + crate::ui::style::SPACE_MD,
            "narrow first chip must not collide with item count label"
        );
        assert!(
            (layout.row_rect.max.x - last_label.max.x).abs() <= 2.0,
            "narrow rightmost hint label must sit flush with status bar right edge"
        );
    });
    h.save_screenshot(&evidence_png!("_narrow_400x520"))
        .expect("render narrow 400x520 status bar");
}

/// Stint 1394: New File's name field in the palette, under the command it
/// runs; the Explorer behind keeps its list.
#[test]
fn screenshot_file_browser_new_file_prompt() {
    let mut h = PlexiUiHarness::new_sized(880.0, 560.0);
    let root = h.workspace_root().to_path_buf();
    std::fs::write(root.join("plan.md"), "# Plan\n").expect("seed plan.md");
    h.open_file_browser(root);
    h.run_steps(3);

    super::view_commands::open_palette_with_query(&mut h, "new file");
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);

    assert!(h.host_has_label("New File"));
    assert!(h.host_has_label("Name"));
    h.save_screenshot(&evidence_png!())
        .expect("render the New File form");
}

/// Stint 1934: Cmd+E from a terminal opens the Explorer as a right split
/// beside it; Enter on a file opens the editor beside the Explorer, which
/// stays; the browsing footer reads "Esc back".
#[test]
fn screenshot_explorer_right_split_beside_terminal_and_editor() {
    let panes = |h: &mut PlexiUiHarness| {
        h.with_app(|app| app.windows.iter().map(|w| w.panes.len()).sum::<usize>())
    };
    let mut h = PlexiUiHarness::new_sized(1400.0, 760.0);
    let root = h.workspace_root().canonicalize().expect("canonical root");
    std::fs::create_dir(root.join("src")).expect("mkdir");
    for (name, body) in [
        ("README.md", "# Workbench\n\nNotes for the walkthrough.\n"),
        ("notes.txt", "x"),
    ] {
        std::fs::write(root.join(name), body).expect("write fixture");
    }
    let seeded = h.with_app_mut(|app| {
        app.set_context_root(root.clone(), None);
        let context = app.pane_context_env_for_window(0);
        let launch = app.desktop_terminal_launch(context, Some(root.clone()), None);
        app.seed_window_root_pane(0, launch)
    });
    assert!(seeded.is_some(), "a terminal pane must start");
    h.run_steps(5);

    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::E);
    h.run_steps(4);
    let explorer = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .iter()
            .find(|(_, pane)| {
                pane.as_view()
                    .is_some_and(|v| v.manifest_id == "file_browser")
            })
            .map(|(id, _)| *id)
            .expect("Cmd+E opened the Explorer")
    });
    assert_eq!(panes(&mut h), 2, "terminal plus Explorer, side by side");
    assert!(
        !h.host_has_label("back"),
        "at the context root the footer offers no Esc hint"
    );
    h.save_screenshot(&evidence_png!("_terminal_and_explorer"))
        .expect("split screenshot");

    let readme = h.with_app_mut(|app| {
        let view = app.windows[app.active_window]
            .panes
            .get_mut(&explorer)
            .and_then(|p| p.as_view_mut())
            .expect("Explorer pane");
        let crate::host::pane::ViewRuntime::Builtin(b) = &mut view.runtime else {
            panic!("builtin Explorer");
        };
        let browser = b
            .as_any_mut()
            .downcast_mut::<crate::file_browser::FileBrowserView>()
            .expect("FileBrowserView");
        browser.select_entry_named_for_test("README.md")
    });
    assert!(readme, "README.md is listed");
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app_mut(|app| app.wait_for_file_opens_for_test());
    h.run_steps(4);
    assert_eq!(panes(&mut h), 3, "the editor opens and the Explorer stays");
    h.save_screenshot(&evidence_png!("_editor_beside_explorer"))
        .expect("editor screenshot");
}

/// The Explorer view in the harness.
fn with_explorer<R>(
    h: &mut PlexiUiHarness,
    f: impl FnOnce(&mut crate::file_browser::FileBrowserView) -> R,
) -> R {
    h.with_app_mut(|app| {
        let view = app
            .windows
            .iter_mut()
            .flat_map(|w| w.panes.values_mut())
            .find_map(|pane| match &mut pane.as_view_mut()?.runtime {
                crate::host::pane::ViewRuntime::Builtin(view) => {
                    view.as_any_mut()
                        .downcast_mut::<crate::file_browser::FileBrowserView>()
                }
                _ => None,
            })
            .expect("an Explorer pane");
        f(view)
    })
}

fn paints(h: &mut PlexiUiHarness, label: &str) -> bool {
    h.harness()
        .output()
        .shapes
        .iter()
        .any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == label))
}

/// Stint 1975: a folder asked for stays pending; under 500 ms the Explorer
/// keeps showing the folder it has, with no spinner and no loading text.
#[test]
fn screenshot_file_browser_pending_folder_keeps_the_current_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photos = dir.path().join("photos");
    std::fs::create_dir(&photos).expect("mkdir photos");
    std::fs::write(photos.join("harbour.jpg"), b"x").expect("write photo");
    std::fs::write(dir.path().join("notes.txt"), b"x").expect("write notes");

    let mut h = PlexiUiHarness::new_sized(680.0, 420.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    with_explorer(&mut h, |view| {
        view.hold_listing_for_test(true);
        assert!(view.select_entry_named_for_test("photos"));
    });
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(!paints(&mut h, "Loading\u{2026}"), "no loading text");
    assert!(paints(&mut h, "notes.txt"), "the folder shown keeps its rows");
    assert!(!paints(&mut h, "harbour.jpg"));
    assert!(!with_explorer(&mut h, |view| view.pending_spinner_shown_for_test()));
    h.save_screenshot(&evidence_png!())
        .expect("render the pending folder");

    with_explorer(&mut h, |view| {
        view.hold_listing_for_test(false);
        view.settle();
    });
    h.run_steps(2);
    assert!(!paints(&mut h, "Loading\u{2026}"));
    assert!(paints(&mut h, "harbour.jpg"), "the listing landed");
    assert!(!paints(&mut h, "notes.txt"), "rows switched with the folder");
}

/// Stint 1975: past 500 ms pending, the toolbar shows a spinner beside the
/// breadcrumb, at the default width and narrow.
#[test]
fn screenshot_file_browser_pending_folder_shows_a_spinner_after_500ms() {
    for (width, suffix) in [(680.0, "_default"), (360.0, "_narrow")] {
        let dir = tempfile::tempdir().expect("tempdir");
        let photos = dir.path().join("photos");
        std::fs::create_dir(&photos).expect("mkdir photos");
        std::fs::write(dir.path().join("notes.txt"), b"x").expect("write notes");

        let mut h = PlexiUiHarness::new_sized(width, 420.0);
        h.open_file_browser(dir.path().to_path_buf());
        h.run_steps(3);
        with_explorer(&mut h, |view| {
            view.hold_listing_for_test(true);
            assert!(view.select_entry_named_for_test("photos"));
        });
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(3);
        assert!(
            !with_explorer(&mut h, |view| view.pending_spinner_shown_for_test()),
            "no spinner before 500 ms"
        );

        with_explorer(&mut h, |view| {
            view.age_pending_folder_for_test(std::time::Duration::from_millis(600));
        });
        h.run_steps(2);
        assert!(
            with_explorer(&mut h, |view| view.pending_spinner_shown_for_test()),
            "the spinner shows after 500 ms"
        );
        assert!(!paints(&mut h, "Loading\u{2026}"));
        assert!(paints(&mut h, "notes.txt"));
        h.save_screenshot(&evidence_png!(suffix))
            .expect("render the spinner");
    }
}

/// Stint 1935: a paste shows its progress in the status bar at once and
/// its result when the worker finishes.
#[test]
fn screenshot_file_browser_paste_in_progress() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("Project Assets");
    std::fs::create_dir(&folder).expect("mkdir folder");
    std::fs::write(folder.join("logo.png"), b"x").expect("write logo");
    std::fs::write(src.path().join("brief.pdf"), b"x").expect("write brief");
    std::fs::write(dst.path().join("notes.txt"), b"x").expect("write notes");

    let mut h = PlexiUiHarness::new_sized(680.0, 420.0);
    let root = dst.path().canonicalize().expect("canonical dst");
    h.with_app_mut(|app| app.set_context_root(root, None));
    h.open_file_browser(dst.path().to_path_buf());
    h.run_steps(3);
    let (open_gate, gate) = std::sync::mpsc::channel();
    with_explorer(&mut h, |view| {
        view.stage_copy_for_test(vec![folder.clone(), src.path().join("brief.pdf")]);
        view.gate_next_operation_for_test(gate);
    });
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::V);
    h.run_steps(3);
    assert!(
        paints(&mut h, "\u{00b7} Pasting 2 items\u{2026}"),
        "the paste shows it is running"
    );
    h.save_screenshot(&evidence_png!())
        .expect("render the paste in progress");

    open_gate.send(()).expect("the paste waits on the gate");
    with_explorer(&mut h, |view| view.settle());
    h.run_steps(2);
    assert!(
        paints(&mut h, "\u{00b7} Pasted 2 items"),
        "the result shows"
    );
    assert!(
        paints(&mut h, "Project Assets/"),
        "the pasted folder is listed"
    );
    h.save_screenshot(&evidence_png!("-done"))
        .expect("render the finished paste");
}

/// A narrow Explorer keeps its toolbar actions whole (stint 1965 item 4):
/// Back, Forward, View and Actions are required, so each label paints
/// unclipped and the breadcrumb takes only the width left.
#[test]
fn screenshot_file_browser_narrow_toolbar_keeps_its_actions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir
        .path()
        .join("a-rather-long-parent-folder")
        .join("another-long-folder")
        .join("work");
    std::fs::create_dir_all(&folder).expect("fixture folder");
    std::fs::write(folder.join("readme.md"), b"# r\n").expect("fixture file");

    for (width, tag) in [(260.0, "_260"), (200.0, "_200")] {
        let mut h = PlexiUiHarness::new_sized(width, 520.0);
        h.with_app_mut(|app| app.sidebar_visible = false);
        h.open_file_browser(folder.clone());
        h.run_steps(3);
        h.save_screenshot(&evidence_png!(tag))
            .expect("render narrow Explorer toolbar");
        for label in ["Actions \u{2304}", "View \u{2304}"] {
            let whole = h.harness().output().shapes.iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::Text(text)
                    if text.galley.text() == label
                        && clipped
                            .clip_rect
                            .contains_rect(text.visual_bounding_rect()))
            });
            assert!(whole, "{tag}: {label:?} must paint whole, unclipped");
        }
    }
}

/// Explorer navigation updates the native window title while the toolbar
/// continues to identify the active context.
#[test]
fn screenshot_file_browser_title_follows_navigation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let parent = dir.path().join("parent-folder");
    let launch = parent.join("launch-folder");
    std::fs::create_dir_all(&launch).expect("fixture folders");
    let mut h = PlexiUiHarness::new_sized(900.0, 520.0);
    h.with_app_mut(|app| app.sidebar_visible = false);
    h.open_file_browser(launch);
    h.run_steps(3);
    let native_title_ends_with = |h: &PlexiUiHarness, label: &str| {
        h.with_app(|app| {
            app.last_sent_window_title
                .as_deref()
                .is_some_and(|title| title.ends_with(label))
        })
    };
    let toolbar_title = |h: &PlexiUiHarness| {
        h.with_app(|app| {
            app.ctx
                .data(|d| d.get_temp::<String>(egui::Id::new("titlebar_visible_title")))
                .expect("toolbar navigation")
        })
    };
    let context_before = toolbar_title(&h);
    assert!(native_title_ends_with(&h, " — launch-folder"));
    h.harness().key_press(egui::Key::ArrowLeft);
    for _ in 0..40 {
        h.step();
        if native_title_ends_with(&h, " — parent-folder") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
    h.save_screenshot(&evidence_png!())
        .expect("render the title after navigating");
    assert!(
        native_title_ends_with(&h, " — parent-folder"),
        "the native title names the folder shown"
    );
    assert_eq!(toolbar_title(&h), context_before);
}

/// Stint 1905: End in a long folder scrolls the list to the last row while the
/// breadcrumb and the search bar stay where they were, inside the pane.
#[test]
fn file_browser_header_stays_pinned_when_end_scrolls_a_long_folder() {
    use egui_kittest::kittest::Queryable;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("long-folder");
    std::fs::create_dir_all(&root).expect("mkdir root");
    for i in 0..300 {
        std::fs::write(root.join(format!("file_{i:03}.txt")), b"x").expect("write file");
    }

    let mut h = PlexiUiHarness::new_sized_ppp(640.0, 480.0, 2.0);
    let root_clone = root.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.set_context_root(root_clone.clone(), None);
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                root_clone.clone(),
            )),
            PluginPermissions::builtin(),
            root_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(3);

    let pane_id = h
        .with_app(|app| app.windows[app.active_window].panes.keys().copied().next())
        .expect("opened pane id");
    let pane_rect = h.with_app(|app| {
        let window = &app.windows[app.active_window];
        let tile_id = window
            .tree
            .tiles
            .iter()
            .find_map(|(tile_id, tile)| {
                matches!(tile, egui_tiles::Tile::Pane(id) if *id == pane_id).then_some(tile_id)
            })
            .expect("pane tile");
        window.tree.tiles.rect(*tile_id).expect("painted pane rect")
    });

    let header_rects = |h: &mut PlexiUiHarness| {
        let crumb = h.harness().get_by_label("long-folder").rect() / 2.0;
        let search = h.harness().get_by_label("Filter this folder…").rect() / 2.0;
        (crumb, search)
    };
    let (crumb_before, search_before) = header_rects(&mut h);
    // The selected entry's name: the first row before End, the last after.
    let selected_name = |h: &mut PlexiUiHarness| {
        h.with_app_mut(|app| {
            let fb = app.windows[app.active_window]
                .panes
                .values_mut()
                .find_map(|p| {
                    let ViewRuntime::Builtin(b) = &mut p.as_view_mut()?.runtime else {
                        return None;
                    };
                    b.as_any_mut()
                        .downcast_mut::<crate::file_browser::FileBrowserView>()
                })
                .expect("FileBrowserView pane");
            let paths = fb.selected_paths();
            assert_eq!(paths.len(), 1, "one row is selected");
            paths[0].file_name().expect("file name").to_string_lossy().into_owned()
        })
    };
    let painted = |h: &mut PlexiUiHarness, name: &str| {
        h.harness().output().shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == name)
        })
    };
    let first_name = selected_name(&mut h);
    assert!(painted(&mut h, &first_name), "the first row starts on screen");

    h.harness().key_press(egui::Key::End);
    h.run_steps(4);

    let last_name = selected_name(&mut h);
    assert_ne!(last_name, first_name, "End selects the last row");
    assert!(
        painted(&mut h, &last_name),
        "End must scroll the list to the last row"
    );
    assert!(
        !painted(&mut h, &first_name),
        "the first row has scrolled off after End"
    );
    let (crumb_after, search_after) = header_rects(&mut h);
    for (name, before, after) in [
        ("breadcrumb", crumb_before, crumb_after),
        ("search bar", search_before, search_after),
    ] {
        assert_eq!(before, after, "{name} must not move when the list scrolls");
        assert!(
            pane_rect.contains_rect(after),
            "{name} {after:?} must stay inside the pane {pane_rect:?}"
        );
    }
}

/// Stint 1905 review shot: at a large pane font size the search placeholder
/// grows with the field and sits on its vertical centre.
#[test]
fn screenshot_file_browser_search_field_at_large_font() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("scaled-search");
    std::fs::create_dir_all(&root).expect("mkdir root");
    std::fs::write(root.join("alpha.rs"), b"fn alpha() {}\n").expect("write alpha");

    let mut h = PlexiUiHarness::new_sized_ppp(640.0, 400.0, 2.0);
    let root_clone = root.clone();
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.set_context_root(root_clone.clone(), None);
        app.open_builtin_view_pane(
            Box::new(crate::file_browser::FileBrowserView::new(
                root_clone.clone(),
            )),
            PluginPermissions::builtin(),
            root_clone,
            None,
            None,
            None,
        );
    });
    h.run_steps(3);
    h.with_app_mut(|app| app.adjust_focused_pane_font_size(10.0));
    h.run_steps(4);
    h.save_screenshot(&evidence_png!())
        .expect("render scaled search field");
}

/// Stint 1966 visual review: at 200 pt the footer hints drop whole instead of
/// clipping at the pane edge.
#[test]
fn screenshot_explorer_footer_at_200_pt() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("alpha.txt"), b"x").expect("write fixture");
    let mut h = PlexiUiHarness::new_sized(200.0, 560.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(3);
    h.save_screenshot(&evidence_png!())
        .expect("footer screenshot");
}

/// Stint 1976: the Explorer's column header and rows keep one width whether or
/// not the list scrolls. egui reserves the scrollbar gutter only once content
/// overflows, so a list laid out at `available_width` shifts its columns when
/// it grows past the pane.
fn explorer_column_edges(entries: usize, screenshot: Option<&str>) -> (f32, f32) {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..entries {
        std::fs::write(dir.path().join(format!("entry-{index:03}.txt")), "x").unwrap();
    }
    let mut h = PlexiUiHarness::new_sized(720.0, 520.0);
    h.open_file_browser(dir.path().to_path_buf());
    h.run_steps(4);
    let texts: Vec<(egui::Pos2, String)> = h
        .harness()
        .output()
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some((text.pos, text.galley.text().to_owned())),
            _ => None,
        })
        .collect();
    let header = texts
        .iter()
        .find(|(_, text)| text.starts_with("Modified"))
        .expect("the header paints the Modified column");
    // The first row's modified cell: the rightmost text within the row band
    // just below the header.
    let row_cell = texts
        .iter()
        .filter(|(pos, _)| pos.y > header.0.y + 8.0 && pos.y < header.0.y + 60.0)
        .map(|(pos, _)| pos.x)
        .fold(f32::MIN, f32::max);
    if let Some(path) = screenshot {
        h.save_screenshot(path).expect("render the Explorer list");
    }
    (header.0.x, row_cell)
}

#[test]
fn explorer_columns_do_not_shift_when_the_list_starts_to_scroll() {
    let (short_header, short_row) = explorer_column_edges(3, None);
    let (long_header, long_row) = explorer_column_edges(300, None);
    assert_eq!(
        short_header, long_header,
        "header column moved with overflow"
    );
    assert_eq!(short_row, long_row, "row column moved with overflow");
}

#[test]
fn screenshot_explorer_short_and_long_list_share_one_width() {
    explorer_column_edges(3, Some(&evidence_png!("-short")));
    explorer_column_edges(300, Some(&evidence_png!("-long")));
}
