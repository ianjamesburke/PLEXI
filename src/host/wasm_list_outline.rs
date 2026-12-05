//! Keyed outlines (stint 1994). A keyed list travels flat: each item may name
//! the key of its parent and of its group. The host rebuilds the tree, owns
//! fold state by key, and decides which rows are visible. Every consumer
//! (painting, keys, pane state, node clicks) reads the same [`Outline`].

use std::collections::{HashMap, HashSet};

use super::types::SelectList;

/// What a fold toggle names: an item or a group header, by its key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FoldKey {
    Item(String),
    Group(String),
}

/// Host-owned fold state of one list. A key takes its declared `folded` the
/// first time it appears; after that only the host changes it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Folds(HashMap<FoldKey, bool>);

impl Folds {
    /// Record the declared state of every key seen for the first time, and
    /// forget keys the list no longer has.
    pub fn observe(&mut self, list: &SelectList) {
        let present: HashSet<FoldKey> = list
            .items
            .iter()
            .map(|item| FoldKey::Item(item.key.clone()))
            .chain(
                list.groups
                    .iter()
                    .map(|group| FoldKey::Group(group.key.clone())),
            )
            .collect();
        self.0.retain(|key, _| present.contains(key));
        for item in &list.items {
            self.0
                .entry(FoldKey::Item(item.key.clone()))
                .or_insert(item.folded);
        }
        for group in &list.groups {
            self.0
                .entry(FoldKey::Group(group.key.clone()))
                .or_insert(group.folded);
        }
    }

    pub fn set(&mut self, key: FoldKey, folded: bool) {
        self.0.insert(key, folded);
    }

    fn get(&self, key: FoldKey, declared: bool) -> bool {
        self.0.get(&key).copied().unwrap_or(declared)
    }
}

/// One row in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Group(usize),
    Item(usize),
}

/// The tree a keyed list declares, with fold state applied. Indices are
/// positions in `SelectList::items` and `SelectList::groups`.
pub(crate) struct Outline {
    order: Vec<Row>,
    parent: Vec<Option<usize>>,
    depth: Vec<usize>,
    children: Vec<Vec<usize>>,
    group: Vec<Option<usize>>,
    folded: Vec<bool>,
    hidden: Vec<bool>,
    descendants: Vec<usize>,
    group_folded: Vec<bool>,
    group_count: Vec<usize>,
}

impl Outline {
    /// Build from an admitted list (see [`validate`]). An unknown parent is
    /// treated as top level and a cycle is cut, so a list that slipped past
    /// admission still paints without looping.
    pub fn new(list: &SelectList, folds: &Folds) -> Self {
        let len = list.items.len();
        let index: HashMap<&str, usize> = list
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.key.as_str(), index))
            .collect();
        let groups: HashMap<&str, usize> = list
            .groups
            .iter()
            .enumerate()
            .map(|(index, group)| (group.key.as_str(), index))
            .collect();
        let parent: Vec<Option<usize>> = list
            .items
            .iter()
            .map(|item| {
                item.parent
                    .as_deref()
                    .and_then(|key| index.get(key).copied())
            })
            .collect();
        let mut children = vec![Vec::new(); len];
        for (child, parent) in parent.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(child);
            }
        }
        let folded: Vec<bool> = list
            .items
            .iter()
            .map(|item| folds.get(FoldKey::Item(item.key.clone()), item.folded))
            .collect();
        let group_folded: Vec<bool> = list
            .groups
            .iter()
            .map(|group| folds.get(FoldKey::Group(group.key.clone()), group.folded))
            .collect();
        let sections: Vec<Option<usize>> = if list.groups.is_empty() {
            vec![None]
        } else {
            (0..list.groups.len()).map(Some).collect()
        };
        let roots: Vec<Vec<usize>> = sections
            .iter()
            .map(|section| {
                (0..len)
                    .filter(|&item| {
                        parent[item].is_none()
                            && list.items[item]
                                .group
                                .as_deref()
                                .and_then(|key| groups.get(key).copied())
                                == *section
                    })
                    .collect()
            })
            .collect();
        let mut outline = Self {
            order: Vec::with_capacity(len + list.groups.len()),
            parent,
            depth: vec![0; len],
            children,
            group: vec![None; len],
            folded,
            hidden: vec![false; len],
            descendants: vec![0; len],
            group_folded,
            group_count: vec![0; list.groups.len()],
        };
        let mut visited = vec![false; len];
        for (section, roots) in sections.into_iter().zip(roots) {
            if let Some(group) = section {
                outline.order.push(Row::Group(group));
            }
            let section_hidden = section.is_some_and(|group| outline.group_folded[group]);
            // Explicit stack: an outline may be deep, and a paint pass must
            // never recurse once per level.
            let mut stack: Vec<(usize, usize, bool)> = roots
                .into_iter()
                .rev()
                .map(|root| (root, 0, section_hidden))
                .collect();
            while let Some((item, depth, hidden)) = stack.pop() {
                if std::mem::replace(&mut visited[item], true) {
                    continue;
                }
                outline.order.push(Row::Item(item));
                outline.depth[item] = depth;
                outline.group[item] = section;
                outline.hidden[item] = hidden;
                if let (Some(group), 0) = (section, depth) {
                    outline.group_count[group] += 1;
                }
                let below = hidden || outline.folded[item];
                for &child in outline.children[item].iter().rev() {
                    stack.push((child, depth + 1, below));
                }
            }
        }
        // Pre-order: a row's descendants follow it, so one reverse pass
        // totals every subtree.
        for row in outline.order.iter().rev() {
            if let Row::Item(item) = *row {
                if let Some(parent) = outline.parent[item] {
                    outline.descendants[parent] += outline.descendants[item] + 1;
                }
            }
        }
        outline
    }

    /// Every row in display order, hidden ones included.
    pub fn order(&self) -> &[Row] {
        &self.order
    }

    /// The rows a viewer sees: every group header and every unhidden item.
    pub fn visible_rows(&self) -> impl Iterator<Item = Row> + '_ {
        self.order.iter().copied().filter(|row| match row {
            Row::Group(_) => true,
            Row::Item(item) => !self.hidden[*item],
        })
    }

    /// Visible items in display order: what keyboard movement walks.
    pub fn visible_items(&self) -> Vec<usize> {
        self.visible_rows()
            .filter_map(|row| match row {
                Row::Item(item) => Some(item),
                Row::Group(_) => None,
            })
            .collect()
    }

    pub fn is_nested(&self) -> bool {
        !self.group_count.is_empty() || self.children.iter().any(|kids| !kids.is_empty())
    }

    pub fn hidden(&self, item: usize) -> bool {
        self.hidden[item]
    }

    pub fn depth(&self, item: usize) -> usize {
        self.depth[item]
    }

    pub fn parent(&self, item: usize) -> Option<usize> {
        self.parent[item]
    }

    pub fn first_child(&self, item: usize) -> Option<usize> {
        self.children[item].first().copied()
    }

    pub fn group(&self, item: usize) -> Option<usize> {
        self.group[item]
    }

    /// `Some(folded)` for an item with children; `None` for a leaf.
    pub fn folded(&self, item: usize) -> Option<bool> {
        (!self.children[item].is_empty()).then_some(self.folded[item])
    }

    /// How many rows a folded parent hides; zero when it is open or a leaf.
    pub fn hides(&self, item: usize) -> usize {
        if self.folded(item) == Some(true) {
            self.descendants[item]
        } else {
            0
        }
    }

    pub fn group_folded(&self, group: usize) -> bool {
        self.group_folded[group]
    }

    /// Items that belong directly to the group (no parent). Nested rows are
    /// counted by their parent's own folded badge.
    pub fn group_count(&self, group: usize) -> usize {
        self.group_count[group]
    }

    /// `item` if it is visible, else its nearest visible ancestor. `None`
    /// when a folded group hides the whole chain.
    pub fn nearest_visible(&self, item: usize) -> Option<usize> {
        let mut at = Some(item);
        while let Some(item) = at {
            if !self.hidden[item] {
                return Some(item);
            }
            at = self.parent[item];
        }
        None
    }
}

/// Admission rules for an outline. Every refusal names the key at fault.
pub(crate) fn validate(list: &SelectList) -> Result<(), String> {
    let mut group_keys = HashSet::new();
    for group in &list.groups {
        if group.key.trim().is_empty() {
            return Err("ListGroup requires a nonblank key".into());
        }
        if !group_keys.insert(group.key.as_str()) {
            return Err(format!(
                "SelectList has duplicate group key {:?}",
                group.key
            ));
        }
        if group.label.trim().is_empty() {
            return Err(format!(
                "ListGroup {:?} requires a nonblank label",
                group.key
            ));
        }
    }
    let items: HashMap<&str, &super::types::ListItem> = list
        .items
        .iter()
        .map(|item| (item.key.as_str(), item))
        .collect();
    for item in &list.items {
        match (&item.group, list.groups.is_empty()) {
            (Some(group), true) => {
                return Err(format!(
                    "ListItem {:?} names group {group:?}, but the list declares no groups",
                    item.key
                ));
            }
            (Some(group), false) if !group_keys.contains(group.as_str()) => {
                return Err(format!(
                    "ListItem {:?} names unknown group {group:?}",
                    item.key
                ));
            }
            (None, false) => {
                return Err(format!(
                    "ListItem {:?} needs a group: the list declares groups",
                    item.key
                ));
            }
            _ => {}
        }
        if let Some(parent) = &item.parent {
            let Some(parent_item) = items.get(parent.as_str()) else {
                return Err(format!(
                    "ListItem {:?} names unknown parent {parent:?}",
                    item.key
                ));
            };
            if parent_item.group != item.group {
                return Err(format!(
                    "ListItem {:?} is in group {:?} but its parent {parent:?} is in {:?}",
                    item.key, item.group, parent_item.group
                ));
            }
        }
    }
    // Every chain ends at a root or at an item already proven to; a chain
    // that revisits its own path is a cycle.
    let mut rooted: HashSet<&str> = HashSet::new();
    for item in &list.items {
        let mut path = Vec::new();
        let mut on_path = HashSet::new();
        let mut at = Some(item.key.as_str());
        while let Some(key) = at {
            if rooted.contains(key) {
                break;
            }
            if !on_path.insert(key) {
                return Err(format!("ListItem {key:?} is its own ancestor"));
            }
            path.push(key);
            at = items[key].parent.as_deref();
        }
        rooted.extend(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::types::{ListGroup, ListItem};
    use super::*;

    fn list(items: &[(&str, Option<&str>, bool)]) -> SelectList {
        SelectList {
            items: items
                .iter()
                .map(|(key, parent, folded)| ListItem {
                    key: (*key).into(),
                    label: format!("Task {key}"),
                    detail: None,
                    actions: Vec::new(),
                    status: None,
                    badges: Vec::new(),
                    parent: parent.map(Into::into),
                    group: None,
                    folded: *folded,
                })
                .collect(),
            groups: Vec::new(),
            initial_selection: None,
            on_selection_change: None,
            shortcuts: Vec::new(),
        }
    }

    #[test]
    fn children_follow_their_parent_in_declared_order_whatever_the_wire_order() {
        let list = list(&[
            ("a1x", Some("a1"), false),
            ("b", None, false),
            ("a1", Some("a"), false),
            ("a", None, false),
        ]);
        let mut folds = Folds::default();
        folds.observe(&list);
        let outline = Outline::new(&list, &folds);
        let keys: Vec<_> = outline
            .visible_items()
            .into_iter()
            .map(|i| list.items[i].key.as_str())
            .collect();
        assert_eq!(keys, ["b", "a", "a1", "a1x"]);
        assert_eq!(outline.depth(0), 2);
    }

    #[test]
    fn declared_fold_applies_once_and_host_state_wins_after() {
        let mut declared = list(&[("a", None, true), ("a1", Some("a"), false)]);
        let mut folds = Folds::default();
        folds.observe(&declared);
        assert!(Outline::new(&declared, &folds).hidden(1));
        folds.set(FoldKey::Item("a".into()), false);
        declared.items[0].folded = true;
        folds.observe(&declared);
        assert!(
            !Outline::new(&declared, &folds).hidden(1),
            "a refresh never refolds"
        );
        assert_eq!(Outline::new(&declared, &folds).folded(0), Some(false));
        assert_eq!(Outline::new(&declared, &folds).folded(1), None);
    }

    #[test]
    fn a_folded_group_hides_its_rows_but_not_its_header() {
        let mut grouped = list(&[("a", None, false), ("a1", Some("a"), false)]);
        for item in &mut grouped.items {
            item.group = Some("backlog".into());
        }
        grouped.groups = vec![ListGroup {
            key: "backlog".into(),
            label: "Backlog".into(),
            folded: true,
        }];
        let mut folds = Folds::default();
        folds.observe(&grouped);
        let outline = Outline::new(&grouped, &folds);
        assert_eq!(outline.visible_rows().collect::<Vec<_>>(), [Row::Group(0)]);
        assert_eq!(
            outline.group_count(0),
            1,
            "a nested row is its parent's, not the group's"
        );
        assert_eq!(outline.nearest_visible(1), None);
    }
}
