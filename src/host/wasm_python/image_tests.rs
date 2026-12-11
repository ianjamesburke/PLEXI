//! Stint 1279 A3: a live Python guest runs the package image captured at its
//! start, and a reload is a new guest generation with the new image's own
//! declarations.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use super::consent_tests::{launch, monitor, python, title, wait_for_title};
use crate::testing::HostHarness;

const PLUGIN: &str = "image-probe";

fn write_manifest(dir: &std::path::Path, capability: &str) {
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{PLUGIN}\"\nname = \"Image Probe\"\nversion = \"0.1.0\"\n\n[plugin.capabilities]\ncapabilities = [\"timer\", \"{capability}\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{PLUGIN}.main\"\ndefault = true\n"
        ),
    )
    .expect("write manifest");
}

/// `init` titles the guest `boot`; its first timer imports `lazy` only then.
fn write_main(dir: &std::path::Path, boot: &str) {
    std::fs::write(
        dir.join("main.py"),
        format!(
            "from plexi_sdk.effects import SetTimer, SetTitle\n\
             from plexi_sdk.events import FilePickCancelled, FilePicked, TimerFired\n\
             from plexi_sdk.ui import Column\n\n\
             seen = []\n\n\
             def note(text):\n    seen.append(text)\n    return [SetTitle(' '.join(seen))]\n\n\
             def init(size, args):\n    return [SetTitle('{boot}'), SetTimer(1, 100)]\n\n\
             def update(event):\n\
             \x20   if isinstance(event, TimerFired):\n\
             \x20       import lazy\n\
             \x20       return note('{boot} lazy:' + lazy.VALUE)\n\
             \x20   if isinstance(event, FilePicked):\n        return note('picked')\n\
             \x20   if isinstance(event, FilePickCancelled):\n        return note('cancelled')\n\
             \x20   return []\n\n\
             def view():\n    return Column([])\n"
        ),
    )
    .expect("write main.py");
}

/// A picker that holds its dialog open until the test releases it.
struct HeldPicker {
    opened: Mutex<bool>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    chosen: std::path::PathBuf,
}

impl crate::host::services::PickerService for HeldPicker {
    fn pick(
        &self,
        _request: &crate::host::services::FilePickRequest,
    ) -> crate::host::services::FilePickOutcome {
        *self.opened.lock().unwrap() = true;
        let _ = self.release.lock().unwrap().recv();
        crate::host::services::FilePickOutcome::Picked(vec![self.chosen.clone()])
    }
}

/// The first red of slice A3 (design section 3). One pane, one reload:
/// - a lazy import after the start reads the captured module, not an edit
///   made after the capture;
/// - the reloaded guest gets the reloaded manifest's capability list, not
///   the old guest's;
/// - a pick the old guest opened answers nobody after the reload;
/// - the old generation's image folder is released with it.
#[test]
fn reload_cannot_pair_an_old_guest_with_a_new_manifest() {
    let dir = tempfile::tempdir().expect("plugin dir");
    write_manifest(dir.path(), "fs.pick");
    write_main(dir.path(), "v1");
    std::fs::write(dir.path().join("lazy.py"), "VALUE = 'captured'\n").unwrap();
    let chosen = dir.path().join("chosen.txt");
    std::fs::write(&chosen, "chosen").unwrap();
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    // Edits below are the test's own; only an explicit reload replaces the guest.
    h.app.hot_reload.unwatch(pane);
    std::fs::write(dir.path().join("lazy.py"), "VALUE = 'edited'\n").unwrap();

    assert_eq!(
        wait_for_title(&mut h, pane, "lazy:"),
        "v1 lazy:captured",
        "a lazy import runs the module captured at the start"
    );

    let root = python(&mut h, pane).config.workspace_root.clone();
    let package = python(&mut h, pane).origin().package().to_string();
    monitor()
        .remember_plugin_capability(PLUGIN, &package, &root, "fs.pick", None)
        .expect("allow the pick");
    let (release, held) = std::sync::mpsc::channel();
    let picker = Arc::new(HeldPicker {
        opened: Mutex::new(false),
        release: Mutex::new(held),
        chosen,
    });
    python(&mut h, pane).picker = picker.clone();
    python(&mut h, pane).handle_message(json!({"type": "open_file_picker", "request_id": "old"}));
    let start = std::time::Instant::now();
    while !*picker.opened.lock().unwrap() {
        h.run_frames(1);
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the old guest's pick opens"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let old_image = python(&mut h, pane).origin().image().dir().to_path_buf();
    write_manifest(dir.path(), "fs.read");
    write_main(dir.path(), "v2");
    assert!(h.app.reload_view_pane(pane, "test"), "the pane reloads");
    assert_eq!(wait_for_title(&mut h, pane, "v2 lazy:"), "v2 lazy:edited");
    assert_eq!(
        python(&mut h, pane).config.declared_capabilities,
        vec!["timer".to_string(), "fs.read".to_string()],
        "the new guest declares what its own manifest declares"
    );
    assert!(
        !old_image.exists(),
        "the old generation's image is released"
    );

    release.send(()).unwrap();
    for _ in 0..20 {
        h.run_frames(1);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        title(&mut h, pane),
        "v2 lazy:edited",
        "no stale pick reaches the new guest"
    );
    assert!(
        python(&mut h, pane).granted_fs_roots.is_empty(),
        "the old guest's pick grants the new guest nothing"
    );
}
