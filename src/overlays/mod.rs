use plexi_host_model::model::PaneId;
use crate::ui::style;
use crate::ui::theme::Colors;
use egui::{Align, Layout, RichText};

pub(crate) mod confirmations;
pub(crate) mod misc;
pub(crate) mod palette;
pub(crate) mod toolbar;

use crate::app::PlexiApp;

pub(crate) const MODAL_WIDTH: f32 = 400.0;

/// Ask for a folder with the system's own picker. Blocks, so call it from a
/// background thread. `None` when it was cancelled or could not open.
pub(crate) fn pick_folder() -> Option<std::path::PathBuf> {
    let mut command;
    if cfg!(target_os = "macos") {
        command = crate::host::env::command("osascript");
        command.args(["-e", "POSIX path of (choose folder)"]);
    } else if cfg!(windows) {
        command = crate::host::env::command("powershell");
        command.args([
            "-NoProfile",
            "-STA",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; \
             $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
             if ($d.ShowDialog() -eq 'OK') { $d.SelectedPath }",
        ]);
    } else {
        command = crate::host::env::command("zenity");
        command.args(["--file-selection", "--directory"]);
    }
    let output = command
        .output()
        .inspect_err(|error| log::error!("pick_folder: {error}"))
        .ok()?;
    let path = String::from_utf8_lossy(&output.stdout);
    let path = path.trim_end_matches(['\n', '\r']);
    (!path.is_empty()).then(|| path.into())
}

// layout-gap: no layout-report matrix yet
pub(crate) fn draw_contact_footer(ui: &mut egui::Ui, colors: &Colors) {
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("If you have any ideas, want to help, or just want to say what's up...")
                .size(style::TEXT_CAPTION)
                .color(colors.text_dim),
        );
        ui.add_space(style::SPACE_SM / 2.0);
        {
            let email = "ADHDISNTREAL@GMAIL.COM";
            let mailto = "mailto:ADHDisntreal@gmail.com";
            let font_id = egui::FontId::proportional(style::TEXT_CAPTION);
            let email_w = ui.fonts_mut(|f| {
                f.layout_no_wrap(email.to_string(), font_id, colors.text_dim)
                    .size()
                    .x
            });
            let btn_w = 24.0;
            let gap = ui.spacing().item_spacing.x;
            let pad = ((ui.available_width() - email_w - gap - btn_w) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                ui.hyperlink_to(
                    RichText::new(email)
                        .size(style::TEXT_CAPTION)
                        .color(colors.text_dim),
                    mailto,
                );
                crate::ui::button::copy_button(
                    ui,
                    egui::Id::new("shortcuts_email_copy"),
                    "ADHDisntreal@gmail.com",
                    colors,
                );
            });
        }
        ui.add_space(style::SPACE_SM / 2.0);
        ui.hyperlink_to(
            RichText::new("❤️  Support the project")
                .size(style::TEXT_CAPTION)
                .color(colors.text_dim),
            "https://buymeacoffee.com/ianjamesbu8",
        );
    });
}
