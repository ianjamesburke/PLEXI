//! The actions menu painter (stint 1940): a floating list of kit rows at an
//! anchor, each a command title with its chord, disabled rows carrying their
//! reason. A group row (stint 1959) carries a chevron and breaks out into a
//! second list beside the menu. State and key handling live in
//! `app::actions_menu`; this paints and reports what the pointer did.

use super::{list::ListRow, style, theme::Colors};
use crate::host::keys::CommandMark;

/// Bundled Nerd Font (Codicons): the submenu chevron, the active-state check
/// and the sort direction.
const CHEVRON_RIGHT: &str = "\u{eab6}";
const CHECK: &str = "\u{eab2}";
const ARROW_UP: &str = "\u{eaa1}";
const ARROW_DOWN: &str = "\u{ea9a}";

pub(crate) struct Row<'a> {
    pub title: &'a str,
    pub chord: Option<&'a str>,
    pub unavailable: Option<&'a str>,
    pub mark: Option<CommandMark>,
    /// A group: the row opens a submenu.
    pub submenu: bool,
}

/// The submenu of the group row `parent`.
pub(crate) struct Sub<'a> {
    pub parent: usize,
    pub rows: &'a [Row<'a>],
    pub cursor: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Output {
    /// An enabled row was clicked.
    pub clicked: Option<usize>,
    /// The pointer is over a row, enabled or not.
    pub pointer_row: Option<usize>,
    /// An enabled submenu row was clicked.
    pub sub_clicked: Option<usize>,
    /// The pointer is over an enabled submenu row.
    pub sub_hovered: Option<usize>,
    /// A press landed outside the menu and its submenu.
    pub dismissed: bool,
    pub rows: Vec<egui::Rect>,
    pub sub_rows: Vec<egui::Rect>,
    pub sub_rect: Option<egui::Rect>,
}

/// What one painted list reports.
struct Listed {
    rect: egui::Rect,
    rows: Vec<egui::Rect>,
    clicked: Option<usize>,
    hovered: Option<usize>,
    pointer_row: Option<usize>,
}

/// The trailing text of a row: a chevron for a group, the check mark and
/// direction of an active command, else its chord.
fn meta(row: &Row<'_>) -> String {
    if row.submenu {
        return CHEVRON_RIGHT.to_owned();
    }
    match row.mark {
        Some(CommandMark::Ascending) => format!("{CHECK} {ARROW_UP}"),
        Some(CommandMark::Descending) => format!("{CHECK} {ARROW_DOWN}"),
        None => row.chord.unwrap_or_default().to_owned(),
    }
}

/// Where a submenu goes: beside `menu`, level with its group row, on the
/// right when it fits, else on the left, else pinned inside the screen.
pub(crate) fn submenu_pos(
    menu: egui::Rect,
    group_row: egui::Rect,
    width: f32,
    screen: egui::Rect,
) -> egui::Pos2 {
    let y = group_row.top() - style::SPACE_XS;
    let x = if menu.right() + width <= screen.right() {
        menu.right()
    } else if menu.left() - width >= screen.left() {
        menu.left() - width
    } else {
        (screen.right() - width).max(screen.left())
    };
    egui::pos2(x, y)
}

/// Where and how wide one list is painted.
struct Place {
    id: &'static str,
    at: egui::Pos2,
    width: f32,
}

fn list(
    ctx: &egui::Context,
    place: Place,
    screen: egui::Rect,
    rows: &[Row<'_>],
    cursor: Option<usize>,
    colors: &Colors,
) -> Listed {
    let Place { id, at, width } = place;
    let mut listed = Listed {
        rect: egui::Rect::NOTHING,
        rows: Vec::with_capacity(rows.len()),
        clicked: None,
        hovered: None,
        pointer_row: None,
    };
    // Use the room below the anchor; with too little, take the screen's
    // height and let the area move up. Longer lists scroll.
    let below = screen.bottom() - at.y - 2.0 * style::SPACE_XS;
    let max_height = if below >= style::ACTIONS_MENU_MIN_ROOM {
        below
    } else {
        screen.height() - 2.0 * style::SPACE_XS
    };
    let metas: Vec<String> = rows.iter().map(meta).collect();
    let widest = metas
        .iter()
        .max_by_key(|text| text.chars().count())
        .map_or("", String::as_str);
    let area_id = egui::Id::new(id);
    let area = egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fixed_pos(at)
        // An area's default size caps its content; give it the full budget.
        .default_size(egui::vec2(width, max_height + 2.0 * style::SPACE_XS))
        // egui keeps an area's size between showings and caps the content
        // to it, so a list opened after a shorter one would be cut to that
        // height. Measure afresh whenever this list opens or its rows change.
        .sizing_pass(needs_sizing_pass(ctx, area_id, rows))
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
                    let content_width = crate::ui::list::scroll_content_width(ui);
                    egui::ScrollArea::vertical()
                        // animated(false): required by scroll_row_into_view.
                        .animated(false)
                        .max_height(max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width(content_width);
                            for (index, row) in rows.iter().enumerate() {
                                let selected = cursor == Some(index);
                                let mut list_row = ListRow::new(row.title)
                                    .meta(&metas[index])
                                    .meta_reserve(widest)
                                    .selected(selected);
                                list_row = match row.unavailable {
                                    Some(reason) => {
                                        list_row.secondary(reason).body_color(colors.text_dim)
                                    }
                                    None => list_row.dense(),
                                };
                                let response = ui
                                    .push_id((id, index), |ui| list_row.show(ui, colors))
                                    .inner;
                                listed.rows.push(response.rect());
                                if selected {
                                    keep_selected_in_view(ui, area_id, index, response.rect());
                                }
                                if response.row_hovered() {
                                    listed.pointer_row = Some(index);
                                }
                                if row.unavailable.is_some() {
                                    continue;
                                }
                                if response.row_clicked() {
                                    listed.clicked = Some(index);
                                }
                                if response.row_hovered() {
                                    listed.hovered = Some(index);
                                }
                            }
                        });
                });
        });
    listed.rect = area.response.rect;
    listed
}

/// Scrolls the list's viewport to the selected row `index` once per change of
/// selection, never again while the person scrolls on their own. The row counts
/// as handled only when it is fully inside the viewport, so a frame that could
/// not scroll (a sizing pass, a discarded pass) is retried on the next.
fn keep_selected_in_view(ui: &egui::Ui, area_id: egui::Id, index: usize, row: egui::Rect) {
    let key = area_id.with("scrolled_to");
    let changed = ui.ctx().data(|data| data.get_temp::<usize>(key)) != Some(index);
    crate::ui::list::scroll_rect_into_view(ui, row, changed);
    if ui.clip_rect().contains_rect(row) {
        ui.ctx().data_mut(|data| data.insert_temp(key, index));
    }
}

/// Whether the list `id` must be measured again this frame: it was not
/// shown last frame, or it shows other rows than it did.
fn needs_sizing_pass(ctx: &egui::Context, id: egui::Id, rows: &[Row<'_>]) -> bool {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for row in rows {
        (row.title, row.chord, row.unavailable, row.submenu).hash(&mut hasher);
    }
    let rows_key = hasher.finish();
    let layer = egui::LayerId::new(egui::Order::Foreground, id);
    let shown = ctx.memory(|memory| memory.areas().visible_last_frame(&layer));
    let key = id.with("rows");
    let same_rows = ctx.data_mut(|data| {
        let last = data.get_temp::<u64>(key);
        data.insert_temp(key, rows_key);
        last == Some(rows_key)
    });
    let resize = !shown || !same_rows;
    if resize {
        // A list that opens or changes rows scrolls to its selection afresh.
        ctx.data_mut(|data| data.remove::<usize>(id.with("scrolled_to")));
        log::debug!("actions_menu: measuring {id:?} for {} rows", rows.len());
    }
    resize
}

pub(crate) fn show(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    rows: &[Row<'_>],
    cursor: Option<usize>,
    sub: Option<Sub<'_>>,
    colors: &Colors,
) -> Output {
    let screen = ctx.content_rect().shrink(style::SPACE_MD);
    let width = style::ACTIONS_MENU_W.min(screen.width());
    let menu = list(
        ctx,
        Place {
            id: "actions_menu",
            at: anchor,
            width,
        },
        screen,
        rows,
        cursor,
        colors,
    );
    let mut out = Output {
        clicked: menu.clicked,
        pointer_row: menu.pointer_row,
        rows: menu.rows.clone(),
        ..Output::default()
    };
    let mut rects = vec![menu.rect];
    if let Some(sub) = sub {
        if let Some(group_row) = menu.rows.get(sub.parent) {
            let sub_width = style::ACTIONS_SUBMENU_W.min(screen.width());
            let at = submenu_pos(menu.rect, *group_row, sub_width, screen);
            let listed = list(
                ctx,
                Place {
                    id: "actions_submenu",
                    at,
                    width: sub_width,
                },
                screen,
                sub.rows,
                sub.cursor,
                colors,
            );
            out.sub_clicked = listed.clicked;
            out.sub_hovered = listed.hovered;
            out.sub_rows = listed.rows;
            out.sub_rect = Some(listed.rect);
            rects.push(listed.rect);
        }
    }
    out.dismissed = ctx.input(|input| {
        input.pointer.any_pressed()
            && input
                .pointer
                .press_origin()
                .is_some_and(|at| !rects.iter().any(|rect| rect.contains(at)))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h))
    }

    /// A submenu opens to the right, flips left with no room on the right,
    /// and with room on neither side stays fully on screen.
    #[test]
    fn submenu_opens_right_flips_left_and_stays_on_screen() {
        let screen = rect(0.0, 0.0, 1000.0, 700.0);
        let row = rect(20.0, 100.0, 280.0, 30.0);
        let w = 232.0;

        let menu = rect(16.0, 40.0, 300.0, 300.0);
        assert_eq!(submenu_pos(menu, row, w, screen).x, menu.right());

        let menu = rect(660.0, 40.0, 300.0, 300.0);
        let at = submenu_pos(menu, row, w, screen);
        assert_eq!(at.x, menu.left() - w, "flipped left");

        let narrow = rect(0.0, 0.0, 400.0, 700.0);
        let menu = rect(50.0, 40.0, 300.0, 300.0);
        let at = submenu_pos(menu, row, w, narrow);
        assert!(
            at.x >= narrow.left() && at.x + w <= narrow.right(),
            "{at:?}"
        );
    }
}
