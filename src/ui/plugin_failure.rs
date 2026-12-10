use std::collections::BTreeMap;
use std::time::Instant;

use super::button::{self, ButtonKind, KitButton};
use super::foreground::{Role, Surface};
use super::theme::Colors;
use super::toast::ToastShell;
use super::{style, text, typography};
use crate::host::guest_text;
use crate::host::plugin_failure::{PluginFailure, PluginFailures};

#[derive(Default)]
pub(crate) struct PluginFailureToast {
    name: String,
    message: &'static str,
    failures: PluginFailures,
    expires_at: Option<Instant>,
}

impl PluginFailureToast {
    pub(crate) fn record(
        &mut self,
        plugin_id: &str,
        name: &str,
        message: &'static str,
        reason: &str,
    ) {
        self.name = guest_text::bound_line(name, guest_text::MAX_TITLE_CHARS).0;
        self.message = message;
        self.failures
            .record(plugin_id, reason, "The host refused a palette command.");
        self.expires_at = Some(Instant::now() + style::TOAST_DWELL_NOTICE);
    }
}

pub(crate) struct PaneAction {
    pub(crate) reload: bool,
    pub(crate) dismiss: bool,
}

pub(crate) fn pane(
    ui: &mut egui::Ui,
    colors: &Colors,
    failures: &PluginFailures,
    plugin_id: &str,
    has_view: bool,
) -> PaneAction {
    let fill = colors.bg_toolbar;
    egui::Frame::new()
        .fill(fill)
        .stroke(style::hairline_border(colors.border))
        .inner_margin(egui::Margin::symmetric(
            style::SPACE_SM as i8,
            style::SPACE_XS as i8,
        ))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let surface = Surface::over(colors.bg_darkest, fill);
            let mut text_colors = *colors;
            text_colors.text_dim = surface.foreground(colors.danger, Role::SmallText);
            if failures.reloading {
                typography::caption_strong(ui, "Reloading...", &text_colors);
            } else if let Some(failure) = failures.latest.as_ref() {
                let title = if has_view {
                    "This plugin hit an error. Showing the last view that worked."
                } else {
                    "This plugin hit an error. Try reloading it."
                };
                let title = if failure.count > 1 {
                    let count =
                        text::format_count_plural(failure.count as usize, "error", "errors");
                    format!("{title} ({count})")
                } else {
                    title.to_owned()
                };
                typography::caption_strong(ui, title, &text_colors);
            }
            if let Some(failure) = failures.latest.as_ref() {
                text_colors.text_dim = surface.foreground(colors.text_dim, Role::SmallText);
                let line = failure_line(failures, plugin_id, failure);
                let line = text::elide(
                    ui,
                    &line,
                    egui::FontId::proportional(style::TEXT_HINT),
                    ui.available_width(),
                    text::Side::Trailing,
                );
                typography::caption(ui, line, &text_colors);
            }
            // layout-raw: src/ui/plugin_failure.rs: The strip puts kit actions below bounded text and wraps complete controls when pane width is limited.
            ui.horizontal_wrapped(|ui| {
                let reload = ui
                    .add_enabled(
                        !failures.reloading,
                        KitButton::new("Reload plugin", colors).surface(fill),
                    )
                    .clicked();
                let dismiss = if let Some(failure) = failures.latest.as_ref() {
                    let dismiss = has_view && dismiss(ui, colors, fill);
                    copy(ui, colors, fill, failure);
                    dismiss
                } else {
                    false
                };
                PaneAction { reload, dismiss }
            })
            .inner
        })
        .inner
}

fn failure_line(failures: &PluginFailures, plugin_id: &str, failure: &PluginFailure) -> String {
    match &failure.guest_message {
        Some(message) => format!("{} says: {message}", failures.plugin_name(plugin_id)),
        None => failure.reason.clone(),
    }
}

pub(crate) fn toast(
    ctx: &egui::Context,
    colors: &Colors,
    notices: &mut BTreeMap<String, PluginFailureToast>,
) {
    let now = Instant::now();
    let mut next_summary = None;
    notices.retain(|_, toast| {
        let deadline = toast.failures.summarize_due(now);
        next_summary = next_summary.into_iter().chain(deadline).min();
        toast.expires_at.is_some_and(|at| at > now)
    });
    if notices.is_empty() {
        return;
    }

    let fill = colors.bg_sidebar;
    let surface = Surface::over(colors.bg_darkest, fill);
    let mut text_colors = *colors;
    text_colors.text_primary = surface.foreground(colors.text_primary, Role::SmallText);
    ToastShell::bottom("plugin_failures").show(ctx, colors, |ui| {
        notices.retain(|plugin_id, toast| {
            let Some(failure) = toast.failures.latest.as_ref() else {
                return false;
            };
            let (dismissed, copied) = ui
                .push_id(plugin_id, |ui| {
                    typography::body_strong(ui, &toast.name, &text_colors);
                    typography::body(ui, toast.message, &text_colors);
                    // layout-raw: src/app/view_commands.rs::draw_plugin_failure_toasts: The toast puts copy and dismiss in a shared action row that wraps whole controls on narrow widths.
                    ui.horizontal_wrapped(|ui| {
                        (dismiss(ui, colors, fill), copy(ui, colors, fill, failure))
                    })
                    .inner
                })
                .inner;
            if copied {
                toast.expires_at = Some(now + style::TOAST_DWELL_NOTICE);
            }
            !dismissed
        });
    });
    if let Some(next) = notices
        .values()
        .filter_map(|toast| toast.expires_at)
        .chain(next_summary)
        .min()
    {
        ctx.request_repaint_after(next.saturating_duration_since(now));
    }
}

fn dismiss(ui: &mut egui::Ui, colors: &Colors, fill: egui::Color32) -> bool {
    ui.add(
        KitButton::new("Dismiss", colors)
            .kind(ButtonKind::Ghost)
            .surface(fill),
    )
    .clicked()
}

fn copy(ui: &mut egui::Ui, colors: &Colors, fill: egui::Color32, failure: &PluginFailure) -> bool {
    button::copy_button_with_label(
        ui,
        ui.id().with(("copy", failure.at)),
        &failure.text,
        colors,
        Some(button::CopyButtonLabel {
            action: "Copy plugin error",
            surface: fill,
            visible: false,
            focusable: true,
        }),
    )
}
