//! Stint 1964: a huge folder in the Explorer does not slow every frame.

use super::FileBrowserView;
use crate::host::pane::ViewRuntime;
use crate::testing::HostHarness;
use plexi_host_model::model::PaneId;
use std::time::{Duration, Instant};

/// A folder of `count` empty files, cheap to create.
fn folder_of(count: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for i in 0..count {
        std::fs::File::create(dir.path().join(format!("f{i:06}.txt"))).expect("create file");
    }
    dir
}

fn explorer_pane_id(harness: &HostHarness) -> PaneId {
    harness.app.windows[0]
        .panes
        .iter()
        .find_map(|(id, pane)| {
            let view = pane.as_view()?;
            let ViewRuntime::Builtin(app) = &view.runtime else {
                return None;
            };
            (app.type_id() == "file_browser" && view.manifest_id != "test").then_some(*id)
        })
        .expect("explorer pane")
}

/// A harness with a filler pane and, split beside it, an Explorer showing
/// `dir` with its listing already applied. Returns the two pane ids.
fn harness_showing(dir: &std::path::Path) -> (HostHarness, PaneId, PaneId) {
    let mut view = FileBrowserView::new(dir.to_path_buf());
    view.settle();
    let mut harness = HostHarness::new();
    let filler = harness.add_test_pane();
    harness.focus_pane(filler);
    harness.run_frames(1);
    harness.app.open_builtin_view_pane(
        Box::new(view),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let explorer = explorer_pane_id(&harness);
    (harness, filler, explorer)
}

fn explorer(harness: &mut HostHarness, pane: PaneId) -> &mut FileBrowserView {
    let view = harness.app.windows[0]
        .panes
        .get_mut(&pane)
        .and_then(|pane| pane.as_view_mut())
        .expect("explorer view pane");
    let ViewRuntime::Builtin(app) = &mut view.runtime else {
        panic!("explorer is a builtin view");
    };
    app.as_any_mut()
        .downcast_mut::<FileBrowserView>()
        .expect("pane is an Explorer")
}

/// Run logic passes until the Explorer's listing worker has been idle for a
/// second: the watcher's relists after the folder was made have landed, so
/// what is measured next is the steady cost of showing the folder.
fn settle_listing(harness: &mut HostHarness, pane: PaneId) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(60));
    let mut idle_since: Option<Instant> = None;
    while Instant::now() < deadline {
        harness.hidden_frame();
        if explorer(harness, pane).listing_task.is_idle() {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(1) {
                return;
            }
        } else {
            idle_since = None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the Explorer kept relisting for a minute");
}

/// The slowest of `n` passes run by `pass`.
fn slowest(n: u32, mut pass: impl FnMut()) -> Duration {
    (0..n)
        .map(|_| {
            let start = Instant::now();
            pass();
            start.elapsed()
        })
        .max()
        .unwrap_or_default()
}

#[derive(Debug)]
struct FrameCosts {
    focused_frame: Duration,
    unfocused_frame: Duration,
    logic_pass: Duration,
}

fn measure(count: usize) -> FrameCosts {
    let dir = folder_of(count);
    let (mut harness, filler, explorer) = harness_showing(dir.path());
    settle_listing(&mut harness, explorer);
    harness.focus_pane(explorer);
    harness.run_frames(3);
    let focused_frame = slowest(5, || {
        harness.run_frames(1);
    });
    harness.focus_pane(filler);
    harness.run_frames(3);
    let unfocused_frame = slowest(5, || {
        harness.run_frames(1);
    });
    let logic_pass = slowest(5, || {
        harness.hidden_frame();
    });
    let costs = FrameCosts {
        focused_frame,
        unfocused_frame,
        logic_pass,
    };
    eprintln!("stint 1964 entries={count} {costs:?}");
    costs
}

/// The budget a host frame may spend with a 200,000-entry folder shown:
/// the installed bound is a 250 ms `pane list` reply, and a reply waits
/// for at most one frame.
const FRAME_BUDGET: Duration = Duration::from_millis(100);

#[test]
#[ignore = "perf-gate: creates 200,000 files and times host frames"]
fn perf_gate_huge_folder_frame_and_logic_pass_stay_within_budget() {
    let costs = measure(200_000);
    assert!(
        costs.focused_frame < FRAME_BUDGET
            && costs.unfocused_frame < FRAME_BUDGET
            && costs.logic_pass < FRAME_BUDGET,
        "a 200,000-entry Explorer must keep every pass under {FRAME_BUDGET:?}: {costs:?}"
    );
}

/// File names painted in the last frame.
fn painted_names(harness: &HostHarness) -> usize {
    fn count(shape: &egui::Shape) -> usize {
        match shape {
            egui::Shape::Text(text) => usize::from(text.galley.text().starts_with("f0")),
            egui::Shape::Vec(shapes) => shapes.iter().map(count).sum(),
            _ => 0,
        }
    }
    harness
        .last_full_output
        .as_ref()
        .expect("a frame ran")
        .shapes
        .iter()
        .map(|clipped| count(&clipped.shape))
        .sum()
}

/// A frame lays out and paints the rows on screen, not every entry: the
/// deterministic counterpart of the budget gate above.
#[test]
fn a_long_folder_paints_only_the_rows_on_screen() {
    let dir = folder_of(3_000);
    let (mut harness, filler, explorer) = harness_showing(dir.path());
    for focused in [explorer, filler] {
        harness.focus_pane(focused);
        harness.run_frames(2);
        let painted = painted_names(&harness);
        assert!(
            (1..=100).contains(&painted),
            "a 3,000-entry folder in an 800-point window paints {painted} rows"
        );
    }
}

/// Where the last frame painted the file name `name`.
fn painted_name_rect(harness: &HostHarness, name: &str) -> Option<egui::Rect> {
    fn find(shape: &egui::Shape, name: &str) -> Option<egui::Rect> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == name => {
                Some(shape.visual_bounding_rect())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, name)),
            _ => None,
        }
    }
    let output = harness.last_full_output.as_ref().expect("a frame ran");
    output
        .shapes
        .iter()
        .find_map(|clipped| {
            find(&clipped.shape, name).map(|rect| rect.intersect(clipped.clip_rect))
        })
        .filter(|rect| rect.is_positive())
}

/// Rows that were never laid out still scroll into view and take clicks
/// once on screen: selecting the last entry shows it, and clicking a row near
/// the end selects that row.
#[test]
fn a_long_folder_scrolls_to_and_clicks_rows_far_down() {
    let dir = folder_of(3_000);
    let (mut harness, _filler, pane) = harness_showing(dir.path());
    harness.focus_pane(pane);
    harness.run_frames(2);
    let view = explorer(&mut harness, pane);
    let name_at = |row: usize| view.entries[row].name.clone();
    let (last, near_end) = (name_at(2_999), name_at(2_990));
    assert!(painted_name_rect(&harness, &last).is_none());

    let view = explorer(&mut harness, pane);
    view.selected = 2_999;
    view.pending_scroll = true;
    harness.run_frames(2);
    assert!(
        painted_name_rect(&harness, &last).is_some(),
        "the selected last row is scrolled into view"
    );
    assert!(painted_names(&harness) <= 100);

    let target = painted_name_rect(&harness, &near_end).expect("a row near the end is on screen");
    let at = target.center();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let pointer = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![pointer(true)],
        vec![pointer(false)],
        vec![],
    ] {
        harness.frame(egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        });
    }
    let view = explorer(&mut harness, pane);
    assert_eq!(
        view.selected_entry().map(|entry| entry.name.as_str()),
        Some(near_end.as_str()),
        "clicking a row far down selects it"
    );
}
