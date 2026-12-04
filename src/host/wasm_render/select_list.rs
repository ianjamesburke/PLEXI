use egui::{Id, PointerButton, Response};
use plexi_host_model::picker::RowKey;

use crate::app::input_owner::{pointer_admitted, published_frame_owner_is_pane};
use crate::ui::focus::{self, SurfaceKey};
use crate::ui::{
    button,
    list::{ListGroupHeader, ListRow, RowBadge, RowFold},
};

use super::super::wasm_view::bindings::plexi::platform::types::{Action, ListItem, SelectList};
use super::super::wasm_view::list_input::{
    fold_id, group_id, row_id, select_list_id, ActionOrigin, TargetedAction,
};
use super::super::wasm_view::outline::{FoldKey, Row};
use super::super::wasm_view::{list_selection_change, ListSelection};
use super::{badge_fill, stable_node_id, BadgeColor, IndexedNode, RenderResult, TreeRenderEnv};

pub(super) fn render(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    node: &IndexedNode,
    list: &SelectList,
    out: &mut RenderResult,
) {
    let list_id = env.surface_key.map_or_else(
        || stable_node_id(ui, "keyed_select_list", node),
        |surface| select_list_id(surface, &node.key),
    );
    let sizing = env.in_row_measure || ui.is_sizing_pass();
    let previous = env.list_selections.get(&node.key);
    // A declared group always draws its header, so only a list with neither
    // items nor groups has nothing to show.
    if list.items.is_empty() && list.groups.is_empty() && previous.is_none() {
        return;
    }
    let old_key = env.list_selections.selected_key(&node.key, list);
    let mut selected = old_key
        .as_ref()
        .and_then(|key| list.items.iter().position(|item| item.key == *key));
    // The selected row was removed: the row that took its place (or the new
    // last row) is selected, so the list is unselected only when it is empty.
    if selected.is_none() && old_key.is_some() && !list.items.is_empty() {
        selected = previous
            .as_ref()
            .and_then(|selection| selection.index)
            .map(|index| index.min(list.items.len() - 1));
    }
    let keyboard_owned = !sizing
        && match env.surface_key {
            Some(SurfaceKey::Pane(pane)) => {
                published_frame_owner_is_pane(ui.ctx(), pane).unwrap_or(true)
            }
            _ => true,
        };
    let pointer_owned = !sizing && pointer_admitted(ui.ctx());
    let rows: Vec<_> = list
        .items
        .iter()
        .map(|item| match env.surface_key {
            Some(SurfaceKey::Pane(pane)) => row_id(pane, &node.key, &item.key),
            _ => list_id.with(RowKey::new("item", &item.key)),
        })
        .collect();
    let groups: Vec<_> = list
        .groups
        .iter()
        .map(|group| group_id(list_id, &group.key))
        .collect();
    let clicked = |id: Id| {
        pointer_owned
            && ui
                .ctx()
                .read_response(id)
                .is_some_and(|response| response.clicked_by(PointerButton::Primary))
            || keyboard_owned
                && ui.input(|input| {
                    input
                        .accesskit_action_requests(id, egui::accesskit::Action::Click)
                        .next()
                        .is_some()
                })
    };
    // Fold marks and group headers answer against the previous paint, like
    // row selection below, so this paint already shows the result.
    let mut outline = env.list_selections.outline(&node.key, list);
    if !sizing {
        let mut toggled = false;
        for (index, item) in list.items.iter().enumerate() {
            if let Some(folded) = outline.folded(index).filter(|_| clicked(fold_id(rows[index]))) {
                env.list_selections
                    .set_folded(&node.key, FoldKey::Item(item.key.clone()), !folded);
                toggled = true;
            }
        }
        for (index, group) in list.groups.iter().enumerate() {
            if clicked(groups[index]) {
                env.list_selections.set_folded(
                    &node.key,
                    FoldKey::Group(group.key.clone()),
                    !outline.group_folded(index),
                );
                toggled = true;
            }
        }
        if toggled {
            outline = env.list_selections.outline(&node.key, list);
        }
    }

    // Accept row selection against the previous hit data before presenting the
    // current selection and its selected-only actions.
    let mut claim = previous
        .as_ref()
        .is_some_and(|selection| selection.claim_focus);
    if !sizing {
        for (index, id) in rows.iter().enumerate() {
            if !outline.hidden(index) && clicked(*id) {
                selected = Some(index);
                claim = true;
            }
        }
    }
    // A fold may have just hidden the selection: it lands on the nearest
    // visible ancestor, and the change below is delivered once.
    if let Some(index) = selected.filter(|index| outline.hidden(*index)) {
        selected = outline.nearest_visible(index);
    }
    // Rows without a detail line draw at the kit's dense single-line height.
    let dense = list.items.iter().all(|item| item.detail.is_none());
    let nested = outline.is_nested();

    let mut action_surfaces = Vec::new();
    let mut colors = *env.colors;
    colors.bg_sidebar = colors.terminal_bg;
    let scroll = selected.is_some()
        && (claim || previous.as_ref().and_then(|selection| selection.index) != selected);
    let first_visible = outline.visible_items().first().copied();
    let mut show_rows = |ui: &mut egui::Ui| {
        // Dense rows sit one spacing step apart, close enough to read as one
        // outline; the row inset keeps adjacent highlights from touching.
        if dense {
            ui.spacing_mut().item_spacing.y = crate::ui::style::SPACE_XS;
        }
        // Hidden rows are never laid out: a folded outline costs only what
        // it shows.
        for shown in outline.visible_rows() {
            let index = match shown {
                Row::Group(group) => {
                    let header = ListGroupHeader {
                        label: &list.groups[group].label,
                        count: outline.group_count(group),
                        folded: outline.group_folded(group),
                    };
                    header.show(ui, groups[group], &colors);
                    continue;
                }
                Row::Item(index) => index,
            };
            let (item, id) = (&list.items[index], &rows[index]);
            let is_selected = selected == Some(index);
            // One row represents the list in egui's Tab order. Every row
            // remains clickable, and inline actions keep their own tab stops.
            let tab_stop = is_selected || (selected.is_none() && first_visible == Some(index));
            let hides = outline.hides(index);
            let hidden_count = format!("{hides} folded");
            let badges: Vec<_> = (hides > 0)
                .then(|| RowBadge {
                    text: &hidden_count,
                    fill: badge_fill(&colors, BadgeColor::Neutral),
                })
                .into_iter()
                .chain(item.badges.iter().map(|badge| RowBadge {
                    text: &badge.text,
                    fill: badge_fill(&colors, badge.color),
                }))
                .collect();
            let mut row = ListRow::new(&item.label)
                .id(*id)
                .badges(&badges)
                .selected(is_selected)
                .selectable_option(item.detail.as_deref().unwrap_or_default(), tab_stop);
            if dense {
                row = row.dense();
            }
            if nested {
                row = row.outline(
                    outline.depth(index),
                    match outline.folded(index) {
                        None => RowFold::Leaf,
                        Some(false) => RowFold::Open(fold_id(*id)),
                        Some(true) => RowFold::Folded(fold_id(*id)),
                    },
                );
            }
            if let Some(detail) = &item.detail {
                row = row.secondary(detail);
            }
            if let Some(tone) = item.status {
                row = row.status(badge_fill(&colors, tone));
            }
            let offered: Vec<_> = item
                .actions
                .iter()
                .filter(|action| !action.selected_only || is_selected)
                .collect();
            match offered.as_slice() {
                [only] if only.unavailable_reason.is_none() => {
                    row = row.trailing_action(&only.label).trailing_id(id.with((
                        "direct",
                        &only.id,
                        only.selected_only,
                    )));
                }
                [] => {}
                _ => {
                    row = row.trailing_action("Actions").trailing_id(id.with("menu"));
                }
            }
            let row = row.show(ui, &colors);
            if sizing {
                continue;
            }
            row.scroll_into_view(ui, scroll && is_selected);
            if let Some(reason) = offered
                .first()
                .and_then(|action| action.unavailable_reason.as_ref())
            {
                row.response().clone().on_hover_text(reason);
            }
            if let Some(fold) = row.fold_response() {
                action_surfaces.push(fold.id);
            }
            if let Some(trailing) = row.trailing_response() {
                action_surfaces.push(trailing.id);
                if row_actions(
                    trailing,
                    node,
                    item,
                    &offered,
                    env,
                    out,
                    (pointer_owned, keyboard_owned, is_selected),
                ) {
                    selected = Some(index);
                }
            }
        }
    };
    if ui.available_height().is_finite() {
        let content_width = crate::ui::list::scroll_content_width(ui);
        egui::ScrollArea::vertical()
            .id_salt(list_id)
            .auto_shrink([false, true])
            .animated(false)
            .show(ui, |ui| {
                ui.set_width(content_width);
                show_rows(ui);
            });
    } else {
        // A ViewRoot or Scrollable body already owns vertical scrolling.
        // A scope keeps the dense gap off the ui the list was given.
        ui.scope(show_rows);
    }
    if sizing {
        return;
    }
    let focused_row = selected.map(|index| rows[index]);
    if let (Some(surface), Some(default)) = (
        env.surface_key,
        focused_row.or_else(|| first_visible.map(|index| rows[index])),
    ) {
        focus::register_list_surfaces(
            ui.ctx(),
            surface,
            outline.visible_items().into_iter().map(|index| rows[index]),
            action_surfaces,
            default,
            if claim && keyboard_owned {
                focused_row
            } else {
                None
            },
        );
    }
    let new_key = selected.map(|index| RowKey::new("item", &list.items[index].key));
    let new_item = new_key.as_ref().map(RowKey::stable_id);
    if let Some(event) = list_selection_change(
        list.on_selection_change.as_deref(),
        old_key.as_deref(),
        new_item,
    ) {
        out.selection_changes.push(event);
    }
    if old_key.as_deref() != new_item {
        ui.ctx().request_repaint();
    }
    env.list_selections.store(
        &node.key,
        ListSelection {
            key: new_key,
            index: selected,
            claim_focus: claim && !keyboard_owned,
        },
    );
}

fn row_actions(
    response: &Response,
    list: &IndexedNode,
    item: &ListItem,
    offered: &[&Action],
    env: TreeRenderEnv<'_>,
    out: &mut RenderResult,
    (pointer_owned, keyboard_owned, selected): (bool, bool, bool),
) -> bool {
    let origin = |response: &Response| {
        if !response.clicked() {
            return None;
        }
        let origin = button_origin(response);
        (if origin == ActionOrigin::Pointer {
            pointer_owned
        } else {
            keyboard_owned
        })
        .then_some(origin)
    };
    let mut activate = |action: &Action, origin| match TargetedAction::row(
        env.epoch, &list.key, item, action, selected, origin,
    ) {
        Ok(action) => {
            out.targeted_actions.push(action);
            true
        }
        Err(error) => {
            log::info!("plugin UI action refused: {error}");
            false
        }
    };
    let register_selection_target = |id| {
        if let Some(surface) = env.surface_key {
            focus::register_list_item_action(&response.ctx, select_list_id(surface, &list.key), id);
        }
    };
    if let [only @ Action {
        unavailable_reason: None,
        ..
    }] = offered
    {
        register_selection_target(response.id);
        return origin(response).is_some_and(|origin| activate(only, origin));
    }
    let popup = egui::Popup::menu(response);
    let popup = if origin(response).is_some() || !response.clicked() {
        popup
    } else {
        popup.open(false)
    };
    popup
        .show(|ui| {
            for action in offered {
                let id = Id::new((response.id, &action.id, action.selected_only));
                let response = ui
                    .scope_builder(
                        egui::UiBuilder::new().id_salt(id).global_scope(true),
                        |ui| {
                            ui.add_enabled_ui(action.unavailable_reason.is_none(), |ui| {
                                button::menu_item(ui, &action.label, env.colors)
                            })
                            .inner
                        },
                    )
                    .inner;
                if let Some(reason) = &action.unavailable_reason {
                    response.ctx.accesskit_node_builder(response.id, |node| {
                        node.set_description(reason.clone())
                    });
                    response.on_disabled_hover_text(reason);
                } else {
                    register_selection_target(response.id);
                    if let Some(surface) = env.surface_key {
                        focus::register_action_surface(ui.ctx(), surface, response.id);
                    }
                    if origin(&response).is_some_and(|origin| activate(action, origin)) {
                        ui.close();
                        return true;
                    }
                }
            }
            false
        })
        .is_some_and(|response| response.inner)
}

pub(super) fn button_origin(response: &Response) -> ActionOrigin {
    if response.clicked_by(PointerButton::Primary) {
        ActionOrigin::Pointer
    } else if response.ctx.input(|input| {
        input
            .accesskit_action_requests(response.id, egui::accesskit::Action::Click)
            .next()
            .is_some()
    }) {
        ActionOrigin::Accessibility
    } else {
        ActionOrigin::ButtonKey
    }
}
