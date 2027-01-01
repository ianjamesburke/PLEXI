use crate::app::permissions::PluginPermissions;
use crate::app::view_trait::{View, ViewCommand, ViewRenderContext};
use plexi_host_model::model::PaneId;
use egui_term::{BackendSettings, PtyEvent, TerminalBackend};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

pub(crate) const SEMANTIC_PANE_STATE_SCHEMA_VERSION: u32 = 4;

fn short_session_id(id: &str) -> &str {
    const MAX_SESSION_ID_CHARS: usize = 12;
    let end = id
        .char_indices()
        .nth(MAX_SESSION_ID_CHARS)
        .map(|(index, _)| index)
        .unwrap_or(id.len());
    &id[..end]
}

/// `command` as it can be typed into pane `pane_id`'s shell. A persona spans
/// lines, and a line editor acts on each one, so such a command is typed as a
/// private one-shot script for the shell to source instead.
fn typed_command(
    command: &str,
    profile_dir: &std::path::Path,
    pane_id: PaneId,
) -> Result<String, String> {
    use std::io::Write as _;
    if !command.chars().any(char::is_control) {
        return Ok(command.to_string());
    }
    let dir = profile_dir.join("agent_resume");
    let failed = |step: &str, error: &dyn std::fmt::Display| {
        format!("{step} resume script in {}: {error}", dir.display())
    };
    std::fs::create_dir_all(&dir).map_err(|e| failed("create folder for", &e))?;
    // Created owner-only, under a name nothing can place first.
    let mut script = tempfile::Builder::new()
        .prefix(&format!("pane-{pane_id}-"))
        .suffix(".sh")
        .tempfile_in(&dir)
        .map_err(|e| failed("create", &e))?;
    let path = crate::host::shell::shell_quote(&script.path().to_string_lossy());
    writeln!(script, "/bin/rm -f {path}\n{command}").map_err(|e| failed("write", &e))?;
    script.keep().map_err(|e| failed("keep", &e))?;
    log::info!("standby: pane {pane_id} resumes through a one-shot script");
    Ok(format!(". {path}"))
}

fn standby_session_line(
    session: &crate::workspace::SavedAgentSession,
    cached_resume_command: Option<&crate::cli::agent::ResumeCommand>,
) -> String {
    match (
        crate::cli::AgentHarness::parse(&session.harness),
        session
            .session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty()),
    ) {
        (Some(harness), Some(id))
            if cached_resume_command
                .is_some_and(|command| harness.adapter().command_resumes(&command.run, id)) =>
        {
            format!(
                "{} · resumes session {} ({})",
                session.harness,
                short_session_id(id),
                session.last_state.as_str()
            )
        }
        (Some(crate::cli::AgentHarness::Pi), Some(id)) => format!(
            "{} · session {} not found, Enter starts a new one",
            session.harness,
            short_session_id(id)
        ),
        _ => format!(
            "{} · no saved session, Enter starts a new one",
            session.harness
        ),
    }
}

/// Runtime-neutral, read-only representation returned by `plexi pane state`.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct SemanticPaneState {
    pub schema_version: u32,
    pub runtime_kind: String,
    pub roots: Vec<String>,
    pub nodes: Vec<SemanticPaneNode>,
}

impl Default for SemanticPaneState {
    fn default() -> Self {
        Self::empty("builtin")
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct SemanticPaneNode {
    pub id: String,
    /// The node ref `plexi pane click --node` takes (`crate::host::node_ref`).
    /// Only plugin panes mint refs; a builtin pane's nodes have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    pub role: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,
    /// A selected `button`, `list_item` or `table_row`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub selected: bool,
    /// A `table`'s column headers or a `table_row`'s cells.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub canvas_commands: Vec<serde_json::Value>,
    /// A keyed `list_item`'s leading status tone (`accent`, `success`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// A keyed `list_item`'s trailing badges, in declared order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<SemanticBadge>,
    /// Where a keyed outline row or group header sits in its outline.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub outline: Option<SemanticOutline>,
}

/// A keyed outline row's place: `depth` from its group's top level, `folded`
/// for a parent or group (absent on a leaf), the `group` key it sits in,
/// `hidden` when a fold hides it, and how many rows a folded parent `hides`.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct SemanticOutline {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub hides: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct SemanticBadge {
    pub text: String,
    pub tone: &'static str,
}

/// The tone name a badge color goes by in the SDKs and in pane state.
pub(crate) fn badge_tone(color: crate::host::wasm_view::bindings::plexi::platform::types::BadgeColor) -> &'static str {
    use crate::host::wasm_view::bindings::plexi::platform::types::BadgeColor;
    match color {
        BadgeColor::Accent => "accent",
        BadgeColor::Success => "success",
        BadgeColor::Warning => "warning",
        BadgeColor::Danger => "danger",
        BadgeColor::Neutral => "neutral",
    }
}

impl SemanticPaneNode {
    /// One plugin tree node's role, label and value, without a ref.
    pub(crate) fn from_indexed(node: &crate::host::wasm_view::IndexedNode) -> Self {
        use crate::host::wasm_view::UiNodeData;

        let mut selected = false;
        let mut cells = Vec::new();
        let (role, label, value) = match &node.data {
            UiNodeData::Empty => ("empty", None, None),
            UiNodeData::Text(text) => ("text", Some(text.text.clone()), None),
            UiNodeData::Markdown(markdown) => ("markdown", Some(markdown.text.clone()), None),
            UiNodeData::Button(button) => {
                selected = button.selected;
                ("button", Some(button.label.clone()), None)
            }
            UiNodeData::TextInput(input) => (
                "text_input",
                Some(input.placeholder.clone()),
                (!input.password).then(|| input.value.clone()),
            ),
            UiNodeData::Row(_) => ("row", None, None),
            UiNodeData::Column(_) => ("column", None, None),
            UiNodeData::ViewRoot(root) => ("view_root", root.title.clone(), root.subtitle.clone()),
            UiNodeData::ProgressBar(progress) => (
                "progress_bar",
                progress.label.clone(),
                Some(progress.value.to_string()),
            ),
            UiNodeData::Badge(badge) => ("badge", Some(badge.text.clone()), None),
            UiNodeData::ListView(_) => ("list_view", None, None),
            UiNodeData::SelectList(_) => ("select_list", None, None),
            UiNodeData::ListItem(item) => {
                selected = item.selected;
                ("list_item", None, None)
            }
            UiNodeData::Table(table) => {
                cells = table.columns.clone();
                ("table", None, None)
            }
            UiNodeData::TableRow(row) => {
                selected = row.selected;
                cells = row.cells.clone();
                ("table_row", None, None)
            }
            UiNodeData::Scroll(_) => ("scroll", None, None),
            UiNodeData::Padding(_) => ("padding", None, None),
            UiNodeData::Box(node) => {
                selected = node.selected == Some(true);
                (
                    "box",
                    node.label.clone(),
                    node.selected.map(|on| if on { "on" } else { "off" }.to_string()),
                )
            }
            UiNodeData::Divider => ("divider", None, None),
            UiNodeData::Space(space) => (
                "space",
                None,
                Some(format!(
                    "{}{}",
                    space.size,
                    if space.grow { "+grow" } else { "" }
                )),
            ),
            UiNodeData::Surface(surface) => (
                "surface",
                None,
                Some(format!("{}x{}", surface.width, surface.height)),
            ),
            UiNodeData::Canvas(canvas) => (
                "canvas",
                None,
                Some(format!("{}x{}", canvas.width, canvas.height)),
            ),
            UiNodeData::SurfaceHeader(surface_header) => (
                "surface_header",
                Some(surface_header.title.clone()),
                (!surface_header.subtitle.is_empty()).then(|| surface_header.subtitle.clone()),
            ),
            UiNodeData::FooterKeys(footer_keys) => (
                "footer_keys",
                None,
                Some(format!("{} entries", footer_keys.entries.len())),
            ),
            UiNodeData::Pinned(pinned) => (
                "pinned",
                None,
                Some(format!("{:?}", pinned.edge).to_ascii_lowercase()),
            ),
            UiNodeData::Spinner(spinner) => (
                "spinner",
                (!spinner.label.is_empty()).then(|| spinner.label.clone()),
                None,
            ),
        };
        SemanticPaneNode {
            id: node.id.to_string(),
            r#ref: None,
            role: role.to_string(),
            disabled: match &node.data {
                UiNodeData::Button(button) => button.disabled,
                UiNodeData::Box(node) => node.disabled,
                _ => false,
            },
            label,
            value,
            children: crate::host::wasm_view::children(&node.data)
                .iter()
                .map(u32::to_string)
                .collect(),
            selected,
            cells,
            bounds: None,
            canvas_commands: Vec::new(),
            status: None,
            badges: Vec::new(),
            outline: None,        }
    }
}

impl SemanticPaneState {
    pub(crate) fn empty(runtime_kind: &str) -> Self {
        Self {
            schema_version: SEMANTIC_PANE_STATE_SCHEMA_VERSION,
            runtime_kind: runtime_kind.to_string(),
            roots: Vec::new(),
            nodes: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_process_frame(frame: &serde_json::Value) -> Self {
        let mut nodes = Vec::new();
        let roots = collect_process_semantics(frame, "frame", &mut nodes);
        Self {
            schema_version: SEMANTIC_PANE_STATE_SCHEMA_VERSION,
            runtime_kind: "process".to_string(),
            roots,
            nodes,
        }
    }

    pub(crate) fn from_accesskit(
        nodes: &egui::IdMap<egui::accesskit::Node>,
        pane_rect: egui::Rect,
    ) -> Self {
        let mut nodes: Vec<SemanticPaneNode> = nodes
            .iter()
            .filter_map(|(id, node)| {
                let bounds = node.bounds()?;
                let center = egui::pos2(
                    ((bounds.x0 + bounds.x1) / 2.0) as f32,
                    ((bounds.y0 + bounds.y1) / 2.0) as f32,
                );
                pane_rect.contains(center).then(|| SemanticPaneNode {
                    id: id.value().to_string(),
                    r#ref: None,
                    role: format!("{:?}", node.role()).to_ascii_lowercase(),
                    disabled: node.is_disabled(),
                    label: node.label().map(str::to_string),
                    value: node.value().map(str::to_string),
                    children: node.children().iter().map(|id| id.0.to_string()).collect(),
                    selected: false,
                    cells: Vec::new(),
                    bounds: Some([bounds.x0, bounds.y0, bounds.x1, bounds.y1]),
                    canvas_commands: Vec::new(),
                    status: None,
                    badges: Vec::new(),
                    outline: None,                })
            })
            .collect();
        let retained_ids: std::collections::HashSet<String> =
            nodes.iter().map(|node| node.id.clone()).collect();
        for node in &mut nodes {
            node.children.retain(|child| retained_ids.contains(child));
        }
        let child_ids: std::collections::HashSet<&str> = nodes
            .iter()
            .flat_map(|node| node.children.iter().map(String::as_str))
            .collect();
        let roots = nodes
            .iter()
            .filter(|node| !child_ids.contains(node.id.as_str()))
            .map(|node| node.id.clone())
            .collect();
        Self {
            schema_version: SEMANTIC_PANE_STATE_SCHEMA_VERSION,
            runtime_kind: "builtin".to_string(),
            roots,
            nodes,
        }
    }

    /// The semantics of a plugin pane's committed tree, with a node ref for
    /// every node minted for the pane whose launch epoch is `epoch`.
    pub(crate) fn from_wasm_tree(
        tree: &crate::host::wasm_view::UiTree,
        epoch: u128,
        selections: &crate::host::wasm_view::ListSelections,
    ) -> Self {
        use crate::host::{node_ref, wasm_view::UiNodeData};
        use crate::host::wasm_view::list_input::{ActionOrigin, TargetedAction};

        let refs = node_ref::refs(tree, epoch);
        let mut nodes = Vec::with_capacity(tree.nodes.len());
        let mut list_items = Vec::new();
        let mut action_nodes = Vec::new();
        for node in &tree.nodes {
            let mut semantic = SemanticPaneNode {
                r#ref: refs.get(&node.id).map(ToString::to_string),
                ..SemanticPaneNode::from_indexed(node)
            };
            if let UiNodeData::SelectList(list) = &node.data {
                use crate::host::wasm_view::outline::{FoldKey, Row};
                let outline = selections.outline(&node.key, list);
                let nested = outline.is_nested();
                let minted = semantic.r#ref.is_some();
                for row in outline.order() {
                    let index = match *row {
                        Row::Group(group) => {
                            let declared = &list.groups[group];
                            let folded = outline.group_folded(group);
                            let id = format!("{}/group/{group}", node.id);
                            semantic.children.push(id.clone());
                            list_items.push(SemanticPaneNode {
                                r#ref: minted.then(|| {
                                    node_ref::fold_ref(node, &FoldKey::Group(declared.key.clone()), !folded, epoch)
                                        .to_string()
                                }),
                                role: "list_group".to_owned(),
                                label: Some(declared.label.clone()),
                                value: Some(outline.group_count(group).to_string()),
                                outline: Some(SemanticOutline {
                                    folded: Some(folded),
                                    ..SemanticOutline::default()
                                }),
                                ..SemanticPaneNode::empty_child(id)
                            });
                            continue;
                        }
                        Row::Item(index) => index,
                    };
                    let item = &list.items[index];
                    let hidden = outline.hidden(index);
                    let id = format!("{}/item/{index}", node.id);
                    semantic.children.push(id.clone());
                    let selected = selections.item_selected(&node.key, list, &item.key);
                    let mut children = Vec::new();
                    if let (Some(folded), false) = (outline.folded(index), hidden) {
                        let fold_id = format!("{id}/fold");
                        children.push(fold_id.clone());
                        action_nodes.push(SemanticPaneNode {
                            r#ref: minted.then(|| {
                                node_ref::fold_ref(node, &FoldKey::Item(item.key.clone()), !folded, epoch)
                                    .to_string()
                            }),
                            role: "disclosure".to_owned(),
                            label: Some(if folded { "Unfold" } else { "Fold" }.to_owned()),
                            ..SemanticPaneNode::empty_child(fold_id)
                        });
                    }
                    for (index, action) in item.actions.iter().enumerate()
                        .filter(|(_, action)| !hidden && (!action.selected_only || selected))
                    {
                        let action_id = format!("{id}/action/{index}");
                        let reference = minted.then(|| {
                            node_ref::action_ref(node, &item.key, action, epoch).to_string()
                        });
                        children.push(action_id.clone());
                        action_nodes.push(SemanticPaneNode::named_action(action_id, action, reference));
                    }
                    list_items.push(SemanticPaneNode {
                        id,
                        r#ref: (minted && !hidden)
                            .then(|| node_ref::list_item_ref(node, list, item, epoch).to_string()),
                        role: "list_item".to_owned(),
                        disabled: false,
                        label: Some(item.label.clone()),
                        value: item.detail.clone(),
                        children,
                        selected,
                        cells: Vec::new(),
                        bounds: None,
                        canvas_commands: Vec::new(),
                        status: item.status.map(|color| badge_tone(color).to_owned()),
                        badges: item
                            .badges
                            .iter()
                            .map(|badge| SemanticBadge {
                                text: badge.text.clone(),
                                tone: badge_tone(badge.color),
                            })
                            .collect(),
                        outline: nested.then(|| SemanticOutline {
                            depth: Some(outline.depth(index)),
                            folded: outline.folded(index),
                            group: outline.group(index).map(|group| list.groups[group].key.clone()),
                            hidden,
                            hides: outline.hides(index),
                        }),
                    });
                }
            }
            if let UiNodeData::ViewRoot(root) = &node.data {
                for (index, action) in root.actions.iter().enumerate()
                    .filter(|(_, action)| action.selected_list.is_some())
                {
                    let id = format!("{}/action/{index}", node.id);
                    let target = TargetedAction::root(
                        epoch, &node.key, action, &tree.nodes, selections, ActionOrigin::Socket,
                    ).ok();
                    let reference = target.map(|target| {
                        node_ref::action_ref(node, target.item_key(), action, epoch).to_string()
                    });
                    semantic.children.push(id.clone());
                    action_nodes.push(SemanticPaneNode::named_action(id, action, reference));
                }
            }
            nodes.push(semantic);
        }
        // Canvas metadata is joined to the arena prefix in arena order.
        nodes.extend(list_items);
        nodes.extend(action_nodes);
        Self {
            schema_version: SEMANTIC_PANE_STATE_SCHEMA_VERSION,
            runtime_kind: "wasm".to_string(),
            roots: vec![tree.root.to_string()],
            nodes,
        }
    }

    pub(crate) fn expose_canvas_commands(&mut self, tree: &crate::host::wasm_view::UiTree) {
        use crate::host::wasm_view::UiNodeData;

        for (state_node, tree_node) in self.nodes.iter_mut().zip(&tree.nodes) {
            if let UiNodeData::Canvas(canvas) = &tree_node.data {
                state_node.canvas_commands = canvas
                    .commands
                    .iter()
                    .map(semantic_canvas_command)
                    .collect();
            }
        }
    }
}

impl SemanticPaneNode {
    /// A synthetic child node with nothing set but its id.
    fn empty_child(id: String) -> Self {
        Self {
            id,
            r#ref: None,
            role: String::new(),
            disabled: false,
            label: None,
            value: None,
            children: Vec::new(),
            selected: false,
            cells: Vec::new(),
            bounds: None,
            canvas_commands: Vec::new(),
            status: None,
            badges: Vec::new(),
            outline: None,
        }
    }

    fn named_action(
        id: String, action: &crate::host::wasm_view::Action, reference: Option<String>,
    ) -> Self {
        Self {
            id,
            disabled: reference.is_none() || action.unavailable_reason.is_some(),
            r#ref: reference,
            role: "button".into(),
            label: Some(action.label.clone()),
            value: action.unavailable_reason.clone(),
            children: Vec::new(),
            selected: false,
            cells: Vec::new(),
            bounds: None,
            canvas_commands: Vec::new(),
            status: None,
            badges: Vec::new(),
            outline: None,        }
    }
}

#[cfg(test)]
fn collect_process_semantics(
    value: &serde_json::Value,
    path: &str,
    nodes: &mut Vec<SemanticPaneNode>,
) -> Vec<String> {
    match value {
        serde_json::Value::Array(values) => values
            .iter()
            .enumerate()
            .flat_map(|(index, value)| {
                collect_process_semantics(value, &format!("{path}.{index}"), nodes)
            })
            .collect(),
        serde_json::Value::Object(object) => {
            let children: Vec<String> = object
                .iter()
                .flat_map(|(key, value)| {
                    collect_process_semantics(value, &format!("{path}.{key}"), nodes)
                })
                .collect();
            let Some(role) = object.get("type").and_then(serde_json::Value::as_str) else {
                return children;
            };
            let label = object
                .get("text")
                .or_else(|| object.get("label"))
                .or_else(|| object.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let value = object.get("value").and_then(|value| match value {
                serde_json::Value::String(value) => Some(value.clone()),
                serde_json::Value::Number(value) => Some(value.to_string()),
                _ => None,
            });
            nodes.push(SemanticPaneNode {
                id: path.to_string(),
                r#ref: None,
                role: role.to_string(),
                disabled: false,
                label,
                value,
                children,
                selected: false,
                cells: Vec::new(),
                bounds: process_command_bounds(object),
                canvas_commands: Vec::new(),
                status: None,
                badges: Vec::new(),
                outline: None,            });
            vec![path.to_string()]
        }
        _ => Vec::new(),
    }
}

fn semantic_canvas_command(
    command: &crate::host::wasm_view::bindings::plexi::platform::types::CanvasCommand,
) -> serde_json::Value {
    use crate::host::wasm_view::bindings::plexi::platform::types::CanvasCommand;

    match command {
        CanvasCommand::Rect(rect) => serde_json::json!({
            "type": "rect",
            "x": rect.x,
            "y": rect.y,
            "width": rect.width,
            "height": rect.height,
            "fill": semantic_color(&rect.fill),
            "radius": rect.radius,
        }),
        CanvasCommand::Circle(circle) => serde_json::json!({
            "type": "circle",
            "x": circle.x,
            "y": circle.y,
            "radius": circle.radius,
            "fill": semantic_color(&circle.fill),
        }),
        CanvasCommand::Line(line) => serde_json::json!({
            "type": "line",
            "x1": line.x1,
            "y1": line.y1,
            "x2": line.x2,
            "y2": line.y2,
            "width": line.width,
            "color": semantic_color(&line.color),
        }),
        CanvasCommand::Text(text) => serde_json::json!({
            "type": "text",
            "x": text.x,
            "y": text.y,
            "text": text.text,
            "size": text.size,
            "color": semantic_color(&text.color),
            "bold": text.bold,
            "monospace": text.monospace,
            "align": format!("{:?}", text.align).to_ascii_lowercase(),
        }),
        CanvasCommand::Polyline(line) => serde_json::json!({
            "type": "polyline",
            "points": line.points.iter().map(|p| [p.x, p.y]).collect::<Vec<_>>(),
            "width": line.width,
            "color": semantic_color(&line.color),
        }),
        CanvasCommand::Area(area) => serde_json::json!({
            "type": "area",
            "points": area.points.iter().map(|p| [p.x, p.y]).collect::<Vec<_>>(),
            "baseline": area.baseline,
            "top": semantic_color(&area.top),
            "bottom": semantic_color(&area.bottom),
        }),
    }
}

fn semantic_color(
    color: &crate::host::wasm_view::bindings::plexi::platform::types::Color,
) -> String {
    if color.a == u8::MAX {
        format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
    } else {
        format!(
            "#{:02x}{:02x}{:02x}{:02x}",
            color.r, color.g, color.b, color.a
        )
    }
}

#[cfg(test)]
fn process_command_bounds(object: &serde_json::Map<String, serde_json::Value>) -> Option<[f64; 4]> {
    let x = object.get("x")?.as_f64()?;
    let y = object.get("y")?.as_f64()?;
    let width = object
        .get("w")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let height = object
        .get("h")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    Some([x, y, x + width, y + height])
}

// ---------------------------------------------------------------------------
// Pane ADT (spec §2) — Terminal | App | Portal.
// Issue #1374 added the Portal variant (formerly SubContext).
// ---------------------------------------------------------------------------

pub enum Pane {
    Terminal(Box<TerminalPane>),
    View(Box<ViewPane>),
    /// A tile that represents a child context nested inside this one.
    /// Renders a summary card with pane count, status, and per-pane summaries.
    /// Cmd+Enter zooms into the sub-context when this tile has focus.
    Portal(Box<PortalPane>),
}

/// A hook report owns the state unconditionally for this long. Afterward,
/// host-observed Working may corroborate activity that contradicts a stale
/// hook Idle; fresh hook reports and hook Working always remain authoritative.
pub(crate) const HOOK_AGENT_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(3);

/// Quiet window after which a foreground agent TUI with no hook report yet is
/// considered idle by the host-observed detector, measured from the last
/// change to the text on screen. Two seconds: longer than a once-a-second
/// counter (an agent whose only visible motion is an elapsed-seconds display)
/// plus the jitter of the 1 Hz detector tick, so such an agent never samples
/// Idle between ticks of its counter (stint 1508). A real Codex boot draws in
/// bursts with gaps under ~300ms and goes quiet within ~2.2s, so this still
/// separates "drawing" from "at the prompt" well inside the 60s boot window.
pub(crate) const OBSERVED_AGENT_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// PTY output this soon after a committed resize is the host's doing, not the
/// agent's (stint 1231): a TUI repaints on SIGWINCH, and that repaint must not
/// flip an idle agent to Working. A focus change writes nothing to the PTY
/// (egui_term sends no focus-in/out reports), so it opens no window (stint 1438).
pub(crate) const HOST_INDUCED_QUIET: std::time::Duration = std::time::Duration::from_millis(750);

fn select_terminal_agent<'a>(
    reported: Option<&'a plexi_protocol::PaneAgentState>,
    hook: Option<&'a plexi_protocol::PaneAgentState>,
    hook_reported_at: Option<std::time::Instant>,
    observed: Option<&'a plexi_protocol::PaneAgentState>,
    now: std::time::Instant,
) -> Option<&'a plexi_protocol::PaneAgentState> {
    if reported.is_some() {
        return reported;
    }
    let Some(hook) = hook else {
        return observed;
    };
    if hook.state != plexi_protocol::AgentState::Idle {
        if hook_reported_at.is_none() && observed.is_some() {
            return observed;
        }
        return Some(hook);
    }
    let hook_is_stale = hook_reported_at
        .is_some_and(|reported| now.saturating_duration_since(reported) >= HOOK_AGENT_FRESHNESS);
    let contradicts_idle = observed.is_some_and(|observed| {
        observed.agent == hook.agent && observed.state == plexi_protocol::AgentState::Working
    });
    if hook_is_stale && contradicts_idle {
        observed
    } else {
        Some(hook)
    }
}

/// A portal pane points at a child context and caches its rolled-up state.
pub struct PortalPane {
    pub pane_id: PaneId,
    pub target_context_id: u64,
    pub context_state: Option<plexi_protocol::ContextState>,
}

impl Pane {
    pub fn id(&self) -> PaneId {
        match self {
            Pane::Terminal(t) => t.id,
            Pane::View(a) => a.id,
            Pane::Portal(p) => p.pane_id,
        }
    }

    pub fn as_terminal(&self) -> Option<&TerminalPane> {
        match self {
            Pane::Terminal(t) => Some(t),
            _ => None,
        }
    }

    /// The terminal process this slot runs, whether it is the top occupant
    /// or covered by an overlay. A covered terminal keeps running, so every
    /// question about who a live process is (its socket peer, posture, role)
    /// is asked of it, never of the overlay (stint 1632).
    pub(crate) fn terminal_incarnation(&self) -> Option<&TerminalPane> {
        match self {
            Pane::Terminal(t) => Some(t),
            Pane::View(view) => view
                .overlay_replaced
                .as_deref()
                .and_then(Pane::terminal_incarnation),
            Pane::Portal(_) => None,
        }
    }

    /// Hand the Explorer preferences to every view in this slot, covered or
    /// not.
    pub(crate) fn apply_explorer_prefs(&mut self, prefs: &crate::file_browser::ExplorerPrefs) {
        if let Pane::View(view) = self {
            if let ViewRuntime::Builtin(app) = &mut view.runtime {
                app.apply_explorer_prefs(prefs);
            }
            if let Some(covered) = view.overlay_replaced.as_deref_mut() {
                covered.apply_explorer_prefs(prefs);
            }
        }
    }

    /// The registered child of a builtin view under this slot's ID.
    pub(crate) fn child_call_binding(&self) -> Option<crate::app::view_trait::ChildCallBinding<'_>> {
        let view = self.as_view()?;
        let current = match &view.runtime {
            ViewRuntime::Builtin(runtime) => runtime.child_call_binding(),
            _ => None,
        };
        current.or_else(|| view.overlay_replaced.as_deref()?.child_call_binding())
    }

    /// Revoke terminal and builtin child credentials at logical removal,
    /// including those of any covered pane.
    pub(crate) fn revoke_credentials(&mut self) {
        match self {
            Pane::Terminal(t) => t.revoke_credentials(),
            Pane::View(view) => {
                if let ViewRuntime::Builtin(runtime) = &mut view.runtime {
                    runtime.stop_bound_child();
                }
                if let Some(covered) = view.overlay_replaced.as_deref_mut() {
                    covered.revoke_credentials();
                }
            }
            Pane::Portal(_) => {}
        }
    }

    /// [`Self::terminal_incarnation`], mutably: the terminal in this slot,
    /// covered by an overlay or not.
    pub(crate) fn terminal_incarnation_mut(&mut self) -> Option<&mut TerminalPane> {
        match self {
            Pane::Terminal(t) => Some(t),
            Pane::View(view) => view
                .overlay_replaced
                .as_deref_mut()
                .and_then(Pane::terminal_incarnation_mut),
            Pane::Portal(_) => None,
        }
    }

    pub fn as_terminal_mut(&mut self) -> Option<&mut TerminalPane> {
        match self {
            Pane::Terminal(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_view(&self) -> Option<&ViewPane> {
        match self {
            Pane::View(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_view_mut(&mut self) -> Option<&mut ViewPane> {
        match self {
            Pane::View(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_portal(&self) -> Option<&PortalPane> {
        match self {
            Pane::Portal(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_portal_mut(&mut self) -> Option<&mut PortalPane> {
        match self {
            Pane::Portal(p) => Some(p),
            _ => None,
        }
    }

    /// True if this pane is an active agent pane (terminal agent or plugin agent).
    pub fn is_agent_pane(&self) -> bool {
        match self {
            Pane::Terminal(t) => t.is_agent_pane(),
            Pane::View(a) => a.agent.is_some(),
            Pane::Portal(_) => false,
        }
    }

    /// The pane's agent state, from the shared detector's two signal sources:
    /// hook-reported state (`SetAgentState`, authoritative while fresh and
    /// whenever Working) plus the host-observed synthesis from
    /// `tick_terminal_activity` (known agent process in the PTY foreground +
    /// output-settle state). A stale hook Idle may yield to corroborated
    /// observed Working until the output settles again.
    /// Every consumer — `pane list`, `pane state`, the `pane new --agent`
    /// boot predicate — reads through here, so they stay correct together.
    pub fn agent(&self) -> Option<&plexi_protocol::PaneAgentState> {
        match self {
            Pane::Terminal(t) => t.selected_agent(std::time::Instant::now()),
            Pane::View(a) => a
                .agent
                .as_ref()
                .or_else(|| a.overlay_replaced.as_deref().and_then(Pane::agent)),
            Pane::Portal(_) => None,
        }
    }

    /// Agent report with terminal exit and completion precedence applied.
    pub(crate) fn effective_agent(&self) -> Option<plexi_protocol::PaneAgentState> {
        match self {
            Pane::Terminal(t) => {
                let mut report = self.agent().cloned().or_else(|| {
                    t.is_agent_pane().then(|| plexi_protocol::PaneAgentState {
                        pane_id: t.id,
                        state: plexi_protocol::AgentState::Idle,
                        agent: t
                            .agent_harness
                            .clone()
                            .or_else(|| t.standby_session.as_ref().map(|s| s.harness.clone()))
                            .unwrap_or_default(),
                        detail: None,
                        session_id: t.agent_session_id.clone(),
                    })
                })?;
                (report.state, report.detail) = t.effective_agent_state();
                Some(report)
            }
            Pane::View(_) => self.agent().cloned(),
            Pane::Portal(_) => None,
        }
    }

    /// App-reported pip status, checking the outer plugin then any overlay-replaced
    /// pane underneath (mirrors `agent()`).
    pub fn pip_status(&self) -> Option<plexi_protocol::PipStatus> {
        match self {
            Pane::View(a) => a
                .pip_status
                .or_else(|| a.overlay_replaced.as_deref().and_then(Pane::pip_status)),
            Pane::Terminal(_) | Pane::Portal(_) => None,
        }
    }

    /// A plugin's yellow health pip keeps its color without implying agent work.
    pub fn static_health_pip(&self) -> bool {
        self.pip_status() == Some(plexi_protocol::PipStatus::Yellow)
            && !self
                .agent()
                .is_some_and(|agent| agent.state == plexi_protocol::AgentState::Working)
    }

    /// Activity state for the unified activity dot. Generic terminal process
    /// liveness is tracked separately and does not imply agent activity.
    /// A terminal shows its live children's roll-up when it outranks its own.
    pub fn effective_activity(&self) -> Option<&plexi_protocol::AgentState> {
        match self {
            Pane::Terminal(t) => t.shown_state(self.own_activity()),
            _ => self.own_activity(),
        }
    }

    fn own_activity(&self) -> Option<&plexi_protocol::AgentState> {
        if let Some(pip) = self.pip_status() {
            return Some(pip.as_agent_state());
        }
        if let Pane::Terminal(t) = self {
            if t.is_agent_pane() && (t.exited || t.completion_stands() || t.waits()) {
                use plexi_protocol::AgentState;
                return Some(match t.effective_agent_state().0 {
                    AgentState::Working => &AgentState::Working,
                    AgentState::Idle => &AgentState::Idle,
                    AgentState::NeedsYou => &AgentState::NeedsYou,
                    AgentState::Blocked => &AgentState::Blocked,
                    AgentState::Failed => &AgentState::Failed,
                    AgentState::Interrupted => &AgentState::Interrupted,
                    AgentState::Completed => &AgentState::Completed,
                    AgentState::ExitedUnreported => &AgentState::ExitedUnreported,
                });
            }
        }
        if let Some(a) = self.agent() {
            return Some(&a.state);
        }
        match self {
            Pane::Terminal(_) => None,
            Pane::View(a) => a
                .overlay_replaced
                .as_deref()
                .and_then(Pane::effective_activity),
            Pane::Portal(_) => None,
        }
    }

    pub fn set_agent(&mut self, agent: Option<plexi_protocol::PaneAgentState>) -> bool {
        self.set_agent_with_dirty(agent).0
    }

    /// Set the pane's agent state and return `(found, session_or_state_changed)`.
    /// Callers on `PlexiApp` use the second boolean to trigger `mark_workspace_dirty()`
    /// whenever `session_id` or `state` transitions so crashes never lose active
    /// session IDs or states.
    pub fn set_agent_with_dirty(
        &mut self,
        agent: Option<plexi_protocol::PaneAgentState>,
    ) -> (bool, bool) {
        match self {
            Pane::Terminal(t) => {
                let prev_state = t.agent.as_ref().map(|a| a.state.clone());
                let prev_session = t
                    .agent_session_id
                    .clone()
                    .or_else(|| t.agent.as_ref().and_then(|a| a.session_id.clone()));
                let mut agent = agent;
                if let Some(ref mut a) = agent {
                    if let Some(ref sid) = a.session_id {
                        if !sid.trim().is_empty() {
                            t.agent_session_id = Some(sid.clone());
                        } else {
                            a.session_id = t.agent_session_id.clone();
                        }
                    } else if t.agent_session_id.is_some() {
                        a.session_id = t.agent_session_id.clone();
                    }
                    if t.agent_harness.is_none()
                        && crate::cli::AgentHarness::parse(&a.agent).is_some()
                    {
                        t.agent_harness = Some(a.agent.clone());
                    }
                    if let Some(ref mut standby) = t.standby_session {
                        standby.last_state = a.state.clone();
                        standby.last_detail = a.detail.clone();
                        if a.session_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            standby.session_id = a.session_id.clone();
                        }
                    }
                }
                let new_state = agent.as_ref().map(|a| a.state.clone());
                let new_session = t
                    .agent_session_id
                    .clone()
                    .or_else(|| agent.as_ref().and_then(|a| a.session_id.clone()));
                let changed = prev_state != new_state || prev_session != new_session;
                t.update_fleet_transition(prev_state.as_ref(), new_state.as_ref());
                t.agent_reported_at = agent.as_ref().map(|_| std::time::Instant::now());
                t.agent = agent;
                (true, changed)
            }
            Pane::View(a) => {
                if let Some(replaced) = a.overlay_replaced.as_deref_mut() {
                    replaced.set_agent_with_dirty(agent)
                } else {
                    let prev_state = a.agent.as_ref().map(|s| s.state.clone());
                    let prev_session = a.agent.as_ref().and_then(|s| s.session_id.clone());
                    let new_state = agent.as_ref().map(|s| s.state.clone());
                    let new_session = agent.as_ref().and_then(|s| s.session_id.clone());
                    let changed = prev_state != new_state || prev_session != new_session;
                    a.agent = agent;
                    (true, changed)
                }
            }
            Pane::Portal(_) => (false, false),
        }
    }

    /// Set the plugin-reported pip status. View panes only (mirrors `set_agent`'s
    /// overlay delegation). Terminals and portals have no pip surface → false.
    pub fn set_pip_status(&mut self, status: Option<plexi_protocol::PipStatus>) -> bool {
        match self {
            Pane::View(a) => {
                if let Some(replaced) = a.overlay_replaced.as_deref_mut() {
                    replaced.set_pip_status(status)
                } else {
                    a.pip_status = status;
                    true
                }
            }
            Pane::Terminal(_) | Pane::Portal(_) => false,
        }
    }

    pub fn slots(&self) -> Option<&HashMap<String, PathBuf>> {
        match self {
            Pane::Terminal(t) => Some(&t.slots),
            Pane::View(a) => Some(&a.slots),
            Pane::Portal(_) => None,
        }
    }

    pub fn slots_mut(&mut self) -> Option<&mut HashMap<String, PathBuf>> {
        match self {
            Pane::Terminal(t) => Some(&mut t.slots),
            Pane::View(a) => Some(&mut a.slots),
            Pane::Portal(_) => None,
        }
    }

    /// Returns the target context_id if this is a Portal pane.
    pub fn portal_target(&self) -> Option<u64> {
        match self {
            Pane::Portal(p) => Some(p.target_context_id),
            _ => None,
        }
    }

    /// Resume a Standby agent pane, returning whether it woke.
    pub fn resume_from_standby(&mut self) -> Result<bool, String> {
        match self {
            Pane::Terminal(t) => t.resume_from_standby().map(|command| command.is_some()),
            Pane::View(a) => a
                .overlay_replaced
                .as_deref_mut()
                .map_or(Ok(false), Pane::resume_from_standby),
            Pane::Portal(_) => Ok(false),
        }
    }
}

// ---------------------------------------------------------------------------
// TerminalPane — PTY-only state
// ---------------------------------------------------------------------------

/// An open record says this pane's agent waits on the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PersonWait {
    /// The question. `None` for an approval, whose text only its requester reads.
    pub(crate) detail: Option<String>,
}

/// One permission prompt a harness is showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenPrompt {
    /// The subagent that asked, or the main agent.
    pub(crate) agent_id: Option<String>,
    pub(crate) call: String,
    pub(crate) detail: Option<String>,
    /// The row it filed for the person; a child of an agent files none.
    pub(crate) needs_you_id: Option<String>,
}

/// The foreground agent process this pane observed, fixed to its kernel start time.
#[derive(Debug)]
pub(crate) struct ObservedAgentProcess {
    pub(crate) name: String,
    pid: u32,
    start: crate::platform::process::ProcStart,
}

impl ObservedAgentProcess {
    pub(crate) fn new(pid: u32, name: &str) -> Option<Self> {
        let info = crate::platform::process::process_info(pid)?;
        Some(Self {
            name: name.to_owned(),
            pid,
            start: info.start,
        })
    }

    pub(crate) fn has_exited(&self) -> bool {
        #[cfg(windows)]
        if !super::pane_liveness::pid_is_alive(self.pid) {
            return true;
        }
        // SAFETY: getpgid only reads kernel metadata for the recorded PID.
        #[cfg(unix)]
        if unsafe { libc::getpgid(self.pid as i32) } < 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return true;
        }
        // A recycled PID proves departure as well. An unreadable start time
        // leaves the process's status unknown until a later observation.
        crate::platform::process::process_info(self.pid)
            .is_some_and(|info| info.start != self.start)
    }
}

pub struct TerminalPane {
    _process_group: super::process_cleanup::PaneProcessGroup,
    pub fleet_result: Option<serde_json::Value>,
    pub fleet_seen: bool,
    pub fleet_dismissed: bool,
    pub fleet_done_unseen: bool,
    pub fleet_since: u64,
    /// Milliseconds since the Unix epoch of the last human interaction.
    pub last_interaction_at: u64,
    /// Pane ID — matches the key used in HashMap<PaneId, Pane>.
    pub id: PaneId,
    pub backend: TerminalBackend,
    pub exited: bool,
    /// Observed PTY exit status (`Code`, `Signal`, or `Unknown`), recorded in
    /// `drain_pty_events` or `AgentDone` so `compute_context_state` and crash
    /// retention can distinguish exit 0 from non-zero/signal failures.
    pub(crate) exit_status: Option<crate::host::pane_lifecycle::ExitStatus>,
    pub name: Option<String>,
    /// Context-derived placeholder title displayed before shell integration reports a title.
    pub placeholder_title: Option<String>,
    /// When true, the name was set explicitly by the user and OSC title sequences must not overwrite it.
    pub name_locked: bool,
    pub font_size: f32,
    /// When true, the pane closes automatically when its process exits cleanly with code 0.
    /// Set by `plexi pane new --ephemeral` or `plexi agent spawn --ephemeral`.
    pub ephemeral: bool,
    /// Parent master pane ID (`PLEXI_PARENT_PANE`), used for Tier 1 `Blocked` escalation.
    pub parent_pane_id: Option<u64>,
    /// Host-derived roll-up of live agent descendants (`refresh_agent_rollups`).
    pub(crate) child_rollup: Option<crate::agent::fleet::ChildRollup>,
    /// Spawn-time grouping label. Never an authority or a routing key.
    pub(crate) work_ref: Option<String>,
    /// Header-right pips for live direct children (`refresh_agent_rollups`).
    pub(crate) child_pips: Vec<crate::ui::pane_header::ChildPip>,
    pub(crate) parent_owner: Option<crate::broker::principal::PanePrincipal>,
    /// Unspoofable spawner provenance (`"human"`, `"agent:<name>"`, `"team:<team>/<run_id>"`, `"system"`).
    pub spawned_by: Option<String>,
    /// Queued child `agent done` results waiting for this interactive parent pane to become Idle.
    pub pending_child_results: Vec<crate::workspace::QueuedChildResult>,
    /// Configured or hook-detected CLI agent harness (`claude`, `codex`, `pi`, `agy`).
    pub agent_harness: Option<String>,
    /// Latest captured CLI agent session ID for resume (`claude --resume <id>`, etc.).
    pub agent_session_id: Option<String>,
    /// Optional agent role config name (`.plexi/agents/<name>.toml`).
    pub agent_role: Option<String>,
    /// The named Claude memory identity selected at launch.
    pub(crate) claude_memory: Option<crate::agent::memory::ClaudeMemoryIdentity>,
    /// Where the launched definition came from.
    pub(crate) definition_source: Option<crate::agent::source::DefinitionSource>,
    /// The pane's credentials and the authority binding they were issued
    /// from (posture, provenance), fixed at construction (stint 1632).
    /// `None` only for a credential-free fixture.
    credentials: Option<crate::pane_ops::construct::PaneCredentials>,
    /// The kernel start time of the shell this pane spawned, read right
    /// after the spawn and, if that read failed, again on first use. A socket
    /// peer is this pane's process when its ancestor matches the pid and
    /// this start time (stint 1285).
    shell_start: std::sync::OnceLock<crate::platform::process::ProcStart>,
    /// Test only: the late read of the shell's start time fails too.
    #[cfg(test)]
    shell_start_unreadable_for_test: bool,
    /// Latest blocked reason reported by hook or `plexi agent ask`.
    pub last_blocked_reason: Option<plexi_protocol::AgentBlockedReason>,
    /// Cached tail preview preserved across Standby / Interrupted restore.
    pub tail_preview: Option<String>,
    /// Set when the agent explicitly completed via `plexi agent done` or clean ephemeral exit.
    pub agent_completed: bool,
    /// A prompt started a turn after the last completion, so the `completed`
    /// slot describes earlier work (stint 1890).
    pub turn_since_completed: bool,
    /// What the agent is waiting on the person for. Written only by
    /// [`crate::app::PlexiApp::sync_person_waits`], from the open records.
    pub(crate) waiting_on_person: Option<PersonWait>,
    /// Claude permission prompts still on screen. Reports from subagents and
    /// sibling tools do not end them (stint 1890).
    pub(crate) open_prompts: Vec<OpenPrompt>,
    /// The agent launch the host started in this pane, if it has not ended.
    /// Set only through [`TerminalPane::begin_agent_launch`]; ended only by
    /// [`TerminalPane::observe_agent_launch`] (stint 1396).
    pub agent_launch: Option<AgentLaunch>,
    /// When present, this background/sub-context agent pane was restored into lightweight
    /// `[Plexi Standby]` and has not yet launched its agent CLI process.
    pub standby_session: Option<crate::workspace::SavedAgentSession>,
    /// Resume command captured when entering Standby, so rendering never probes session files.
    pub(crate) standby_resume_command: Option<crate::cli::agent::ResumeCommand>,
    /// Working directory captured when entering `[Plexi Standby]`.
    pub standby_cwd: Option<PathBuf>,
    /// Working directory configured when spawning the PTY backend.
    pub initial_cwd: Option<PathBuf>,
    /// Most recent CLI resume invocation dispatched by startup restore or Standby wake.
    pub last_resumed_command: Option<String>,
    /// Last OSC 2 title string the process wrote, tracked independently of `name` and `name_locked`.
    /// Used by FocusChanged events to record what was running in the pane.
    pub pty_title: Option<String>,
    /// Cached result for the workspace-scope badge. The actual probe hits the
    /// OS for the child process cwd, so the render path throttles it.
    pub(crate) outside_workspace_cached: bool,
    /// The person asked, from this sealed pane's notice, for a new pane in
    /// its place (stint 1632). Taken by the tiling pass.
    pub(crate) reopen_requested: bool,
    pub(crate) outside_workspace_checked_at: Option<std::time::Instant>,
    pub(crate) outside_workspace_root: Option<PathBuf>,
    pub agent: Option<plexi_protocol::PaneAgentState>,
    /// Receipt time of the latest lifecycle hook report. Used only to bound
    /// how long hook Idle suppresses contradictory host-observed Working.
    pub(crate) agent_reported_at: Option<std::time::Instant>,
    /// Host-observed agent state, synthesized in `tick_terminal_activity`
    /// when a known agent binary holds the PTY foreground: identity from the
    /// foreground process name or interpreter script argv, state from the
    /// agent-output settle (`observed_output_state`). Covers both the pre-hook boot
    /// window and stale hook-Idle gaps.
    pub observed_agent: Option<plexi_protocol::PaneAgentState>,
    /// Last detected foreground agent, retained across suspension to detect exit.
    pub(crate) last_observed_agent: Option<ObservedAgentProcess>,
    /// Agent state mapped from OSC 7501 program-status records, refreshed in
    /// `tick_terminal_activity`. Highest-priority signal: when set it wins over
    /// hook and observed state; `None` leaves the old selection untouched.
    pub reported_7501: Option<plexi_protocol::PaneAgentState>,
    /// Host-observed terminal activity (foreground process running, exited),
    /// polled via `tcgetpgrp` in `tick_terminal_activity`. Separate from
    /// `agent`, which is hook-reported; `agent` wins when both are present.
    pub activity: Option<plexi_protocol::AgentState>,
    pub slots: HashMap<String, PathBuf>,
    /// When this pane last produced *any* PTY event, stamped in
    /// `drain_pty_events`. `pane send --submit` settles on the absence of these:
    /// a quiet window here means the program has finished redrawing and is ready
    /// for Enter. This is deliberately not the capture cursor — an in-place TUI
    /// redraw (Claude Code, Codex) never advances that counter, so it would
    /// report a busy pane as idle.
    pub last_pty_output_at: Option<std::time::Instant>,
    /// When the pane last changed the text on screen without the host
    /// provoking it. Observed agent state settles on this
    /// (`observed_output_state`), so neither an idle agent's resize repaint
    /// (stints 1231, 1438) nor a timer repaint of the same text counts as
    /// agent activity.
    pub(crate) last_agent_activity_at: Option<std::time::Instant>,
    /// `backend.visible_text_fingerprint()` when output was last examined.
    pub(crate) screen_fingerprint: Option<u64>,
    /// When output last changed the text on screen, host-induced or not. The
    /// settle falls back to this before the agent has activity of its own.
    pub(crate) last_screen_change_at: Option<std::time::Instant>,
    /// The resize commit whose quiet window already traced ignored output.
    host_induced_output_logged_for: Option<std::time::Instant>,
    /// OSC 7501 program-status records, fed by the PTY byte tap.
    pub program_status: crate::program_status::SharedProgramStatus,
    /// Test-only copy of the environment handed to the PTY constructor.
    #[cfg(test)]
    pub spawn_env: HashMap<String, String>,
}

/// An agent launch the host started in a terminal pane (stint 1396).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLaunch {
    pub started: std::time::Instant,
    pub kind: AgentLaunchKind,
    /// The activity tick has seen this launch run. For a
    /// [`AgentLaunchKind::Command`], anything running in the pane; for a
    /// [`AgentLaunchKind::TypedResume`], the detector naming its harness.
    pub seen_running: bool,
}

/// How the host started the agent, which decides what proves it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLaunchKind {
    /// A host-dispatched shell command: a spawned agent pane, a restored
    /// pane that auto-resumes, or an alias typed by `pane new --agent`.
    Command,
    /// A resume command typed into the pane's existing interactive shell (a
    /// Standby wake). Only the host detector naming `harness` in the PTY
    /// foreground proves it ran; a hook's child or a slow prompt does not.
    TypedResume { harness: String },
}

/// Terminal rows the Agents palette preview reads from the bottom of a pane.
/// Sized to clear an inline TUI's input box and status lines.
pub const PALETTE_PREVIEW_ROWS: usize = 20;

/// How long a [`AgentLaunchKind::Command`] launch never seen running may sit
/// at a bare prompt before it counts as ended. A launch seen running ends on
/// the first bare prompt; this never expires a running agent.
pub const AGENT_LAUNCH_START_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Safety expiry for a [`AgentLaunchKind::TypedResume`] the detector never
/// saw run, such as a resume line cleared with Ctrl-C at the prompt.
pub const TYPED_RESUME_EXPIRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Why a terminal pane could not start: its PTY spawn failed (stint 1499).
#[derive(Debug)]
pub struct TerminalSpawnError {
    pub pane_id: u64,
    pub program: String,
    pub working_directory: Option<PathBuf>,
    pub cause: String,
}

impl std::fmt::Display for TerminalSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "terminal {}: PTY spawn of {} in {} failed: {}",
            self.pane_id,
            self.program,
            self.working_directory.as_deref().map_or_else(
                || "the default directory".to_string(),
                |dir| dir.display().to_string()
            ),
            self.cause
        )
    }
}

impl std::error::Error for TerminalSpawnError {}

impl TerminalPane {
    /// Start a constructed terminal under `credentials` (see
    /// `PlexiApp::construct_terminal`, the only production caller).
    pub(crate) fn start(
        id: u64,
        ctx: egui::Context,
        tx: Sender<(u64, PtyEvent)>,
        settings: BackendSettings,
        default_font_size: f32,
        credentials: crate::pane_ops::construct::PaneCredentials,
    ) -> Result<Self, TerminalSpawnError> {
        Self::spawn(id, ctx, tx, settings, default_font_size, Some(credentials))
    }

    /// A terminal with no credentials and no authority binding, for test and
    /// scene fixtures that need a live PTY. Its posture is the broker
    /// default; nothing can authenticate as it.
    #[cfg(test)]
    pub(crate) fn fixture(
        id: u64,
        ctx: egui::Context,
        tx: Sender<(u64, PtyEvent)>,
        settings: BackendSettings,
        default_font_size: f32,
    ) -> Result<Self, TerminalSpawnError> {
        Self::spawn(id, ctx, tx, settings, default_font_size, None)
    }

    fn spawn(
        id: u64,
        ctx: egui::Context,
        tx: Sender<(u64, PtyEvent)>,
        mut settings: BackendSettings,
        default_font_size: f32,
        credentials: Option<crate::pane_ops::construct::PaneCredentials>,
    ) -> Result<Self, TerminalSpawnError> {
        settings.env.insert(
            super::process_cleanup::SESSION_ENV.into(),
            super::process_cleanup::session_marker().into(),
        );
        let ephemeral = settings
            .env
            .get("PLEXI_EPHEMERAL")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let parent_pane_id = settings
            .env
            .get("PLEXI_PARENT_PANE")
            .and_then(|v| v.parse::<u64>().ok());
        let spawned_by = credentials
            .as_ref()
            .map(|c| c.authority().grant().spawned_by.clone())
            .or_else(|| settings.env.get("PLEXI_SPAWNED_BY").cloned())
            .filter(|s| !s.trim().is_empty())
            // A pane nobody stamped (new window/split/first shell) was opened by the
            // person at the desktop; agent and system spawners stamp themselves.
            .or_else(|| Some("human".to_string()));
        let agent_harness = settings.env.get("PLEXI_AGENT_HARNESS").cloned();
        let agent_role = settings.env.get("PLEXI_AGENT_ROLE").cloned();

        let initial_cwd = settings.working_directory.clone();
        let placeholder_title = if settings.env.contains_key("PLEXI_CONTEXT_NAME") {
            let context_name = settings
                .env
                .get("PLEXI_CONTEXT_NAME")
                .cloned()
                .unwrap_or_default();
            let context_root = settings.env.get("PLEXI_CONTEXT_ROOT").map(PathBuf::from);
            crate::pane_ops::create::derive_context_placeholder_title(
                &context_name,
                settings.working_directory.as_deref(),
                context_root.as_deref(),
            )
        } else {
            None
        };
        if let Some(ref placeholder) = placeholder_title {
            log::info!(
                "terminal_pane: initialized stable pane chrome for pane_id={id} placeholder_title={placeholder:?} provenance={spawned_by:?}"
            );
        }
        #[cfg(test)]
        let spawn_env = settings.env.clone();
        let program_status = crate::program_status::SharedProgramStatus::default();
        settings.byte_tap = Some(egui_term::ByteTapHandle::new(
            crate::program_status::ProgramStatusTap::new(id, program_status.clone()),
        ));
        let program = settings.shell.clone();
        let working_directory = settings.working_directory.clone();
        #[cfg(test)]
        if let Err(cause) = crate::pane_ops::construct::probes::backend_entry(&settings) {
            let error = TerminalSpawnError {
                pane_id: id,
                program,
                working_directory,
                cause,
            };
            log::error!("{error}");
            return Err(error);
        }
        let backend = match TerminalBackend::new(id, ctx, tx, settings) {
            Ok(b) => b,
            Err(e) => {
                let error = TerminalSpawnError {
                    pane_id: id,
                    program,
                    working_directory,
                    cause: e.to_string(),
                };
                log::error!("{error}");
                return Err(error);
            }
        };
        let process_group = super::process_cleanup::PaneProcessGroup::record(backend.child_pid());
        let shell_start =
            crate::platform::process::process_info(backend.child_pid()).map(|info| info.start);
        log::info!(
            "terminal_pane: pane_id={id} shell pid={} start_recorded={}",
            backend.child_pid(),
            shell_start.is_some()
        );
        let shell_start_cell = std::sync::OnceLock::new();
        if let Some(start) = shell_start {
            let _ = shell_start_cell.set(start);
        }
        Ok(Self {
            _process_group: process_group,
            shell_start: shell_start_cell,
            #[cfg(test)]
            shell_start_unreadable_for_test: false,
            id,
            backend,
            exited: false,
            exit_status: None,
            name: None,
            placeholder_title,
            name_locked: false,
            font_size: default_font_size,
            ephemeral,
            parent_owner: None,
            parent_pane_id,
            child_rollup: None,
            work_ref: None,
            child_pips: Vec::new(),
            spawned_by,
            pending_child_results: Vec::new(),
            agent_harness,
            agent_session_id: None,
            agent_role,
            claude_memory: None,
            definition_source: None,
            credentials,
            last_blocked_reason: None,
            tail_preview: None,
            agent_completed: false,
            turn_since_completed: false,
            waiting_on_person: None,
            open_prompts: Vec::new(),
            agent_launch: None,
            standby_session: None,
            standby_resume_command: None,
            standby_cwd: None,
            initial_cwd,
            last_resumed_command: None,
            pty_title: None,
            outside_workspace_cached: false,
            reopen_requested: false,
            outside_workspace_checked_at: None,
            outside_workspace_root: None,
            fleet_result: None,
            fleet_seen: false,
            fleet_dismissed: false,
            fleet_done_unseen: false,
            fleet_since: crate::platform::clock::now_secs(),
            last_interaction_at: 0,
            agent: None,
            agent_reported_at: None,
            observed_agent: None,
            last_observed_agent: None,
            reported_7501: None,
            activity: None,
            slots: HashMap::new(),
            last_pty_output_at: None,
            last_agent_activity_at: None,
            screen_fingerprint: None,
            last_screen_change_at: None,
            host_induced_output_logged_for: None,
            program_status,
            #[cfg(test)]
            spawn_env,
        })
    }

    /// Return the active display name for pane chrome: the explicit or shell-reported
    /// title when present, falling back to the context-derived placeholder title.
    pub fn display_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.placeholder_title.as_deref())
    }

    /// True if this terminal pane is or was an agent pane (configured harness/role,
    /// hook-reported agent, host-observed agent, or restored Standby session).
    pub fn is_agent_pane(&self) -> bool {
        self.agent_harness.is_some()
            || self.agent_role.is_some()
            || self.agent.is_some()
            || self.reported_7501.is_some()
            || self.observed_agent.is_some()
            || self.standby_session.is_some()
    }

    /// Whether `pid` started at `start` is this pane's shell process: the
    /// same pid AND the same kernel incarnation (stint 1285).
    pub(crate) fn is_shell_process(
        &self,
        pid: u32,
        start: crate::platform::process::ProcStart,
    ) -> bool {
        if self.backend.child_pid() != pid {
            return false;
        }
        let recorded = self.shell_start.get().copied().or_else(|| {
            // The read at spawn failed: try again now, while the shell lives.
            if self.exited {
                return None;
            }
            #[cfg(test)]
            if self.shell_start_unreadable_for_test {
                return None;
            }
            let start = crate::platform::process::process_info(pid)?.start;
            log::info!("terminal_pane: pane_id={} shell start recorded late", self.id);
            Some(*self.shell_start.get_or_init(|| start))
        });
        match recorded {
            Some(recorded) => recorded == start,
            // Still unreadable: match the live shell by pid alone, as alpha
            // did, rather than turn the pane's own shell into an outside
            // process (Codex 3290 r3).
            None => {
                log::info!(
                    "terminal_pane: pane_id={} shell start unreadable; matched by pid as alpha did",
                    self.id
                );
                !self.exited
            }
        }
    }

    /// Test only: the start-time read at spawn failed.
    #[cfg(test)]
    pub(crate) fn forget_shell_start_for_test(&mut self, late_read_fails: bool) {
        self.shell_start = std::sync::OnceLock::new();
        self.shell_start_unreadable_for_test = late_read_fails;
    }

    /// Why this pane's authority could not be established, when it could
    /// not: the pane says so in itself.
    pub(crate) fn sealed_reason(&self) -> Option<crate::broker::pane_authority::SealReason> {
        self.authority().and_then(|a| a.grant().sealed_reason())
    }

    /// The pane was opened by a desktop action: the one fact "human owned"
    /// still means. It grants no authority to a socket caller in the pane
    /// (stint 1285).
    pub(crate) fn is_desktop_granted(&self) -> bool {
        self.authority().is_some_and(|a| a.grant().is_desktop())
    }

    /// Human-readable provenance badge for GUI headers (`"spawned by you"`, `"spawned by researcher"`, etc.).
    pub fn spawned_by_badge(&self) -> Option<String> {
        format_spawned_by_badge(self.spawned_by.as_deref())
    }

    /// True when this terminal pane is running an idle shell (not exited, not an
    /// agent pane, and no foreground child process is running on the PTY).
    pub fn is_idle_shell(&self) -> bool {
        if self.exited || self.is_agent_pane() {
            return false;
        }
        if matches!(
            self.activity,
            Some(plexi_protocol::AgentState::Working | plexi_protocol::AgentState::Completed)
        ) {
            return false;
        }
        let shell_pid = self.backend.child_pid();
        let fg = self.backend.foreground_pid();
        !fg.is_some_and(|fg| fg > 0 && fg != shell_pid as i32)
    }
    /// True when this agent pane is currently in lightweight `[Plexi Standby]`.
    pub fn is_standby(&self) -> bool {
        self.standby_session.is_some()
    }

    /// Record that the host just launched or resumed an agent in this pane.
    /// Every path that starts an agent process calls this: a spawned agent
    /// pane, a restored pane that auto-resumes, and a Standby wake.
    pub fn begin_agent_launch(&mut self, kind: AgentLaunchKind) {
        log::info!("agent launch: pane {} {kind:?} began", self.id);
        self.agent_launch = Some(AgentLaunch {
            started: std::time::Instant::now(),
            kind,
            seen_running: false,
        });
    }

    /// End the agent launch once the shell is back at its own prompt, and only
    /// on positive evidence: the shell holds the PTY foreground, a successful
    /// child count is zero, the shell has left its launch command (it is
    /// readable, is not still the host's pre-exec fork, and no longer carries
    /// `-c`), and the launch was seen running (see [`AgentLaunch`]) or its
    /// start window passed ([`AGENT_LAUNCH_START_GRACE`] for a command,
    /// [`TYPED_RESUME_EXPIRY`] for a typed resume, logged). `fg_agent` is the
    /// known agent the detector found leading the PTY foreground this tick.
    /// An observation that fails or is missing keeps the launch running, so an
    /// unknown never reads as an absent agent. Returns true when it ended.
    pub fn observe_agent_launch(
        &mut self,
        fg_pgid: Option<i32>,
        children: &std::io::Result<usize>,
        fg_agent: Option<&str>,
    ) -> bool {
        let Some(launch) = self.agent_launch.as_mut() else {
            return false;
        };
        if self.exited {
            return false;
        }
        let shell_pid = self.backend.child_pid();
        let ran = match &launch.kind {
            AgentLaunchKind::Command => {
                fg_pgid.is_some_and(|fg| fg != shell_pid as i32)
                    || matches!(children, Ok(n) if *n > 0)
            }
            AgentLaunchKind::TypedResume { harness } => fg_agent.is_some_and(|agent| {
                crate::host::shell::known_agent_process(harness).unwrap_or(harness) == agent
            }),
        };
        if ran {
            launch.seen_running = true;
        }
        if fg_pgid != Some(shell_pid as i32) || !matches!(children, Ok(0)) {
            return false;
        }
        if !launch.seen_running {
            let window = match launch.kind {
                AgentLaunchKind::Command => AGENT_LAUNCH_START_GRACE,
                AgentLaunchKind::TypedResume { .. } => TYPED_RESUME_EXPIRY,
            };
            if launch.started.elapsed() < window {
                return false;
            }
            log::info!(
                "agent launch: pane {} {:?} never seen running after {:?}; expiring at a bare prompt",
                self.id,
                launch.kind,
                launch.started.elapsed()
            );
        }
        let host_name = std::env::current_exe().ok().and_then(|exe| {
            exe.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        });
        let name = crate::host::shell::get_pid_name(shell_pid);
        let left_launch = crate::host::shell::get_pid_argv(shell_pid)
            .is_some_and(|argv| !argv.iter().any(|arg| arg == "-c"));
        if name.is_none() || name == host_name || !left_launch {
            return false;
        }
        self.agent_launch = None;
        true
    }

    /// Formatted `[Plexi Standby]` label and resume instruction when this pane is in Standby.
    pub fn standby_banner(&self) -> Option<String> {
        let s = self.standby_session.as_ref()?;
        let label = self
            .name
            .as_deref()
            .or(self.agent_role.as_deref())
            .unwrap_or(&s.harness);
        let cwd = self
            .standby_cwd
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "unknown directory".to_string());
        if crate::app::is_finished_script_session(s) {
            return Some(format!(
                "[Plexi] {label} · {cwd}\nscript · finished ({:?})\n[done]",
                s.last_state
            ));
        }
        let session_line = standby_session_line(s, self.standby_resume_command.as_ref());
        let session_line = match (&s.last_state, &s.last_detail) {
            (plexi_protocol::AgentState::Failed, Some(error)) => {
                format!("{session_line}\n{error}")
            }
            _ => session_line,
        };
        Some(format!(
            "[Plexi Standby] {label} · {cwd}\n{session_line}\n[Enter] resume"
        ))
    }

    /// Exit `[Plexi Standby]` and dispatch the Harness Adapter resume command
    /// into the terminal's PTY in its restored `cwd`.
    pub fn resume_from_standby(&mut self) -> Result<Option<String>, String> {
        let Some(standby) = self.standby_session.as_ref() else {
            return Ok(None);
        };
        if crate::app::is_finished_script_session(standby) {
            return Ok(None);
        }
        let harness = crate::cli::AgentHarness::parse(&standby.harness);
        let cwd = self
            .standby_cwd
            .as_deref()
            .or(self.initial_cwd.as_deref());
        let profile_dir = crate::config::config_dir();
        let cmd = self.standby_resume_command.clone().or_else(|| {
            crate::cli::agent::RecordedAgent::of_session(standby, cwd)
                .map(|agent| agent.restore(standby.session_id.as_deref(), &profile_dir))
        });
        let cmd = match (cmd, standby.claude_memory.as_ref()) {
            (Some(command), memory) => crate::cli::agent::bind_saved_claude_memory(
                command,
                memory,
                &standby.harness,
                standby.config_name.as_deref(),
                standby.ephemeral,
            )
            .map(Some),
            (None, Some(_)) => Err(format!(
                "invalid Claude memory binding for harness={}",
                standby.harness
            )),
            (None, None) => Ok(None),
        };
        let cmd = cmd.and_then(|cmd| {
            cmd.map(|cmd| {
                let launch_command = crate::cli::agent::with_resume_hooks(
                    harness,
                    &cmd,
                    standby.session_id.as_deref(),
                    standby.claude_memory.is_some(),
                );
                typed_command(&launch_command, &profile_dir, self.id).map(|typed| (cmd, typed))
            })
            .transpose()
        });
        let cmd = cmd.inspect_err(|error| self.report_restore_error(error))?;
        let Some(standby) = self.standby_session.take() else {
            return Ok(None);
        };
        self.standby_resume_command = None;
        if let Some((resume_cmd, typed)) = &cmd {
            if harness.is_some_and(|h| {
                standby
                    .session_id
                    .as_deref()
                    .is_some_and(|sid| !h.session_exists(sid))
            }) {
                self.agent_session_id = None;
                if let Some(ref mut a) = self.agent {
                    a.session_id = None;
                }
            }
            let line = if standby.ephemeral {
                format!("{typed}; exit $?\n")
            } else {
                format!("{typed}\n")
            };
            self.backend
                .process_command(egui_term::BackendCommand::Write(line.into_bytes()));
            self.last_resumed_command = Some(resume_cmd.shown.clone());
            self.begin_agent_launch(AgentLaunchKind::TypedResume {
                harness: standby.harness.clone(),
            });
        }
        log::info!(
            "standby: resumed agent pane {} harness={} session_id={:?}",
            self.id,
            standby.harness,
            standby.session_id
        );
        Ok(Some(cmd.map_or(standby.harness, |(cmd, _)| cmd.shown)))
    }

    pub(crate) fn report_restore_error(&mut self, error: &str) {
        log::error!("agent_restore: cannot resume pane {}: {error}", self.id);
        if let Some(session) = &mut self.standby_session {
            session.last_state = plexi_protocol::AgentState::Failed;
            session.last_detail = Some(error.to_owned());
        }
        if let Some(agent) = &mut self.agent {
            agent.state = plexi_protocol::AgentState::Failed;
            agent.detail = Some(error.to_owned());
        }
    }

    /// Capture a compact tail preview from the terminal buffer, falling back to
    /// any previously preserved `tail_preview`.
    pub fn capture_tail_preview(&self) -> Option<String> {
        self.tail_preview_window(8, 4)
    }

    /// The last 3 non-blank rows a header pip peeks (stint 2199).
    pub(crate) fn capture_peek(&self) -> Option<String> {
        self.tail_preview_window(8, 3)
    }

    /// Capture the newest [`PALETTE_PREVIEW_ROWS`] non-blank rows, bottom
    /// anchored, so an inline TUI's recent output shows above its input box
    /// and status lines. Standby panes return their saved `tail_preview`.
    pub fn capture_palette_preview(&self) -> Option<String> {
        let preview = self.tail_preview_window(PALETTE_PREVIEW_ROWS, PALETTE_PREVIEW_ROWS);
        log::info!(
            "palette agents: pane {} preview captured {} rows",
            self.id,
            preview.as_deref().map_or(0, |text| text.lines().count())
        );
        preview
    }

    /// Read `window` terminal rows, drop blanks, keep the newest `keep`.
    fn tail_preview_window(&self, window: usize, keep: usize) -> Option<String> {
        if self.is_standby() {
            return self.tail_preview.clone().or_else(|| {
                self.standby_session
                    .as_ref()
                    .and_then(|s| s.tail_preview.clone())
            });
        }
        let lines: Vec<String> = self
            .backend
            .capture_lines(window)
            .into_iter()
            .map(|l| l.trim_end().to_string())
            .filter(|l| !l.trim().is_empty() && !l.contains("[Plexi Standby]"))
            .collect();
        if lines.is_empty() {
            self.tail_preview.clone()
        } else {
            let start = lines.len().saturating_sub(keep);
            Some(lines[start..].join("\n"))
        }
    }

    /// Capture the saved Standby view tail, retaining blank rows between content.
    pub fn capture_standby_scrollback_tail(&self, lines: usize) -> Option<Vec<String>> {
        if self.is_standby() {
            return self
                .standby_session
                .as_ref()
                .and_then(|session| session.standby_scrollback_tail.clone());
        }
        let tail = self.backend.capture_lines(lines);
        (!tail.is_empty()).then_some(tail)
    }

    fn update_fleet_transition(
        &mut self,
        previous: Option<&plexi_protocol::AgentState>,
        next: Option<&plexi_protocol::AgentState>,
    ) {
        use plexi_protocol::AgentState;
        if previous == next {
            return;
        }
        self.fleet_since = crate::platform::clock::now_secs();
        if next == Some(&AgentState::Completed)
            || (previous == Some(&AgentState::Working) && next == Some(&AgentState::Idle))
        {
            self.fleet_done_unseen = true;
            self.fleet_seen = false;
            self.fleet_dismissed = false;
        } else if next == Some(&AgentState::Working) {
            self.fleet_done_unseen = false;
            self.fleet_seen = false;
            self.fleet_dismissed = false;
            self.agent_completed = false;
        } else {
            self.fleet_dismissed = false;
        }
    }

    pub(crate) fn set_reported_7501(&mut self, reported: Option<plexi_protocol::PaneAgentState>) {
        let now = std::time::Instant::now();
        let before = self.selected_agent(now).map(|a| a.state.clone());
        self.reported_7501 = reported;
        let after = self.selected_agent(now).map(|a| a.state.clone());
        self.update_fleet_transition(before.as_ref(), after.as_ref());
    }

    /// Store the host's observation. Returns whether the agent the pane shows
    /// (`selected_agent`: who and in what state) changed; an observation that
    /// a fresher hook or an OSC 7501 report outranks changes nothing visible.
    pub(crate) fn set_observed_agent(
        &mut self,
        observed: Option<plexi_protocol::PaneAgentState>,
    ) -> bool {
        let now = std::time::Instant::now();
        let shown = |t: &Self| {
            t.selected_agent(now)
                .map(|a| (a.agent.clone(), a.state.clone()))
        };
        let before = shown(self);
        self.observed_agent = observed;
        let after = shown(self);
        self.update_fleet_transition(
            before.as_ref().map(|(_, state)| state),
            after.as_ref().map(|(_, state)| state),
        );
        before != after
    }

    /// The agent and state the pane shows now.
    pub(crate) fn shown_agent(&self) -> Option<plexi_protocol::PaneAgentState> {
        self.selected_agent(std::time::Instant::now()).cloned()
    }

    /// Hook, observed and OSC 7501 state merged by `select_terminal_agent`.
    fn selected_agent(&self, now: std::time::Instant) -> Option<&plexi_protocol::PaneAgentState> {
        select_terminal_agent(
            self.reported_7501.as_ref(),
            self.agent.as_ref(),
            self.agent_reported_at,
            self.observed_agent.as_ref(),
            now,
        )
    }

    /// True while PTY output is attributed to the host, not the agent: for
    /// `HOST_INDUCED_QUIET` after a resize reached the program.
    pub(crate) fn host_induced_quiet(&self, now: std::time::Instant) -> bool {
        self.backend
            .last_resize_commit_at()
            .is_some_and(|at| now < at + HOST_INDUCED_QUIET)
    }

    /// Stamp one PTY event. `pane send --submit` settles on every event.
    pub(crate) fn stamp_pty_event(&mut self, now: std::time::Instant) {
        self.last_pty_output_at = Some(now);
    }

    /// After a batch of PTY events: output that left the screen text as it
    /// was (a timer repaint, an escape sequence with nothing to show) is not
    /// agent activity.
    pub(crate) fn observe_screen_change(&mut self, now: std::time::Instant) {
        let fingerprint = self.backend.visible_text_fingerprint();
        if self.screen_fingerprint == Some(fingerprint) {
            return;
        }
        self.screen_fingerprint = Some(fingerprint);
        self.record_pty_event(now);
    }

    /// Stamp output that changed the screen. `last_pty_output_at` always
    /// advances. Agent activity advances outside a host-induced quiet window,
    /// and inside one while the agent is already active: a working agent keeps
    /// working through a resize drag, so only an idle agent's SIGWINCH repaint
    /// is discounted.
    pub(crate) fn record_pty_event(&mut self, now: std::time::Instant) {
        self.last_pty_output_at = Some(now);
        // An agent whose boot settled with no activity of its own is judged
        // on the last screen change, so a resize redraw must not move it.
        let settled_without_activity = self.last_agent_activity_at.is_none()
            && self
                .last_screen_change_at
                .is_some_and(|at| now.saturating_duration_since(at) >= OBSERVED_AGENT_SETTLE);
        if !(settled_without_activity && self.host_induced_quiet(now)) {
            self.last_screen_change_at = Some(now);
        }
        let already_active = self
            .last_agent_activity_at
            .is_some_and(|at| now.saturating_duration_since(at) < OBSERVED_AGENT_SETTLE);
        if !self.host_induced_quiet(now) || already_active {
            self.last_agent_activity_at = Some(now);
            return;
        }
        let commit = self.backend.last_resize_commit_at();
        if self.host_induced_output_logged_for != commit {
            self.host_induced_output_logged_for = commit;
            log::info!(
                "terminal {}: PTY output inside host-induced window ignored for agent state",
                self.id
            );
        }
    }

    /// Observed agent state from the agent-output settle: Idle once the agent
    /// has produced no output of its own for `OBSERVED_AGENT_SETTLE`.
    ///
    /// Before the agent has any output of its own (a fresh boot whose every
    /// byte landed in host-induced windows: the first layout resize, the
    /// focus it took), there is nothing to discount against, so the settle
    /// runs on the last change to the screen text. Otherwise the boot never
    /// settles, and a timer repaint of the same text would keep it Working.
    pub(crate) fn observed_output_state(
        &self,
        now: std::time::Instant,
    ) -> plexi_protocol::AgentState {
        let settled = self
            .last_agent_activity_at
            .or(self.last_screen_change_at)
            .is_some_and(|at| now.saturating_duration_since(at) >= OBSERVED_AGENT_SETTLE);
        if settled {
            plexi_protocol::AgentState::Idle
        } else {
            plexi_protocol::AgentState::Working
        }
    }

    /// Whether the agent's last completion still describes its work.
    pub(crate) fn completion_stands(&self) -> bool {
        self.agent_completed || (!self.turn_since_completed && self.slots.contains_key("completed"))
    }

    /// Whether the live agent is waiting on someone, whatever it reports.
    pub(crate) fn waits(&self) -> bool {
        !self.exited && (self.waiting_on_person.is_some() || !self.open_prompts.is_empty())
    }

    /// `own` unless this pane's child roll-up outranks it (stint 2198).
    pub(crate) fn shown_state<'a>(
        &'a self,
        own: Option<&'a plexi_protocol::AgentState>,
    ) -> Option<&'a plexi_protocol::AgentState> {
        crate::agent::fleet::shown_state(own, self.child_rollup.as_ref())
    }

    /// The state every surface shows: what the agent is waiting on, then its
    /// own state.
    pub(crate) fn effective_agent_state(&self) -> (plexi_protocol::AgentState, Option<String>) {
        use plexi_protocol::AgentState;
        let (state, detail) = self.own_agent_state();
        if self.exited {
            (state, detail)
        } else if let Some(wait) = &self.waiting_on_person {
            (AgentState::NeedsYou, wait.detail.clone().or(detail))
        } else if let Some(prompt) = self.open_prompts.last() {
            (AgentState::Blocked, prompt.detail.clone().or(detail))
        } else {
            (state, detail)
        }
    }

    /// Completion takes precedence over a failed process exit, then the report.
    /// Saved with the session: a record outlives a restart, a wait does not.
    fn own_agent_state(&self) -> (plexi_protocol::AgentState, Option<String>) {
        let report = self.selected_agent(std::time::Instant::now());
        let state = report
            .map(|a| a.state.clone())
            .or_else(|| self.standby_session.as_ref().map(|s| s.last_state.clone()))
            .unwrap_or(plexi_protocol::AgentState::Idle);
        let detail = report.and_then(|a| a.detail.clone()).or_else(|| {
            self.standby_session
                .as_ref()
                .and_then(|s| s.last_detail.clone())
        });
        // A live agent that is working is not completed, whatever it finished.
        let working = state == plexi_protocol::AgentState::Working
            && !self.exited
            && self.standby_session.is_none();
        Self::resolve_agent_state(
            self.completion_stands() && !working,
            self.exited.then_some(self.exit_status).flatten(),
            state,
            detail,
        )
    }

    fn resolve_agent_state(
        completed: bool,
        exit: Option<crate::host::pane_lifecycle::ExitStatus>,
        state: plexi_protocol::AgentState,
        detail: Option<String>,
    ) -> (plexi_protocol::AgentState, Option<String>) {
        if completed || state == plexi_protocol::AgentState::Completed {
            (plexi_protocol::AgentState::Completed, detail)
        } else if let Some(status) = exit.filter(|s| s.is_failure()) {
            (plexi_protocol::AgentState::Failed, Some(status.summary()))
        } else if exit.is_some() && state == plexi_protocol::AgentState::Working {
            (plexi_protocol::AgentState::Interrupted, detail)
        } else {
            (state, detail)
        }
    }

    /// This incarnation's handle to the grant it was constructed under.
    pub(crate) fn authority(
        &self,
    ) -> Option<&std::sync::Arc<crate::broker::pane_authority::LivePaneAuthority>> {
        self.credentials.as_ref().map(|c| c.authority())
    }

    /// The pane's permission ceiling, fixed at admission: `Ok(None)` is the
    /// baseline. A pane with no grant, or a sealed one, is refused.
    pub(crate) fn permission_ceiling(
        &self,
    ) -> Result<
        Option<&crate::broker::PermissionPosture>,
        crate::broker::pane_authority::SealedAuthority,
    > {
        self.authority()
            .ok_or(crate::broker::pane_authority::SealedAuthority {
                reason: crate::broker::pane_authority::SealReason::Unestablished,
            })?
            .grant()
            .posture()
    }

    /// Revoke this pane's credentials at its logical removal, before its
    /// backend is disposed of (stint 1632).
    pub(crate) fn revoke_credentials(&mut self) {
        if let Some(credentials) = self.credentials.as_mut() {
            credentials.revoke();
        }
    }

    #[cfg(test)]
    pub(crate) fn credentials(&self) -> Option<&crate::pane_ops::construct::PaneCredentials> {
        self.credentials.as_ref()
    }

    /// Run this pane under `grant` from now on, with no credential (tests).
    #[cfg(test)]
    pub(crate) fn replace_grant_for_test(
        &mut self,
        grant: crate::broker::pane_authority::PaneAuthority,
    ) {
        let live = crate::broker::pane_authority::LivePaneAuthority::admitted(grant);
        live.mark_live();
        self.credentials = Some(crate::pane_ops::construct::PaneCredentials::without_tokens(
            live,
        ));
    }

    /// Build the persisted [`crate::workspace::SavedAgentSession`] for this pane
    /// if it is an agent pane.
    pub fn build_saved_agent_session(&self) -> Option<crate::workspace::SavedAgentSession> {
        self.build_saved_agent_session_with_scrollback(20)
    }

    /// Build the persisted agent session with a bounded Standby scrollback tail.
    pub fn build_saved_agent_session_with_scrollback(
        &self,
        standby_scrollback_lines: usize,
    ) -> Option<crate::workspace::SavedAgentSession> {
        if !self.is_agent_pane() {
            return None;
        }
        if let Some(ref standby) = self.standby_session {
            let mut s = standby.clone();
            if let Some(ref sid) = self.agent_session_id {
                s.session_id = Some(sid.clone());
            }
            if let Some(ref role) = self.agent_role {
                s.config_name = Some(role.clone());
            }
            if let Ok(Some(posture)) = self.permission_ceiling() {
                s.permission_posture = Some(posture.clone());
            }
            (s.last_state, s.last_detail) = self.own_agent_state();
            s.turn_since_completed = self.turn_since_completed;
            if self.last_blocked_reason.is_some() {
                s.last_blocked_reason = self.last_blocked_reason;
            }
            if self.parent_pane_id.is_some() {
                s.parent_pane_id = self.parent_pane_id;
            }
            if self.spawned_by.is_some() {
                s.spawned_by = self.spawned_by.clone();
            }
            if !self.pending_child_results.is_empty() {
                s.pending_child_results = self.pending_child_results.clone();
            }
            s.fleet_result = self.fleet_result.clone();
            s.fleet_seen = self.fleet_seen;
            s.fleet_dismissed = self.fleet_dismissed;
            s.fleet_done_unseen = self.fleet_done_unseen;
            s.fleet_since = self.fleet_since;
            s.last_interaction_at = self.last_interaction_at;
            s.ephemeral = self.ephemeral;
            if s.tail_preview.is_none() {
                s.tail_preview = self.tail_preview.clone();
            }
            return Some(s);
        }

        let harness = self
            .agent_harness
            .clone()
            .or_else(|| self.agent.as_ref().map(|a| a.agent.clone()))
            .or_else(|| self.observed_agent.as_ref().map(|a| a.agent.clone()))
            .unwrap_or_else(|| "claude".to_string());
        let session_id = self
            .agent_session_id
            .clone()
            .or_else(|| self.agent.as_ref().and_then(|a| a.session_id.clone()));
        let (last_state, last_detail) = self.own_agent_state();

        Some(crate::workspace::SavedAgentSession {
            fleet_result: self.fleet_result.clone(),
            fleet_seen: self.fleet_seen,
            fleet_dismissed: self.fleet_dismissed,
            fleet_done_unseen: self.fleet_done_unseen,
            fleet_since: self.fleet_since,
            last_interaction_at: self.last_interaction_at,
            harness,
            config_name: self.agent_role.clone(),
            claude_memory: self.claude_memory.clone(),
            definition_source: self.definition_source.clone(),
            permission_posture: self.permission_ceiling().ok().flatten().cloned(),
            session_id,
            last_state,
            last_blocked_reason: self.last_blocked_reason,
            last_detail,
            parent_pane_id: self.parent_pane_id,
            spawned_by: self.spawned_by.clone(),
            pending_child_results: self.pending_child_results.clone(),
            ephemeral: self.ephemeral,
            tail_preview: self.capture_tail_preview(),
            standby_scrollback_tail: self.capture_standby_scrollback_tail(standby_scrollback_lines),
            turn_since_completed: self.turn_since_completed,
        })
    }

    /// Build a closed-run [`crate::workspace::AgentHistoryRecord`] for this pane
    /// if it is an agent pane.
    pub fn build_history_record(
        &self,
        context_id: u64,
        context_name: &str,
        cwd: PathBuf,
    ) -> Option<crate::workspace::AgentHistoryRecord> {
        let session = self.build_saved_agent_session()?;
        let summary = self
            .slots
            .get("summary")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| session.last_detail.clone());
        let result = self
            .slots
            .get("result")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .or_else(|| self.fleet_result.clone());
        let closed_at = crate::platform::clock::now_secs();
        let run_id = format!("run-{}-{closed_at}", self.id);
        Some(crate::workspace::AgentHistoryRecord {
            fleet_seen: self.fleet_seen,
            fleet_dismissed: self.fleet_dismissed,
            chat_archived: false,
            run_id,
            pane_id: self.id,
            context_id,
            context_name: context_name.to_string(),
            parent_pane_id: session.parent_pane_id,
            spawned_by: session.spawned_by,
            pane_name: self.name.clone(),
            harness: session.harness,
            config_name: session.config_name,
            claude_memory: session.claude_memory,
            definition_source: session.definition_source,
            permission_posture: session.permission_posture,
            authority: self
                .authority()
                .and_then(|a| serde_json::to_value(a.grant()).ok()),
            session_id: session.session_id,
            cwd,
            ephemeral: session.ephemeral,
            last_state: session.last_state,
            last_blocked_reason: session.last_blocked_reason,
            last_detail: session.last_detail,
            summary,
            result,
            tail_preview: session.tail_preview,
            slots: self.slots.clone(),
            closed_at,
        })
    }

    /// Build the CLI resume invocation (`claude --resume <id>`, `codex resume <id>`,
    /// `pi --session <id>`, `agy --resume <id>`) when both a harness and session ID
    /// have been captured for this terminal pane.
    pub fn resume_command(&self) -> Option<String> {
        let harness_str = self
            .agent_harness
            .as_deref()
            .or_else(|| self.standby_session.as_ref().map(|s| s.harness.as_str()))
            .or_else(|| self.agent.as_ref().map(|a| a.agent.as_str()))
            .or_else(|| self.observed_agent.as_ref().map(|a| a.agent.as_str()))?;
        let harness = crate::cli::AgentHarness::parse(harness_str)?;
        let session_id = self
            .agent_session_id
            .as_deref()
            .or_else(|| {
                self.standby_session
                    .as_ref()
                    .and_then(|s| s.session_id.as_deref())
            })
            .or_else(|| self.agent.as_ref().and_then(|a| a.session_id.as_deref()))?;
        let (role, source, ephemeral) = match &self.standby_session {
            Some(session) => (
                session.config_name.as_deref(),
                crate::agent::source::DefinitionSource::recorded(
                    session.definition_source.as_ref(),
                    session.claude_memory.as_ref(),
                ),
                session.ephemeral,
            ),
            None => (
                self.agent_role.as_deref(),
                crate::agent::source::DefinitionSource::recorded(
                    self.definition_source.as_ref(),
                    self.claude_memory.as_ref(),
                ),
                self.ephemeral,
            ),
        };
        Some(
            crate::cli::agent::RecordedAgent {
                role,
                harness,
                source,
                ephemeral,
                cwd: self.initial_cwd.as_deref(),
            }
            .shown_resume(session_id, &crate::config::config_dir()),
        )
    }
}

/// Badge for a pane its own person opened. It labels an existing header bar but
/// never forces one: every plain shell is human-spawned.
pub const SPAWNED_BY_HUMAN_BADGE: &str = "spawned by you";

/// Format an unspoofable `spawned_by` provenance string into a concise GUI badge.
pub fn format_spawned_by_badge(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    if crate::broker::pane_authority::Spawner::parse(Some(s))
        == crate::broker::pane_authority::Spawner::Desktop
    {
        return Some(SPAWNED_BY_HUMAN_BADGE.to_string());
    }
    if let Some(agent_name) = s.strip_prefix("agent:") {
        let name = agent_name.trim();
        if !name.is_empty() {
            return Some(format!("spawned by {name}"));
        }
    }
    if let Some(team_spec) = s.strip_prefix("team:") {
        let spec = team_spec.trim();
        if !spec.is_empty() {
            return Some(format!("spawned by team:{spec}"));
        }
    }
    if s == "system" {
        return Some("spawned by system".to_string());
    }
    Some(format!("spawned by {s}"))
}

#[cfg(test)]
mod spawn_error_tests {
    use super::*;

    /// Stint 1499: a terminal that cannot start says why, naming the program
    /// and the original cause, instead of returning a bare None.
    #[test]
    fn terminal_spawn_failure_names_the_program_and_the_cause() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let error = match TerminalPane::fixture(
            7,
            egui::Context::default(),
            tx,
            BackendSettings {
                shell: "/nonexistent/plexi-test-shell".into(),
                ..Default::default()
            },
            14.0,
        ) {
            Ok(_) => panic!("a missing shell must not start a terminal"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("/nonexistent/plexi-test-shell"), "{error}");
        assert!(error.contains("PTY spawn"), "{error}");
        assert!(
            error.to_lowercase().contains("no such file"),
            "names the original cause: {error}"
        );
    }
}

#[cfg(test)]
mod agent_source_tests {
    use super::*;
    use plexi_protocol::{AgentState, PaneAgentState};

    #[test]
    fn effective_agent_state_precedence_table() {
        use crate::host::pane_lifecycle::ExitStatus;
        for (completed, exit, reported, expected, detail) in [
            (
                true,
                Some(ExitStatus::Code(3)),
                AgentState::Working,
                AgentState::Completed,
                "report",
            ),
            (
                false,
                Some(ExitStatus::Code(3)),
                AgentState::Completed,
                AgentState::Completed,
                "report",
            ),
            (
                false,
                Some(ExitStatus::Code(3)),
                AgentState::Working,
                AgentState::Failed,
                "exited (3)",
            ),
            (
                false,
                Some(ExitStatus::Code(0)),
                AgentState::Working,
                AgentState::Interrupted,
                "report",
            ),
            (
                false,
                None,
                AgentState::Blocked,
                AgentState::Blocked,
                "report",
            ),
        ] {
            let actual = super::TerminalPane::resolve_agent_state(
                completed,
                exit,
                reported,
                Some("report".into()),
            );
            assert_eq!(actual, (expected, Some(detail.into())));
        }
    }

    use std::time::{Duration, Instant};

    fn saved_session(
        harness: &str,
        session_id: Option<&str>,
    ) -> crate::workspace::SavedAgentSession {
        crate::workspace::SavedAgentSession {
            fleet_result: None,
            fleet_seen: false,
            fleet_done_unseen: false,
            fleet_dismissed: false,
            fleet_since: 0,
            last_interaction_at: 0,
            harness: harness.to_string(),
            config_name: None,
            claude_memory: None,
            definition_source: None,
            permission_posture: None,
            session_id: session_id.map(str::to_string),
            last_state: AgentState::Blocked,
            last_blocked_reason: None,
            last_detail: None,
            parent_pane_id: None,
            spawned_by: None,
            pending_child_results: Vec::new(),
            ephemeral: false,
            tail_preview: None,
            turn_since_completed: false,
            standby_scrollback_tail: None,
        }
    }

    #[test]
    fn standby_banner_describes_resume_and_new_session_cases() {
        use crate::cli::agent::ResumeCommand;
        assert_eq!(
            standby_session_line(
                &saved_session("codex", Some("thread-0123456789")),
                Some(&ResumeCommand::plain("codex resume thread-0123456789")),
            ),
            "codex · resumes session thread-01234 (blocked)"
        );
        assert_eq!(
            standby_session_line(
                &saved_session("claude", None),
                Some(&ResumeCommand::plain("claude"))
            ),
            "claude · no saved session, Enter starts a new one"
        );

        assert_eq!(
            standby_session_line(
                &saved_session("pi", Some("missing-session")),
                // Stint 1891: a fresh launch that carries flags still resumes nothing.
                Some(&ResumeCommand::plain("pi --no-extensions --no-mcp"))
            ),
            "pi · session missing-sess not found, Enter starts a new one"
        );
    }

    fn state(state: AgentState) -> PaneAgentState {
        PaneAgentState {
            pane_id: 7,
            state,
            agent: "codex".to_string(),
            detail: None,
            session_id: None,
        }
    }

    #[test]
    fn fresh_hook_idle_remains_authoritative_over_observed_working() {
        let now = Instant::now();
        let hook = state(AgentState::Idle);
        let observed = state(AgentState::Working);
        let selected = select_terminal_agent(
            None,
            Some(&hook),
            Some(now - Duration::from_millis(100)),
            Some(&observed),
            now,
        )
        .expect("agent");
        assert_eq!(selected.state, AgentState::Idle);
    }

    #[test]
    fn stale_hook_idle_yields_to_observed_working_then_returns_idle() {
        let now = Instant::now();
        let hook = state(AgentState::Idle);
        let working = state(AgentState::Working);
        let idle = state(AgentState::Idle);
        let stale_at = now - HOOK_AGENT_FRESHNESS - Duration::from_millis(1);

        let selected =
            select_terminal_agent(None, Some(&hook), Some(stale_at), Some(&working), now)
                .expect("agent");
        assert_eq!(selected.state, AgentState::Working);

        let selected = select_terminal_agent(None, Some(&hook), Some(stale_at), Some(&idle), now)
            .expect("agent");
        assert_eq!(selected.state, AgentState::Idle);
    }

    #[test]
    fn ps7501_reported_state_beats_hook_and_observed() {
        let now = Instant::now();
        let reported = state(AgentState::NeedsYou);
        let hook = state(AgentState::Working);
        let observed = state(AgentState::Idle);
        let selected = select_terminal_agent(
            Some(&reported),
            Some(&hook),
            Some(now),
            Some(&observed),
            now,
        )
        .expect("agent");
        assert_eq!(selected.state, AgentState::NeedsYou);
    }

    #[test]
    fn ps7501_no_record_leaves_old_selection() {
        let now = Instant::now();
        let hook = state(AgentState::Working);
        let observed = state(AgentState::Idle);
        let selected = select_terminal_agent(None, Some(&hook), Some(now), Some(&observed), now)
            .expect("agent");
        assert_eq!(selected.state, AgentState::Working);
        let selected =
            select_terminal_agent(None, None, None, Some(&observed), now).expect("agent");
        assert_eq!(selected.state, AgentState::Idle);
        assert!(select_terminal_agent(None, None, None, None, now).is_none());
    }

    #[test]
    fn hook_working_is_never_overridden() {
        let now = Instant::now();
        let hook = state(AgentState::Working);
        let observed = state(AgentState::Idle);
        let selected = select_terminal_agent(
            None,
            Some(&hook),
            Some(now - HOOK_AGENT_FRESHNESS - Duration::from_secs(1)),
            Some(&observed),
            now,
        )
        .expect("agent");
        assert_eq!(selected.state, AgentState::Working);
    }
}

// ---------------------------------------------------------------------------
// ViewPane — dedicated plugin runtime (process or in-process builtin)
// ---------------------------------------------------------------------------

/// A pointer click injected by `HostRequest::ClickPane`/`DragPane`
/// (`plexi pane click <x> <y>`, `plexi pane drag`, or `HostHarness::inject_click`),
/// queued on `PlexiApp` and consumed by the canvas render pass for the
/// target pane on the next frame it renders.
///
/// egui's own click detection (`Response::clicked()`) resolves
/// `viewport.interact_widgets` once, inside `Context::begin_pass`, strictly
/// before host/plugin code runs — so a click cannot be faked by mutating
/// `ctx.input_mut()` mid-pass the way `KeyPane` replays keys (key checks
/// re-scan `InputState.events` live at widget-render time; pointer-click
/// detection does not). `PendingPaneClick` is delivered instead to the
/// Canvas branch of `render_node`, matched against the frame's live canvas
/// rect: the same hit-test a real click needs, resolved explicitly. A node
/// is never a pointer target: `plexi pane click --node` is a semantic
/// activation (`ViewRuntime::activate_node`), delivered from `App::logic`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingPaneClick {
    /// Absolute screen position of the pointer sample.
    pub pos: egui::Pos2,
    pub button: &'static str,
    /// Which pointer transition this sample delivers. `Click` (the default,
    /// what `ClickPane` queues) is a press+release pair;
    /// `Press`/`Move`/`Release` are the per-frame samples of an
    /// `HostRequest::DragPane` schedule (stint 0510) — one sample per frame,
    /// resolved against that frame's live canvas rect like any click.
    pub phase: PointerPhase,
}

/// Pointer transition carried by one [`PendingPaneClick`] sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerPhase {
    Click,
    Press,
    Move,
    Release,
}

/// Builtin views publish AccessKit semantics for observation only; they have
/// no committed tree, so no node refs.
pub(crate) const BUILTIN_HAS_NO_NODE_REFS: &str =
    "is a builtin view and has no node refs; click by position with pane click <x> <y>";

/// Room one view instance holds for one directed-pipe control event:
/// `DirectedPipeIncoming`, `DirectedPipeOpened`, `DirectedPipeOpenRefused`
/// or `PipeClosed` (stint 1681). Dropped unused, it is released.
#[derive(Debug)]
#[must_use = "held room is released when dropped; deliver into it or drop it on purpose"]
pub(crate) enum ControlSlot {
    /// A runtime whose input never fills: an opted-in builtin, or WASM.
    Unbounded,
    /// Room held in a Python guest's stdin.
    Stdin(crate::host::wasm_python::control_room::StdinSlot),
}

/// What an open request holds from its admission at the opener on: room for
/// its one answer, and, when the opener had it, for the `PipeClosed` of the
/// connection it may become. A fresh open admitted without close room
/// reserves it at dispatch; an idempotent open never needs it.
#[derive(Debug)]
pub(crate) struct OpenAdmission {
    pub(crate) answer: ControlSlot,
    pub(crate) close: Option<ControlSlot>,
}

/// One control event's room to reserve, sized for the event it will hold.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ControlRoom<'a> {
    /// The `PipeClosed` of a connection this view opened.
    OpenerClose { pipe_id: &'a str },
    /// The `PipeClosed` of a connection another view opened to this one.
    TargetClose { pipe_id: &'a str },
}

/// Why a view instance cannot take a directed-pipe control event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NotAdmitted {
    /// It is not a directed-pipe endpoint, or no longer one: a builtin that
    /// does not take them, a guest that has finished or failed.
    NotAnEndpoint,
    /// It has no room now; a reader that catches up makes room.
    Full,
}

/// Prefix of a development pane's tool identity: see
/// [`ViewPane::tool_identity`].
pub(crate) const DEVELOPMENT_TOOL_IDENTITY: &str = "dev:";

/// Who a live view pane is: see [`ViewRuntime::origin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneOrigin<'a> {
    /// Compiled into this binary.
    Builtin,
    /// A plugin guest, as admission verified it.
    Guest(&'a crate::host::plugin_admission::GuestOrigin),
}

impl PaneOrigin<'_> {
    /// Whether this pane may act under its declared plugin id: every builtin,
    /// and a guest that owns its declared id.
    pub(crate) fn owns_declared_id(self) -> bool {
        match self {
            Self::Builtin => true,
            Self::Guest(origin) => origin.owns_declared_id(),
        }
    }

    /// Whether this pane's running generation is the bundled Permissions
    /// plugin. Read at each use, so a reload answers for the new guest.
    pub(crate) fn is_permissions_ui(self) -> bool {
        match self {
            Self::Builtin => false,
            Self::Guest(origin) => crate::host::wasm_python::is_permissions_ui(origin),
        }
    }
}

pub enum ViewRuntime {
    Builtin(Box<dyn View>),
    Python(Box<crate::host::wasm_python::LivePythonPane>),
    /// A sandboxed WASM component plugin driven by the synchronous effect loop.
    /// Neither a subprocess nor a native in-process builtin — it runs inside a
    /// per-pane `wasmtime::Store`.
    Wasm(Box<crate::host::wasm_pane::LiveWasmPane>),
}

impl ViewRuntime {
    pub(crate) fn plugin_failures(
        &mut self,
    ) -> Option<(&mut crate::host::plugin_failure::PluginFailures, bool)> {
        match self {
            Self::Python(runtime) => {
                let has_view = runtime.has_rendered_tree();
                Some((&mut runtime.failures, has_view))
            }
            Self::Wasm(runtime) => {
                let has_view = runtime.has_admitted_view();
                Some((&mut runtime.failures, has_view))
            }
            Self::Builtin(_) => None,
        }
    }

    /// Who this pane is (stint 1733): a Rust builtin, or a guest with the
    /// origin admission verified when it started. Fixed at construction;
    /// never re-resolved from the filesystem. Two panes with one plugin id
    /// but different origins are different plugins: a development copy never
    /// stands in for the bundled one.
    pub(crate) fn origin(&self) -> PaneOrigin<'_> {
        match self {
            Self::Python(runtime) => PaneOrigin::Guest(runtime.origin()),
            Self::Wasm(live) => PaneOrigin::Guest(live.origin()),
            Self::Builtin(_) => PaneOrigin::Builtin,
        }
    }

    pub fn submit_external_turn(
        &mut self,
        text: String,
        request_id: String,
        response_file: String,
        opts: crate::app::view_trait::ExternalTurnOpts,
    ) -> Result<(), String> {
        match self {
            ViewRuntime::Builtin(app) => {
                app.submit_external_turn(text, request_id, response_file, opts)
            }
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => {
                Err("this plugin does not accept external turns".to_string())
            }
        }
    }

    pub fn take_config_saved(&mut self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.take_config_saved(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    pub fn switch_commands_scope(&mut self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.switch_commands_scope(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    /// Where the actions menu opens for the keyboard route, and which
    /// commands it lists.
    pub fn keyboard_actions_menu(&self) -> Option<(egui::Pos2, crate::host::keys::ViewCommandSet)> {
        match self {
            ViewRuntime::Builtin(app) => app.keyboard_actions_menu(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    pub fn captures_editor_shortcuts(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.captures_editor_shortcuts(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
        pending_click: Option<PendingPaneClick>,
    ) {
        match self {
            ViewRuntime::Builtin(app) => app.ui(ui, ctx),
            ViewRuntime::Python(app) => app.ui(ui, ctx.colors, pending_click, ctx.pane_id),
            ViewRuntime::Wasm(app) => app.ui(ui, ctx.colors, pending_click, ctx.pane_id),
        }
    }

    pub fn handle_key(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        match self {
            ViewRuntime::Builtin(app) => app.handle_key(input),
            ViewRuntime::Python(app) => app.handle_key(input),
            ViewRuntime::Wasm(app) => app.handle_key(input),
        }
    }

    pub(crate) fn handle_list_keys(
        &mut self,
        input: &mut crate::app::input_router::PlexiInput,
        pane: u64,
        focused: egui::Id,
        ctx: &egui::Context,
    ) -> bool {
        match self {
            ViewRuntime::Builtin(_) => false,
            ViewRuntime::Python(app) => app.handle_list_keys(input, pane, focused, ctx),
            ViewRuntime::Wasm(app) => app.handle_list_keys(input, pane, focused, ctx),
        }
    }

    /// Deliver the one bare Escape that just surrendered a declarative
    /// `TextInput`'s egui focus. Ordinary key routing reserves Escape for the
    /// host CloseView binding; this narrowly-scoped path lets the field's plugin
    /// react to its own focus-loss Escape before that binding is suppressed.
    pub fn handle_text_input_escape(
        &mut self,
        input: &crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        match self {
            // Preserve the existing builtin TextInput Escape behavior. The
            // caller consumes this one focus-loss Escape before CloseView runs.
            ViewRuntime::Builtin(app) => app.handle_key(input),
            ViewRuntime::Python(app) => app.handle_text_input_escape(input),
            ViewRuntime::Wasm(app) => app.handle_text_input_escape(input),
        }
    }

    pub fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        let mut commands = self.take_runtime_commands();
        // Intake: an open is admitted where it leaves its opener (stint 1681).
        for command in &mut commands {
            if let ViewCommand::OpenDirectedPipe { admission, .. } = command {
                if admission.is_none() {
                    *admission = self.admit_open_at_intake();
                }
            }
        }
        commands
    }

    fn take_runtime_commands(&mut self) -> Vec<ViewCommand> {
        match self {
            ViewRuntime::Builtin(app) => app.take_pending_commands(),
            ViewRuntime::Python(app) => app.take_pending_commands(),
            ViewRuntime::Wasm(app) => {
                let mut commands: Vec<_> = app
                    .take_host_effects()
                    .into_iter()
                    .map(|effect| ViewCommand::WasmHostEffect {
                        pane_id: 0,
                        effect,
                        emitter: None,
                    })
                    .collect();
                commands.extend(app.take_view_commands());
                commands
            }
        }
    }

    pub fn keyboard_capture(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.keyboard_capture(),
            ViewRuntime::Python(_) => false,
            ViewRuntime::Wasm(_) => false,
        }
    }

    /// Whether this runtime asks the host to route bare Enter to its action
    /// handler while a declarative text input has focus.
    pub fn submit_on_focused_text_input_enter(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.submit_on_focused_text_input_enter(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    pub(crate) fn runs_chord_while_typing(
        &self,
        chord: &crate::app::input_router::PlexiInput,
    ) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.runs_chord_while_typing(chord),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    pub fn wants_close(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.wants_close(),
            ViewRuntime::Python(app) => app.wants_close(),
            ViewRuntime::Wasm(app) => app.wants_close(),
        }
    }

    /// Every state file this runtime persists to, resolved against its live
    /// context root. Only file-backed runtimes (Python today) have any.
    pub fn state_paths(&self) -> Vec<(crate::host::state_scope::StateScope, std::path::PathBuf)> {
        match self {
            ViewRuntime::Python(app) => app.state_paths(),
            ViewRuntime::Builtin(_) | ViewRuntime::Wasm(_) => Vec::new(),
        }
    }

    /// Re-read one scope's state file after an external change (see
    /// `LivePythonPane::apply_external_state`). No-op for runtimes without
    /// file-backed state.
    pub fn apply_external_state(&mut self, scope: crate::host::state_scope::StateScope) {
        match self {
            ViewRuntime::Python(app) => app.apply_external_state(scope),
            ViewRuntime::Builtin(_) | ViewRuntime::Wasm(_) => {}
        }
    }

    pub fn queue_outbound_event(&mut self, event: plexi_protocol::PlexiEvent) {
        match self {
            ViewRuntime::Builtin(app) => app.queue_outbound_event(event),
            ViewRuntime::Python(app) => app.queue_outbound_event(event),
            ViewRuntime::Wasm(app) => app.queue_outbound_event(event),
        }
    }

    /// Whether this instance holds an agent tree read or watch (stint 2200).
    pub(crate) fn agent_tree_due(&self) -> bool {
        matches!(self, ViewRuntime::Python(app) if app.agent_tree_due())
    }

    pub(crate) fn wants_agent_tree(&self) -> bool {
        matches!(self, ViewRuntime::Python(app) if app.wants_agent_tree())
    }

    /// Offer the agent tree of this pane's own context.
    pub(crate) fn offer_agent_tree(&mut self, snapshot: &serde_json::Value) {
        if let ViewRuntime::Python(app) = self {
            app.offer_agent_tree(snapshot);
        }
    }

    /// Whether this instance is a directed-pipe endpoint now: it can take
    /// the control events that open and close connections. A builtin is one
    /// only if it opts in; a guest stops being one when it finishes or
    /// fails, even while its pane stays mounted (stint 1681).
    pub(crate) fn is_directed_pipe_endpoint(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.accepts_directed_pipe_events(),
            ViewRuntime::Python(app) => app.can_receive_host_events(),
            ViewRuntime::Wasm(app) => app.is_running(),
        }
    }

    /// Admit an open request this instance made, at intake, for a runtime
    /// whose input never fills. A Python guest's opens are admitted where it
    /// takes them from the guest, since its stdin can fill.
    fn admit_open_at_intake(&self) -> Option<OpenAdmission> {
        match self {
            ViewRuntime::Builtin(_) | ViewRuntime::Wasm(_) => {
                self.is_directed_pipe_endpoint().then_some(OpenAdmission {
                    answer: ControlSlot::Unbounded,
                    close: Some(ControlSlot::Unbounded),
                })
            }
            ViewRuntime::Python(_) => None,
        }
    }

    /// Hold room for one control event.
    pub(crate) fn reserve_directed_control(
        &mut self,
        room: ControlRoom<'_>,
    ) -> Result<ControlSlot, NotAdmitted> {
        if !self.is_directed_pipe_endpoint() {
            return Err(NotAdmitted::NotAnEndpoint);
        }
        match self {
            ViewRuntime::Builtin(_) | ViewRuntime::Wasm(_) => Ok(ControlSlot::Unbounded),
            ViewRuntime::Python(app) => app.reserve_control(room).map(ControlSlot::Stdin),
        }
    }

    /// Deliver a control event into the room `slot` holds. Fails when this
    /// instance is no longer an endpoint, or (WASM) the event names a
    /// connection or request it does not know.
    pub(crate) fn deliver_directed_control(
        &mut self,
        slot: ControlSlot,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), String> {
        if !self.is_directed_pipe_endpoint() {
            return Err("not a directed pipe endpoint".to_string());
        }
        match (self, slot) {
            (ViewRuntime::Builtin(app), ControlSlot::Unbounded) => {
                app.queue_outbound_event(event);
                Ok(())
            }
            (ViewRuntime::Wasm(app), ControlSlot::Unbounded) => app.try_queue_outbound_event(event),
            (ViewRuntime::Python(app), ControlSlot::Stdin(slot)) => {
                app.deliver_control(slot, event)
            }
            (runtime, slot) => Err(format!(
                "room {slot:?} is not held by this {} runtime",
                runtime.runtime_kind()
            )),
        }
    }

    /// Deliver `DirectedPipeIncoming` now, into free room: it is sent while
    /// the open is being prepared, so it needs no held room.
    pub(crate) fn deliver_directed_incoming(
        &mut self,
        event: plexi_protocol::PlexiEvent,
    ) -> Result<(), String> {
        if !self.is_directed_pipe_endpoint() {
            return Err("not a directed pipe endpoint".to_string());
        }
        match self {
            ViewRuntime::Builtin(app) => {
                app.queue_outbound_event(event);
                Ok(())
            }
            ViewRuntime::Wasm(app) => app.try_queue_outbound_event(event),
            ViewRuntime::Python(app) => app.deliver_unreserved_control(event),
        }
    }

    /// Returns None when this runtime does not support NotifyAction.
    pub(crate) fn try_queue_notify_action(
        &mut self,
        event: plexi_protocol::PlexiEvent,
    ) -> Option<Result<(), crate::host::wasm_python::OutboundEventError>> {
        if !self.supports_notify_action() {
            return None;
        }
        match self {
            ViewRuntime::Python(app) => Some(app.try_queue_outbound_event(event)),
            ViewRuntime::Builtin(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    pub(crate) fn supports_notify_action(&self) -> bool {
        matches!(self, ViewRuntime::Python(_))
            && matches!(self.lifecycle().0, "starting" | "running")
    }

    /// Register a directed pipe on this runtime's local pipe registry so
    /// `has_pipe_reader` reflects the connection on the target runtime.
    /// `Ok(false)` when the runtime keeps no local pipe registry (builtins).
    pub fn register_directed_pipe(
        &mut self,
        pipe_id: &str,
        generation: u64,
    ) -> Result<bool, String> {
        match self {
            ViewRuntime::Builtin(_) => Ok(false),
            ViewRuntime::Python(app) => app.register_directed_pipe(pipe_id).map(|()| true),
            ViewRuntime::Wasm(app) => app
                .register_directed_pipe(pipe_id, generation)
                .map(|()| true),
        }
    }

    /// Close a host-retired directed pipe on this runtime's local pipe
    /// registry. Builtin plugins keep none, so there is nothing to close.
    pub fn close_directed_pipe(&mut self, pipe_id: &str, generation: u64) {
        match self {
            ViewRuntime::Builtin(_) => {}
            ViewRuntime::Python(app) => app.close_directed_pipe(pipe_id, generation),
            ViewRuntime::Wasm(app) => app.close_directed_pipe(pipe_id, generation),
        }
    }

    /// True when `pipe_id` is open on this runtime's local pipe registry.
    #[cfg(test)]
    pub fn has_pipe_reader(&self, pipe_id: &str) -> bool {
        match self {
            ViewRuntime::Builtin(_) => false,
            ViewRuntime::Python(app) => app.has_pipe_reader(pipe_id),
            ViewRuntime::Wasm(app) => app.has_pipe_reader(pipe_id),
        }
    }

    pub fn runtime_kind(&self) -> &'static str {
        match self {
            ViewRuntime::Builtin(_) => "builtin",
            ViewRuntime::Python(_) => "python",
            ViewRuntime::Wasm(_) => "wasm",
        }
    }

    /// Deliver the CLI/host semantic action contract to every plugin runtime.
    pub fn approval_request_id(&self) -> Option<String> {
        match self {
            ViewRuntime::Builtin(app) => app.approval_request_id(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    pub fn send_plugin_action(&mut self, action: String, args: Vec<String>) -> Result<(), String> {
        match self {
            ViewRuntime::Wasm(app) => {
                if !args.is_empty() {
                    return Err("WASM UI actions do not accept positional arguments".to_string());
                }
                app.dispatch_ui_action(action)
            }
            ViewRuntime::Builtin(app) => {
                app.queue_outbound_event(plexi_protocol::PlexiEvent::Action { action, args });
                Ok(())
            }
            ViewRuntime::Python(app) => {
                app.queue_outbound_event(plexi_protocol::PlexiEvent::Action { action, args });
                Ok(())
            }
        }
    }

    /// Activate the node `reference` names. `Ok(None)` transfers the reply
    /// to an in-flight Python list action that still needs a guest checkpoint.
    pub(crate) fn activate_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
        response_file: Option<&str>,
    ) -> Result<Option<crate::host::node_ref::Activation>, crate::host::node_ref::ActivationFailure> {
        match self {
            ViewRuntime::Builtin(_) => Err(format!("this pane {BUILTIN_HAS_NO_NODE_REFS}").into()),
            ViewRuntime::Python(app) => app.activate_node(reference, response_file),
            ViewRuntime::Wasm(app) => app.activate_node(reference).map(Some),
        }
    }

    /// Withdraw a focus activation the host could not complete.
    pub(crate) fn cancel_node_focus_request(&mut self) {
        match self {
            ViewRuntime::Builtin(_) => {}
            ViewRuntime::Python(app) => app.cancel_node_focus_request(),
            ViewRuntime::Wasm(app) => app.cancel_node_focus_request(),
        }
    }

    /// The arena id `reference` names on the pane's committed tree.
    pub(crate) fn resolve_node(
        &mut self,
        reference: &crate::host::node_ref::NodeRef,
    ) -> Result<u32, String> {
        match self {
            ViewRuntime::Builtin(_) => Err(format!("this pane {BUILTIN_HAS_NO_NODE_REFS}")),
            ViewRuntime::Python(app) => app.resolve_node(reference),
            ViewRuntime::Wasm(app) => app.resolve_node(reference),
        }
    }

    pub(crate) fn tool_event_sender(
        &self,
        repaint: egui::Context,
    ) -> Option<crate::plexi_ai::tool_dispatch::PluginEventSender> {
        match self {
            ViewRuntime::Python(app) => Some(
                crate::plexi_ai::tool_dispatch::PluginEventSender::Python(app.tool_event_sender()),
            ),
            ViewRuntime::Wasm(app) => Some(
                crate::plexi_ai::tool_dispatch::PluginEventSender::Wasm(app.input_sender(repaint)),
            ),
            ViewRuntime::Builtin(_) => None,
        }
    }

    pub fn sync_cwd(&mut self, new_cwd: &std::path::Path) {
        match self {
            ViewRuntime::Builtin(app) => app.sync_cwd(new_cwd),
            ViewRuntime::Python(_) => {}
            ViewRuntime::Wasm(_) => {}
        }
    }

    pub(crate) fn semantic_details(&self) -> Option<serde_json::Value> {
        match self {
            ViewRuntime::Builtin(app) => app.semantic_state(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    pub(crate) fn request_close(&mut self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.request_close(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => true,
        }
    }

    pub(crate) fn service_external(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.service_external(wake),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    /// Show a built-in view the root of its context ([`View::show_context_root`]).
    pub(crate) fn show_context_root(&mut self, root: Option<&std::path::Path>) {
        if let ViewRuntime::Builtin(app) = self {
            app.show_context_root(root);
        }
    }

    /// Show a built-in view its context's Assistant tool mode.
    pub(crate) fn show_assistant_tool_mode(&mut self, mode: Option<crate::config::AssistantToolMode>) {
        if let ViewRuntime::Builtin(app) = self {
            app.show_assistant_tool_mode(mode);
        }
    }

    pub(crate) fn sync_change_set(&mut self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.sync_change_set(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => false,
        }
    }

    /// Whether a built-in view loaded its document ([`View::document_load`]).
    /// Process plugins report load problems themselves.
    pub(crate) fn document_load(&self) -> Option<crate::app::view_trait::DocumentLoad> {
        match self {
            ViewRuntime::Builtin(app) => app.document_load(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    pub(crate) fn editor_buffer(&self) -> Option<crate::host::changes::OpenEditorBuffer> {
        match self {
            ViewRuntime::Builtin(app) => app.editor_buffer(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    /// Lifecycle is an observation of the runtime, not a pane-existence flag.
    pub(crate) fn lifecycle(&self) -> (&'static str, Option<&str>) {
        match self {
            ViewRuntime::Builtin(_) => ("running", None),
            ViewRuntime::Python(app) => app.lifecycle(),
            ViewRuntime::Wasm(app) if app.is_running() => ("running", None),
            ViewRuntime::Wasm(_) => ("exited", None),
        }
    }

    /// Poll state that must stay current even when eframe skips rendering an
    /// occluded host window.
    pub(crate) fn poll_runtime_state(&mut self) {
        if let ViewRuntime::Python(app) = self {
            app.poll_runtime_state();
        }
    }

    pub(crate) fn drop_file(&mut self, path_or_url: &str) -> Result<serde_json::Value, String> {
        match self {
            ViewRuntime::Builtin(app) => app.drop_file(path_or_url),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => {
                Err("target plugin does not accept file drops".to_string())
            }
        }
    }

    pub fn type_id(&self) -> &'static str {
        match self {
            ViewRuntime::Builtin(app) => app.type_id(),
            ViewRuntime::Python(_) => "python-wasm",
            ViewRuntime::Wasm(_) => "wasm",
        }
    }

    pub fn serialize_state(&self) -> Option<serde_json::Value> {
        match self {
            ViewRuntime::Builtin(app) => app.serialize_state(),
            ViewRuntime::Python(_) => None,
            // WASM plugin state is persisted host-side via the file-backed
            // StateStore, not through workspace JSON.
            ViewRuntime::Wasm(_) => None,
        }
    }

    /// Enough launch context to relaunch this exact plugin through the normal
    /// open path on a workspace restore (stint 0680). `None` for builtins —
    /// they restore through `restore_builtin_view_pane`'s `builtin_factory`
    /// lookup instead, which needs no relaunch context.
    pub fn launch_spec(&self) -> Option<crate::workspace::SavedViewLaunch> {
        match self {
            ViewRuntime::Builtin(_) => None,
            ViewRuntime::Python(app) => Some(app.launch_spec()),
            ViewRuntime::Wasm(app) => Some(app.launch_spec()),
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            ViewRuntime::Builtin(app) => app.display_name(),
            ViewRuntime::Python(app) => app.display_name(),
            ViewRuntime::Wasm(app) => app.display_name(),
        }
    }

    /// Seed text for the rename-pane overlay. See [`App::rename_seed`].
    pub fn rename_seed(&self) -> Option<String> {
        match self {
            ViewRuntime::Builtin(app) => app.rename_seed(),
            ViewRuntime::Python(_) => None,
            ViewRuntime::Wasm(_) => None,
        }
    }

    /// See [`crate::app::view_trait::View::take_renamed_from`].
    pub fn take_renamed_from(&mut self) -> Option<String> {
        match self {
            ViewRuntime::Builtin(app) => app.take_renamed_from(),
            ViewRuntime::Python(_) | ViewRuntime::Wasm(_) => None,
        }
    }

    /// Notify the plugin that its pane was renamed. See [`App::on_pane_renamed`].
    pub fn on_pane_renamed(&mut self, name: &str) {
        match self {
            ViewRuntime::Builtin(app) => app.on_pane_renamed(name),
            ViewRuntime::Python(_) => {}
            ViewRuntime::Wasm(_) => {}
        }
    }

    /// Push the pane's current context root into runtimes that resolve
    /// state paths at call time. Builtins ignore it.
    pub fn refresh_context_root(&mut self, root: &std::path::Path) {
        match self {
            ViewRuntime::Builtin(_) => {}
            ViewRuntime::Python(app) => app.set_context_root(root),
            ViewRuntime::Wasm(app) => app.set_context_root(root),
        }
    }

    /// Pump event I/O for a pane not in the active context.
    pub fn background_tick(&mut self) {
        match self {
            ViewRuntime::Builtin(app) => app.background_tick(),
            ViewRuntime::Python(app) => app.background_tick(),
            ViewRuntime::Wasm(app) => app.background_tick(),
        }
    }

    /// Does this pane have pending background work that `background_tick`
    /// would make progress on?
    pub fn needs_background_tick(&self) -> bool {
        match self {
            ViewRuntime::Builtin(app) => app.needs_background_tick(),
            ViewRuntime::Python(app) => app.needs_background_tick(),
            ViewRuntime::Wasm(app) => app.needs_background_tick(),
        }
    }

    /// Current nav stack depth as reported by the plugin via `PushNav`/`PopNav`.
    /// Always 0 for builtin plugins — they manage their own internal navigation.
    pub fn nav_stack_depth(&self) -> usize {
        match self {
            ViewRuntime::Builtin(_) => 0,
            ViewRuntime::Python(_) => 0,
            ViewRuntime::Wasm(_) => 0,
        }
    }

    /// Title of the current top-of-stack view for pane chrome display.
    /// `None` when the stack is empty (root view — no back arrow shown).
    pub fn nav_top_title(&self) -> Option<&str> {
        match self {
            ViewRuntime::Builtin(_) => None,
            ViewRuntime::Python(_) => None,
            ViewRuntime::Wasm(_) => None,
        }
    }

    /// The `view_id` the plugin should navigate back to (the entry below current
    /// top, or empty string for root). Used to populate `NavBack { view_id }`.
    pub fn nav_back_view_id(&self) -> String {
        match self {
            ViewRuntime::Builtin(_) => String::new(),
            ViewRuntime::Python(_) => String::new(),
            ViewRuntime::Wasm(_) => String::new(),
        }
    }

    pub(crate) fn set_pending_notification_count(&mut self, count: usize) {
        let _ = count;
    }

    /// Serialize the last-rendered frame (Vec<RenderCommand>) as a JSON array.
    /// Returns `None` for builtin plugins (no accessible frame).
    pub(crate) fn frame_json(&self) -> Option<serde_json::Value> {
        match self {
            ViewRuntime::Builtin(_) => None,
            ViewRuntime::Python(_) => None,
            ViewRuntime::Wasm(_) => None,
        }
    }
}

pub struct ViewPane {
    pub id: PaneId,
    pub runtime: ViewRuntime,
    pub workspace_root: PathBuf,
    pub permissions: PluginPermissions,
    pub manifest_id: String,
    pub name: String,
    /// Pane group this plugin joined at spawn. Only `sync_plugin_cwd` reads it, and
    /// only builtin panes are ever assigned one — see `LaunchSection::join_group`.
    pub pane_group: Option<String>,
    /// The terminal pane this plugin was spawned alongside. CdRequest routes here
    /// directly — no tile-tree walk needed.
    pub linked_pane_id: Option<PaneId>,
    /// Pane hidden by an overlay plugin. Closing the plugin restores this pane instead
    /// of deleting the tile.
    pub overlay_replaced: Option<Box<Pane>>,
    pub agent: Option<plexi_protocol::PaneAgentState>,
    /// App-reported pip status (red/yellow/green). Takes priority over derived
    /// activity for the activity dot. `None` = fall back to agent()/host-observed.
    pub pip_status: Option<plexi_protocol::PipStatus>,
    pub slots: HashMap<String, PathBuf>,
    /// Last semantics committed by the production render path for native plugins.
    pub(crate) semantic_state: SemanticPaneState,
    /// This view instance, distinct from any other view that later occupies
    /// the same pane slot (an overlay, a replacement). Replies to a request
    /// go to the incarnation that made it (stint 1632).
    pub(crate) incarnation: ViewIncarnation,
}

/// One view instance's identity, fresh for every constructed view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewIncarnation(u64);

impl Default for ViewIncarnation {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

impl ViewPane {
    /// The public namespace for this pane's tools. The broker separately
    /// binds calls to the running guest's captured package.
    /// A pane that owns its declared id uses that id. A development copy
    /// declaring a bundled plugin's id is `dev:<id>:<pane>`: `:` never appears
    /// in a plugin id (`validate_plugin_id`), and a bundled instance's
    /// qualified name `<id>:<pane>` has one colon, so the two never match,
    /// even for an overlay that reuses the covered pane's id.
    pub(crate) fn tool_identity(&self) -> String {
        if self.runtime.origin().owns_declared_id() {
            return self.manifest_id.clone();
        }
        format!(
            "{DEVELOPMENT_TOOL_IDENTITY}{}:{}",
            self.manifest_id, self.id
        )
    }

    pub(crate) fn semantic_state(&self) -> SemanticPaneState {
        match &self.runtime {
            ViewRuntime::Builtin(_) => self.semantic_state.clone(),
            ViewRuntime::Python(app) => app.semantic_state(),
            ViewRuntime::Wasm(app) => app.semantic_state().clone(),
        }
    }
}

impl Drop for ViewPane {
    fn drop(&mut self) {
        // Overlay views reuse the covered pane's id, so connector tools are
        // released by view identity: only this view's tools go, and a covered
        // view's tools come back (stint 1324). This runs for every view,
        // including one still covering another pane when its tile closes.
        crate::plexi_ai::tool_dispatch::release_view(
            self.id,
            crate::plexi_ai::tool_dispatch::ViewInstanceKey::of(self),
            &self.manifest_id,
        );
        // Event subscriptions are still keyed by pane id alone, so an overlay
        // leaves them to the pane it covered.
        if self.overlay_replaced.is_some() {
            log::info!(
                "view pane: dropped overlay pane={} without clearing restored pane subscriptions",
                self.id
            );
            return;
        }
        let (subscriptions, deliveries) = crate::host::plugin_timeline::global()
            .lock()
            .unwrap()
            .clear_subscriber(
                crate::broker::ActorType::Plugin,
                &crate::host::event_subscriptions::plugin_subscriber_id(self.id),
            );
        log::info!(
            "view pane: dropped pane={} and cleared {} event subscription(s), {} queued delivery(ies)",
            self.id,
            subscriptions,
            deliveries
        );
    }
}

#[cfg(test)]
mod semantic_state_tests {
    use super::*;

    #[test]
    fn process_frame_normalization_preserves_text_and_runtime_kind() {
        let frame = serde_json::json!([
            {"type": "text", "text": "process label", "x": 1.0, "y": 2.0},
            {"type": "rect", "hit_region": "open-settings"}
        ]);

        let state = SemanticPaneState::from_process_frame(&frame);

        assert_eq!(state.schema_version, SEMANTIC_PANE_STATE_SCHEMA_VERSION);
        assert_eq!(state.runtime_kind, "process");
        assert!(state
            .nodes
            .iter()
            .any(|node| { node.role == "text" && node.label.as_deref() == Some("process label") }));
    }

    #[test]
    fn default_builtin_state_has_valid_versioned_metadata() {
        let state = SemanticPaneState::default();

        assert_eq!(state.schema_version, SEMANTIC_PANE_STATE_SCHEMA_VERSION);
        assert_eq!(state.runtime_kind, "builtin");
    }

    #[test]
    fn accesskit_normalization_removes_children_outside_pane() {
        let parent_id = egui::Id::new("parent");
        let inside_id = egui::Id::new("inside");
        let outside_id = egui::Id::new("outside");
        let mut parent = egui::accesskit::Node::new(egui::accesskit::Role::Group);
        parent.set_bounds(egui::accesskit::Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 100.0,
        });
        parent.push_child(inside_id.value().into());
        parent.push_child(outside_id.value().into());
        let node_at = |x0, x1| {
            let mut node = egui::accesskit::Node::new(egui::accesskit::Role::Label);
            node.set_bounds(egui::accesskit::Rect {
                x0,
                y0: 10.0,
                x1,
                y1: 20.0,
            });
            node
        };
        let mut nodes = egui::IdMap::default();
        nodes.insert(parent_id, parent);
        nodes.insert(inside_id, node_at(10.0, 20.0));
        nodes.insert(outside_id, node_at(200.0, 220.0));

        let state = SemanticPaneState::from_accesskit(
            &nodes,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(100.0, 100.0)),
        );
        let parent = state
            .nodes
            .iter()
            .find(|node| node.id == parent_id.value().to_string())
            .expect("parent retained");

        assert_eq!(parent.children, vec![inside_id.value().to_string()]);
    }
}
