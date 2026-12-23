use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};

use super::{UiNodeData, UiTree, children, types};

pub(crate) fn legacy_action(handler_id: String) -> types::UiActionEvent {
    types::UiActionEvent {
        handler_id,
        node_key: None,
        action_id: None,
        item_key: None,
        args: Vec::new(),
    }
}

/// The WIT tuple list is converted to the Python argument map at this boundary.
pub(crate) fn action_args(
    event: &types::UiActionEvent,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let mut args = BTreeMap::new();
    for (name, value) in &event.args {
        if args.contains_key(name.as_str()) {
            return Err("UI action arguments contain a duplicate name".into());
        }
        let value = serde_json::from_str(value).map_err(|_| "invalid UI action argument JSON")?;
        args.insert(name.clone(), value);
    }
    Ok(args)
}

/// The most bytes a `Markdown` node may carry. Unlike a `Text` label, whose
/// galley egui caches, markdown is parsed again on every frame it is drawn,
/// so its size is bounded where the tree is admitted.
pub(crate) const MAX_MARKDOWN_BYTES: usize = crate::host::guest_text::MAX_BLOCK_BYTES;

pub(crate) fn admit(tree: &UiTree) -> Result<(), String> {
    let result = validate(tree);
    if let Err(reason) = &result {
        log::info!("plugin UI tree admission refused: {reason}");
    }
    result
}

fn validate(tree: &UiTree) -> Result<(), String> {
    let nodes: HashMap<_, _> = tree.nodes.iter().map(|node| (node.id, node)).collect();
    if nodes.len() != tree.nodes.len() {
        return Err("ui tree contains duplicate node ids".into());
    }
    if !nodes.contains_key(&tree.root) {
        return Err("ui tree root is not present in its arena".into());
    }
    let mut list_keys = HashSet::new();
    for node in &tree.nodes {
        validate_numbers(&node.data)?;
        if children(&node.data)
            .iter()
            .any(|id| !nodes.contains_key(id))
        {
            return Err(format!(
                "ui tree node {} references a missing child",
                node.id
            ));
        }
        if let UiNodeData::Markdown(markdown) = &node.data {
            if markdown.text.len() > MAX_MARKDOWN_BYTES {
                return Err(format!(
                    "Markdown text is {} bytes; a Markdown node carries at most {MAX_MARKDOWN_BYTES}",
                    markdown.text.len()
                ));
            }
        }
        if let UiNodeData::TextInput(input) = &node.data {
            if input.multiline && input.password {
                return Err("TextInput cannot be both multiline and password".into());
            }
            if input.on_cancel.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err("TextInput on_cancel must be a nonblank handler ID".into());
            }
        }
        if let UiNodeData::ViewRoot(root) = &node.data {
            if node.id != tree.root || node.key.trim().is_empty() {
                return Err("ViewRoot must be the tree root and have a nonblank key".into());
            }
            validate_actions(&root.actions, "ViewRoot")?;
            if root.on_find.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err("ViewRoot on_find must be a nonblank handler ID".into());
            }
        }
        if let UiNodeData::SelectList(list) = &node.data {
            if node.key.trim().is_empty() || !list_keys.insert(node.key.as_str()) {
                return Err("SelectList list keys must be nonblank and unique".into());
            }
            if list.on_selection_change.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err("SelectList on_selection_change must be a nonblank handler ID".into());
            }
            if list.initial_selection.as_ref().is_some_and(|key| key.trim().is_empty()) {
                return Err("SelectList initial_selection must be a nonblank item key".into());
            }
            let mut shortcuts = HashSet::new();
            for (key, action) in &list.shortcuts {
                let valid = egui::Key::ALL.iter().copied().any(|candidate| {
                    !super::list_input::navigation_key(candidate)
                        && !matches!(candidate, egui::Key::Escape | egui::Key::Tab | egui::Key::Enter | egui::Key::Space)
                        && super::super::wasm_pane::canonical_key_name(candidate) == *key
                });
                if !valid || action.trim().is_empty() || !shortcuts.insert(key) {
                    return Err("SelectList shortcuts require distinct unmodified keys and nonblank action IDs".into());
                }
            }
            let mut item_keys = HashSet::new();
            for item in &list.items {
                if item.key.trim().is_empty() {
                    return Err("ListItem requires a nonblank key".into());
                }
                if !item_keys.insert(item.key.as_str()) {
                    return Err(format!("SelectList has duplicate item key {:?}", item.key));
                }
                if item.label.trim().is_empty() {
                    return Err("ListItem requires a nonblank label".into());
                }
                if item.badges.iter().any(|badge| badge.text.trim().is_empty()) {
                    return Err("ListItem badges require nonblank text".into());
                }
                validate_actions(&item.actions, "ListItem")?;
            }
            super::outline::validate(list)?;
        }
    }
    validate_acyclic(&nodes)?;
    let index = super::super::node_ref::TreeIndex::new(tree.root, &tree.nodes);
    if index.nodes.values().any(|node| {
        matches!(node.data, UiNodeData::SelectList(_)) && index.ambiguous.contains(&node.id)
    }) {
        return Err("SelectList identity is ambiguous".into());
    }
    if let UiNodeData::ViewRoot(root) = &nodes[&tree.root].data {
        for action in &root.actions {
            if action.selected_list.as_ref().is_some_and(|key| {
                !index.nodes.values().any(|node| {
                    node.key == *key && matches!(node.data, UiNodeData::SelectList(_))
                })
            })
            {
                return Err("ViewRoot action binding requires a reachable SelectList key".into());
            }
        }
    }
    Ok(())
}

fn validate_actions(actions: &[types::Action], owner: &str) -> Result<(), String> {
    let mut ids = HashSet::new();
    for action in actions {
        if action.selected_list.is_some() && owner != "ViewRoot" {
            return Err("Only ViewRoot actions can use selected_list".into());
        }
        if action.selected_only && owner != "ListItem" {
            return Err("Only ListItem actions can use selected_only".into());
        }
        if action.id.trim().is_empty() || !ids.insert(&action.id) {
            return Err(format!("{owner} action IDs must be nonblank and unique"));
        }
        if action.label.trim().is_empty() || action.label.chars().any(char::is_control) {
            return Err(format!("{owner} action requires a nonblank, single-line label"));
        }
        if action.unavailable_reason.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(format!("{owner} unavailable action requires a nonblank reason"));
        }
    }
    Ok(())
}

enum Visit {
    Active,
    Done,
}

fn validate_acyclic(nodes: &HashMap<u32, &types::IndexedNode>) -> Result<(), String> {
    let mut visited = HashMap::new();
    // Use an explicit stack so validation can walk deep trees without recursion.
    let mut stack = Vec::new();
    for &start in nodes.keys() {
        let Entry::Vacant(entry) = visited.entry(start) else {
            continue;
        };
        entry.insert(Visit::Active);
        stack.push((start, children(&nodes[&start].data).into_owned().into_iter()));
        while let Some((id, edges)) = stack.last_mut() {
            let Some(child) = edges.next() else {
                visited.insert(*id, Visit::Done);
                stack.pop();
                continue;
            };
            match visited.entry(child) {
                Entry::Occupied(entry) if matches!(entry.get(), Visit::Active) => {
                    return Err("ui tree contains a cycle".into());
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(entry) => {
                    entry.insert(Visit::Active);
                    stack.push((child, children(&nodes[&child].data).into_owned().into_iter()));
                }
            }
        }
    }
    Ok(())
}

fn validate_numbers(data: &UiNodeData) -> Result<(), String> {
    fn finite(values: &[f32]) -> Result<(), String> {
        if values.iter().all(|n| n.is_finite()) {
            Ok(())
        } else {
            Err("ui node contains a nonfinite number".into())
        }
    }
    match data {
        UiNodeData::Text(node) => finite(&[node.size.unwrap_or_default()]),
        UiNodeData::Row(node) => finite(&[node.gap]),
        UiNodeData::Column(node) => finite(&[node.gap]),
        UiNodeData::Padding(node) => finite(&[node.top, node.right, node.bottom, node.left]),
        UiNodeData::Space(node) => finite(&[node.size]),
        UiNodeData::Box(node) => finite(&[
            node.radius,
            node.padding_x,
            node.padding_y,
            node.width.unwrap_or_default(),
            node.height.unwrap_or_default(),
            node.stroke.as_ref().map_or(0.0, |stroke| stroke.width),
        ]),
        UiNodeData::ProgressBar(node) => finite(&[node.value, node.max]),
        UiNodeData::Canvas(node) => {
            finite(&[node.width, node.height])?;
            for command in &node.commands {
                use types::CanvasCommand::*;
                match command {
                    Rect(r) => finite(&[r.x, r.y, r.width, r.height, r.radius])?,
                    Circle(c) => finite(&[c.x, c.y, c.radius])?,
                    Line(l) => finite(&[l.x1, l.y1, l.x2, l.y2, l.width])?,
                    Text(t) => finite(&[t.x, t.y, t.size])?,
                    Polyline(line) => {
                        finite(&[line.width])?;
                        line.points.iter().try_for_each(|p| finite(&[p.x, p.y]))?;
                    }
                    Area(area) => {
                        finite(&[area.baseline])?;
                        area.points.iter().try_for_each(|p| finite(&[p.x, p.y]))?;
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
