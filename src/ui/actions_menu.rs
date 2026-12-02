//! The actions menu painter (stint 1940): a floating list of kit rows at an
//! anchor, each a command title with its chord, disabled rows carrying their
//! reason. State and key handling live in `app::actions_menu`; this paints
//! and reports what the pointer did.

use super::{list::ListRow, style, theme::Colors};

pub(crate) struct Row<'a> {
    pub title: &'a str,
    pub chord: Option<&'a str>,
    pub unavailable: Option<&'a str>,
}

#[derive(Default)]
pub(crate) struct Output {
    /// An enabled row was clicked.
    pub clicked: Option<usize>,
    /// The pointer is over an enabled row.
    pub hovered: Option<usize>,
    /// A press landed outside the menu.
    pub dismissed: bool,
}

pub(crate) fn show(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    rows: &[Row<'_>],
    cursor: Option<usize>,
    colors: &Colors,
) -> Output {
    let mut out = Output::default();
    let screen = ctx.content_rect().shrink(style::SPACE_MD);
    let width = style::ACTIONS_MENU_W.min(screen.width());
    // Use the room below the anchor; with too little, take the screen's
    // height and let the area move up. Longer lists scroll.
    let below = screen.bottom() - anchor.y - 2.0 * style::SPACE_XS;
    let max_height = if below >= style::ACTIONS_MENU_MIN_ROOM {
        below
    } else {
        screen.height() - 2.0 * style::SPACE_XS
    };
    let widest_chord = rows
        .iter()
        .filter_map(|row| row.chord)
        .max_by_key(|chord| chord.chars().count())
        .unwrap_or_default();
    let area = egui::Area::new(egui::Id::new("actions_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(anchor)
        // An area's default size caps its content; give it the full budget.
        .default_size(egui::vec2(width, max_height + 2.0 * style::SPACE_XS))
        .constrain_to(screen)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(colors.bg_sidebar)
                .stroke(style::hairline_border(colors.border))
                .corner_radius(style::RADIUS_MD)
                .shadow(style::elevation_shadow())
                .inner_margin(egui::Margin::same(style::SPACE_XS as i8))
                .show(ui, |ui| {
                    ui.set_width(width - 2.0 * style::SPACE_XS);
                    egui::ScrollArea::vertical()
                        // animated(false): required by scroll_row_into_view.
                        .animated(false)
                        .max_height(max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            for (index, row) in rows.iter().enumerate() {
                                let selected = cursor == Some(index);
                                let mut list_row = ListRow::new(row.title)
                                    .meta(row.chord.unwrap_or_default())
                                    .meta_reserve(widest_chord)
                                    .selected(selected);
                                list_row = match row.unavailable {
                                    Some(reason) => {
                                        list_row.secondary(reason).body_color(colors.text_dim)
                                    }
                                    None => list_row.dense(),
                                };
                                let response = ui
                                    .push_id(("actions_menu_row", index), |ui| {
                                        list_row.show(ui, colors)
                                    })
                                    .inner;
                                if selected {
                                    response.scroll_into_view(ui, false);
                                }
                                if row.unavailable.is_some() {
                                    continue;
                                }
                                if response.row_clicked() {
                                    out.clicked = Some(index);
                                }
                                if response.row_hovered() {
                                    out.hovered = Some(index);
                                }
                            }
                        });
                });
        });
    let menu_rect = area.response.rect;
    out.dismissed = ctx.input(|input| {
        input.pointer.any_pressed()
            && input
                .pointer
                .press_origin()
                .is_some_and(|at| !menu_rect.contains(at))
    });
    out
}
