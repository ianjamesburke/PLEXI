//! `plexi pane send --submit`: type text, wait for the pane to go quiet, press
//! Enter, and answer once the screen shows the program took it.
//!
//! Enter cannot follow the text at once. A terminal program reads the two
//! arriving together as one paste and keeps the Enter as a newline, and the
//! echo of the text would later read as "the screen changed".

use super::PlexiApp;
use plexi_host_model::model::PaneId;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Output silence, and time since typing, that count as settled.
const QUIET: Duration = Duration::from_millis(350);
/// A pane that never goes quiet still gets its Enter after this long.
const SETTLE_MAX: Duration = Duration::from_secs(5);
/// How long the screen is watched after an Enter.
const CONFIRM: Duration = Duration::from_secs(5);
/// How long the sender waits for the answer: both phases, and slack.
pub(crate) const REPLY_LIMIT: Duration = Duration::from_secs(15);
const TAIL_LINES: usize = 20;
const POLL: Duration = Duration::from_millis(50);
/// What an agent program shows when it folded a paste instead of taking it as
/// a prompt. One more Enter submits it.
const COLLAPSED_PASTE: &str = "paste again to expand";

enum Phase {
    Settle { until: Instant },
    Confirm { until: Instant, before: Vec<String> },
}

pub(crate) struct PendingSubmit {
    pane_id: PaneId,
    response_file: Option<String>,
    phase: Phase,
    typed_at: Instant,
    retried: bool,
}

fn settled(since_typed: Duration, since_output: Option<Duration>) -> bool {
    since_typed >= QUIET && since_output.is_none_or(|quiet| quiet >= QUIET)
}

impl PlexiApp {
    pub(crate) fn submit_in_flight(&self, pane_id: PaneId) -> bool {
        self.pending_submits.iter().any(|s| s.pane_id == pane_id)
    }

    /// Track a submit whose text was just typed into `pane_id`.
    pub(super) fn register_submit(&mut self, pane_id: PaneId, response_file: Option<String>) {
        let typed_at = Instant::now();
        self.pending_submits.push(PendingSubmit {
            pane_id,
            response_file,
            phase: Phase::Settle {
                until: typed_at + SETTLE_MAX,
            },
            typed_at,
            retried: false,
        });
    }

    /// Advance every submit. Called from `App::logic`, which also runs while
    /// the window is hidden.
    pub(super) fn service_submits(&mut self, ctx: &egui::Context) {
        if self.pending_submits.is_empty() {
            return;
        }
        let now = Instant::now();
        for mut submit in std::mem::take(&mut self.pending_submits) {
            match self.advance_submit(&mut submit, now) {
                Some(reply) => {
                    log::info!("pane_submit: pane_id={} {reply}", submit.pane_id);
                    if let Some(file) = &submit.response_file {
                        crate::rpc::write_json_response(file, reply);
                    }
                }
                None => self.pending_submits.push(submit),
            }
        }
        if !self.pending_submits.is_empty() {
            let frame = Duration::from_secs_f32(ctx.input(|input| input.predicted_dt));
            ctx.request_repaint_after(frame + POLL);
        }
    }

    fn advance_submit(&mut self, submit: &mut PendingSubmit, now: Instant) -> Option<Value> {
        let pane_id = submit.pane_id;
        let Some(pane) = self.pane_mut(pane_id) else {
            return Some(json!({
                "error": format!("pane {pane_id} closed before the submission could be confirmed"),
            }));
        };
        let tail = pane.backend.capture_lines(TAIL_LINES);
        match &submit.phase {
            Phase::Settle { until } => {
                let quiet = pane.last_pty_output_at.map(|at| now.duration_since(at));
                if settled(now.duration_since(submit.typed_at), quiet) || now >= *until {
                    press_enter(pane);
                    submit.phase = Phase::Confirm {
                        until: now + CONFIRM,
                        before: tail,
                    };
                }
                None
            }
            Phase::Confirm { until, before } => {
                let changed = tail != *before;
                let collapsed = tail.iter().any(|line| line.contains(COLLAPSED_PASTE));
                if changed && !collapsed {
                    return Some(json!({
                        "ok": true, "retried": submit.retried, "evidence": "screen_changed",
                    }));
                }
                if collapsed && !submit.retried && (changed || now >= *until) {
                    press_enter(pane);
                    submit.retried = true;
                    submit.phase = Phase::Confirm {
                        until: now + CONFIRM,
                        before: tail,
                    };
                    return None;
                }
                (now >= *until).then(|| {
                    json!({
                        "error": format!("submission not confirmed on pane {pane_id}"),
                        "input_line": &tail[tail.len().saturating_sub(4)..],
                        "retried": submit.retried,
                    })
                })
            }
        }
    }
}

fn press_enter(pane: &mut crate::host::pane::Pane) {
    pane.write(b"\r".to_vec());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_waits_for_quiet_since_typing_and_since_output() {
        let long = QUIET * 2;
        let short = QUIET / 2;
        assert!(!settled(short, None));
        assert!(!settled(long, Some(short)));
        assert!(settled(long, Some(long)));
        assert!(settled(long, None));
    }
}
