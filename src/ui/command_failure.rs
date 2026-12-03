//! The toast a failed palette-launched saved command raises: one compact row
//! per failure naming the step and why, with Copy error and a countdown ring.
//! It leaves after `TOAST_DWELL_FAILURE` of unhovered time and never takes
//! keyboard focus; the attention entry and the `user_command: run failed` log
//! record are the durable copy.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::button::{self, CopyButtonLabel};
use super::foreground::{Role, Surface};
use super::theme::Colors;
use super::toast::{CountdownRing, ToastShell};
use super::{bounded, layout_report, snap, style, text};
use crate::host::guest_text;

const TOAST_ID: &str = "command_failures";
/// cod-error in the bundled JetBrainsMono Nerd Font.
const DANGER_MARK: &str = "\u{ea87}";

/// One failed run, as the failure sink reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandFailure {
    pub(crate) name: String,
    /// `i/n`, the failed step of the run.
    pub(crate) step: String,
    /// The step as it ran, arguments substituted.
    pub(crate) command: String,
    pub(crate) exit: i32,
    pub(crate) reason: String,
}

impl CommandFailure {
    fn bounded_name(&self) -> String {
        guest_text::bound_line(&self.name, guest_text::MAX_TITLE_CHARS).0
    }

    pub(crate) fn title(&self) -> String {
        format!(
            "\u{201c}{}\u{201d} failed at step {}",
            self.bounded_name(),
            self.step
        )
    }

    /// The row's label: `name · step i/n`.
    fn label(&self) -> String {
        format!("{} \u{b7} step {}", self.bounded_name(), self.step)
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

struct Shown {
    failure: CommandFailure,
    /// Dwell left; only unhovered frames count it down.
    remaining: Duration,
}

/// The latest failure of each saved command, until its dwell runs out or the
/// person dismisses it.
#[derive(Default)]
pub(crate) struct CommandFailureToasts {
    shown: BTreeMap<String, Shown>,
    ticked_at: Option<Instant>,
}

impl CommandFailureToasts {
    /// A command's newer failure replaces its older one with a fresh dwell.
    pub(crate) fn record(&mut self, failure: CommandFailure) {
        self.shown.insert(
            failure.name.clone(),
            Shown {
                failure,
                remaining: style::TOAST_DWELL_FAILURE,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> Option<&CommandFailure> {
        self.shown.get(name).map(|shown| &shown.failure)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    /// Move the last frame back by `by`, as if that much time had passed.
    #[cfg(test)]
    pub(crate) fn age(&mut self, by: Duration) {
        let at = self.ticked_at.expect("a failure toast has been shown");
        self.ticked_at = Some(at.checked_sub(by).expect("clock has room to backdate"));
    }

    /// Count the dwell down by the time since the last frame unless the toast
    /// is hovered, and drop the failures whose dwell is spent.
    fn tick(&mut self, now: Instant, hovered: bool) {
        let elapsed = match self.ticked_at {
            Some(at) if !hovered => now.saturating_duration_since(at),
            _ => Duration::ZERO,
        };
        self.shown.retain(|name, shown| {
            shown.remaining = shown.remaining.saturating_sub(elapsed);
            if shown.remaining.is_zero() {
                log::info!(
                    "user_command: failure toast expired name={name:?} dwell={:?}",
                    style::TOAST_DWELL_FAILURE
                );
            }
            !shown.remaining.is_zero()
        });
        self.ticked_at = (!self.shown.is_empty()).then_some(now);
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, colors: &Colors) {
        if self.shown.is_empty() {
            return;
        }
        let hovered = ctx
            .memory(|m| m.area_rect(egui::Id::new(TOAST_ID)))
            .zip(ctx.input(|i| i.pointer.hover_pos()))
            .is_some_and(|(rect, pos)| rect.contains(pos));
        self.tick(Instant::now(), hovered);
        if self.shown.is_empty() {
            return;
        }
        let fill = colors.bg_sidebar;
        let surface = Surface::over(colors.bg_darkest, fill);
        let ink = Ink {
            mark: surface.foreground(colors.danger, Role::SmallText),
            label: surface.foreground(colors.text_primary, Role::SmallText),
            reason: surface.foreground(colors.text_dim, Role::SmallText),
        };
        let copy = CopyButtonLabel {
            action: "Copy error",
            surface: fill,
            visible: true,
            focusable: false,
        };
        let mut dismissed = Vec::new();
        ToastShell::bottom(TOAST_ID)
            .max_width(style::TOAST_BAR_MAX_WIDTH)
            .show(ctx, colors, |ui| {
                let actions =
                    copy.natural_width(ui, colors) + style::SPACE_MD + CountdownRing::SIZE;
                let width = self
                    .shown
                    .values()
                    .map(|shown| lane_width(ui, &shown.failure) + style::SPACE_MD + actions)
                    .fold(0.0, f32::max)
                    .min(ui.available_width());
                for (name, shown) in &self.shown {
                    let remaining =
                        shown.remaining.as_secs_f32() / style::TOAST_DWELL_FAILURE.as_secs_f32();
                    let dismiss = ui
                        .push_id(name, |ui| {
                            row(ui, &shown.failure, remaining, width, &copy, colors, &ink)
                        })
                        .inner;
                    if dismiss {
                        log::info!("user_command: failure toast dismissed name={name:?}");
                        dismissed.push(name.clone());
                    }
                }
            });
        for name in dismissed {
            self.shown.remove(&name);
        }
        if self.shown.is_empty() {
            self.ticked_at = None;
        } else if !hovered {
            // The ring drains every frame until the toast leaves.
            ctx.request_repaint();
        }
    }
}

/// Text colors resolved against the toast's fill.
struct Ink {
    mark: egui::Color32,
    label: egui::Color32,
    reason: egui::Color32,
}

fn mark_font() -> egui::FontId {
    egui::FontId::proportional(style::TEXT_CONTROL)
}

fn label_font() -> egui::FontId {
    crate::ui::theme::font_medium(style::TEXT_CONTROL)
}

fn reason_font() -> egui::FontId {
    egui::FontId::proportional(style::TEXT_CAPTION)
}

fn natural(ui: &egui::Ui, text: &str, font: egui::FontId) -> f32 {
    text::elided_galley(ui, text, font, f32::MAX, text::Side::Trailing)
        .size()
        .x
}

/// The width the mark, label and reason take unelided.
fn lane_width(ui: &egui::Ui, failure: &CommandFailure) -> f32 {
    natural(ui, DANGER_MARK, mark_font())
        + natural(ui, &failure.label(), label_font())
        + natural(ui, &failure.reason, reason_font())
        + style::SPACE_SM * 2.0
}

/// One failure: the mark, `name · step i/n` and the elided reason, then Copy
/// error and the countdown ring on the trailing edge. Returns whether the
/// ring was clicked. Below the inline minimum the actions drop to a second
/// line under the text.
fn row(
    ui: &mut egui::Ui,
    failure: &CommandFailure,
    remaining: f32,
    width: f32,
    copy: &CopyButtonLabel,
    colors: &Colors,
    ink: &Ink,
) -> bool {
    let mut capture = layout_report::Capture::begin(ui.painter(), "command_failure_toast");
    let height = style::BUTTON_H_MD;
    let copy_width = copy.natural_width(ui, colors);
    let slots = [
        bounded::Slot {
            id: "dismiss",
            width: CountdownRing::SIZE,
            compact: None,
            required: true,
        },
        bounded::Slot {
            id: "copy",
            width: copy_width,
            compact: None,
            required: true,
        },
    ];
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
                log::info!("user_command: failure toast reflow width={width:.1}");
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
        DANGER_MARK,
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
    let label_text = failure.label();
    let reason_natural = natural(ui, &failure.reason, reason_font());
    let label_budget = natural(ui, &label_text, label_font())
        .min((after_mark - style::SPACE_SM - reason_natural).max(after_mark * 0.5));
    let label = text::elided_galley(
        ui,
        &label_text,
        label_font(),
        label_budget,
        text::Side::Trailing,
    );
    let reason_budget = (after_mark - label.size().x - style::SPACE_SM).max(0.0);
    place(label, ink.label, "label", &mut capture);
    let reason = text::elided_galley(
        ui,
        &failure.reason,
        reason_font(),
        reason_budget,
        text::Side::Trailing,
    );
    place(reason, ink.reason, "reason", &mut capture);
    ui.interact(lane, ui.id().with("text"), egui::Sense::hover())
        .on_hover_text(failure.copy_text());

    let mut dismissed = false;
    for slot in &actions {
        let mut slot_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(slot.id)
                .max_rect(slot.rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        match slot.id {
            "copy" => {
                let id = slot_ui.id().with("copy");
                button::copy_button_with_label(
                    &mut slot_ui,
                    id,
                    &failure.copy_text(),
                    colors,
                    Some(*copy),
                );
            }
            _ => {
                dismissed = CountdownRing::new(remaining)
                    .show(&mut slot_ui, colors, copy.surface)
                    .clicked();
            }
        }
    }
    capture.finish(ui.painter(), bounds, copy.surface, vec![], vec![]);
    dismissed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(name: &str) -> CommandFailure {
        CommandFailure {
            name: name.into(),
            step: "1/2".into(),
            command: "pane new --worktree 'pee poo' -n 'pee poo'".into(),
            exit: 1,
            reason: "'pee poo' is not a valid branch name: it contains a space.".into(),
        }
    }

    /// Stint 1967: the dwell counts only unhovered time, and a spent failure
    /// leaves with an info record.
    #[test]
    fn the_dwell_counts_unhovered_time_only() {
        let capture = crate::testing::test_log::capture();
        let mut toasts = CommandFailureToasts::default();
        toasts.record(failure("worktree"));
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
                && line == "user_command: failure toast expired name=\"worktree\" dwell=5s"
        }));
    }

    /// A newer failure of the same command starts a fresh dwell.
    #[test]
    fn a_newer_failure_restarts_the_dwell() {
        let mut toasts = CommandFailureToasts::default();
        toasts.record(failure("worktree"));
        let start = Instant::now();
        toasts.tick(start, false);
        toasts.tick(start + Duration::from_secs(4), false);
        toasts.record(failure("worktree"));
        toasts.tick(start + Duration::from_secs(8), false);
        assert!(toasts.get("worktree").is_some());
    }
}
