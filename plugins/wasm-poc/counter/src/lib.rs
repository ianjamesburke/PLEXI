// Counter — typed-node interaction POC for the Plexi WASM runtime.

wit_bindgen::generate!({
    world: "plexi-plugin",
    path: "wit/world.wit",
});

use exports::plexi::platform::lifecycle::Guest;
use plexi::platform::host_log;
use plexi::platform::types::{
    Action, Alignment, BadgeColor, BadgeNode, ButtonNode, ButtonStyle, ColumnNode, Effect, FooterKeyEntry, FooterKeysNode, IndexedNode,
    InputEvent,
    Justify, ListBadge, ListGroup, ListItem, MarkdownNode, RowNode, ScrollNode, SelectList, StateSnapshot, TextInputNode,
    TextNode, TextTone, UiNodeData, UiTree, ViewRoot,
};

const INCREMENT_HANDLER: &str = "increment";

struct Counter {
    /// `task-outline` mode: the outline alone, every item open, no actions.
    task_outline: bool,
    /// `task-board` mode: the Stint board layout with a detail region.
    task_board: bool,
    /// `task-board-short` mode: `task-board` with one parent and one child per group.
    board_short: bool,
    /// What the `task-board` text filter holds; the host sends every edit back.
    board_filter: String,
    /// Selection changes the host delivered (keyed outline modes).
    changes: u32,
    count: u32,
    next_id: u32,
    recovery: bool,
    bad_view: Option<&'static str>,
    list_mode: Option<String>,
    selected_key: String,
    activation: String,
    activated_list: String,
    /// `multiline` mode: the editor's draft, `None` in every other mode.
    body: Option<String>,
    submitted: String,
    /// `chips` mode: the chips that are on, `None` in every other mode.
    chips: Option<Vec<&'static str>>,
    markdown: bool,
    task_rows: bool,
    /// `keyboard` mode, `None` in every other mode. The filter is `board_filter`.
    keyboard: Option<KeyboardMode>,
    /// `keyboard search`: whether the filter field is open.
    searching: bool,
    cancels: u32,
    finds: u32,
    /// Every action and key event the `keyboard` view received.
    events: Vec<String>,
}

/// The `keyboard` views node-click-probe also shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyboardMode {
    /// An autofocus field with on_cancel, on_find and a footer.
    Full,
    /// The same view without on_cancel, on_find or the footer.
    Plain,
    /// The Stint board's shape: the field exists only while searching, find
    /// opens it empty and cancel closes it.
    Search,
}

const CHIPS: [&str; 3] = ["Running", "Ready", "Blocked"];

/// `markdown` mode: a Stint task body, the same text node-click-probe shows.
const TASK_BODY: &str = r#"## Scope

- A `Markdown(text)` component in both SDKs and a matching WIT node, drawn through the host's shared markdown style so every plugin that shows a task body gets the same rendering.
- Inert by construction: see [the spec](https://plexiapp.com/docs) and ![diagram](file:///etc/hosts), drawn as text.

## Done When

1. A test written first proves an image and a link open nothing.
2. Oversized input is refused at admission.

- [x] Python fixture
- [ ] Native fixture

```sh
plexi pane state 3
```
"#;

/// `task-rows` mode: an outline-style task list, the same rows node-click-probe
/// shows. Each row is a status tone, a label and trailing badges.
const TASK_ROWS: [(&str, &str, BadgeColor, &[(&str, BadgeColor)]); 4] = [
    ("1994", "Keyed lists nest: child rows, group headers, host-owned folding", BadgeColor::Accent,
     &[("frees 3", BadgeColor::Neutral), ("2h 10m", BadgeColor::Neutral), ("p2", BadgeColor::Warning), ("L", BadgeColor::Accent)]),
    ("1993", "Keyed list rows show a status mark and trailing badges", BadgeColor::Success,
     &[("1h 5m", BadgeColor::Neutral), ("p2", BadgeColor::Warning), ("M", BadgeColor::Accent)]),
    ("1996", "ViewRoot detail region", BadgeColor::Danger,
     &[("blocked", BadgeColor::Danger), ("p1", BadgeColor::Danger)]),
    ("2001", "Stale SDK multiline test", BadgeColor::Neutral, &[("p3", BadgeColor::Neutral)]),
];

impl Counter {
    fn new() -> Self {
        Counter {
            count: 0,
            next_id: 0,
            recovery: false,
            bad_view: None,
            list_mode: None,
            selected_key: "a".into(),
            activation: String::new(),
            activated_list: String::new(),
            body: None,
            submitted: String::new(),
            chips: None,
            markdown: false,
            task_rows: false,
            task_outline: false,
            task_board: false,
            board_short: false,
            board_filter: String::new(),
            changes: 0,
            keyboard: None,
            searching: false,
            cancels: 0,
            finds: 0,
            events: Vec::new(),
        }
    }

    fn node(&mut self, key: &str, data: UiNodeData) -> IndexedNode {
        let id = self.next_id;
        self.next_id += 1;
        IndexedNode {
            id,
            key: key.to_string(),
            data,
        }
    }

    fn handle(&mut self, event: InputEvent) -> Vec<Effect> {
        if self.keyboard.is_some() {
            match event {
                InputEvent::UiValueChange(change) if change.handler_id == "filter" => self.board_filter = change.value,
                InputEvent::UiAction(action) => {
                    match action.handler_id.as_str() {
                        "cancel" => self.cancels += 1,
                        "find" => self.finds += 1,
                        _ => {}
                    }
                    if self.keyboard == Some(KeyboardMode::Search) {
                        match action.handler_id.as_str() {
                            "cancel" => self.searching = false,
                            "find" => {
                                self.searching = true;
                                self.board_filter.clear();
                            }
                            _ => {}
                        }
                    }
                    self.events.push(format!("a:{}", action.handler_id));
                }
                InputEvent::Key(key) if key.pressed => self.events.push(format!("k:{}", key.key)),
                _ => {}
            }
            return vec![];
        }
        if let Some(on) = self.chips.as_mut() {
            if let InputEvent::UiAction(action) = event {
                if let Some(chip) = CHIPS.iter().find(|chip| action.handler_id == format!("chip:{chip}")) {
                    match on.iter().position(|c| c == chip) {
                        Some(at) => drop(on.remove(at)),
                        None => on.push(chip),
                    }
                }
            }
            return vec![];
        }
        if self.task_board {
            if let InputEvent::UiValueChange(change) = event {
                if change.handler_id == "filter" {
                    self.board_filter = change.value;
                }
            }
            return vec![];
        }
        if let Some(body) = self.body.as_mut() {
            match event {
                InputEvent::UiValueChange(change) if change.handler_id == "body" => *body = change.value,
                InputEvent::UiAction(action) if action.handler_id == "commit" => self.submitted = body.clone(),
                _ => {}
            }
            return vec![];
        }
        if self.list_mode.is_some() {
            match event {
                InputEvent::UiValueChange(change) if change.handler_id == "selection" => {
                    if self.list_mode.as_deref() == Some("remove-on-select") && change.value == "b" {
                        self.list_mode = Some("remove".into());
                    }
                    self.selected_key = change.value;
                    self.changes += 1;
                }
                InputEvent::UiAction(event) if matches!(event.node_key.as_deref(), Some("grants" | "other-grants"))
                    && matches!(event.action_id.as_deref(), Some("open" | "shortcut" | "bound-open"))
                    && event.action_id.as_deref() == Some(event.handler_id.as_str())
                    && event.args.is_empty() =>
                {
                    if let Some(key) = event.item_key {
                        self.activation.push('/');
                        self.activation.push_str(&key);
                        self.activated_list = event.node_key.unwrap_or_default();
                    }
                }
                InputEvent::Key(key) if key.pressed && self.list_mode.as_deref().is_some_and(|mode| mode.starts_with("outline")) => {
                    match key.key.as_str() {
                        "s" => self.list_mode = Some("outline-reorder".into()),
                        "d" => self.list_mode = Some("outline-remove".into()),
                        "m" => self.list_mode = Some("outline-duplicate".into()),
                        "enter" | "space" | "up" | "down" | "left" | "right" | "h" | "l" => {
                            self.activation = "unexpected raw key".into()
                        }
                        _ => {}
                    }
                }
                InputEvent::Key(key) if key.pressed => match key.key.as_str() {
                    "s" => self.list_mode = Some("reorder".into()),
                    "d" => self.list_mode = Some("remove".into()),
                    "m" => self.list_mode = Some("duplicate".into()),
                    "p" => self.list_mode = Some("reparent".into()),
                    "enter" | "space" | "up" | "down" => self.activation = "unexpected raw key".into(),
                    _ => {}
                },
                _ => {}
            }
            return vec![];
        }
        match event {
            InputEvent::UiAction(action)
                if self.recovery
                    && action.node_key.as_deref() == Some("recovery")
                    && action.action_id.as_deref() == Some("restore")
                    && action.item_key.is_none()
                    && action.args.is_empty() =>
            {
                self.count += 1;
                vec![]
            }
            InputEvent::Key(key) if self.recovery && key.pressed => {
                if matches!(key.key.as_str(), "enter" | "space") {
                    self.count += 100;
                }
                self.bad_view = match key.key.as_str() {
                    "m" => Some("malformed"),
                    "o" => Some("oversized"),
                    _ => None,
                };
                vec![]
            }
            InputEvent::UiAction(action) if action.handler_id == INCREMENT_HANDLER => {
                self.count += 1;
                vec![]
            }
            _ => vec![],
        }
    }

    fn list_tree(&mut self, mode: &str) -> UiTree {
        self.next_id = 0;
        let keys: Vec<String> = match mode {
            "reorder" => ["c", "a", "b"].map(str::to_owned).to_vec(),
            "remove" => ["a", "c"].map(str::to_owned).to_vec(),
            "duplicate" => ["a", "a"].map(str::to_owned).to_vec(),
            "empty" => vec![],
            "large" => (0..4000).map(|index| format!("{index:04}")).collect(),
            _ => ["a", "b", "c"].map(str::to_owned).to_vec(),
        };
        let mut summary = vec![format!("Selection: {}", self.selected_key), format!("Activations: {}", self.activation), format!("Inventory: {mode}")];
        if !self.activated_list.is_empty() {
            summary.push(format!("Activated list: {}", self.activated_list));
        }
        let mut nodes = summary
            .into_iter().enumerate().map(|(index, text)| {
                self.node(&format!("summary/{index}"), UiNodeData::Text(TextNode {
                    monospace: false,
                    text, tone: Some(TextTone::Body), size: None, bold: false,
                    color: None, truncate: false, align: Alignment::Start,
                }))
            }).collect::<Vec<_>>();
        nodes.push(self.node("grants", UiNodeData::SelectList(SelectList {
            items: keys.into_iter().map(|key| ListItem {
                label: format!("Grant {key}"), detail: Some(format!("Workspace permission {key}")),
                key, actions: vec![Action {
                    id: "open".into(), label: "Open entry".into(), unavailable_reason: None,
                    selected_list: None, selected_only: mode == "selected-only",
                }],
                status: None, badges: Vec::new(), parent: None, group: None, folded: false,
            }).collect(),
            groups: Vec::new(),
            initial_selection: Some(if mode == "large" { "0000" } else { "a" }.into()),
            on_selection_change: Some("selection".into()),
            shortcuts: vec![("x".into(), "shortcut".into())],
        })));
        let mut body: Vec<_> = nodes.iter().map(|node| node.id).collect();
        if mode == "reparent" {
            let grants = body.pop().expect("keyed list appended last");
            let wrapper = self.node("wrapper", UiNodeData::Column(ColumnNode {
                children: vec![grants], gap: 0.0, align: Alignment::Start,
                justify: Justify::Start, grow: false,
            }));
            body.push(wrapper.id);
            nodes.push(wrapper);
            let other = self.node("other-grants", UiNodeData::SelectList(SelectList {
                items: vec![ListItem {
                    key: "a".into(), label: "Other grant a".into(), detail: None,
                    actions: vec![Action {
                        id: "open".into(), label: "Open entry".into(), unavailable_reason: None,
                        selected_list: None, selected_only: false,
                    }],
                    status: None, badges: Vec::new(), parent: None, group: None, folded: false,
                }],
                groups: Vec::new(),
                initial_selection: None, on_selection_change: Some("selection".into()),
                shortcuts: vec![],
            }));
            body.push(other.id);
            nodes.push(other);
        }
        let root = self.node("keyed-list", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Permission inventory".into()), subtitle: None,
            body, detail: Vec::new(),
            actions: if mode == "bound-open" { vec![Action {
                id: "bound-open".into(), label: "Open selection".into(),
                unavailable_reason: None, selected_list: Some("grants".into()), selected_only: false,
            }] } else { vec![] },
            on_find: None,
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn recovery_tree(&mut self) -> UiTree {
        self.next_id = 0;
        let mut text = vec![format!("Restored: {}", self.count)];
        text.extend((1..=24).map(|n| format!("Deleted project notes {n:02}")));
        if self.bad_view == Some("oversized") {
            text[0] = "x".repeat(5 * 1024 * 1024);
        }
        let mut nodes = text.into_iter().enumerate().map(|(i, text)| {
            self.node(&format!("recovery/{i}"), UiNodeData::Text(TextNode {
                monospace: false,
                text,
                tone: Some(TextTone::Body),
                size: Some(13.0),
                bold: false,
                color: None,
                truncate: false,
                align: Alignment::Start,
            }))
        }).collect::<Vec<_>>();
        let root = self.node("recovery", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Recently deleted".into()),
            subtitle: Some("Review before restoring".into()),
            body: nodes.iter().map(|node| node.id).collect(),
            detail: Vec::new(),
            actions: vec![Action {
                id: "restore".into(),
                label: if self.bad_view == Some("malformed") { " ".into() } else { "Restore".into() },
                unavailable_reason: None,
                selected_list: None,
                selected_only: false,
            }],
            on_find: None,
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn text(&mut self, key: &str, text: String) -> IndexedNode {
        self.node(key, UiNodeData::Text(TextNode {
            monospace: false,
            tone: None, text, size: None, bold: false, color: None, truncate: false,
            align: Alignment::Start,
        }))
    }

    fn multiline_tree(&mut self, body: String) -> UiTree {
        self.next_id = 0;
        let mut nodes = vec![
            self.text("body-label", format!("Body: {}", body.replace('\n', "|"))),
            self.text("submitted", format!("Submitted: {}", self.submitted.replace('\n', "|"))),
            self.node("body", UiNodeData::TextInput(TextInputNode {
                value: body, placeholder: "Write a note".into(), on_change: "body".into(),
                on_submit: "commit".into(), password: false, autofocus: false, multiline: true,
                on_cancel: None,
            })),
        ];
        let root = self.node("root", UiNodeData::Column(ColumnNode {
            children: nodes.iter().map(|node| node.id).collect(), gap: 10.0,
            align: Alignment::Start, justify: Justify::Start, grow: true,
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn chips_tree(&mut self, on: Vec<&'static str>) -> UiTree {
        self.next_id = 0;
        let on: Vec<&'static str> = CHIPS.iter().copied().filter(|chip| on.contains(chip)).collect();
        let label = self.text("chips-label", format!("Chips: {}", on.join(",")));
        let mut nodes = vec![label];
        let buttons: Vec<IndexedNode> = CHIPS
            .iter()
            .map(|chip| {
                self.node(chip, UiNodeData::Button(ButtonNode {
                    label: (*chip).into(),
                    on_click: format!("chip:{chip}"),
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    selected: on.contains(chip),
                }))
            })
            .collect();
        let row = self.node("chips", UiNodeData::Row(RowNode {
            children: buttons.iter().map(|node| node.id).collect(), gap: 8.0,
            align: Alignment::Center, justify: Justify::Start, grow: false,
        }));
        let row_id = row.id;
        nodes.extend(buttons);
        nodes.push(row);
        let root = self.node("root", UiNodeData::Column(ColumnNode {
            children: vec![nodes[0].id, row_id], gap: 10.0,
            align: Alignment::Start, justify: Justify::Start, grow: true,
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    /// `keyed-list outline`: the outline node-click-probe shows, flattened
    /// the way the WIT carries it (parent and group keys per item).
    fn outline_tree(&mut self, mode: &str) -> UiTree {
        self.next_id = 0;
        // (key, parent, group, declared folded)
        let mut rows: Vec<(&str, Option<&str>, &str, bool)> = vec![
            ("a", None, "running", false),
            ("a1", Some("a"), "running", false),
            ("a1x", Some("a1"), "running", false),
            ("a2", Some("a"), "running", false),
            ("b", None, "running", true),
            ("b1", Some("b"), "running", false),
            ("c", None, "next", false),
            ("d", None, "next", false),
            ("e", None, "backlog", false),
        ];
        let mut groups = vec![("running", "Running", false), ("next", "Up next", false), ("backlog", "Backlog", true)];
        match mode {
            // Siblings keep declared order, so reversing the wire reverses
            // every level, as the Python fixture's reorder does.
            "outline-reorder" => {
                rows.reverse();
                groups.swap(0, 1);
            }
            "outline-remove" => rows.retain(|(key, ..)| !matches!(*key, "a2" | "d")),
            "outline-duplicate" => rows.insert(7, ("a1x", Some("c"), "next", false)),
            "outline-empty" => rows.clear(),
            _ => {}
        }
        let summary = [
            format!("Selection: {}", self.selected_key),
            format!("Changes: {}", self.changes),
            format!("Activations: {}", self.activation),
            format!("Inventory: {mode}"),
        ];
        let mut nodes: Vec<_> = summary.into_iter().enumerate().map(|(index, text)| {
            self.node(&format!("summary/{index}"), UiNodeData::Text(TextNode {
                monospace: false,
                text, tone: Some(TextTone::Body), size: None, bold: false,
                color: None, truncate: false, align: Alignment::Start,
            }))
        }).collect();
        let items = rows.into_iter().map(|(key, parent, group, folded)| ListItem {
            key: key.into(),
            label: if mode == "outline-duplicate" && parent == Some("c") {
                "Task C copy".into()
            } else {
                format!("Task {}", key.to_uppercase().replacen("X", "x", 1))
            },
            detail: None,
            actions: vec![Action {
                id: "open".into(), label: "Open".into(), unavailable_reason: None,
                selected_list: None, selected_only: false,
            }],
            status: (key == "a").then_some(BadgeColor::Accent),
            badges: if matches!(key, "a" | "c") {
                vec![ListBadge { text: "p2".into(), color: BadgeColor::Warning }]
            } else {
                Vec::new()
            },
            parent: parent.map(Into::into),
            group: Some(group.into()),
            folded,
        }).collect();
        nodes.push(self.node("grants", UiNodeData::SelectList(SelectList {
            items,
            groups: groups.into_iter().map(|(key, label, folded)| ListGroup {
                key: key.into(), label: label.into(), folded,
            }).collect(),
            initial_selection: Some("a".into()),
            on_selection_change: Some("selection".into()),
            shortcuts: Vec::new(),
        })));
        let body = nodes.iter().map(|node| node.id).collect();
        let root = self.node("keyed-list", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Task outline".into()), subtitle: None, body, detail: Vec::new(), actions: Vec::new(),
            on_find: None,
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn task_rows_tree(&mut self) -> UiTree {
        self.next_id = 0;
        let items = TASK_ROWS.iter().map(|(key, label, status, badges)| ListItem {
            key: (*key).into(), label: (*label).into(), detail: None, actions: vec![],
            status: Some(*status),
            badges: badges.iter().map(|(text, color)| ListBadge { text: (*text).into(), color: *color }).collect(),
            parent: None, group: None, folded: false,
        }).collect();
        let list = self.node("tasks", UiNodeData::SelectList(SelectList {
            items, groups: Vec::new(), initial_selection: Some("1993".into()), on_selection_change: None, shortcuts: vec![],
        }));
        let root = self.node("root", UiNodeData::Column(ColumnNode {
            children: vec![list.id], gap: 10.0,
            align: Alignment::Stretch, justify: Justify::Start, grow: true,
        }));
        let root_id = root.id;
        UiTree { root: root_id, nodes: vec![list, root] }
    }

    fn markdown_tree(&mut self) -> UiTree {
        self.next_id = 0;
        let body = self.node("task-body", UiNodeData::Markdown(MarkdownNode { text: TASK_BODY.into() }));
        let scroll = self.node("task-scroll", UiNodeData::Scroll(ScrollNode { child: body.id, horizontal: false }));
        let root = self.node("root", UiNodeData::Column(ColumnNode {
            children: vec![scroll.id], gap: 10.0,
            align: Alignment::Stretch, justify: Justify::Start, grow: true,
        }));
        let root_id = root.id;
        UiTree { root: root_id, nodes: vec![body, scroll, root] }
    }

    /// `task-board`: filter chips, a filter field and a long nested keyed list
    /// in the body, one task in `detail`; the view node-click-probe shows.
    fn task_board_tree(&mut self) -> UiTree {
        const STATUS: [BadgeColor; 5] = [
            BadgeColor::Accent, BadgeColor::Success, BadgeColor::Danger, BadgeColor::Warning, BadgeColor::Neutral,
        ];
        const GROUPS: [(&str, &str); 3] = [("running", "Running"), ("next", "Up next"), ("backlog", "Backlog")];
        self.next_id = 0;
        let (parents, kids) = if self.board_short { (1usize, 1usize) } else { (14, 3) };
        let mut items = Vec::new();
        for (g, (group, _)) in GROUPS.iter().enumerate() {
            for n in 0..parents {
                let row = |key: String, label: String, at: usize, parent: Option<String>| ListItem {
                    key, label, detail: None, actions: vec![],
                    status: Some(STATUS[at % STATUS.len()]),
                    badges: vec![ListBadge { text: format!("p{}", at % 4 + 1), color: BadgeColor::Warning }],
                    parent, group: Some((*group).into()), folded: false,
                };
                let parent = format!("{group}-{n}");
                items.push(row(parent.clone(), format!("Stint {}: a parent task", 1000 + 14 * g + n), n, None));
                for c in 0..kids {
                    items.push(row(
                        format!("{parent}-{c}"),
                        format!("Stint {}: a child task", 2000 + 100 * g + 3 * n + c),
                        n + c,
                        Some(parent.clone()),
                    ));
                }
            }
        }
        let buttons: Vec<IndexedNode> = CHIPS
            .iter()
            .map(|chip| {
                self.node(chip, UiNodeData::Button(ButtonNode {
                    label: (*chip).into(), on_click: format!("chip:{chip}"),
                    style: ButtonStyle::Secondary, disabled: false, selected: *chip != "Blocked",
                }))
            })
            .collect();
        let chips = self.node("chips", UiNodeData::Row(RowNode {
            children: buttons.iter().map(|node| node.id).collect(), gap: 8.0,
            align: Alignment::Center, justify: Justify::Start, grow: false,
        }));
        let filter = self.node("filter", UiNodeData::TextInput(TextInputNode {
            value: self.board_filter.clone(), placeholder: "Filter tasks".into(), on_change: "filter".into(),
            on_submit: String::new(), password: false, autofocus: false, multiline: false,
            on_cancel: None,
        }));
        let list = self.node("tasks", UiNodeData::SelectList(SelectList {
            items,
            groups: GROUPS.iter().map(|(key, label)| ListGroup {
                key: (*key).into(), label: (*label).into(), folded: false,
            }).collect(),
            initial_selection: Some("running-0".into()),
            on_selection_change: None,
            shortcuts: Vec::new(),
        }));
        let title = self.node("detail-title", UiNodeData::Text(TextNode {
            monospace: false,
            tone: None, text: "Stint 1996: ViewRoot detail region".into(), size: None, bold: true,
            color: None, truncate: false, align: Alignment::Start,
        }));
        let badges: Vec<IndexedNode> = [("p2", BadgeColor::Warning), ("size m", BadgeColor::Accent), ("in progress", BadgeColor::Success)]
            .into_iter()
            .map(|(text, color)| self.node(&format!("badge-{text}"), UiNodeData::Badge(BadgeNode { text: text.into(), color })))
            .collect();
        let badge_row = self.node("detail-badges", UiNodeData::Row(RowNode {
            children: badges.iter().map(|node| node.id).collect(), gap: 8.0,
            align: Alignment::Center, justify: Justify::Start, grow: false,
        }));
        let blurb = self.text("detail-text", "Beside the list when the pane is wide, under it when narrow.".into());
        let markdown = self.node("detail-body", UiNodeData::Markdown(MarkdownNode {
            text: vec![TASK_BODY; 6].join("\n\n"),
        }));
        let root = self.node("task-board", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Stint board".into()),
            subtitle: None,
            body: vec![chips.id, filter.id, list.id],
            detail: vec![title.id, badge_row.id, blurb.id, markdown.id],
            actions: vec![
                Action {
                    id: "open".into(), label: "Open".into(), unavailable_reason: None,
                    selected_list: Some("tasks".into()), selected_only: false,
                },
                Action {
                    id: "close".into(), label: "Close".into(), unavailable_reason: None,
                    selected_list: None, selected_only: false,
                },
            ],
            on_find: None,
        }));
        let root_id = root.id;
        let mut nodes = buttons;
        nodes.extend([chips, filter, list, title]);
        nodes.extend(badges);
        nodes.extend([badge_row, blurb, markdown, root]);
        UiTree { root: root_id, nodes }
    }

    /// `keyboard`: an autofocus filter field, a long keyed list, on_find and a
    /// trailing FooterKeys beside two actions; the view node-click-probe shows.
    fn keyboard_tree(&mut self, mode: KeyboardMode) -> UiTree {
        self.next_id = 0;
        let plain = mode == KeyboardMode::Plain;
        let mut nodes = vec![
            self.text("filter-label", format!("Filter: {}", self.board_filter)),
            self.text("cancels", format!("Cancels: {}", self.cancels)),
            self.text("finds", format!("Finds: {}", self.finds)),
            self.text("events", format!("Events: {}", self.events.join(","))),
        ];
        if mode != KeyboardMode::Search || self.searching {
            nodes.push(self.node("filter", UiNodeData::TextInput(TextInputNode {
                value: self.board_filter.clone(), placeholder: "Filter rows".into(), on_change: "filter".into(),
                on_submit: "filter".into(), password: false, autofocus: true, multiline: false,
                on_cancel: (!plain).then(|| "cancel".into()),
            })));
        }
        let keys = ["a", "b", "c"].map(String::from).into_iter().chain((4..=40).map(|n| format!("{n:02}")));
        nodes.push(self.node("rows", UiNodeData::SelectList(SelectList {
            items: keys.map(|key| ListItem {
                label: format!("Row {key}"), key, detail: None, actions: vec![],
                status: None, badges: Vec::new(), parent: None, group: None, folded: false,
            }).collect(),
            groups: Vec::new(),
            initial_selection: Some("a".into()),
            on_selection_change: None,
            shortcuts: Vec::new(),
        })));
        if !plain {
            // A bare FooterKeys; node-click-probe's is wrapped in a bottom Pinned.
            nodes.push(self.node("keys", UiNodeData::FooterKeys(FooterKeysNode {
                entries: [("j", "down"), ("k", "up"), ("cmd+f", "find"), ("esc", "leave field")]
                    .into_iter()
                    .map(|(key, description)| FooterKeyEntry { keys: vec![key.into()], description: description.into() })
                    .collect(),
                divider: true,
            })));
        }
        let action = |id: &str, label: &str, list: Option<&str>| Action {
            id: id.into(), label: label.into(), unavailable_reason: None,
            selected_list: list.map(Into::into), selected_only: false,
        };
        let root = self.node("keyboard", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Keyboard".into()),
            subtitle: None,
            body: nodes.iter().map(|node| node.id).collect(),
            detail: Vec::new(),
            actions: vec![action("open", "Open", Some("rows")), action("close", "Close", None)],
            on_find: (!plain).then(|| "find".into()),
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn build_tree(&mut self) -> UiTree {
        if let Some(mode) = self.keyboard {
            return self.keyboard_tree(mode);
        }
        if self.task_board {
            return self.task_board_tree();
        }
        if self.task_outline {
            let mut tree = self.outline_tree("task-outline");
            // The bare list: no summary lines, no ViewRoot chrome.
            let list = tree.nodes.iter().position(|node| node.key == "grants").expect("outline list");
            let mut list = tree.nodes.swap_remove(list);
            list.id = 0;
            list.key = "tasks".into();
            if let UiNodeData::SelectList(select) = &mut list.data {
                for item in &mut select.items {
                    item.actions.clear();
                    item.folded = false;
                    item.status = match item.key.as_str() {
                        "a" => Some(BadgeColor::Accent),
                        "b" => Some(BadgeColor::Danger),
                        "c" => Some(BadgeColor::Success),
                        _ => None,
                    };
                }
            }
            let root = IndexedNode {
                id: 1,
                key: "root".into(),
                data: UiNodeData::Column(ColumnNode {
                    children: vec![0], gap: 10.0,
                    align: Alignment::Stretch, justify: Justify::Start, grow: true,
                }),
            };
            return UiTree { root: 1, nodes: vec![list, root] };
        }
        if self.markdown {
            return self.markdown_tree();
        }
        if self.task_rows {
            return self.task_rows_tree();
        }
        if let Some(on) = self.chips.clone() {
            return self.chips_tree(on);
        }
        if let Some(body) = self.body.clone() {
            return self.multiline_tree(body);
        }
        if let Some(mode) = self.list_mode.clone() {
            if mode.starts_with("outline") {
                return self.outline_tree(&mode);
            }
            return self.list_tree(&mode);
        }
        if self.recovery {
            return self.recovery_tree();
        }
        self.next_id = 0;
        let mut nodes = Vec::new();

        let title = self.node(
            "title",
            UiNodeData::Text(TextNode {
                monospace: false,
                tone: None,
                text: "WASM Counter".to_string(),
                size: Some(18.0),
                bold: true,
                color: None,
                truncate: false,
                align: Alignment::Start,
            }),
        );
        let title_id = title.id;
        nodes.push(title);

        let count = self.node(
            "count",
            UiNodeData::Text(TextNode {
                monospace: false,
                tone: None,
                text: format!("Count: {}", self.count),
                size: Some(14.0),
                bold: false,
                color: None,
                truncate: false,
                align: Alignment::Start,
            }),
        );
        let count_id = count.id;
        nodes.push(count);

        let button = self.node(
            "increment",
            UiNodeData::Button(ButtonNode {
                label: "Increment".to_string(),
                on_click: INCREMENT_HANDLER.to_string(),
                style: ButtonStyle::Primary,
                disabled: false,
                selected: false,
            }),
        );
        let button_id = button.id;
        nodes.push(button);

        let root = self.node(
            "root",
            UiNodeData::Column(ColumnNode {
                children: vec![title_id, count_id, button_id],
                gap: 10.0,
                align: Alignment::Start,
                justify: Justify::Start,
                grow: true,
            }),
        );
        let root_id = root.id;
        nodes.push(root);

        UiTree {
            root: root_id,
            nodes,
        }
    }
}

struct Component;

static mut APP: Option<Counter> = None;

fn app() -> &'static mut Counter {
    unsafe { (*core::ptr::addr_of_mut!(APP)).as_mut().unwrap() }
}

impl Guest for Component {
    fn init(_state: StateSnapshot, _size: (f32, f32), args: Vec<String>) -> Vec<Effect> {
        host_log::info("counter: init");
        unsafe {
            let mut counter = Counter::new();
            counter.recovery = args.first().is_some_and(|arg| arg == "view-root");
            counter.markdown = args.first().is_some_and(|arg| arg == "markdown");
            counter.task_rows = args.first().is_some_and(|arg| arg == "task-rows");
            counter.task_outline = args.first().is_some_and(|arg| arg == "task-outline");
            counter.task_board =
                args.first().is_some_and(|arg| arg == "task-board" || arg == "task-board-short");
            counter.board_short = args.first().is_some_and(|arg| arg == "task-board-short");
            if args.first().is_some_and(|arg| arg == "keyboard") {
                counter.keyboard = Some(match args.get(1).map(String::as_str) {
                    Some("plain") => KeyboardMode::Plain,
                    Some("search") => KeyboardMode::Search,
                    _ => KeyboardMode::Full,
                });
            }
            if args.first().is_some_and(|arg| arg == "chips") {
                counter.chips = Some(vec!["Running", "Blocked"]);
            }
            if args.first().is_some_and(|arg| arg == "multiline") {
                counter.body = Some("first line\nsecond line".into());
            }
            if args.first().is_some_and(|arg| arg == "keyed-list") {
                counter.list_mode = Some(args.get(1).cloned().unwrap_or_else(|| "normal".into()));
            }
            APP = Some(counter);
        }
        vec![]
    }

    fn update(event: InputEvent) -> Vec<Effect> {
        app().handle(event)
    }

    fn view() -> UiTree {
        app().build_tree()
    }
}

export!(Component);

#[cfg(test)]
mod tests {
    use super::*;
    use plexi::platform::types::{UiActionEvent, UiValueChangeEvent};

    fn tree_text(tree: &UiTree) -> String {
        tree.nodes
            .iter()
            .filter_map(|n| match &n.data {
                UiNodeData::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn initial_view_shows_zero() {
        let mut app = Counter::new();
        assert!(tree_text(&app.build_tree()).contains("Count: 0"));
    }

    #[test]
    fn increment_action_updates_view() {
        let mut app = Counter::new();
        let effects = app.handle(InputEvent::UiAction(UiActionEvent {
            handler_id: INCREMENT_HANDLER.to_string(),
            node_key: None,
            action_id: None,
            item_key: None,
            args: Vec::new(),
        }));
        assert!(effects.is_empty());
        assert!(tree_text(&app.build_tree()).contains("Count: 1"));
    }

    #[test]
    fn unrelated_value_change_is_ignored() {
        let mut app = Counter::new();
        app.handle(InputEvent::UiValueChange(UiValueChangeEvent {
            handler_id: "name".to_string(),
            value: "Ada".to_string(),
        }));
        assert!(tree_text(&app.build_tree()).contains("Count: 0"));
    }
}
