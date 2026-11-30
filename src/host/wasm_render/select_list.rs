use egui::{Id, Key, Modifiers, PointerButton, Response};
use plexi_host_model::picker::RowKey;

use crate::app::input_owner::{pointer_admitted, published_frame_owner_is_pane};
use crate::ui::focus::{self, SurfaceKey};
use crate::ui::{button, list::ListRow};

use super::super::wasm_view::bindings::plexi::platform::types::{
    Action, ListItem, SelectList, UiActionEvent,
};
use super::super::wasm_view::{list_selection_change, ListSelection};
use super::{stable_node_id, IndexedNode, RenderResult, TreeRenderEnv};

pub(crate) fn keyed_list_navigation_key(key: Key) -> bool {
    matches!(
        key,
        Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End | Key::J | Key::K
    )
}

pub(super) fn render(
    ui: &mut egui::Ui,
    env: TreeRenderEnv<'_>,
    node: &IndexedNode,
    list: &SelectList,
    out: &mut RenderResult,
) {
    let list_id = env.surface_key.map_or_else(
        || stable_node_id(ui, "keyed_select_list", node),
        |surface| Id::new((surface, "keyed_select_list", &node.key)),
    );
    let sizing = env.in_row_measure || ui.is_sizing_pass();
    let previous = env.list_selections.get(&node.key);
    let initial = list.initial_selection.as_deref();
    let selected_key = match &previous {
        None => initial,
        Some(selection) => selection.key.as_ref().map(RowKey::stable_id),
    };
    let mut selected =
        selected_key.and_then(|key| list.items.iter().position(|item| item.key == key));
    let start = selected;
    if list.items.is_empty() && previous.is_none() {
        return;
    }

    let area = egui::ScrollArea::vertical()
        .id_salt(list_id)
        .auto_shrink([false, true])
        .animated(false);
    let mut colors = *env.colors;
    colors.bg_sidebar = colors.terminal_bg;
    // The scoped key is the identity of a presented row. Include the current
    // default action so a hit recorded by egui on the last pass can only
    // activate the same item/action pair in the admitted tree. Unlike a
    // positional hit, this remains valid when rows reorder.
    let rows: Vec<_> = list
        .items
        .iter()
        .map(|item| {
            let key = RowKey::new("item", &item.key);
            let action = item
                .actions
                .first()
                .map(|action| (&action.id, action.unavailable_reason.is_some()));
            let id = list_id.with((&key, action));
            (key, id)
        })
        .collect();
    let keyboard_owned = !sizing
        && match env.surface_key {
            Some(SurfaceKey::Pane(pane)) => {
                published_frame_owner_is_pane(ui.ctx(), pane).unwrap_or(true)
            }
            _ => true,
        };
    let focused = keyboard_owned
        .then(|| ui.memory(|memory| memory.focused()))
        .flatten();
    let claim_focus = previous.as_ref().is_some_and(|selection| selection.claim_focus);
    let focused_index = if keyboard_owned && claim_focus {
        selected
    } else {
        focused.and_then(|focused| rows.iter().position(|(_, id)| *id == focused))
    };
    let moved = focused_index.and_then(|index| move_selection(ui, index, rows.len()));
    if moved.is_some() {
        selected = moved;
    }
    let pointer_owned = !sizing && pointer_admitted(ui.ctx());
    let mut claim = selected
        .filter(|_| moved.is_some() || (keyboard_owned && claim_focus))
        .map(|index| rows[index].1);
    let mut actions = Vec::new();
    let scroll = selected.is_some()
        && (previous.as_ref().and_then(|selection| selection.index) != selected || moved.is_some());
    let mut show_rows = |ui: &mut egui::Ui| {
        for (index, (item, (_, id))) in list.items.iter().zip(&rows).enumerate() {
            let mut row = ListRow::new(&item.label)
                .id(*id)
                .selected(selected == Some(index));
            if let Some(detail) = &item.detail {
                row = row.secondary(detail);
            }
            match item.actions.as_slice() {
                [only] if only.unavailable_reason.is_none() => {
                    row = row.trailing_action(&only.label)
                }
                [] => {}
                _ => row = row.trailing_action("Actions"),
            }
            let row = row.show(ui, &colors);
            if sizing {
                continue;
            }
            row.scroll_into_view(ui, scroll && selected == Some(index));
            let response = row.response();
            let pointer_click = response.clicked_by(PointerButton::Primary);
            let default_activation = keyboard_owned
                && (!claim_focus || selected == Some(index))
                && response.clicked()
                && !pointer_click;
            if (pointer_owned && pointer_click) || default_activation {
                selected = Some(index);
                claim = Some(*id);
            }
            if let Some(action) = item.actions.first() {
                if let Some(reason) = &action.unavailable_reason {
                    response.clone().on_hover_text(reason);
                    ui.ctx().accesskit_node_builder(response.id, |node| {
                        node.set_description(reason.clone())
                    });
                } else if default_activation {
                    activate(node, item, action, out);
                }
            }
            if let Some(trailing) = row.trailing_response() {
                actions.push(trailing.id);
                if row_actions(
                    trailing,
                    node,
                    item,
                    env,
                    out,
                    pointer_owned,
                    keyboard_owned,
                ) {
                    selected = Some(index);
                }
            }
        }
    };
    if ui.available_height().is_finite() {
        area.show(ui, show_rows);
    } else {
        // A ViewRoot or Scrollable body already owns vertical scrolling.
        show_rows(ui);
    }
    if sizing {
        return;
    }
    if let (Some(surface), Some(default)) = (
        env.surface_key,
        selected.or(Some(0)).and_then(|i| rows.get(i)),
    ) {
        focus::register_list_surfaces(
            ui.ctx(),
            surface,
            rows.iter().map(|(_, id)| *id),
            actions,
            default.1,
            claim,
        );
    }
    let old_key = if previous.is_some() {
        selected_key
    } else {
        start.map(|index| rows[index].0.stable_id())
    };
    let new_key = selected.map(|index| rows[index].0.clone());
    let new_item = new_key.as_ref().map(RowKey::stable_id);
    if let Some(event) = list_selection_change(list.on_selection_change.as_deref(), old_key, new_item)
    {
        out.selection_changes.push(event);
    }
    if old_key != new_item {
        ui.ctx().request_repaint();
    }
    env.list_selections.store(
        &node.key,
        ListSelection {
            key: new_key,
            index: selected,
            claim_focus: claim_focus && !keyboard_owned,
        },
    );
}

fn move_selection(ui: &egui::Ui, index: usize, len: usize) -> Option<usize> {
    let key = ui.input(|input| {
        input.events.iter().find_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if modifiers.is_none() && keyed_list_navigation_key(*key) => Some(*key),
            _ => None,
        })
    })?;
    ui.input_mut(|input| input.consume_key(Modifiers::NONE, key));
    ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    Some(match key {
        Key::ArrowUp | Key::K => index.saturating_sub(1),
        Key::ArrowDown | Key::J => (index + 1).min(len - 1),
        Key::End => len - 1,
        _ => 0,
    })
}

fn row_actions(
    response: &Response,
    list: &IndexedNode,
    item: &ListItem,
    env: TreeRenderEnv<'_>,
    out: &mut RenderResult,
    pointer_owned: bool,
    keyboard_owned: bool,
) -> bool {
    let accepted = |response: &Response| {
        response.clicked()
            && if response.clicked_by(PointerButton::Primary) {
                pointer_owned
            } else {
                keyboard_owned
            }
    };
    if let [only @ Action {
        unavailable_reason: None,
        ..
    }] = item.actions.as_slice()
    {
        if accepted(response) {
            activate(list, item, only, out);
            return true;
        }
        return false;
    }
    let popup = egui::Popup::menu(response);
    let popup = if accepted(response) || !response.clicked() {
        popup
    } else {
        popup.open(false)
    };
    popup
        .show(|ui| {
            for action in &item.actions {
                let id = Id::new((response.id, &action.id));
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
                        node.set_description(reason.clone());
                    });
                    response.on_disabled_hover_text(reason);
                } else {
                    if let Some(surface) = env.surface_key {
                        focus::register_action_surface(ui.ctx(), surface, response.id);
                    }
                    if accepted(&response) {
                        activate(list, item, action, out);
                        ui.close();
                        return true;
                    }
                }
            }
            false
        })
        .is_some_and(|response| response.inner)
}

fn activate(list: &IndexedNode, item: &ListItem, action: &Action, out: &mut RenderResult) {
    log::info!(
        "plugin UI list item activated: action={}",
        crate::host::guest_text::shown(&action.id)
    );
    out.named_actions.push(UiActionEvent {
        handler_id: action.id.clone(),
        node_key: Some(list.key.clone()),
        action_id: Some(action.id.clone()),
        item_key: Some(item.key.clone()),
        args: Vec::new(),
    });
}
