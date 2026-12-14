use crate::app::image_viewer_view::ImageViewerView;
use crate::app::permissions::PluginPermissions;
use crate::app::view_trait::View;
use crate::host::pane::ViewRuntime;
use crate::testing::{load_aware_timeout, HostHarness};
use plexi_host_model::model::PaneId;
use std::path::Path;
use std::time::{Duration, Instant};

fn write_png(path: &Path, width: u32, red: u8) {
    image::RgbImage::from_pixel(width, 64, image::Rgb([red, 40, 100]))
        .save(path)
        .unwrap();
}

fn open(h: &mut HostHarness, path: &Path) -> PaneId {
    h.app.open_builtin_view_pane(
        Box::new(ImageViewerView::new(path.to_owned())),
        PluginPermissions::builtin(),
        path.parent().unwrap().to_owned(),
        None,
        Some("tab"),
        None,
    );
    h.run_frames(3);
    h.state().open_panes[0]
}

fn viewer(h: &mut HostHarness, id: PaneId) -> &mut ImageViewerView {
    image_view(&mut h.app, id)
}
fn image_view(app: &mut crate::app::PlexiApp, id: PaneId) -> &mut ImageViewerView {
    let view = app.windows[0]
        .panes
        .get_mut(&id)
        .unwrap()
        .as_view_mut()
        .unwrap();
    let ViewRuntime::Builtin(app) = &mut view.runtime else {
        panic!("expected builtin")
    };
    app.as_any_mut().downcast_mut().unwrap()
}

fn wait_image(
    h: &mut HostHarness,
    id: PaneId,
    width: usize,
    error: bool,
    replaced: Option<egui::TextureId>,
) -> egui::TextureId {
    let deadline = Instant::now() + load_aware_timeout(Duration::from_secs(5));
    loop {
        h.run_frames(1);
        let (size, texture, failed) = viewer(h, id).loaded_image();
        if size == Some([width, 64]) && failed == error && texture != replaced {
            return texture.unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "expected {width}x64 error={error}, got {size:?} error={failed} texture={texture:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn image_viewer_reloads_writes_and_renames() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slide.png");
    write_png(&path, 80, 10);
    let mut h = HostHarness::new();
    let id = open(&mut h, &path);
    wait_image(&mut h, id, 80, false, None);
    let logs = crate::testing::test_log::capture();
    write_png(&path, 120, 20);
    let old = wait_image(&mut h, id, 120, false, None);
    assert_eq!(
        viewer(&mut h, id).serialize_state().unwrap()["fit_to_view"],
        true
    );
    viewer(&mut h, id).set_manual_zoom(1.75);
    write_png(&path, 120, 210);
    wait_image(&mut h, id, 120, false, Some(old));
    let next = dir.path().join("next.png");
    write_png(&next, 160, 30);
    std::fs::rename(next, &path).unwrap();
    wait_image(&mut h, id, 160, false, None);
    let state = viewer(&mut h, id).serialize_state().unwrap();
    assert_eq!(state["fit_to_view"], false);
    assert_eq!(state["zoom"], 1.75);
    let sizes: Vec<_> = logs
        .records()
        .into_iter()
        .filter(|(level, line)| {
            *level == log::Level::Info
                && line.contains(&format!("decoded path={} size=", path.display()))
        })
        .map(|(_, line)| {
            eprintln!("{line}");
            line
        })
        .collect();
    assert!(sizes.iter().filter(|s| s.ends_with("120x64")).count() >= 2);
    assert!(sizes.iter().any(|s| s.ends_with("160x64")));
}

#[test]
fn image_viewer_keeps_last_good_until_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slide.png");
    write_png(&path, 80, 10);
    let mut h = HostHarness::new();
    let id = open(&mut h, &path);
    let first = wait_image(&mut h, id, 80, false, None);
    std::fs::write(&path, b"truncated").unwrap();
    assert_eq!(wait_image(&mut h, id, 80, true, None), first);
    write_png(&path, 90, 100);
    let second = wait_image(&mut h, id, 90, false, None);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(wait_image(&mut h, id, 90, true, None), second);
    write_png(&path, 100, 30);
    wait_image(&mut h, id, 100, false, None);
}

#[test]
fn image_viewer_services_inactive_tab_before_reveal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slide.png");
    write_png(&path, 80, 10);
    let mut h = HostHarness::new();
    let id = open(&mut h, &path);
    wait_image(&mut h, id, 80, false, None);
    let other = dir.path().join("cover.png");
    write_png(&other, 100, 100);
    open(&mut h, &other);
    let tree = &h.app.windows[0].tree;
    let tile = tree.tiles.find_pane(&id).unwrap();
    assert!(!tree.active_tiles().contains(&tile));
    write_png(&path, 140, 50);
    let deadline = Instant::now() + load_aware_timeout(Duration::from_secs(5));
    while !viewer(&mut h, id).reload_pending() {
        assert!(
            Instant::now() < deadline,
            "inactive viewer missed the write"
        );
        std::thread::sleep(Duration::from_millis(20));
        h.hidden_frame();
    }
    assert!(h.app.pane_navigate(id));
    h.run_frames(1);
    assert_eq!(viewer(&mut h, id).loaded_image().0, Some([140, 64]));
}

// Scenes cannot rewrite an open file between frames.
#[test]
fn screenshot_image_viewer_reload() {
    use crate::ui_tests::{evidence_png, HarnessOpenTarget, PlexiUiHarness};
    let mut h = PlexiUiHarness::new_sized(1100.0, 800.0);
    let root = h.workspace_root().to_owned();
    let path = root.join("Product preview.png");
    std::fs::copy("assets/app-icon.png", &path).unwrap();
    let id = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "image-viewer",
            cwd: &root,
            args: &[path.display().to_string()],
        })
        .unwrap();
    h.run_steps(4);
    assert_eq!(
        h.with_app_mut(|app| image_view(app, id).loaded_image().0),
        Some([512, 512])
    );
    std::fs::copy("media/screenshot-4.png", &path).unwrap();
    let deadline = Instant::now() + load_aware_timeout(Duration::from_secs(8));
    while h.with_app_mut(|app| image_view(app, id).loaded_image().0) != Some([1403, 902]) {
        assert!(Instant::now() < deadline, "missing updated dimensions");
        std::thread::sleep(Duration::from_millis(30));
        h.step();
    }
    h.run_steps(2);
    h.save_screenshot(&evidence_png!()).unwrap();
    std::fs::remove_file(&path).unwrap();
    let deadline = Instant::now() + load_aware_timeout(Duration::from_secs(8));
    while !h.with_app_mut(|app| image_view(app, id).loaded_image().2) {
        assert!(Instant::now() < deadline, "missing reload error");
        std::thread::sleep(Duration::from_millis(30));
        h.step();
    }
    h.run_steps(2);
    h.save_screenshot(&evidence_png!("_missing")).unwrap();
}
