//! Rust authoring API for Plexi WASM component apps.
//!
//! Implement [`View`], then call [`export_plugin!`] once with an app constructor.

wit_bindgen::generate!({
    world: "plexi-plugin",
    path: "wit",
});

/// Generated WIT bindings for advanced host-interface use.
pub mod bindings {
    pub use crate::{exports, plexi};
}

pub use bindings::plexi::platform::types::*;

/// Values passed to [`View::init`].
pub struct InitContext {
    /// State persisted by an earlier app instance.
    pub state: StateSnapshot,
    /// Initial content size in logical pixels.
    pub size: (f32, f32),
    /// Arguments from the app-open command.
    pub args: Vec<String>,
}

impl InitContext {
    /// Creates an initialization context.
    #[must_use]
    pub fn new(state: StateSnapshot, size: (f32, f32), args: Vec<String>) -> Self {
        Self { state, size, args }
    }

    /// Returns the initial persisted value for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.state
            .entries
            .iter()
            .find_map(|(entry_key, value)| (entry_key == key).then_some(value.as_slice()))
    }
}

/// Lifecycle implemented by a standard Plexi WASM app.
pub trait View {
    /// Initializes app state and returns startup effects.
    fn init(&mut self, _context: InitContext) -> Vec<Effect> {
        Vec::new()
    }

    /// Applies one host event and returns effects.
    fn update(&mut self, event: InputEvent) -> Vec<Effect>;

    /// Builds the current UI tree. This method must not call host imports.
    fn view(&self) -> UiTree;
}

struct PlexiComponent;
static mut PLEXI_VIEW: Option<Box<dyn View>> = None;

fn app() -> &'static mut dyn View {
    unsafe {
        (*core::ptr::addr_of_mut!(PLEXI_VIEW))
            .as_deref_mut()
            .expect("Plexi calls init before update or view")
    }
}

unsafe extern "Rust" {
    fn __plexi_create_view() -> Box<dyn View>;
}

impl bindings::exports::plexi::platform::lifecycle::Guest for PlexiComponent {
    fn init(state: StateSnapshot, size: (f32, f32), args: Vec<String>) -> Vec<Effect> {
        unsafe {
            PLEXI_VIEW = Some(__plexi_create_view());
        }
        app().init(InitContext::new(state, size, args))
    }

    fn update(event: InputEvent) -> Vec<Effect> {
        app().update(event)
    }

    fn view() -> UiTree {
        app().view()
    }
}

export!(PlexiComponent);

/// Exports an [`View`] as the `plexi-plugin` WIT world.
#[macro_export]
macro_rules! export_plugin {
    ($constructor:expr) => {
        /// Creates the app instance used by the generated WIT lifecycle export.
        #[no_mangle]
        pub fn __plexi_create_view() -> Box<dyn $crate::View> {
            Box::new($constructor)
        }
    };
}

/// Persistent state imports.
pub mod state {
    pub use crate::bindings::plexi::platform::host_state::{
        delete, get, list_prefix, set, snapshot,
    };
}

/// Host logging imports.
pub mod log {
    pub use crate::bindings::plexi::platform::host_log::{debug, error, info, warn};
}

/// Constructors for host effects.
pub mod effects {
    use super::*;

    #[must_use]
    pub fn file_read(path: impl Into<String>) -> Effect {
        Effect::FileRead(FileReadEffect { path: path.into() })
    }
    #[must_use]
    pub fn file_write(path: impl Into<String>, content: impl AsRef<[u8]>) -> Effect {
        Effect::FileWrite(FileWriteEffect {
            path: path.into(),
            content: content.as_ref().to_vec(),
        })
    }
    /// Binary-exact file read — the reply's `file-read-result` carries the
    /// file's exact bytes. Cross-SDK name for [`file_read`], which is already
    /// byte-typed in the WIT contract.
    #[must_use]
    pub fn read_bytes(path: impl Into<String>) -> Effect {
        file_read(path)
    }
    /// Binary-exact file write. Cross-SDK name for [`file_write`], which is
    /// already byte-typed in the WIT contract.
    #[must_use]
    pub fn write_bytes(path: impl Into<String>, content: impl AsRef<[u8]>) -> Effect {
        file_write(path, content)
    }
    #[must_use]
    pub fn http_fetch(url: impl Into<String>) -> Effect {
        Effect::HttpFetch(HttpFetchEffect {
            url: url.into(),
            method: "GET".into(),
            headers: vec![],
            body: None,
        })
    }
    #[must_use]
    pub fn ai_query(effect: AiQueryEffect) -> Effect {
        Effect::AiQuery(effect)
    }
    #[must_use]
    pub fn declare_event_streams(streams: Vec<EventStreamDecl>) -> Effect {
        Effect::DeclareEventStreams(DeclareEventStreamsEffect { streams })
    }
    #[must_use]
    pub fn emit_event(effect: EmitEventEffect) -> Effect {
        Effect::EmitEvent(effect)
    }
    #[must_use]
    pub fn subscribe_event_streams(effect: SubscribeEventStreamsEffect) -> Effect {
        Effect::SubscribeEventStreams(effect)
    }
    #[must_use]
    pub fn unsubscribe_event_streams(
        request_id: impl Into<String>,
        subscription_id: impl Into<String>,
    ) -> Effect {
        Effect::UnsubscribeEventStreams(UnsubscribeEventStreamsEffect {
            request_id: request_id.into(),
            subscription_id: subscription_id.into(),
        })
    }
    #[must_use]
    pub fn declare_tools(tools: Vec<ToolDecl>) -> Effect {
        Effect::DeclareTools(DeclareToolsEffect { tools })
    }
    #[must_use]
    pub fn tool_result(
        call_id: impl Into<String>,
        output_json: Option<String>,
        error: Option<String>,
    ) -> Effect {
        Effect::ToolResult(ToolResultEffect {
            call_id: call_id.into(),
            output_json,
            error,
        })
    }
    #[must_use]
    pub fn set_timer(id: u32, delay_ms: u32, repeat: bool) -> Effect {
        Effect::SetTimer(TimerEffect {
            id,
            delay_ms,
            repeat,
        })
    }
    #[must_use]
    pub fn cancel_timer(id: u32) -> Effect {
        Effect::CancelTimer(id)
    }
    #[must_use]
    pub fn get_system_stats() -> Effect {
        Effect::GetSystemStats
    }
    #[must_use]
    pub fn set_title(title: impl Into<String>) -> Effect {
        Effect::SetTitle(title.into())
    }
    #[must_use]
    pub fn set_status(status: impl Into<String>) -> Effect {
        Effect::SetStatus(status.into())
    }
    #[must_use]
    pub fn close_self() -> Effect {
        Effect::CloseSelf
    }
    #[must_use]
    pub fn request_capability(capability: impl Into<String>) -> Effect {
        Effect::RequestCapability(capability.into())
    }
    #[must_use]
    pub fn clipboard_read() -> Effect {
        Effect::ClipboardRead
    }
    #[must_use]
    pub fn clipboard_write(text: impl Into<String>) -> Effect {
        Effect::ClipboardWrite(text.into())
    }
    #[must_use]
    /// Post an informational host notification. Native WASM supports only the
    /// `title` and `body` message subset and requires the `notify` capability;
    /// rich PGAP notification fields are intentionally unavailable here.
    pub fn notify(title: impl Into<String>, body: impl Into<String>) -> Effect {
        Effect::Notify(NotificationEffect {
            title: title.into(),
            body: body.into(),
            icon: None,
        })
    }
    #[must_use]
    pub fn spawn(plugin_id: impl Into<String>) -> Effect {
        Effect::Spawn(SpawnEffect {
            plugin_id: plugin_id.into(),
            layout: None,
            args: vec![],
        })
    }
    /// Show a host file picker (`fs.pick` capability). `filter` lists file
    /// extensions without leading dots (empty = all files); `multiple` only
    /// applies to [`FilePickerMode::Open`]. The host replies with
    /// `input-event` `file-picked` — whose paths are pre-granted for
    /// `file_read` / `file_write` — or `file-pick-cancelled`.
    #[must_use]
    pub fn open_file_picker(
        request_id: impl Into<String>,
        filter: Vec<String>,
        multiple: bool,
        mode: FilePickerMode,
    ) -> Effect {
        Effect::OpenFilePicker(OpenFilePickerEffect {
            request_id: request_id.into(),
            filter,
            multiple,
            mode,
        })
    }
}

/// Arena UI tree builder. Each method maps one-to-one to a WIT `ui-node-data` variant.
pub mod ui {
    use super::*;

    fn text_input_node(
        value: impl Into<String>,
        placeholder: impl Into<String>,
        on_change: impl Into<String>,
        on_submit: impl Into<String>,
    ) -> TextInputNode {
        TextInputNode {
            value: value.into(),
            placeholder: placeholder.into(),
            on_change: on_change.into(),
            on_submit: on_submit.into(),
            password: false,
            autofocus: false,
            multiline: false,
            on_cancel: None,
        }
    }

    /// `Tree::set_justify` was given an id that is not a row or column.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct NotAContainer {
        pub id: u32,
    }

    impl std::fmt::Display for NotAContainer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "node {} is not a row or column; justify applies to rows and columns only",
                self.id
            )
        }
    }

    impl std::error::Error for NotAContainer {}

    /// Builds indexed nodes and assigns stable numeric IDs in insertion order.
    #[derive(Default)]
    pub struct Tree {
        nodes: Vec<IndexedNode>,
    }

    impl Tree {
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }
        fn push(&mut self, key: impl Into<String>, data: UiNodeData) -> u32 {
            let id = self.nodes.len() as u32;
            self.nodes.push(IndexedNode {
                id,
                key: key.into(),
                data,
            });
            id
        }
        pub fn empty(&mut self, key: impl Into<String>) -> u32 {
            self.push(key, UiNodeData::Empty)
        }
        pub fn text(&mut self, key: impl Into<String>, text: impl Into<String>) -> u32 {
            self.text_with_tone(key, text, None)
        }

        pub fn text_with_tone(
            &mut self,
            key: impl Into<String>,
            text: impl Into<String>,
            tone: impl Into<Option<TextTone>>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Text(TextNode {
                    monospace: false,
                    text: text.into(),
                    tone: tone.into(),
                    size: None,
                    bold: false,
                    color: None,
                    truncate: false,
                    align: Alignment::Start,
                }),
            )
        }
        /// A markdown string the host draws: headings, lists, task items,
        /// emphasis, inline and fenced code. Inert: images and links draw as
        /// plain text. The host refuses a tree whose markdown is over 64 KiB.
        pub fn markdown(&mut self, key: impl Into<String>, text: impl Into<String>) -> u32 {
            self.push(
                key,
                UiNodeData::Markdown(MarkdownNode { text: text.into() }),
            )
        }

        /// Declare the root. The body scrolls independently of its actions.
        /// A non-empty `detail` is drawn beside the body when the pane is wide
        /// and under it when narrow; the host picks the width, and Ctrl+D and
        /// Ctrl+U scroll it by half a page.
        /// A root action's `selected_list` binds its input to that list's selection.
        /// `on_find` names the action Cmd+F sends while the view is focused.
        /// A `FooterKeys` node (bare or bottom-`Pinned`) as the last body child
        /// is drawn in the fixed bottom region beside the actions instead of
        /// scrolling with the body.
        pub fn view_root(&mut self, key: impl Into<String>, root: ViewRoot) -> u32 {
            self.push(key, UiNodeData::ViewRoot(root))
        }

        /// Declare a keyed list whose selection and navigation are owned by the host.
        /// Shortcuts target the selected item. Row actions with `selected_only`
        /// are offered only for the selected item.
        ///
        /// An outline travels flat: an item's `parent` names the key it nests
        /// under and its `group` the `ListGroup` header it sits beneath. When
        /// the list declares groups, every item names one, and a child names
        /// its parent's. `folded` applies at first appearance; the host owns
        /// folding after that, and Left/Right and `h`/`l` are its fold keys.
        pub fn select_list(&mut self, key: impl Into<String>, list: SelectList) -> Result<u32, String> {
            let key = key.into();
            if key.trim().is_empty() {
                return Err("SelectList requires a nonblank key".into());
            }
            let mut items = std::collections::HashMap::new();
            for item in &list.items {
                if item.key.trim().is_empty() {
                    return Err("ListItem requires a nonblank key".into());
                }
                if items.insert(item.key.as_str(), item).is_some() {
                    return Err(format!("SelectList has duplicate item key {:?}", item.key));
                }
            }
            let mut groups = std::collections::HashSet::new();
            for group in &list.groups {
                if !groups.insert(group.key.as_str()) {
                    return Err(format!("SelectList has duplicate group key {:?}", group.key));
                }
            }
            for item in &list.items {
                match &item.group {
                    Some(group) if !groups.contains(group.as_str()) => {
                        return Err(format!("ListItem {:?} names unknown group {group:?}", item.key));
                    }
                    None if !groups.is_empty() => {
                        return Err(format!("ListItem {:?} needs a group: the list declares groups", item.key));
                    }
                    _ => {}
                }
                let mut seen = std::collections::HashSet::from([item.key.as_str()]);
                let mut at = item;
                while let Some(parent) = &at.parent {
                    let Some(next) = items.get(parent.as_str()) else {
                        return Err(format!("ListItem {:?} names unknown parent {parent:?}", at.key));
                    };
                    if next.group != at.group {
                        return Err(format!("ListItem {:?} is not in its parent {parent:?}'s group", at.key));
                    }
                    if !seen.insert(parent.as_str()) {
                        return Err(format!("ListItem {parent:?} is its own ancestor"));
                    }
                    at = next;
                }
            }
            Ok(self.push(key, UiNodeData::SelectList(list)))
        }

        pub fn button(
            &mut self,
            key: impl Into<String>,
            label: impl Into<String>,
            on_click: impl Into<String>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Button(ButtonNode {
                    label: label.into(),
                    on_click: on_click.into(),
                    style: ButtonStyle::Primary,
                    disabled: false,
                    selected: false,
                }),
            )
        }

        /// A filter chip: a secondary button drawn as the active member of a
        /// group when `selected`, never as primary. The plugin owns the
        /// selection and sends the next tree on each click.
        pub fn button_chip(
            &mut self,
            key: impl Into<String>,
            label: impl Into<String>,
            on_click: impl Into<String>,
            selected: bool,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Button(ButtonNode {
                    label: label.into(),
                    on_click: on_click.into(),
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    selected,
                }),
            )
        }
        pub fn text_input(
            &mut self,
            key: impl Into<String>,
            value: impl Into<String>,
            placeholder: impl Into<String>,
            on_change: impl Into<String>,
            on_submit: impl Into<String>,
        ) -> u32 {
            let node = text_input_node(value, placeholder, on_change, on_submit);
            self.push(key, UiNodeData::TextInput(node))
        }

        /// A text input that declares itself its pane's default text surface:
        /// the host focuses it when the pane owns input and nothing else is
        /// focused, so revealing an entry form gives it a live cursor without
        /// any imperative focus call (stint 0674).
        pub fn text_input_autofocus(
            &mut self,
            key: impl Into<String>,
            value: impl Into<String>,
            placeholder: impl Into<String>,
            on_change: impl Into<String>,
            on_submit: impl Into<String>,
        ) -> u32 {
            let node = text_input_node(value, placeholder, on_change, on_submit);
            self.push(key, UiNodeData::TextInput(TextInputNode { autofocus: true, ..node }))
        }

        /// A text input from its full record, for fields that set `on_cancel`:
        /// Escape leaves the focused field and sends `ui-action(on_cancel)`.
        pub fn text_input_with(&mut self, key: impl Into<String>, node: TextInputNode) -> u32 {
            self.push(key, UiNodeData::TextInput(node))
        }

        /// A multi-line editor: Enter fires `on_submit`, Shift+Enter inserts a
        /// newline, and the field fills the space left in its column,
        /// scrolling its own text. Place it last in its column.
        pub fn text_input_multiline(
            &mut self,
            key: impl Into<String>,
            value: impl Into<String>,
            placeholder: impl Into<String>,
            on_change: impl Into<String>,
            on_submit: impl Into<String>,
        ) -> u32 {
            let node = text_input_node(value, placeholder, on_change, on_submit);
            self.push(key, UiNodeData::TextInput(TextInputNode { multiline: true, ..node }))
        }
        pub fn row(
            &mut self,
            key: impl Into<String>,
            children: impl IntoIterator<Item = u32>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Row(RowNode {
                    children: children.into_iter().collect(),
                    gap: 8.0,
                    // `align` is the cross axis. A row centers its children
                    // vertically unless the guest says otherwise.
                    align: Alignment::Center,
                    justify: Justify::Start,
                    grow: false,
                }),
            )
        }
        pub fn column(
            &mut self,
            key: impl Into<String>,
            children: impl IntoIterator<Item = u32>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Column(ColumnNode {
                    children: children.into_iter().collect(),
                    gap: 8.0,
                    align: Alignment::Start,
                    justify: Justify::Start,
                    grow: false,
                }),
            )
        }
        pub fn progress_bar(&mut self, key: impl Into<String>, value: f32, max: f32) -> u32 {
            self.push(
                key,
                UiNodeData::ProgressBar(ProgressBarNode {
                    value,
                    max,
                    color: None,
                    label: None,
                }),
            )
        }
        pub fn badge(&mut self, key: impl Into<String>, text: impl Into<String>) -> u32 {
            self.push(
                key,
                UiNodeData::Badge(BadgeNode {
                    text: text.into(),
                    color: BadgeColor::Neutral,
                }),
            )
        }
        pub fn list_view(
            &mut self,
            key: impl Into<String>,
            items: impl IntoIterator<Item = u32>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::ListView(ListNode {
                    items: items.into_iter().collect(),
                }),
            )
        }
        /// A list row wrapping `child`. `on_select` is the complete action
        /// activating the row delivers.
        pub fn list_item(
            &mut self,
            key: impl Into<String>,
            child: u32,
            selected: bool,
            on_select: Option<&str>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::ListItem(ListItemNode {
                    child,
                    selected,
                    on_select: on_select.map(str::to_owned),
                }),
            )
        }
        /// A table: `columns` is the header, `rows` the `table_row` ids.
        pub fn table<C: Into<String>>(
            &mut self,
            key: impl Into<String>,
            columns: impl IntoIterator<Item = C>,
            rows: impl IntoIterator<Item = u32>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Table(TableNode {
                    columns: columns.into_iter().map(Into::into).collect(),
                    rows: rows.into_iter().collect(),
                }),
            )
        }
        /// One table body row. `on_select` is the complete action activating
        /// the row delivers.
        pub fn table_row<C: Into<String>>(
            &mut self,
            key: impl Into<String>,
            cells: impl IntoIterator<Item = C>,
            selected: bool,
            on_select: Option<&str>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::TableRow(TableRowNode {
                    cells: cells.into_iter().map(Into::into).collect(),
                    selected,
                    on_select: on_select.map(str::to_owned),
                }),
            )
        }
        pub fn scroll(&mut self, key: impl Into<String>, child: u32, horizontal: bool) -> u32 {
            self.push(key, UiNodeData::Scroll(ScrollNode { child, horizontal }))
        }
        pub fn padding(&mut self, key: impl Into<String>, child: u32, amount: f32) -> u32 {
            self.push(
                key,
                UiNodeData::Padding(PaddingNode {
                    child,
                    top: amount,
                    right: amount,
                    bottom: amount,
                    left: amount,
                }),
            )
        }
        pub fn canvas(
            &mut self,
            key: impl Into<String>,
            width: f32,
            height: f32,
            commands: impl IntoIterator<Item = CanvasCommand>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Canvas(CanvasNode {
                    width,
                    height,
                    grow: false,
                    commands: commands.into_iter().collect(),
                }),
            )
        }
        pub fn divider(&mut self, key: impl Into<String>) -> u32 {
            self.push(key, UiNodeData::Divider)
        }
        pub fn space(&mut self, key: impl Into<String>, amount: f32) -> u32 {
            self.push(
                key,
                UiNodeData::Space(SpaceNode {
                    size: amount,
                    grow: false,
                }),
            )
        }
        pub fn surface(
            &mut self,
            key: impl Into<String>,
            width: u32,
            height: u32,
            texture_handle: Option<u64>,
        ) -> u32 {
            self.push(
                key,
                UiNodeData::Surface(SurfaceNode {
                    width,
                    height,
                    texture_handle,
                }),
            )
        }
        /// Set the main-axis `justify` of the row or column `id`: along a
        /// row, down a column. `row` and `column` start as `Justify::Start`.
        pub fn set_justify(&mut self, id: u32, justify: Justify) -> Result<(), NotAContainer> {
            match self
                .nodes
                .iter_mut()
                .find(|node| node.id == id)
                .map(|node| &mut node.data)
            {
                Some(UiNodeData::Row(row)) => row.justify = justify,
                Some(UiNodeData::Column(column)) => column.justify = justify,
                _ => return Err(NotAContainer { id }),
            }
            Ok(())
        }
        #[must_use]
        pub fn finish(self, root: u32) -> UiTree {
            UiTree {
                root,
                nodes: self.nodes,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ListItem, SelectList, ui::Tree};

    #[test]
    fn select_list_refuses_duplicate_item_keys_before_adding_a_node() {
        let item = ListItem {
            key: "grant:1".into(),
            label: "Allow".into(),
            detail: None,
            actions: Vec::new(),
            status: None,
            badges: Vec::new(),
            parent: None,
            group: None,
            folded: false,
        };
        let mut tree = Tree::default();
        let result = tree.select_list("grants", SelectList {
            items: vec![item.clone(), item],
            groups: Vec::new(),
            initial_selection: None,
            on_selection_change: None,
            shortcuts: Vec::new(),
        });
        assert!(result.unwrap_err().contains("duplicate item key \"grant:1\""));
        let root = tree.text("root", "Still empty");
        assert_eq!(root, 0);
    }

    fn item(key: &str, parent: Option<&str>) -> ListItem {
        ListItem {
            key: key.into(),
            label: format!("Task {key}"),
            detail: None,
            actions: Vec::new(),
            status: None,
            badges: Vec::new(),
            parent: parent.map(Into::into),
            group: None,
            folded: false,
        }
    }

    fn outline(items: Vec<ListItem>) -> Result<u32, String> {
        Tree::default().select_list("tasks", SelectList {
            items,
            groups: Vec::new(),
            initial_selection: None,
            on_selection_change: None,
            shortcuts: Vec::new(),
        })
    }

    #[test]
    fn select_list_refuses_a_malformed_outline_naming_the_key() {
        outline(vec![item("a", None), item("a1", Some("a")), item("a1x", Some("a1"))]).expect("three levels");
        for (items, key) in [
            (vec![item("a", None), item("a1", Some("a")), item("a1", Some("a"))], "\"a1\""),
            (vec![item("a", Some("zz"))], "\"zz\""),
            (vec![item("x", Some("y")), item("y", Some("x"))], "own ancestor"),
        ] {
            let error = outline(items).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }
}
