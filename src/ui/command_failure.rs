//! The sticky toast a failed palette-launched saved command raises: which
//! step failed, the command it ran and why. It stays until dismissed.

use std::collections::BTreeMap;

use super::button::{self, ButtonKind, KitButton};
use super::foreground::{Role, Surface};
use super::theme::Colors;
use super::toast::ToastShell;
use super::{style, text, typography};
use crate::host::guest_text;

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
    pub(crate) fn title(&self) -> String {
        format!(
            "\u{201c}{}\u{201d} failed at step {}",
            guest_text::bound_line(&self.name, guest_text::MAX_TITLE_CHARS).0,
            self.step
        )
    }

    /// Everything the toast shows, for the clipboard.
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

/// The latest failure of each saved command, until the person dismisses it.
#[derive(Default)]
pub(crate) struct CommandFailureToasts {
    failures: BTreeMap<String, CommandFailure>,
}

impl CommandFailureToasts {
    /// A command's newer failure replaces its older one.
    pub(crate) fn record(&mut self, failure: CommandFailure) {
        self.failures.insert(failure.name.clone(), failure);
    }

    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> Option<&CommandFailure> {
        self.failures.get(name)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.failures.is_empty()
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, colors: &Colors) {
        if self.failures.is_empty() {
            return;
        }
        let fill = colors.bg_sidebar;
        let surface = Surface::over(colors.bg_darkest, fill);
        let mut text_colors = *colors;
        text_colors.text_primary = surface.foreground(colors.text_primary, Role::SmallText);
        text_colors.text_dim = surface.foreground(colors.text_dim, Role::SmallText);
        let mut dismissed = Vec::new();
        ToastShell::bottom("command_failures").show(ctx, colors, |ui| {
            for (name, failure) in &self.failures {
                ui.push_id(name, |ui| {
                    typography::body_strong(ui, failure.title(), &text_colors);
                    let command = text::elide(
                        ui,
                        &failure.command,
                        egui::FontId::monospace(style::TEXT_HINT),
                        ui.available_width(),
                        text::Side::Trailing,
                    );
                    ui.label(
                        egui::RichText::new(command)
                            .monospace()
                            .size(style::TEXT_HINT)
                            .color(text_colors.text_dim),
                    )
                    .on_hover_text(&failure.command);
                    typography::body(ui, &failure.reason, &text_colors);
                    ui.horizontal_wrapped(|ui| {
                        let dismiss = ui
                            .add(
                                KitButton::new("Dismiss", colors)
                                    .kind(ButtonKind::Ghost)
                                    .surface(fill),
                            )
                            .clicked();
                        button::copy_button_with_label(
                            ui,
                            ui.id().with("copy"),
                            &failure.copy_text(),
                            colors,
                            Some(button::CopyButtonLabel {
                                action: "Copy error",
                                surface: fill,
                            }),
                        );
                        if dismiss {
                            log::info!("user_command: failure toast dismissed name={name:?}");
                            dismissed.push(name.clone());
                        }
                    });
                });
            }
        });
        for name in dismissed {
            self.failures.remove(&name);
        }
    }
}
