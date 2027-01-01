//! kittest passes reach `eframe::App::raw_input_hook`, as eframe's do.
//!
//! eframe hands every delivery to the hook before the egui pass
//! (`EpiIntegration::update`). Upstream egui_kittest skips it, so the vendored
//! copy (`deps/egui_kittest-0.34.3/PLEXI-PATCH.md`) calls it on the bootstrap
//! pass and on every step. Each step is still exactly one pass per delivery:
//! a test that needs to cut between deliveries steps, never drains.

use egui::{Event,  RawInput};

/// Records each hook call and each pass, and whether the pass saw the hook's
/// marker event.
#[derive(Default)]
struct HookRecorder {
    log: Vec<&'static str>,
}

const MARKER: &str = "from-hook";

impl eframe::App for HookRecorder {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut RawInput) {
        self.log.push("hook");
        raw_input.events.push(Event::Text(MARKER.to_string()));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let hooked = ui.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, Event::Text(t) if t == MARKER))
        });
        self.log
            .push(if hooked { "hooked pass" } else { "bare pass" });
    }
}

/// The bootstrap pass and every explicit step call the hook exactly once,
/// before the pass, and the pass sees what the hook added.
#[test]
fn kittest_passes_go_through_raw_input_hook() {
    let mut h = egui_kittest::Harness::new_eframe(|_| HookRecorder::default());
    let log = &h.state().log;
    assert_eq!(
        log.first().copied(),
        Some("hook"),
        "bootstrap pass skipped the hook: {log:?}"
    );
    assert!(
        log.chunks(2).all(|pass| pass == ["hook", "hooked pass"]),
        "construction passes: {log:?}"
    );

    h.state_mut().log.clear();
    h.step();
    assert_eq!(h.state().log, ["hook", "hooked pass"], "one explicit step");

    h.state_mut().log.clear();
    h.key_press(egui::Key::A);
    h.step();
    assert_eq!(
        h.state().log,
        ["hook", "hooked pass", "hook", "hooked pass"],
        "one hooked pass per queued event"
    );
}




