//! Stint 1737: what the Files stop says about an index that is still being
//! built, and about one that stopped at a walk budget.

use super::*;
use crate::host::picker_sources::files::{walk_root, FileIndex, WalkFn};
use egui_kittest::kittest::Queryable;
use plexi_host_model::picker::{PickerId, PreviewBody, PreviewStatus};
use std::sync::{mpsc, Mutex};

const INDEXING: &str = "Indexing files\u{2026}";
const CAPPED: &str = "Index limit reached; some files may be missing";

fn harness_at(width: f32) -> (PlexiUiHarness, std::path::PathBuf) {
    let mut h = PlexiUiHarness::new_sized(width, 800.0);
    let root = h.workspace_root().to_path_buf();
    h.with_app_mut(|app| {
        let idx = app.router.active_idx();
        app.router.get_mut(idx).root = root.clone();
    });
    for n in 0..40 {
        std::fs::write(root.join(format!("note-{n:02}.md")), "# Release notes\n")
            .expect("fixture file");
    }
    (h, root)
}

/// More directories than the walk's budget. Their names sort after every
/// other directory, so the rows are the same as without them.
fn exceed_the_directory_budget(root: &std::path::Path) {
    for n in 0..crate::search::WalkConfig::new(root).max_dirs {
        std::fs::create_dir(root.join(format!("z{n:04}"))).expect("fixture directory");
    }
}

/// Serve the Files stop from a walk that waits for a message per walk.
fn hold_walks(h: &mut PlexiUiHarness) -> mpsc::Sender<()> {
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let walk: WalkFn = Arc::new(move |root| {
        // A dropped sender also releases the walk.
        let _released = gate.lock().expect("gate").recv();
        walk_root(root)
    });
    h.with_app_mut(|app| {
        app.palette_sources.files =
            Some(FileIndex::spawn(walk, Arc::clone(&app.ui_wake)).expect("files worker"));
    });
    release
}

fn open_files_stop(h: &mut PlexiUiHarness) {
    h.step();
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(2);
    h.harness().key_press(egui::Key::Tab);
    h.step();
}

fn wait_for(h: &mut PlexiUiHarness, what: &str, done: impl Fn(&PlexiApp) -> bool) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    loop {
        h.step();
        if h.with_app(&done) {
            h.run_steps(2);
            return;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_index(h: &mut PlexiUiHarness) {
    wait_for(h, "a finished Files answer", |app| {
        app.host
            .picker(PickerId::Palette)
            .is_some_and(|picker| !picker.is_loading())
    });
}

fn wait_for_preview(h: &mut PlexiUiHarness) {
    wait_for(h, "the selected file's preview", |app| {
        app.host.picker(PickerId::Palette).is_some_and(|picker| {
            matches!(
                picker.preview(),
                Some(PreviewStatus::Ready(PreviewBody::Text { .. }))
            )
        })
    });
}

fn modal(h: &mut PlexiUiHarness) -> egui::Rect {
    h.with_app(|app| {
        app.palette_input
            .presented_layout()
            .expect("the palette drew")
            .1
    })
}

/// Equal but for egui's sub-pixel rounding.
fn assert_same_size(now: egui::Rect, before: egui::Rect) {
    assert!(
        (now.height() - before.height()).abs() < 1.0,
        "the modal changed height: {before:?} then {now:?}"
    );
}

fn has_label(h: &mut PlexiUiHarness, label: &str) -> bool {
    h.harness().query_by_label(label).is_some()
}

fn check_failed_walk(first: WalkFn, notice: &str, screenshot: &str) {
    let (mut h, _root) = harness_at(1168.0);
    let pending = std::sync::atomic::AtomicBool::new(true);
    let walk: WalkFn = Arc::new(move |root| {
        if pending.swap(false, std::sync::atomic::Ordering::SeqCst) {
            first(root)
        } else {
            walk_root(root)
        }
    });
    h.with_app_mut(|app| {
        app.palette_sources.files =
            Some(FileIndex::spawn(walk, Arc::clone(&app.ui_wake)).expect("files worker"));
    });
    open_files_stop(&mut h);
    wait_for_index(&mut h);
    h.harness().get_by_label(notice);
    assert!(!has_label(&mut h, INDEXING));
    assert!(!has_label(&mut h, "No matching files"));
    h.save_screenshot(screenshot).expect("render failed");

    h.with_app_mut(|app| app.set_palette_query("note"));
    wait_for_index(&mut h);
    h.harness().get_by_label("note-00.md");
    assert!(!has_label(&mut h, notice));
}

// layout-surface: src/ui/picker.rs
#[test]
fn palette_files_walk_error_shows_reason_and_retries() {
    check_failed_walk(
        Arc::new(|_| Err("permission denied".to_owned())),
        "Could not index files: permission denied",
        &evidence_png!(),
    );
}

// layout-surface: src/ui/picker.rs
#[test]
fn palette_files_walk_panic_stops_indexing_and_retries() {
    check_failed_walk(
        Arc::new(|_| panic!("broken walker")),
        "Could not index files: walk panicked: broken walker",
        &evidence_png!(),
    );
}

// layout-surface: src/ui/picker.rs
#[test]
fn palette_files_cold_build_shows_indexing() {
    let (mut h, _root) = harness_at(1168.0);
    let release = hold_walks(&mut h);
    open_files_stop(&mut h);
    wait_for(&mut h, "the cold answer", |app| {
        app.host
            .picker(PickerId::Palette)
            .is_some_and(|picker| picker.is_partial())
    });
    assert!(h.with_app(|app| app
        .host
        .picker(PickerId::Palette)
        .is_some_and(|picker| picker.rows().is_empty())));
    h.harness().get_by_label(INDEXING);
    assert!(!has_label(&mut h, "No matching files"));
    h.save_screenshot(&evidence_png!()).expect("render failed");
    let cold = modal(&mut h);

    // Typing asks again; the line stays up on the pass that has no answer.
    h.with_app_mut(|app| app.set_palette_query("note"));
    h.step();
    h.harness().get_by_label(INDEXING);

    release.send(()).expect("release the cold walk");
    wait_for_index(&mut h);
    wait_for_preview(&mut h);
    assert!(!has_label(&mut h, INDEXING));
    assert!(!has_label(&mut h, CAPPED), "the whole root was indexed");
    h.harness().get_by_label("note-00.md");
    assert_same_size(modal(&mut h), cold);

    // A cached index shows its rows over the same line, at the same size.
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(2);
    open_files_stop(&mut h);
    wait_for_preview(&mut h);
    h.harness().get_by_label(INDEXING);
    h.harness().get_by_label("note-00.md");
    assert_same_size(modal(&mut h), cold);
    h.save_screenshot(&evidence_png!("_cached"))
        .expect("render failed");
}

// layout-surface: src/ui/picker.rs
#[test]
fn palette_files_capped_walk_shows_truncation_notice() {
    for (width, name) in [(1168.0, ""), (600.0, "_narrow")] {
        let (mut h, root) = harness_at(width);
        exceed_the_directory_budget(&root);
        open_files_stop(&mut h);
        wait_for_index(&mut h);
        wait_for_preview(&mut h);
        h.harness().get_by_label(CAPPED);
        h.harness().get_by_label("note-00.md");
        assert!(!has_label(&mut h, INDEXING));
        h.save_screenshot(&evidence_png!(name))
            .expect("render failed");

        // "No matching files" alone would claim the file does not exist.
        h.with_app_mut(|app| app.set_palette_query("zzzqqq"));
        wait_for_index(&mut h);
        h.harness().get_by_label("No matching files");
        h.harness().get_by_label(CAPPED);
        h.save_screenshot(&evidence_png!(format!("{name}_empty")))
            .expect("render failed");

        // Another stop makes no claim about the Files index.
        h.harness().key_press(egui::Key::Tab);
        h.run_steps(3);
        assert!(!has_label(&mut h, CAPPED));
    }
}

/// Stint 1942: the Files stop's preview colors Rust, Python, Markdown and
/// YAML; the worker names the language.
#[test]
fn palette_files_preview_colors_source_files() {
    let (mut h, root) = harness_at(1168.0);
    let sources = [
        (
            "sample.rs",
            "Rust",
            "//! A sample.\nuse std::fmt;\n\n/// Adds two numbers.\nfn add(a: i32, b: i32) -> i32 {\n    let label = \"sum\"; // note\n    println!(\"{label}: {}\", a + b);\n    a + b\n}\n",
        ),
        (
            "sample.py",
            "Python",
            "\"\"\"A sample.\"\"\"\nimport os\n\n\ndef add(a: int, b: int) -> int:\n    label = \"sum\"  # note\n    print(f\"{label}: {a + b}\", os.sep)\n    return a + b\n",
        ),
        (
            "sample.md",
            "Markdown",
            "# Sample\n\nSome *emphasis* and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n",
        ),
        (
            "sample.yaml",
            "YAML",
            "# a comment\nname: sample\nitems:\n  - one\n  - 2\nnested:\n  key: \"value\"\n",
        ),
        (
            "sample.json",
            "JSON",
            "{\n  \"name\": \"sample\",\n  \"count\": 2,\n  \"ok\": true,\n  \"items\": [\"one\", null]\n}\n",
        ),
        (
            "sample.toml",
            "TOML",
            "# Plexi manifest\n[package]\nname = \"plexi\"\nversion = \"2.1.0\"\nedition = 2021\npublish = false\n\n[dependencies]\nsyntect = { version = \"5\", features = [\"default-fancy\"] }\n",
        ),
        (
            "sample.sh",
            "Bourne Again Shell (bash)",
            "#!/bin/bash\n# a comment\nset -euo pipefail\nname=\"sample\"\nfor f in *.txt; do\n  echo \"$name: $f\" | wc -l\ndone\n",
        ),
    ];
    for (name, _, body) in sources {
        std::fs::write(root.join(name), body).expect("fixture source");
    }
    open_files_stop(&mut h);
    wait_for_index(&mut h);
    for (name, language, _) in sources {
        h.with_app_mut(|app| app.set_palette_query(name));
        wait_for(&mut h, "the source file's highlighted preview", |app| {
            app.host.picker(PickerId::Palette).is_some_and(|picker| {
                matches!(
                    picker.preview(),
                    Some(PreviewStatus::Ready(PreviewBody::Text { language: Some(got), .. }))
                        if *got == language
                )
            })
        });
        h.save_screenshot(&evidence_png!(name.replace('.', "_")))
            .expect("render failed");
    }
}
