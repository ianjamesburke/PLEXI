// Counter — typed-node interaction POC for the Plexi WASM runtime.

wit_bindgen::generate!({
    world: "plexi-plugin",
    path: "wit/world.wit",
});

use exports::plexi::platform::lifecycle::Guest;
use plexi::platform::host_log;
use plexi::platform::types::{
    Action, Alignment, ButtonNode, ButtonStyle, ColumnNode, Effect, IndexedNode, InputEvent, Justify,
    ListItem, SelectList, StateSnapshot, TextNode, TextTone, UiNodeData, UiTree, ViewRoot,
};

const INCREMENT_HANDLER: &str = "increment";

struct Counter {
    count: u32,
    next_id: u32,
    recovery: bool,
    bad_view: Option<&'static str>,
    list_mode: Option<String>,
    selected_key: String,
    activation: String,
}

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
        if self.list_mode.is_some() {
            match event {
                InputEvent::UiValueChange(change) if change.handler_id == "selection" => {
                    self.selected_key = change.value;
                }
                InputEvent::UiAction(event) if event.node_key.as_deref() == Some("grants")
                    && event.action_id.as_deref() == Some("open") && event.handler_id == "open"
                    && event.args.is_empty() =>
                {
                    if let Some(key) = event.item_key {
                        self.activation.push('/');
                        self.activation.push_str(&key);
                    }
                }
                InputEvent::Key(key) if key.pressed => match key.key.as_str() {
                    "s" => self.list_mode = Some("reorder".into()),
                    "d" => self.list_mode = Some("remove".into()),
                    "m" => self.list_mode = Some("duplicate".into()),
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
        let mut nodes = [format!("Selection: {}", self.selected_key), format!("Activations: {}", self.activation), format!("Inventory: {mode}")]
            .into_iter().enumerate().map(|(index, text)| {
                self.node(&format!("summary/{index}"), UiNodeData::Text(TextNode {
                    text, tone: Some(TextTone::Body), size: None, bold: false,
                    color: None, truncate: false, align: Alignment::Start,
                }))
            }).collect::<Vec<_>>();
        nodes.push(self.node("grants", UiNodeData::SelectList(SelectList {
            items: keys.into_iter().map(|key| ListItem {
                label: format!("Grant {key}"), detail: Some(format!("Workspace permission {key}")),
                key, actions: vec![Action { id: "open".into(), label: "Open entry".into(), unavailable_reason: None }],
            }).collect(),
            initial_selection: Some(if mode == "large" { "0000" } else { "a" }.into()),
            on_selection_change: Some("selection".into()),
        })));
        let root = self.node("keyed-list", UiNodeData::ViewRoot(ViewRoot {
            title: Some("Permission inventory".into()), subtitle: None,
            body: nodes.iter().map(|node| node.id).collect(), actions: vec![],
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
            actions: vec![Action {
                id: "restore".into(),
                label: if self.bad_view == Some("malformed") { " ".into() } else { "Restore".into() },
                unavailable_reason: None,
            }],
        }));
        let root_id = root.id;
        nodes.push(root);
        UiTree { root: root_id, nodes }
    }

    fn build_tree(&mut self) -> UiTree {
        if let Some(mode) = self.list_mode.clone() {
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
