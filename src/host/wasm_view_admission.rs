use std::collections::{BTreeMap, HashMap, HashSet};

use super::{UiNodeData, UiTree, children, types};

// A 10,000-item Todo measured 50,010 nodes, 10,000 list entries and 5,521,328 JSON bytes.
// These limits leave room for longer labels and JSON escaping.
pub(crate) const MAX_NODES: usize = 65_536;
pub(crate) const MAX_ITEMS: usize = 16_384;
pub(crate) const MAX_UPDATE_ENTRIES: usize = MAX_NODES * 3;
pub(crate) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_TREE_BYTES: usize = 16 * 1024 * 1024;
// A single text, canvas, or other node still has the previous byte ceiling.
const MAX_NODE_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 128;
const MAX_ACTIONS: usize = 32;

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

pub(crate) fn admit(tree: &UiTree) -> Result<(), String> {
    let result = validate(tree);
    if let Err(reason) = &result {
        log::info!("plugin UI tree admission refused: {reason}");
    }
    result
}

fn validate(tree: &UiTree) -> Result<(), String> {
    if tree.nodes.len() > MAX_NODES {
        return Err("ui tree exceeds its node limit".into());
    }
    let nodes: HashMap<_, _> = tree.nodes.iter().map(|node| (node.id, node)).collect();
    if nodes.len() != tree.nodes.len() {
        return Err("ui tree contains duplicate node ids".into());
    }
    if !nodes.contains_key(&tree.root) {
        return Err("ui tree root is not present in its arena".into());
    }
    let mut bytes = 0;
    for node in &tree.nodes {
        let edges = children(&node.data);
        bytes += std::mem::size_of_val(node) + node.key.len() + std::mem::size_of_val(edges);
        let (items, payload_bytes) = payload(&node.data)?;
        bytes += payload_bytes;
        if edges.len().max(items) > MAX_ITEMS {
            return Err("ui node exceeds its item limit".into());
        }
        if payload_bytes > MAX_NODE_PAYLOAD_BYTES || bytes > MAX_TREE_BYTES {
            return Err("ui tree exceeds its byte limit".into());
        }
        if edges.iter().any(|id| !nodes.contains_key(id)) {
            return Err(format!(
                "ui tree node {} references a missing child",
                node.id
            ));
        }
        if let UiNodeData::ViewRoot(root) = &node.data {
            if node.id != tree.root || node.key.trim().is_empty() {
                return Err("ViewRoot must be the tree root and have a nonblank key".into());
            }
            if root.actions.len() > MAX_ACTIONS {
                return Err("ViewRoot exceeds its action limit".into());
            }
            let mut ids = HashSet::new();
            for action in &root.actions {
                if action.id.trim().is_empty() || !ids.insert(&action.id) {
                    return Err("ViewRoot action IDs must be nonblank and unique".into());
                }
                if action.label.trim().is_empty() || action.label.chars().any(char::is_control) {
                    return Err("ViewRoot action requires a nonblank, single-line label".into());
                }
                if action
                    .unavailable_reason
                    .as_deref()
                    .is_some_and(|s| s.trim().is_empty())
                {
                    return Err("ViewRoot unavailable action requires a nonblank reason".into());
                }
            }
        }
    }
    // Account for repeated references as expanded visits, bounding paint work
    // even when multiple parents reference the same subtree.
    let mut visited = HashMap::new();
    for node in &tree.nodes {
        visit(node.id, 1, &nodes, &mut visited)?;
    }
    Ok(())
}

enum Visit {
    Active,
    Done { height: usize, size: usize },
}

fn visit(
    id: u32,
    depth: usize,
    nodes: &HashMap<u32, &types::IndexedNode>,
    visited: &mut HashMap<u32, Visit>,
) -> Result<(usize, usize), String> {
    let depth_error = || "ui tree exceeds its depth limit".to_string();
    if depth > MAX_DEPTH {
        return Err(depth_error());
    }
    match visited.get(&id) {
        Some(Visit::Active) => return Err("ui tree contains a cycle".into()),
        Some(Visit::Done { height, size }) => {
            if depth + height - 1 > MAX_DEPTH {
                return Err(depth_error());
            }
            return Ok((*height, *size));
        }
        None => {}
    }
    visited.insert(id, Visit::Active);
    let mut height = 1;
    let mut size = 1;
    for child in children(&nodes[&id].data) {
        let (child_height, child_size) = visit(*child, depth + 1, nodes, visited)?;
        height = height.max(child_height + 1);
        size += child_size;
        if size > MAX_NODES {
            return Err("ui tree exceeds its expanded node limit".into());
        }
    }
    visited.insert(id, Visit::Done { height, size });
    Ok((height, size))
}

fn payload(data: &UiNodeData) -> Result<(usize, usize), String> {
    fn optional(value: &Option<String>) -> usize {
        value.as_ref().map_or(0, String::len)
    }
    fn finite(values: &[f32]) -> Result<(), String> {
        if values.iter().all(|n| n.is_finite()) {
            Ok(())
        } else {
            Err("ui node contains a nonfinite number".into())
        }
    }
    Ok(match data {
        UiNodeData::ViewRoot(root) => (
            root.actions.len(),
            optional(&root.title)
                + optional(&root.subtitle)
                + root
                    .actions
                    .iter()
                    .map(|action| {
                        action.id.len() + action.label.len() + optional(&action.unavailable_reason)
                    })
                    .sum::<usize>(),
        ),
        UiNodeData::Text(node) => {
            finite(&[node.size.unwrap_or_default()])?;
            (0, node.text.len())
        }
        UiNodeData::Button(node) => (0, node.label.len() + node.on_click.len()),
        UiNodeData::TextInput(node) => (
            0,
            node.value.len() + node.placeholder.len() + node.on_change.len() + node.on_submit.len(),
        ),
        UiNodeData::Row(node) => {
            finite(&[node.gap])?;
            (0, 0)
        }
        UiNodeData::Column(node) => {
            finite(&[node.gap])?;
            (0, 0)
        }
        UiNodeData::Padding(node) => {
            finite(&[node.top, node.right, node.bottom, node.left])?;
            (0, 0)
        }
        UiNodeData::Space(node) => {
            finite(&[node.size])?;
            (0, 0)
        }
        UiNodeData::ProgressBar(node) => {
            finite(&[node.value, node.max])?;
            (0, optional(&node.label))
        }
        UiNodeData::Badge(node) => (0, node.text.len()),
        UiNodeData::Spinner(node) => (0, node.label.len()),
        UiNodeData::SurfaceHeader(node) => (0, node.title.len() + node.subtitle.len()),
        UiNodeData::FooterKeys(node) => {
            let mut items = node.entries.len();
            let mut bytes = std::mem::size_of_val(node.entries.as_slice());
            for entry in &node.entries {
                items = items.max(entry.keys.len());
                bytes += entry.description.len()
                    + std::mem::size_of_val(entry.keys.as_slice())
                    + entry.keys.iter().map(String::len).sum::<usize>();
            }
            (items, bytes)
        }
        UiNodeData::ListItem(node) => (0, optional(&node.on_select)),
        UiNodeData::Table(node) => (
            node.columns.len(),
            node.columns.iter().map(String::len).sum(),
        ),
        UiNodeData::TableRow(node) => (
            node.cells.len(),
            optional(&node.on_select) + node.cells.iter().map(String::len).sum::<usize>(),
        ),
        UiNodeData::Canvas(node) => {
            finite(&[node.width, node.height])?;
            if node.commands.len() > MAX_ITEMS {
                return Err("canvas exceeds its command limit".into());
            }
            let mut bytes = std::mem::size_of_val(node.commands.as_slice());
            for command in &node.commands {
                use types::CanvasCommand::*;
                match command {
                    Rect(r) => finite(&[r.x, r.y, r.width, r.height, r.radius])?,
                    Circle(c) => finite(&[c.x, c.y, c.radius])?,
                    Line(l) => finite(&[l.x1, l.y1, l.x2, l.y2, l.width])?,
                    Text(t) => {
                        finite(&[t.x, t.y, t.size])?;
                        bytes += t.text.len();
                    }
                }
            }
            (node.commands.len(), bytes)
        }
        _ => (0, 0),
    })
}
