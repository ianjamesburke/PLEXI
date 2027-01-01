//! Draws one terminal pane: its name bar or tabs, then the terminal, or a note
//! that its process ended.

use crate::host::pane::Pane;
use crate::spatial::tiling::{
    paint_tab_bar, TabBarAction, TabBarPaintParams, TabGroupInfo, TAB_BAR_HEIGHT,
};
use crate::ui::style;
use crate::ui::theme::{self, Colors};
use egui::Vec2;
use egui_term::{TerminalTheme, TerminalView};
use egui_tiles::TileId;
use plexi_host_model::model::PaneId;
use std::collections::{HashMap, HashSet};

/// The keys one terminal reads this frame. They are taken out of egui before
/// anything draws, so a widget cannot swallow one first (Cmd+A, say). Panes
/// without focus get none; pointer and wheel stay with egui.
#[derive(Default)]
pub struct TerminalInput {
    pub keyboard_events: Vec<egui::Event>,
    pub modifiers: egui::Modifiers,
}

/// Padding around the terminal grid, the same for a tiled and a zoomed pane.
pub(crate) fn terminal_content_padding() -> Vec2 {
    Vec2::splat(style::PANE_CONTENT_INSET)
}

/// What the bar above a terminal shows.
pub(crate) struct Header<'a> {
    /// The tabs this pane is one of.
    pub group: Option<&'a TabGroupInfo>,
    pub tab_labels: &'a HashMap<PaneId, String>,
    pub name: Option<&'a str>,
    /// Members of the group whose process ended with an error.
    pub failed: &'a HashSet<PaneId>,
    pub font_size: f32,
    pub colors: &'a Colors,
}

/// Draw a terminal pane for one frame. Returns whether to close it (its
/// process has ended and the user pressed a key), and what was done to a tab.
pub(crate) fn render(
    ui: &mut egui::Ui,
    pane: &mut Pane,
    is_focused: bool,
    theme: &TerminalTheme,
    header: Header<'_>,
    input: TerminalInput,
    resize_now: std::time::Instant,
) -> (bool, Option<(TileId, TabBarAction)>) {
    let colors = header.colors;
    let tab_action = draw_header(ui, pane, is_focused, &header);

    if pane.exited {
        let text = match pane.exit_status {
            Some(crate::host::pane::ExitStatus::Code(code)) if code != 0 => {
                format!("[process exited with code {code}] press any key to close")
            }
            Some(crate::host::pane::ExitStatus::Signal(signal)) => {
                format!("[process ended by signal {signal}] press any key to close")
            }
            _ => "[process exited] press any key to close".to_string(),
        };
        let color = if pane.failed() {
            colors.danger
        } else {
            colors.text_dim
        };
        ui.centered_and_justified(|ui| ui.colored_label(color, text));
        let close = is_focused
            && input
                .keyboard_events
                .iter()
                .any(|e| matches!(e, egui::Event::Key { pressed: true, .. }));
        return (close, tab_action);
    }

    // The focus reconciler gives this widget egui's focus while the pane owns
    // the keyboard.
    crate::ui::focus::register_default_text_surface(
        ui.ctx(),
        crate::ui::focus::SurfaceKey::Pane(pane.id),
        egui_term::terminal_widget_id(pane.id),
    );
    let view = TerminalView::new(ui, &mut pane.backend)
        .set_focus(is_focused)
        .set_theme(theme.clone())
        .set_font(theme::terminal_font(pane.font_size))
        .set_padding(terminal_content_padding())
        .set_size(ui.available_size())
        .resize_clock(resize_now)
        .with_input(input.keyboard_events, input.modifiers);
    ui.add(view);
    (false, tab_action)
}

/// The tab bar for a pane in a group, a name bar for a named or failed pane,
/// and nothing otherwise.
fn draw_header(
    ui: &mut egui::Ui,
    pane: &Pane,
    is_focused: bool,
    header: &Header<'_>,
) -> Option<(TileId, TabBarAction)> {
    let colors = header.colors;
    let failed = pane.failed();
    if header.group.is_none() && header.name.is_none() && !failed {
        return None;
    }
    // Dimming an unfocused pane leaves its name and tabs legible.
    let body_opacity = ui.painter().opacity();
    ui.set_opacity(1.0);
    let bar = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), TAB_BAR_HEIGHT),
    );
    // egui's item spacing would leave a strip between the bar and the body.
    let spacing = std::mem::take(&mut ui.spacing_mut().item_spacing.y);
    ui.advance_cursor_after_rect(bar);
    ui.spacing_mut().item_spacing.y = spacing;

    let action = if let Some(group) = header.group {
        paint_tab_bar(
            ui.ctx(),
            &ui.painter().with_clip_rect(bar.intersect(ui.clip_rect())),
            TabBarPaintParams {
                bar_rect: bar,
                group,
                tab_labels: header.tab_labels,
                failed: header.failed,
                colors,
                font_size: header.font_size,
            },
        )
        .map(|action| (group.container_tile, action))
    } else {
        ui.painter().rect_filled(bar, 0.0, colors.pane_header_bg());
        let mut text = bar.shrink2(egui::vec2(style::PANE_CONTENT_INSET, 0.0));
        if failed {
            let center = egui::pos2(
                text.left() + style::PANE_HEADER_GLYPH / 2.0,
                bar.center().y,
            );
            ui.painter().circle_filled(center, 4.0, colors.danger);
            text.min.x += style::PANE_HEADER_GLYPH + style::SPACE_SM;
        }
        let galley = crate::ui::text::elided_galley(
            ui,
            header.name.unwrap_or("Terminal"),
            egui::FontId::proportional(header.font_size),
            text.width().max(0.0),
            crate::ui::text::Side::Trailing,
        );
        if !galley.is_empty() {
            let color = if is_focused || failed {
                colors.text_primary
            } else {
                colors.text_secondary(colors.pane_header_bg())
            };
            let pos = text.center() - galley.size() / 2.0;
            crate::ui::snap::galley_snapped(ui.painter(), pos, galley, color);
        }
        None
    };
    ui.set_opacity(body_opacity);
    action
}
