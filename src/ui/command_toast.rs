//! The toast a palette-launched saved command shows: one compact row per run
//! (stints 1960 and 1967), keyed by the run, so two runs of one command each
//! keep their own row and outcome. While the run waits on a step the row shows a
//! spinner, `name · step i/n` and the step as it runs. A finished run shows a
//! check, `name · finished` and the last line the run printed (its summary
//! when it printed nothing), with Copy output for the whole printed tail, and
//! leaves after `TOAST_DWELL_NOTICE`. A failed run shows the failed step, why, and Copy
//! error, and leaves after `TOAST_DWELL_FAILURE`. Each run ends in exactly
//! one of the two. A dwell counts only unhovered time and its ring dismisses
//! on click. The toast never takes keyboard focus; the attention entry and
//! the `user_command: run failed` log record are a failure's durable copy.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::button::{self, CopyButtonLabel};
use super::foreground::{Role, Surface};
use super::theme::Colors;
use super::toast::{ToastRing, ToastShell};
use super::{bounded, layout_report, snap, style, text};
use crate::host::guest_text;

const TOAST_ID: &str = "command_toasts";
/// cod-error, cod-check and cod-play in the bundled JetBrainsMono Nerd Font.
const DANGER_MARK: &str = "\u{ea87}";
const DONE_MARK: &str = "\u{eab2}";
const RUNNING_MARK: &str = "\u{eb2c}";
/// Spinner turns per second.
const SPINNER_SPEED: f64 = 1.25;

fn bounded_name(name: &str) -> String {
    guest_text::bound_line(name, guest_text::MAX_TITLE_CHARS).0
}

/// One failed run, as the failure sink reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandFailure {
    /// The run's id (`UserCommandRun`), the toast's key.
    pub(crate) run: u64,
    pub(crate) name: String,
    /// `i/n`, the failed step of the run.
    pub(crate) step: String,
    /// The step as it ran, arguments substituted.
    pub(crate) command: String,
    pub(crate) exit: i32,
    pub(crate) reason: String,
}

impl CommandFailure {
    pub(crate) fn title(&self) -> String {
        format!(
            "\u{201c}{}\u{201d} failed at step {}",
            bounded_name(&self.name),
            self.step
        )
    }

    /// The whole failure, for the clipboard and the row's hover text.
    fn copy_text(&self) -> String {
        format!(
            "{} (exit {})\n{}\n{}",
            self.title(),
            self.exit,
            self.command,
            self.reason
        )
    }
}

/// One run that finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandFinished {
    /// The run's id (`UserCommandRun`), the toast's key.
    pub(crate) run: u64,
    pub(crate) name: String,
    /// The text beside `name · finished` when the run printed nothing, set
    /// by the run sink.
    pub(crate) summary: String,
    /// What the last step that printed anything printed, its control
    /// characters but line breaks already escaped (stint 1973).
    pub(crate) output: Option<String>,
}

impl CommandFinished {
    /// The last non-blank line the run printed: one line, nothing to escape.
    pub(crate) fn last_line(&self) -> Option<&str> {
        self.output
            .as_deref()?
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
    }
}

/// A run in flight, read from the runner on every frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandRunning {
    /// The run's id (`UserCommandRun`), the toast's key.
    pub(crate) run: u64,
    pub(crate) name: String,
    /// `i/n`, the step it waits on.
    pub(crate) step: String,
    /// That step as it runs, arguments substituted.
    pub(crate) command: String,
}

enum Ended {
    Failed(CommandFailure),
    Finished(CommandFinished),
}

impl Ended {
    fn dwell(&self) -> Duration {
        match self {
            Self::Failed(_) => style::TOAST_DWELL_FAILURE,
            Self::Finished(_) => style::TOAST_DWELL_NOTICE,
        }
    }

    fn state(&self) -> &'static str {
        match self {
            Self::Failed(_) => "failure",
            Self::Finished(_) => "success",
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Failed(failure) => &failure.name,
            Self::Finished(finished) => &finished.name,
        }
    }
}

struct Shown {
    ended: Ended,
    /// Dwell left; only unhovered frames count it down.
    remaining: Duration,
}

/// The outcome of each ended run, keyed by run, until its dwell runs out or
/// the person dismisses it. Runs of the same command never share a row.
#[derive(Default)]
pub(crate) struct CommandToasts {
    shown: BTreeMap<u64, Shown>,
    ticked_at: Option<Instant>,
}

/// A row the toast lists, in order: running runs, then ended ones.
#[derive(Clone, Copy)]
enum Listed<'a> {
    Running(&'a CommandRunning),
    Ended(u64, &'a Shown),
}

impl CommandToasts {
    pub(crate) fn record_failure(&mut self, failure: CommandFailure) {
        self.record(failure.run, Ended::Failed(failure));
    }

    pub(crate) fn record_finished(&mut self, finished: CommandFinished) {
        self.record(finished.run, Ended::Finished(finished));
    }

    fn record(&mut self, run: u64, ended: Ended) {
        log::info!(
            "user_command: {} toast shown name={:?} run={run} dwell={:?}",
            ended.state(),
            ended.name(),
            ended.dwell()
        );
        let remaining = ended.dwell();
        self.shown.insert(run, Shown { ended, remaining });
    }

    /// The newest shown failure of command `name`.
    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> Option<&CommandFailure> {
        self.shown
            .values()
            .rev()
            .find_map(|shown| match &shown.ended {
                Ended::Failed(failure) if failure.name == name => Some(failure),
                _ => None,
            })
    }

    /// The newest shown success of command `name`.
    #[cfg(test)]
    pub(crate) fn finished(&self, name: &str) -> Option<&CommandFinished> {
        self.shown
            .values()
            .rev()
            .find_map(|shown| match &shown.ended {
                Ended::Finished(finished) if finished.name == name => Some(finished),
                _ => None,
            })
    }

    /// One row per running run, then one per ended run.
    fn listed<'a>(&'a self, running: &'a [CommandRunning]) -> Vec<Listed<'a>> {
        running
            .iter()
            .map(Listed::Running)
            .chain(
                self.shown
                    .iter()
                    .map(|(run, shown)| Listed::Ended(*run, shown)),
            )
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    /// Move the last frame back by `by`, as if that much time had passed.
    #[cfg(test)]
    pub(crate) fn age(&mut self, by: Duration) {
        let at = self.ticked_at.expect("a command toast has been shown");
        self.ticked_at = Some(at.checked_sub(by).expect("clock has room to backdate"));
    }

    /// Count the dwell down by the time since the last frame unless the toast
    /// is hovered, and drop the outcomes whose dwell is spent.
    fn tick(&mut self, now: Instant, hovered: bool) {
        let elapsed = match self.ticked_at {
            Some(at) if !hovered => now.saturating_duration_since(at),
            _ => Duration::ZERO,
        };
        self.shown.retain(|run, shown| {
            shown.remaining = shown.remaining.saturating_sub(elapsed);
            if shown.remaining.is_zero() {
                log::info!(
                    "user_command: {} toast expired name={:?} run={run} dwell={:?}",
                    shown.ended.state(),
                    shown.ended.name(),
                    shown.ended.dwell()
                );
            }
            !shown.remaining.is_zero()
        });
        self.ticked_at = (!self.shown.is_empty()).then_some(now);
    }

    /// Paint one row per running run, then one per ended run.
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        colors: &Colors,
        running: &[CommandRunning],
    ) {
        let hovered = ctx
            .memory(|m| m.area_rect(egui::Id::new(TOAST_ID)))
            .zip(ctx.input(|i| i.pointer.hover_pos()))
            .is_some_and(|(rect, pos)| rect.contains(pos));
        self.tick(Instant::now(), hovered);
        if self.shown.is_empty() && running.is_empty() {
            return;
        }
        let fill = colors.bg_sidebar;
        let surface = Surface::over(colors.bg_darkest, fill);
        let ink = |color| surface.foreground(color, Role::SmallText);
        let (label_ink, detail_ink) = (ink(colors.text_primary), ink(colors.text_dim));
        let copy_label = |action: &'static str| CopyButtonLabel {
            action,
            surface: fill,
            visible: true,
            focusable: false,
        };
        let still = ctx.global_style().animation_time <= 0.0;
        let phase = if still {
            0.0
        } else {
            (ctx.input(|i| i.time) * SPINNER_SPEED).fract() as f32
        };
        let rows: Vec<Row> = self
            .listed(running)
            .into_iter()
            .map(|listed| match listed {
                Listed::Running(run) => Row {
                    key: run.run,
                    mark: RUNNING_MARK,
                    mark_ink: ink(colors.accent),
                    label: format!("{} \u{b7} step {}", bounded_name(&run.name), run.step),
                    detail: run.command.clone(),
                    hover: format!("{}\n{}", run.name, run.command),
                    copy: None,
                    ring: Ring::Spinner,
                },
                Listed::Ended(run, shown) => {
                    let left = shown.remaining.as_secs_f32() / shown.ended.dwell().as_secs_f32();
                    match &shown.ended {
                        Ended::Failed(failure) => Row {
                            key: run,
                            mark: DANGER_MARK,
                            mark_ink: ink(colors.danger),
                            label: format!(
                                "{} \u{b7} step {}",
                                bounded_name(&failure.name),
                                failure.step
                            ),
                            detail: failure.reason.clone(),
                            hover: failure.copy_text(),
                            copy: Some((copy_label("Copy error"), failure.copy_text())),
                            ring: Ring::Countdown(left),
                        },
                        Ended::Finished(finished) => Row {
                            key: run,
                            mark: DONE_MARK,
                            mark_ink: ink(colors.success),
                            label: format!("{} \u{b7} finished", bounded_name(&finished.name)),
                            detail: finished
                                .last_line()
                                .unwrap_or(&finished.summary)
                                .to_string(),
                            hover: match &finished.output {
                                Some(output) => format!("{} finished:\n{output}", finished.name),
                                None => format!("{} finished: {}", finished.name, finished.summary),
                            },
                            copy: finished
                                .output
                                .clone()
                                .map(|output| (copy_label("Copy output"), output)),
                            ring: Ring::Countdown(left),
                        },
                    }
                }
            })
            .collect();
        let mut dismissed = Vec::new();
        ToastShell::bottom(TOAST_ID)
            .max_width(style::TOAST_BAR_MAX_WIDTH)
            .show(ctx, colors, |ui| {
                let width = rows
                    .iter()
                    .map(|row| {
                        let copy = row.copy.as_ref().map_or(0.0, |(label, _)| {
                            label.natural_width(ui, colors) + style::SPACE_MD
                        });
                        row.lane_width(ui) + style::SPACE_MD + copy + ToastRing::SIZE
                    })
                    .fold(0.0, f32::max)
                    .min(ui.available_width());
                for row in &rows {
                    let ink = Ink {
                        mark: row.mark_ink,
                        label: label_ink,
                        detail: detail_ink,
                    };
                    let dismiss = ui
                        .push_id(row.key, |ui| {
                            paint_row(ui, row, phase, width, fill, colors, &ink)
                        })
                        .inner;
                    if dismiss {
                        log::info!("user_command: toast dismissed run={}", row.key);
                        dismissed.push(row.key);
                    }
                }
            });
        for run in dismissed {
            self.shown.remove(&run);
        }
        if self.shown.is_empty() {
            self.ticked_at = None;
        }
        // The spinner turns and a countdown drains on every frame.
        if (!running.is_empty() && !still) || (!self.shown.is_empty() && !hovered) {
            ctx.request_repaint();
        }
    }
}

enum Ring {
    Spinner,
    /// Share of the dwell left.
    Countdown(f32),
}

/// One row as painted: the mark, the label and a dim detail, then an
/// optional copy action and the ring on the trailing edge.
struct Row {
    /// The run's id: the row's widget id.
    key: u64,
    mark: &'static str,
    mark_ink: egui::Color32,
    label: String,
    detail: String,
    hover: String,
    /// A copy action and its clipboard text.
    copy: Option<(CopyButtonLabel, String)>,
    ring: Ring,
}

impl Row {
    /// The width the mark, label and detail take unelided.
    fn lane_width(&self, ui: &egui::Ui) -> f32 {
        natural(ui, self.mark, mark_font())
            + natural(ui, &self.label, label_font())
            + natural(ui, &self.detail, detail_font())
            + style::SPACE_SM * 2.0
    }
}

/// Text colors resolved against the toast's fill.
struct Ink {
    mark: egui::Color32,
    label: egui::Color32,
    detail: egui::Color32,
}

fn mark_font() -> egui::FontId {
    egui::FontId::proportional(style::TEXT_CONTROL)
}

fn label_font() -> egui::FontId {
    crate::ui::theme::font_medium(style::TEXT_CONTROL)
}

fn detail_font() -> egui::FontId {
    egui::FontId::proportional(style::TEXT_CAPTION)
}

fn natural(ui: &egui::Ui, text: &str, font: egui::FontId) -> f32 {
    text::elided_galley(ui, text, font, f32::MAX, text::Side::Trailing)
        .size()
        .x
}

/// Paint `row` at `width`. Returns whether its countdown ring was clicked.
/// Below the inline minimum the actions drop to a second line under the text.
fn paint_row(
    ui: &mut egui::Ui,
    row: &Row,
    phase: f32,
    width: f32,
    fill: egui::Color32,
    colors: &Colors,
    ink: &Ink,
) -> bool {
    let mut capture = layout_report::Capture::begin(ui.painter(), "command_toast");
    let height = style::BUTTON_H_MD;
    let mut slots = vec![bounded::Slot {
        id: "ring",
        width: ToastRing::SIZE,
        compact: None,
        required: true,
    }];
    if let Some((copy, _)) = &row.copy {
        slots.push(bounded::Slot {
            id: "copy",
            width: copy.natural_width(ui, colors),
            compact: None,
            required: true,
        });
    }
    let text_minimum = style::SPACE_XL * 3.0;
    let line = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
    let (lane, actions) = match bounded::allocate(line, text_minimum, style::SPACE_MD, &slots) {
        Ok(layout) if layout.text.width() >= text_minimum => (layout.text, layout.slots),
        _ => {
            let below = line.translate(egui::vec2(0.0, height + style::SPACE_SM));
            let layout =
                bounded::allocate(below, 0.0, style::SPACE_MD, &slots).unwrap_or_else(|_| {
                    bounded::RowLayout {
                        text: below,
                        slots: Vec::new(),
                    }
                });
            if !ui
                .ctx()
                .data(|d| d.get_temp::<bool>(ui.id().with("reflow")).unwrap_or(false))
            {
                log::info!("user_command: toast reflow width={width:.1}");
                ui.ctx()
                    .data_mut(|d| d.insert_temp(ui.id().with("reflow"), true));
            }
            (line, layout.slots)
        }
    };
    let bounds = actions.iter().fold(lane, |all, slot| all.union(slot.rect));
    ui.advance_cursor_after_rect(bounds);

    let painter = ui.painter();
    let mark = text::elided_galley(
        ui,
        row.mark,
        mark_font(),
        lane.width(),
        text::Side::Trailing,
    );
    let mut left = lane.left();
    let mut place = |galley: std::sync::Arc<egui::Galley>,
                     color,
                     id: &str,
                     capture: &mut layout_report::Capture| {
        let rect = egui::Rect::from_min_size(
            egui::pos2(left, lane.center().y - galley.size().y / 2.0),
            galley.size(),
        );
        capture.text_slot(id, &galley, lane);
        snap::galley_snapped(painter, rect.min, galley, color);
        left = rect.right() + style::SPACE_SM;
    };
    let after_mark = (lane.width() - mark.size().x - style::SPACE_SM).max(0.0);
    place(mark, ink.mark, "mark", &mut capture);
    let detail_natural = natural(ui, &row.detail, detail_font());
    let label_budget = natural(ui, &row.label, label_font())
        .min((after_mark - style::SPACE_SM - detail_natural).max(after_mark * 0.5));
    let label = text::elided_galley(
        ui,
        &row.label,
        label_font(),
        label_budget,
        text::Side::Trailing,
    );
    let detail_budget = (after_mark - label.size().x - style::SPACE_SM).max(0.0);
    place(label, ink.label, "label", &mut capture);
    let detail = text::elided_galley(
        ui,
        &row.detail,
        detail_font(),
        detail_budget,
        text::Side::Trailing,
    );
    place(detail, ink.detail, "detail", &mut capture);
    // layout-raw: src/ui/command_toast.rs: A hover-only sense over the row's allocated text lane shows the whole run, whose detail may be elided. The command failure and progress toast fixtures exercise the lane beside its actions.
    ui.interact(lane, ui.id().with("text"), egui::Sense::hover())
        .on_hover_text(&row.hover);

    let mut dismissed = false;
    for slot in &actions {
        let mut slot_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(slot.id)
                .max_rect(slot.rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        match (slot.id, &row.copy) {
            ("copy", Some((copy, text))) => {
                let id = slot_ui.id().with("copy");
                button::copy_button_with_label(&mut slot_ui, id, text, colors, Some(*copy));
            }
            _ => {
                let ring = match row.ring {
                    Ring::Spinner => ToastRing::spinner(phase),
                    Ring::Countdown(left) => ToastRing::countdown(left),
                };
                dismissed = ring.show(&mut slot_ui, colors, fill).clicked();
            }
        }
    }
    capture.finish(ui.painter(), bounds, fill, vec![], vec![]);
    dismissed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(run: u64, name: &str) -> CommandFailure {
        CommandFailure {
            run,
            name: name.into(),
            step: "1/2".into(),
            command: "pane new --worktree 'pee poo' -n 'pee poo'".into(),
            exit: 1,
            reason: "'pee poo' is not a valid branch name: it contains a space.".into(),
        }
    }

    fn finished(run: u64, name: &str) -> CommandFinished {
        CommandFinished {
            run,
            name: name.into(),
            summary: "2 steps".into(),
            output: None,
        }
    }

    fn running(run: u64, name: &str) -> CommandRunning {
        CommandRunning {
            run,
            name: name.into(),
            step: "1/2".into(),
            command: "pane new --worktree b".into(),
        }
    }

    /// The runs the toast lists, in order, and whether each is running.
    fn listed(toasts: &CommandToasts, running: &[CommandRunning]) -> Vec<(u64, &'static str)> {
        toasts
            .listed(running)
            .into_iter()
            .map(|listed| match listed {
                Listed::Running(run) => (run.run, "running"),
                Listed::Ended(run, shown) => (run, shown.ended.state()),
            })
            .collect()
    }

    /// Stint 1967: the dwell counts only unhovered time, and a spent failure
    /// leaves with an info record.
    #[test]
    fn the_dwell_counts_unhovered_time_only() {
        let capture = crate::testing::test_log::capture();
        let mut toasts = CommandToasts::default();
        toasts.record_failure(failure(1, "worktree"));
        let start = Instant::now();
        toasts.tick(start, false);
        let almost = style::TOAST_DWELL_FAILURE - Duration::from_millis(100);
        toasts.tick(start + almost, false);
        assert!(toasts.get("worktree").is_some(), "inside its dwell");
        toasts.tick(start + almost + Duration::from_secs(60), true);
        assert!(
            toasts.get("worktree").is_some(),
            "hovered time does not count"
        );
        toasts.tick(
            start + almost + Duration::from_secs(60) + Duration::from_millis(100),
            false,
        );
        assert!(toasts.is_empty(), "spent after its dwell of unhovered time");
        assert!(toasts.ticked_at.is_none());
        assert!(capture.records().iter().any(|(level, line)| {
            *level == log::Level::Info
                && line == "user_command: failure toast expired name=\"worktree\" run=1 dwell=5s"
        }));
    }

    /// Review of PR 3495, finding 7: two runs of one command each keep their
    /// own row. A run in flight never hides another run's outcome, and a
    /// later outcome never replaces an earlier failure before it is shown.
    #[test]
    fn two_runs_of_one_command_keep_their_own_rows_and_outcomes() {
        let mut toasts = CommandToasts::default();
        toasts.record_failure(failure(1, "worktree"));
        assert_eq!(
            listed(&toasts, &[running(2, "worktree")]),
            [(2, "running"), (1, "failure")],
            "the running run hid the other run's failure"
        );
        toasts.record_finished(finished(2, "worktree"));
        assert_eq!(
            listed(&toasts, &[]),
            [(1, "failure"), (2, "success")],
            "the later outcome replaced the earlier failure"
        );
    }

    /// Stint 1960: a finished run leaves after the notice dwell; each outcome
    /// starts its own dwell.
    #[test]
    fn a_finished_run_leaves_after_the_notice_dwell() {
        let capture = crate::testing::test_log::capture();
        let mut toasts = CommandToasts::default();
        toasts.record_finished(finished(3, "worktree"));
        let start = Instant::now();
        toasts.tick(start, false);
        toasts.tick(
            start + style::TOAST_DWELL_NOTICE - Duration::from_millis(50),
            false,
        );
        assert!(toasts.finished("worktree").is_some(), "inside its dwell");
        toasts.tick(start + style::TOAST_DWELL_NOTICE, false);
        assert!(toasts.is_empty(), "gone after the notice dwell");
        let records = capture.records();
        for line in [
            "user_command: success toast shown name=\"worktree\" run=3 dwell=3s",
            "user_command: success toast expired name=\"worktree\" run=3 dwell=3s",
        ] {
            assert!(
                records
                    .iter()
                    .any(|(level, l)| *level == log::Level::Info && l == line),
                "{line}: {records:#?}"
            );
        }
    }
}
