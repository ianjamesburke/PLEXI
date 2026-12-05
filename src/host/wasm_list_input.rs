use egui::{accesskit, Context, Event, Id, Key, PointerButton};
use plexi_host_model::picker::{selection_after_step, RowKey, Step};

use super::outline::FoldKey;
use super::types::{Action, ListItem, UiActionEvent, UiValueChangeEvent};
use super::{
    list_selection_change, IndexedNode, ListSelection, ListSelections, UiNodeData, UiTree,
};
use crate::host::node_ref::{ActivationFailure, TreeIndex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActionOrigin {
    Enter,
    ButtonKey,
    Pointer,
    Accessibility,
    Socket,
    Shortcut(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActionSource {
    Row { selected_only: bool },
    Root(String),
    Shortcut,
}

/// An input names the item it saw, even if a later input moves selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetedAction {
    epoch: u128,
    list: String,
    item: RowKey,
    action: String,
    source: ActionSource,
    origin: ActionOrigin,
}

impl TargetedAction {
    pub fn set_origin(&mut self, origin: ActionOrigin) {
        self.origin = origin;
    }

    pub fn item_key(&self) -> &str {
        self.item.stable_id()
    }

    pub fn row(
        epoch: u128,
        list: &str,
        item: &ListItem,
        action: &Action,
        selected: bool,
        origin: ActionOrigin,
    ) -> Result<Self, ActivationFailure> {
        if action.unavailable_reason.is_some() || (action.selected_only && !selected) {
            return Err(Self::refused());
        }
        Ok(Self {
            epoch,
            list: list.to_owned(),
            item: RowKey::new("item", &item.key),
            action: action.id.clone(),
            source: ActionSource::Row {
                selected_only: action.selected_only,
            },
            origin,
        })
    }

    pub fn root(
        epoch: u128,
        root: &str,
        action: &Action,
        nodes: &[IndexedNode],
        selections: &ListSelections,
        origin: ActionOrigin,
    ) -> Result<Self, ActivationFailure> {
        let key = action.selected_list.as_deref().ok_or_else(Self::refused)?;
        let list = nodes
            .iter()
            .find_map(|node| match &node.data {
                UiNodeData::SelectList(list) if node.key == key => Some(list),
                _ => None,
            })
            .ok_or_else(Self::refused)?;
        let item = selections
            .selected_key(key, list)
            .filter(|key| list.items.iter().any(|item| item.key == *key))
            .ok_or_else(Self::refused)?;
        if action.unavailable_reason.is_some() {
            return Err(Self::refused());
        }
        Ok(Self {
            epoch,
            list: key.to_owned(),
            item: RowKey::new("item", &item),
            action: action.id.clone(),
            source: ActionSource::Root(root.to_owned()),
            origin,
        })
    }

    pub fn resolve(&self, tree: &UiTree, epoch: u128) -> Result<UiActionEvent, ActivationFailure> {
        if self.epoch != epoch {
            return Err(Self::refused());
        }
        let index = TreeIndex::new(tree.root, &tree.nodes);
        let list = index
            .nodes
            .values()
            .find_map(|node| match &node.data {
                UiNodeData::SelectList(list)
                    if node.key == self.list && !index.ambiguous.contains(&node.id) =>
                {
                    Some(list)
                }
                _ => None,
            })
            .ok_or_else(Self::refused)?;
        let item_key = self.item.stable_id();
        let item = list
            .items
            .iter()
            .find(|item| item.key == item_key)
            .ok_or_else(Self::refused)?;
        let available = match &self.source {
            ActionSource::Row { selected_only } => {
                let mut actions = item.actions.iter();
                let matches = |action: &Action| {
                    action.id == self.action
                        && action.selected_only == *selected_only
                        && action.unavailable_reason.is_none()
                };
                if self.origin == ActionOrigin::Enter {
                    actions.next().is_some_and(matches)
                } else {
                    actions.any(matches)
                }
            }
            ActionSource::Root(root_key) => {
                let root = index
                    .nodes
                    .get(&tree.root)
                    .filter(|node| node.key == *root_key);
                root.is_some_and(|node| match &node.data {
                    UiNodeData::ViewRoot(root) => root.actions.iter().any(|action| {
                        action.id == self.action
                            && action.unavailable_reason.is_none()
                            && action.selected_list.as_deref() == Some(self.list.as_str())
                    }),
                    _ => false,
                })
            }
            ActionSource::Shortcut => match &self.origin {
                ActionOrigin::Shortcut(key) => {
                    list.shortcuts.contains(&(key.clone(), self.action.clone()))
                }
                _ => false,
            },
        };
        if !available {
            return Err(Self::refused());
        }
        log::info!(
            "plugin UI item action accepted: origin={:?} action={}",
            self.origin,
            crate::host::guest_text::shown(&self.action)
        );
        Ok(UiActionEvent {
            handler_id: self.action.clone(),
            node_key: Some(self.list.clone()),
            action_id: Some(self.action.clone()),
            item_key: Some(item_key.to_owned()),
            args: Vec::new(),
        })
    }

    fn refused() -> ActivationFailure {
        ActivationFailure::Refused("stale or unavailable list action. Re-read pane state.".into())
    }
}

pub(crate) fn select_list_id(surface: crate::ui::focus::SurfaceKey, list: &str) -> Id {
    Id::new((surface, "keyed_select_list", list))
}

/// The fold mark on the row whose id is `row`.
pub(crate) fn fold_id(row: Id) -> Id {
    row.with("fold")
}

/// A group header in the keyed list whose id is `list`.
pub(crate) fn group_id(list: Id, group: &str) -> Id {
    list.with(RowKey::new("group", group))
}

pub(crate) fn row_id(pane: u64, list: &str, item: &str) -> Id {
    select_list_id(crate::ui::focus::SurfaceKey::Pane(pane), list).with(RowKey::new("item", item))
}

pub(crate) enum ListKeyInput {
    Guest(Vec<Event>),
    Selection(UiValueChangeEvent),
    Action(TargetedAction),
}

fn queue_guest_input(routed: &mut Vec<ListKeyInput>, event: Event) {
    match routed.last_mut() {
        Some(ListKeyInput::Guest(events)) => events.push(event),
        _ => routed.push(ListKeyInput::Guest(vec![event])),
    }
}

/// Egui has already resolved pointer hits against the previous paint. Inspect
/// those hits and AccessKit requests without claiming them from the renderer.
fn has_pending_selection(ctx: &Context, pane: u64, list_key: &str, items: &[ListItem]) -> bool {
    let clicked = ctx.interaction_snapshot(|hits| hits.clicked);
    let (pointer, accesskit) = ctx.input(|input| {
        let pointer = clicked.filter(|_| input.pointer.button_clicked(PointerButton::Primary));
        let accesskit: Vec<_> = input
            .events
            .iter()
            .filter_map(|event| match event {
                Event::AccessKitActionRequest(request)
                    if request.action == accesskit::Action::Click
                        && request.target_tree == accesskit::TreeId::ROOT =>
                {
                    Some(request.target_node)
                }
                _ => None,
            })
            .collect();
        (pointer, accesskit)
    });
    if pointer.is_none() && accesskit.is_empty() {
        return false;
    }
    let hit = |id: Id| pointer == Some(id) || accesskit.contains(&id.accesskit_id());
    let list_id = select_list_id(crate::ui::focus::SurfaceKey::Pane(pane), list_key);
    items
        .iter()
        .any(|item| hit(row_id(pane, list_key, &item.key)))
        || crate::app::input_owner::previous_list_item_action_matches(ctx, list_id, hit)
}

pub(crate) fn route_keys(
    tree: &UiTree,
    selections: &ListSelections,
    focused: Id,
    pane: u64,
    epoch: u128,
    input: &mut crate::app::input_router::PlexiInput,
    ctx: &Context,
) -> Option<Vec<ListKeyInput>> {
    let (node, list) = tree
        .nodes
        .iter()
        .find_map(|node| match &node.data {
            UiNodeData::SelectList(list)
                if list
                    .items
                    .iter()
                    .any(|item| row_id(pane, &node.key, &item.key) == focused) =>
            {
                Some((node, list))
            }
            _ => None,
        })
        .or_else(|| {
            // The focused item may have disappeared since the previous paint.
            tree.nodes.iter().find_map(|node| match &node.data {
                UiNodeData::SelectList(list)
                    if selections
                        .selected_key(&node.key, list)
                        .is_some_and(|key| focused == row_id(pane, &node.key, &key)) =>
                {
                    Some((node, list))
                }
                _ => None,
            })
        })?;
    let mut routed = Vec::new();
    // A refresh since the last paint may have moved the selection into a
    // fold; it lands on the visible ancestor before any key reads it. The
    // lift is host state whether or not the guest listens for the change.
    let outline = selections.outline(&node.key, list);
    if let Some(change) = selections.lift_hidden_selection(&node.key, list, &outline) {
        routed.push(ListKeyInput::Selection(change));
    }
    let mut previous = selections.selected_key(&node.key, list);
    let mut selected = previous
        .as_ref()
        .and_then(|key| list.items.iter().position(|item| item.key == *key));
    let events = input.events().to_vec();
    let mut pending_selection = None;
    for event in events {
        let Event::Key {
            key,
            modifiers,
            pressed,
            repeat,
            ..
        } = event
        else {
            queue_guest_input(&mut routed, event);
            continue;
        };
        if key == Key::Tab && (modifiers.is_none() || modifiers.shift_only()) {
            continue;
        }
        if !modifiers.is_none() {
            queue_guest_input(&mut routed, event);
            continue;
        }
        let key_name = super::super::wasm_pane::canonical_key_name(key);
        let shortcut = list.shortcuts.iter().find(|(name, _)| *name == key_name);
        let navigation = navigation_key(key);
        if !navigation && shortcut.is_none() && !matches!(key, Key::Enter | Key::Space) {
            queue_guest_input(&mut routed, event);
            continue;
        }
        if !pressed {
            continue;
        }
        input.consume_key_exact(egui::Modifiers::NONE, key);
        if repeat && !navigation {
            continue;
        }
        if navigation {
            // Movement walks visible rows only. Left and Right follow the
            // VS Code tree: fold or unfold a parent in place, otherwise move
            // to the parent or the first child. Enter toggles a parent's fold
            // below.
            let outline = selections.outline(&node.key, list);
            let visible = outline.visible_items();
            let at = selected.and_then(|item| visible.iter().position(|&shown| shown == item));
            let step = |step| selection_after_step(at, step, visible.len()).map(|at| visible[at]);
            let fold = |item: usize, folded: bool| {
                selections.set_folded(&node.key, FoldKey::Item(list.items[item].key.clone()), folded);
                Some(item)
            };
            selected = match (key, selected) {
                (Key::ArrowUp | Key::K, _) => step(Step::Up),
                (Key::ArrowDown | Key::J, _) => step(Step::Down),
                (Key::Home, _) => visible.first().copied(),
                (Key::End, _) => visible.last().copied(),
                (Key::ArrowLeft | Key::H, Some(item)) if outline.folded(item) == Some(false) => {
                    fold(item, true)
                }
                (Key::ArrowLeft | Key::H, Some(item)) => outline.parent(item).or(Some(item)),
                (Key::ArrowRight | Key::L, Some(item)) if outline.folded(item) == Some(true) => {
                    fold(item, false)
                }
                (Key::ArrowRight | Key::L, Some(item)) => outline.first_child(item).or(Some(item)),
                _ => selected,
            };
            let item = selected.map(|index| list.items[index].key.as_str());
            if let Some(change) = list_selection_change(
                list.on_selection_change.as_deref(),
                previous.as_deref(),
                item,
            ) {
                routed.push(ListKeyInput::Selection(change));
            }
            previous = item.map(str::to_owned);
            selections.store(
                &node.key,
                ListSelection {
                    key: item.map(|item| RowKey::new("item", item)),
                    index: selected,
                    claim_focus: true,
                },
            );
            continue;
        }
        // Row hits are applied by the paint pass. Refuse activation until a
        // fresh press can name the selection that pass establishes.
        if (shortcut.is_some() || key == Key::Enter)
            && *pending_selection
                .get_or_insert_with(|| has_pending_selection(ctx, pane, &node.key, &list.items))
        {
            log::info!("plugin UI list key refused: pane={pane} key={key_name} selection input in the same frame");
            continue;
        }
        let Some(index) = selected else {
            continue;
        };
        let item = &list.items[index];
        // Enter on a row with children toggles its fold and activates
        // nothing; Enter on a leaf activates its first action (stint 2033).
        if key == Key::Enter && shortcut.is_none() {
            if let Some(folded) = selections.outline(&node.key, list).folded(index) {
                selections.set_folded(&node.key, FoldKey::Item(item.key.clone()), !folded);
                log::info!(
                    "plugin UI list Enter toggled a fold: pane={pane} list={} folded={}",
                    crate::host::guest_text::shown(&node.key),
                    !folded
                );
                continue;
            }
        }
        let activation = if let Some((name, action)) = shortcut {
            Some(TargetedAction {
                epoch,
                list: node.key.clone(),
                item: RowKey::new("item", &item.key),
                action: action.clone(),
                source: ActionSource::Shortcut,
                origin: ActionOrigin::Shortcut(name.clone()),
            })
        } else if key == Key::Enter {
            item.actions.first().and_then(|action| {
                TargetedAction::row(epoch, &node.key, item, action, true, ActionOrigin::Enter).ok()
            })
        } else {
            None
        };
        if let Some(action) = activation {
            routed.push(ListKeyInput::Action(action));
        }
    }
    Some(routed)
}

/// Keys a focused keyed list owns: movement, plus the outline fold keys.
/// A list cannot bind any of them as a shortcut, nested or flat, so its
/// keys never change meaning when its data starts to nest.
pub(crate) fn navigation_key(key: Key) -> bool {
    matches!(
        key,
        Key::ArrowUp
            | Key::ArrowDown
            | Key::ArrowLeft
            | Key::ArrowRight
            | Key::Home
            | Key::End
            | Key::J
            | Key::K
            | Key::H
            | Key::L
    )
}
