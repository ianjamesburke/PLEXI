//! Global tool registry and dispatcher for the v3.7 tool protocol (#399).
//!
//! The tool registry is a singleton shared across all `WASM plugin runtime` instances.
//! When a plugin sends `DrawCommand::ExposeTools`, its pane registers tool
//! definitions + an `PluginEventSender` here. When the broker wants to call a
//! tool, it creates a `ToolDispatcher` snapshot, then calls `dispatch_call`
//! which:
//!   1. Looks up the owning pane's `PluginEventSender`.
//!   2. Sends `PlexiEvent::ToolCall { call_id, name, input_json }` to that pane.
//!   3. Blocks (up to `timeout_ms`) on a `SyncReceiver` for the result.
//!   4. Returns `ToolCallResult { output_json, error }`.
//!
//! Pending calls belong to their provider's incarnation. The command drain feeds
//! `DrawCommand::ToolResult` back here to unblock the waiting broker thread.
//!
//! # Authorization model (#1182, re-scoped stint 0724 Phase C)
//!
//! Every registry entry records the host-established [`ScopeOrigin`](crate::host::scope::ScopeOrigin)
//! of the pane that exposed the tools, captured once at registration time via
//! `PlexiApp::origin_for_pane` — never the pane's (mutable) `workspace_root`.
//! When building a `ToolDispatcher`, the caller supplies its own
//! `viewer_context_id`, also host-resolved, never read from `router.active()`
//! or any client-supplied path. Reachability is decided by
//! `crate::host::scope::evaluate_reach` against `Scope::PluginInstance`: only
//! tools owned in the caller's own context are included in the snapshot — two
//! contexts sharing the same canonical root are NOT mutually reachable,
//! because reachability's runtime dimension is `context_id`, not root. Every
//! `RegistryEntry` is context-owned with no cross-context grant issuance wired
//! yet (`grant: None` everywhere here), so today the rule is simply "same
//! context only." Cross-context tools are invisible to the caller and cannot
//! be invoked — the model never sees them, so confused-deputy calls fail
//! before they can be attempted.
//!
//! Every dispatched call is logged at `info` level with both the caller
//! (plugin_id, pane_id) and provider (pane_id, tool name) so every invocation is
//! attributable in the audit trail.

#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::broker::gate::{AdmitRequest, ToolAdmission, ToolRefusal, RESULT_WITHHELD};
use crate::broker::permit::{PermitError, ToolDispatchPermit, ToolReplyPermit, ToolSubject};
use crate::host::scope::{evaluate_reach, Reach, ScopeOrigin};
use plexi_protocol::{AiTool, PlexiEvent};

// ── PluginEventSender ──────────────────────────────────────────────────────────

/// Thin wrapper that lets external code send `PlexiEvent`s into a pane's
/// stdin channel without exposing the `StdinItem` enum publicly.
pub(crate) enum PluginEventSender {
    #[cfg(test)]
    Channel(std::sync::mpsc::Sender<String>),
    Python(crate::host::wasm_python::AppendableStdin),
    Wasm(crate::host::wasm_pane::WasmInputSender),
}

impl PluginEventSender {
    pub(crate) fn send_event(&self, event: &PlexiEvent) -> Result<(), String> {
        match self {
            #[cfg(test)]
            Self::Channel(tx) => {
                let mut json = serde_json::to_string(event).map_err(|error| error.to_string())?;
                json.push('\n');
                tx.send(json).map_err(|error| error.to_string())?;
                Ok(())
            }
            Self::Python(stdin) => {
                if let PlexiEvent::ToolCall {
                    call_id,
                    name,
                    input_json,
                    caller_id,
                    authorization,
                } = event
                {
                    stdin
                        .push_json_line(&serde_json::json!({
                            "type": "tool_call",
                            "call_id": call_id,
                            "name": name,
                            "input_json": input_json,
                            "caller_id": caller_id,
                            "authorization": authorization,
                        }))
                        .map_err(|error| format!("send ToolCall to Python plugin: {error}"))?;
                }
                Ok(())
            }
            Self::Wasm(sender) => {
                let PlexiEvent::ToolCall {
                    call_id,
                    name,
                    input_json,
                    caller_id,
                    authorization: _,
                } = event
                else {
                    return Err("WASM tool sender only accepts ToolCall events".to_string());
                };
                sender.send_tool_call(
                    call_id.clone(),
                    name.clone(),
                    input_json.clone(),
                    caller_id.clone(),
                )
            }
        }
    }
}

// ── ToolRegistry ────────────────────────────────────────────────────────────

/// One registered plugin — its tool definitions, how to reach it, and the
/// host-established scope origin it was registered from (used for
/// authorization checks).
struct RegistryEntry {
    tools: Vec<AiTool>,
    sender: PluginEventSender,
    provider: Arc<Provider>,
    /// Host-established origin of the pane that exposed these tools, captured
    /// once at registration time via `PlexiApp::origin_for_pane` — stint 0724
    /// Phase C. Reachability is decided from `origin.context_id`, never from
    /// the pane's (mutable, `sync_plugin_cwd`-updated) `workspace_root`.
    origin: ScopeOrigin,
}

impl RegistryEntry {
    /// The owner scope for `evaluate_reach`: context-owned, per the stint's
    /// rule that context-owned resources are visible only inside their
    /// owning context. Two entries with colliding `pane_id`/`plugin_id` in
    /// different contexts are still distinct scopes — `Scope::PluginInstance`
    /// carries `context_id` precisely so a numeric collision across contexts
    /// never grants reach.
    fn owner_scope(&self, pane_id: u64) -> crate::host::scope::Scope {
        crate::host::scope::Scope::PluginInstance {
            pane_id,
            plugin_id: self.provider.plugin_id.clone(),
            context_id: self.origin.context_id,
        }
    }
}

/// The public namespace stays stable across edits. The broker authorizes the
/// captured package, and only this incarnation can answer a call.
struct Provider {
    plugin_id: String,
    package: String,
    owner: ViewInstanceKey,
}

/// The host renews the incarnation on reload, even in the same view allocation.
/// Overlays also have their own incarnation despite sharing the pane id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewInstanceKey(Option<crate::app::view_trait::ViewEmitter>);

impl ViewInstanceKey {
    pub(crate) fn of(view: &crate::host::pane::ViewPane) -> Self {
        Self(Some(crate::app::view_trait::ViewEmitter {
            pane_id: view.id,
            incarnation: view.incarnation,
        }))
    }

    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self(None)
    }

    #[cfg(test)]
    fn fresh(pane_id: u64) -> Self {
        Self(Some(crate::app::view_trait::ViewEmitter {
            pane_id,
            incarnation: Default::default(),
        }))
    }
}

/// What `ToolRegistry::release` did for one dropped view.
#[derive(Debug, PartialEq, Eq)]
enum Release {
    /// The view owned the live tools; `restored` names the plugin whose shelved
    /// tools became live again, if any.
    Live { restored: Option<String> },
    /// The view's tools were shelved under an overlay and are now discarded.
    Shelved,
    /// The view had registered no tools on this pane.
    NotOwned,
}

/// Global map from `pane_id` → `RegistryEntry`.
struct ToolRegistry {
    /// The live registration per pane: what callers see and dispatch reaches.
    entries: HashMap<u64, RegistryEntry>,
    pending: HashMap<String, PendingCall>,
    /// Registrations of views covered by an overlay that registered its own
    /// tools on the same pane id, oldest first. The newest comes back when the
    /// overlay above it releases the pane.
    shelved: HashMap<u64, Vec<RegistryEntry>>,
}

impl ToolRegistry {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            pending: HashMap::new(),
            shelved: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn register(
        &mut self,
        pane_id: u64,
        owner: ViewInstanceKey,
        plugin_id: String,
        tools: Vec<AiTool>,
        sender: PluginEventSender,
        origin: ScopeOrigin,
    ) -> Option<String> {
        let provider = Provider {
            package: plugin_id.clone(),
            plugin_id,
            owner,
        };
        self.install(pane_id, provider, tools, sender, origin)
    }

    /// Re-exposure replaces a view's own tools. An overlay shelves them.
    fn install(
        &mut self,
        pane_id: u64,
        provider: Provider,
        tools: Vec<AiTool>,
        sender: PluginEventSender,
        origin: ScopeOrigin,
    ) -> Option<String> {
        let owner = provider.owner;
        let entry = RegistryEntry {
            tools,
            sender,
            provider: Arc::new(provider),
            origin,
        };
        let previous = self.entries.insert(pane_id, entry)?;
        if previous.provider.owner == owner {
            return None;
        }
        let shelved_plugin = previous.provider.plugin_id.clone();
        self.shelved.entry(pane_id).or_default().push(previous);
        Some(shelved_plugin)
    }

    /// Drop exactly `owner`'s registration on `pane_id`. When it was live, the
    /// most recently shelved registration on that pane becomes live again.
    fn release(&mut self, pane_id: u64, owner: ViewInstanceKey) -> Release {
        // Disconnect waiters on close/reload, including a covered view. The
        // worker owns the call id until it observes the terminal outcome.
        for call in self.pending.values_mut().filter(|call| call.owner == owner) {
            call.reply.take();
        }
        if self
            .entries
            .get(&pane_id)
            .is_some_and(|entry| entry.provider.owner == owner)
        {
            self.entries.remove(&pane_id);
            let restored = self.shelved.get_mut(&pane_id).and_then(Vec::pop);
            if self.shelved.get(&pane_id).is_some_and(Vec::is_empty) {
                self.shelved.remove(&pane_id);
            }
            let restored_plugin = restored
                .as_ref()
                .map(|entry| entry.provider.plugin_id.clone());
            if let Some(entry) = restored {
                self.entries.insert(pane_id, entry);
            }
            return Release::Live {
                restored: restored_plugin,
            };
        }
        let Some(stack) = self.shelved.get_mut(&pane_id) else {
            return Release::NotOwned;
        };
        let before = stack.len();
        stack.retain(|entry| entry.provider.owner != owner);
        let removed = stack.len() != before;
        if stack.is_empty() {
            self.shelved.remove(&pane_id);
        }
        if removed {
            Release::Shelved
        } else {
            Release::NotOwned
        }
    }

    #[cfg(test)]
    fn unregister(&mut self, pane_id: u64) {
        self.entries.remove(&pane_id);
        self.shelved.remove(&pane_id);
    }

    /// Snapshot of tools visible to a caller in `viewer_context_id`, keyed by
    /// tool name. Only panes owned in that same context are included —
    /// decided by `evaluate_reach`, never by comparing paths. Two contexts
    /// anchored at the same canonical root are NOT mutually visible; only
    /// `context_id` equality (or, in a later stint, a `CrossContextGrant`)
    /// grants reach.
    ///
    /// If two panes expose the same tool name, the bare name is not offered.
    /// Each instance stays addressable as `<tool>@<pane_id>`. Silently picking
    /// a pane would let a grant for one board reach the other.
    fn snapshot_for_caller(
        &self,
        viewer_context_id: u64,
    ) -> HashMap<String, (u64, String, AiTool)> {
        let mut map: HashMap<String, (u64, String, AiTool)> = HashMap::new();
        let mut pane_ids: Vec<u64> = self
            .entries
            .iter()
            .filter(|(&pane_id, entry)| {
                matches!(
                    evaluate_reach(&entry.owner_scope(pane_id), viewer_context_id, None),
                    Reach::Allowed
                )
            })
            .map(|(&id, _)| id)
            .collect();
        pane_ids.sort_unstable();

        let mut owners_by_name: HashMap<String, Vec<(u64, AiTool)>> = HashMap::new();
        for &pane_id in &pane_ids {
            let Some(entry) = self.entries.get(&pane_id) else {
                continue;
            };
            for tool in &entry.tools {
                owners_by_name
                    .entry(tool.name.clone())
                    .or_default()
                    .push((pane_id, tool.clone()));
            }
        }
        let qualify = |map: &mut HashMap<String, (u64, String, AiTool)>,
                       name: &str,
                       pane_id: u64,
                       tool: AiTool| {
            let qualified = format!("{name}@{pane_id}");
            let mut exposed = tool.clone();
            exposed.name = qualified.clone();
            map.insert(qualified, (pane_id, tool.name, exposed));
        };
        for (name, owners) in owners_by_name {
            // A development copy's tool is always addressed by its pane, so a
            // bundled plugin's bare tool name never resolves to it and it
            // never takes that name from the bundled pane (stint 1733).
            let (development, mut owners): (Vec<_>, Vec<_>) =
                owners.into_iter().partition(|(pane_id, _)| {
                    self.entries.get(pane_id).is_some_and(|entry| {
                        entry
                            .provider
                            .plugin_id
                            .starts_with(crate::host::pane::DEVELOPMENT_TOOL_IDENTITY)
                    })
                });
            for (pane_id, tool) in development {
                qualify(&mut map, &name, pane_id, tool);
            }
            owners.sort_by_key(|(pane_id, _)| *pane_id);
            if owners.len() == 1 {
                let (pane_id, tool) = owners.pop().unwrap();
                map.insert(name, (pane_id, tool.name.clone(), tool));
                continue;
            }
            if owners.is_empty() {
                continue;
            }
            let panes: Vec<u64> = owners.iter().map(|(pane_id, _)| *pane_id).collect();
            log::info!(
                "tool_dispatch: tool {name} is live on panes {panes:?}; address {name}@<pane>",
                name = crate::host::guest_text::shown(&name)
            );
            for (pane_id, tool) in owners {
                qualify(&mut map, &name, pane_id, tool);
            }
        }
        map
    }

    /// Snapshot for the host MCP server, where every plugin tool is externally
    /// named `<plugin_id>__<tool>`. The original tool name remains attached to
    /// the target so dispatch sends the provider exactly what it registered.
    ///
    /// Multiple live instances keep distinct names `<plugin>:<pane>__<tool>`.
    /// The unqualified `<plugin>__<tool>` name is offered only when one instance
    /// is live, so a call cannot land on an arbitrary pane.
    fn namespaced_snapshot_for_caller(
        &self,
        viewer_context_id: u64,
    ) -> HashMap<String, (u64, String, AiTool)> {
        let mut pane_ids: Vec<u64> = self
            .entries
            .iter()
            .filter(|(&pane_id, entry)| {
                matches!(
                    evaluate_reach(&entry.owner_scope(pane_id), viewer_context_id, None),
                    Reach::Allowed
                )
            })
            .map(|(&pane_id, _)| pane_id)
            .collect();
        pane_ids.sort_unstable();

        let mut candidates: HashMap<String, Vec<(u64, String, AiTool)>> = HashMap::new();
        for pane_id in pane_ids {
            let Some(entry) = self.entries.get(&pane_id) else {
                continue;
            };
            for tool in &entry.tools {
                let external_name = format!("{}__{}", entry.provider.plugin_id, tool.name);
                let mut external_tool = tool.clone();
                external_tool.name = external_name.clone();
                candidates.entry(external_name).or_default().push((
                    pane_id,
                    tool.name.clone(),
                    external_tool,
                ));
            }
        }

        let mut snapshot = HashMap::new();
        for (external_name, mut owners) in candidates {
            owners.sort_by_key(|(pane_id, _, _)| *pane_id);
            if owners.len() == 1 {
                snapshot.insert(external_name, owners.pop().unwrap());
                continue;
            }
            let panes: Vec<u64> = owners.iter().map(|(pane_id, _, _)| *pane_id).collect();
            log::info!(
                "tool_dispatch: {external_name} is live on panes {panes:?}; address <plugin>:<pane>__<tool>", external_name = crate::host::guest_text::shown(&external_name)
            );
            let plugin_id = external_name
                .split_once("__")
                .map(|(app, _)| app)
                .unwrap_or(external_name.as_str());
            for (pane_id, provider_name, mut tool) in owners {
                let qualified = format!("{plugin_id}:{pane_id}__{provider_name}");
                tool.name = qualified.clone();
                snapshot.insert(qualified, (pane_id, provider_name, tool));
            }
        }
        snapshot
    }

    /// Map from plugin_id to tool list for all panes reachable from
    /// `viewer_context_id`. Used by `/plugins` to present tools grouped by the
    /// plugin that exposed them.
    fn apps_for_context(&self, viewer_context_id: u64) -> Vec<(String, Vec<AiTool>)> {
        let mut by_plugin: std::collections::BTreeMap<String, Vec<AiTool>> =
            std::collections::BTreeMap::new();
        for (&pane_id, entry) in &self.entries {
            if !matches!(
                evaluate_reach(&entry.owner_scope(pane_id), viewer_context_id, None),
                Reach::Allowed
            ) {
                continue;
            }
            by_plugin
                .entry(entry.provider.plugin_id.clone())
                .or_default()
                .extend(entry.tools.iter().cloned());
        }
        by_plugin.into_iter().collect()
    }

    /// Structured snapshot of tools visible to a caller in `viewer_context_id`,
    /// preserving the exact `snapshot_for_caller` reachability and `<name>@<pane>`
    /// disambiguation rules `ToolDispatcher::from_registry` uses.
    fn snapshot_entries_for_caller(&self, viewer_context_id: u64) -> Vec<LiveToolEntry> {
        let raw = self.snapshot_for_caller(viewer_context_id);
        let mut out: Vec<LiveToolEntry> = raw
            .into_iter()
            .filter_map(|(exposed_name, (pane_id, provider_name, tool))| {
                let entry = self.entries.get(&pane_id)?;
                Some(LiveToolEntry {
                    name: exposed_name,
                    provider_name,
                    plugin_id: entry.provider.plugin_id.clone(),
                    pane_id,
                    context_id: entry.origin.context_id,
                    description: tool.description,
                    input_schema: tool.input_schema,
                    output_schema: tool.output_schema,
                    read_only: tool.read_only,
                    timeout_ms: tool.timeout_ms,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.plugin_id
                .cmp(&b.plugin_id)
                .then_with(|| a.pane_id.cmp(&b.pane_id))
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }
}

/// One tool in the live tool-registry snapshot for a context, shaped identically
/// to what `ToolDispatcher::from_registry` / `snapshot_for_caller` exposes to
/// agents.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct LiveToolEntry {
    /// Tool name as exposed to callers in this context (`<name>` when one pane
    /// owns it, `<name>@<pane_id>` when multiple panes in the context expose the
    /// same tool name).
    pub name: String,
    /// Tool name as originally registered by the owning plugin (`AiTool.name`).
    pub provider_name: String,
    /// Manifest `plugin.id` of the owning plugin.
    pub plugin_id: String,
    /// Live pane id that registered the tool.
    pub pane_id: u64,
    /// Host-established context id of the owning pane's `ScopeOrigin`.
    pub context_id: u64,
    /// Tool description.
    pub description: String,
    /// Full JSON Schema for tool input (`AiTool.input_schema`).
    pub input_schema: serde_json::Value,
    /// Full JSON Schema for tool output (`AiTool.output_schema`).
    pub output_schema: serde_json::Value,
    /// App-declared hint that the tool only reads state.
    pub read_only: bool,
    /// Optional per-call timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

static GLOBAL_REGISTRY: OnceLock<Arc<Mutex<ToolRegistry>>> = OnceLock::new();

fn global_registry() -> &'static Arc<Mutex<ToolRegistry>> {
    GLOBAL_REGISTRY.get_or_init(|| Arc::new(Mutex::new(ToolRegistry::new())))
}

/// Capture both the sender and its authority from the same live guest.
pub(crate) fn register_view(
    view: &crate::host::pane::ViewPane,
    tools: Vec<AiTool>,
    origin: ScopeOrigin,
    ctx: &egui::Context,
) -> bool {
    let crate::host::pane::PaneOrigin::Guest(guest) = view.runtime.origin() else {
        return false;
    };
    let Some(sender) = view.runtime.tool_event_sender(ctx.clone()) else {
        return false;
    };
    let provider = Provider {
        owner: ViewInstanceKey::of(view),
        plugin_id: view.tool_identity(),
        package: guest.package().to_owned(),
    };
    install(view.id, provider, tools, sender, origin);
    true
}

#[cfg(test)]
pub(crate) fn register(
    pane_id: u64,
    owner: ViewInstanceKey,
    plugin_id: String,
    tools: Vec<AiTool>,
    sender: PluginEventSender,
    origin: ScopeOrigin,
) {
    let provider = Provider {
        package: plugin_id.clone(),
        plugin_id,
        owner,
    };
    install(pane_id, provider, tools, sender, origin);
}

fn install(
    pane_id: u64,
    provider: Provider,
    tools: Vec<AiTool>,
    sender: PluginEventSender,
    origin: ScopeOrigin,
) {
    let count = tools.len();
    let trace_plugin = provider.plugin_id.clone();
    let shelved = global_registry()
        .lock()
        .unwrap()
        .install(pane_id, provider, tools, sender, origin);
    match shelved {
        Some(covered) => log::info!(
            "tool_dispatch: registered {count} tool(s) for pane {pane_id} view {trace_plugin}; shelved the tools of covered view {covered}"
        ),
        None => log::info!(
            "tool_dispatch: registered {count} tool(s) for pane {pane_id} view {trace_plugin}"
        ),
    }
}

/// Release the tools `owner` registered on `pane_id`, and only those. Called
/// from `ViewPane::drop`; a covered view's shelved tools become live again.
pub(crate) fn release_view(pane_id: u64, owner: ViewInstanceKey, plugin_id: &str) {
    let outcome = global_registry()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .release(pane_id, owner);
    match outcome {
        Release::Live {
            restored: Some(restored),
        } => log::info!(
            "tool_dispatch: cleared tools of view {plugin_id} on pane {pane_id}; restored the tools of uncovered view {restored}"
        ),
        Release::Live { restored: None } => {
            log::info!("tool_dispatch: cleared tools of view {plugin_id} on pane {pane_id}")
        }
        Release::Shelved => log::info!(
            "tool_dispatch: cleared shelved tools of covered view {plugin_id} on pane {pane_id}"
        ),
        Release::NotOwned => log::info!(
            "tool_dispatch: view {plugin_id} on pane {pane_id} owned no tools; registry unchanged"
        ),
    }
}

/// Remove every registration for `pane_id`, live and shelved. Production
/// release goes through `release_view`; tests use this for registrations made
/// without a view instance.
#[cfg(test)]
pub(crate) fn unregister(pane_id: u64) {
    global_registry().lock().unwrap().unregister(pane_id);
}

/// Tools currently exposed by live view panes: plugin id, pane id, tool name, description.
pub(crate) fn live_exposed_tools() -> Vec<(String, u64, String, String)> {
    let registry = global_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut tools = Vec::new();
    for (pane_id, entry) in &registry.entries {
        for tool in &entry.tools {
            tools.push((
                entry.provider.plugin_id.clone(),
                *pane_id,
                tool.name.clone(),
                tool.description.clone(),
            ));
        }
    }
    tools.sort_by(|left, right| left.0.cmp(&right.0).then(left.2.cmp(&right.2)));
    tools
}

/// Snapshot the live tool registry visible to a caller in `viewer_context_id`,
/// using the exact `snapshot_for_caller` reachability and disambiguation rules
/// `ToolDispatcher::from_registry` uses.
pub fn snapshot_tools_for_context(viewer_context_id: u64) -> Vec<LiveToolEntry> {
    let entries = global_registry()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .snapshot_entries_for_caller(viewer_context_id);
    log::info!(
        "tool_dispatch: snapshot_tools_for_context context_id={viewer_context_id} count={}",
        entries.len()
    );
    entries
}

/// Whether `pane_id` currently has tools in the process-global registry.
/// Harnesses wait on this after the first render: `ExposeTools` can land a
/// frame later when several guests start at once, and a call before that
/// answers `tool_not_found`.
#[cfg(test)]
pub(crate) fn pane_has_registered_tools(pane_id: u64) -> bool {
    global_registry()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .entries
        .contains_key(&pane_id)
}

// ── Pending calls ────────────────────────────────────────────────────────────

/// Result returned to the broker by a completed tool call.
#[derive(Debug, Clone)]
pub struct ToolCallResult {
    pub output_json: Option<String>,
    pub error: Option<String>,
    /// Stable code: `permission_required`, `permission_denied`, `stale_revision`,
    /// `edit_conflict`, `operation_conflict`, `outcome_unknown`, or `None`.
    pub error_code: Option<String>,
    pub pending_request_id: Option<String>,
}

impl ToolCallResult {
    /// A successful call whose output is already serialized JSON.
    pub fn ok(output_json: impl Into<String>) -> Self {
        Self {
            output_json: Some(output_json.into()),
            error: None,
            error_code: None,
            pending_request_id: None,
        }
    }

    /// A successful call carrying a JSON value to serialize.
    pub fn ok_value(value: serde_json::Value) -> Self {
        Self::ok(value.to_string())
    }

    /// A failed call. `error` is the model-facing reason, tagged with the
    /// convention every tool site uses (`invalid_input:`, `tool_timeout:`, …).
    pub fn err(error: impl Into<String>) -> Self {
        Self {
            output_json: None,
            error: Some(error.into()),
            error_code: None,
            pending_request_id: None,
        }
    }

    pub fn coded(code: &str, call_id: &str, pending: Option<&str>) -> Self {
        Self {
            output_json: None,
            error: Some(crate::broker::gate::structured_error(
                code, call_id, pending,
            )),
            error_code: Some(code.to_string()),
            pending_request_id: pending.map(str::to_string),
        }
    }
}

/// A provider result stays private until its checked observation.
pub(crate) struct ToolReply {
    result: ToolCallResult,
    handoff: ToolHandoff,
}

enum ToolHandoff {
    NotDispatched,
    OutcomeUnknown,
    Returned(ToolReplyPermit),
}

impl ToolReply {
    fn refused(mut result: ToolCallResult) -> Self {
        result.output_json = None;
        Self {
            result,
            handoff: ToolHandoff::NotDispatched,
        }
    }

    fn after_handoff(mut result: ToolCallResult) -> Self {
        result.output_json = None;
        Self {
            result,
            handoff: ToolHandoff::OutcomeUnknown,
        }
    }

    fn returned(result: ToolCallResult, permit: ToolReplyPermit) -> Self {
        Self {
            result,
            handoff: ToolHandoff::Returned(permit),
        }
    }

    fn check(&self) -> Result<Option<std::sync::MutexGuard<'_, ()>>, PermitError> {
        match &self.handoff {
            ToolHandoff::Returned(permit) => permit.check().map(Some),
            _ => Ok(None),
        }
    }

    /// Take a projection under the reply check. Invoke observers and acquire
    /// any persistence locks only after this guard has been released.
    fn project<T>(&self, project: impl FnOnce(&ToolCallResult) -> T) -> Result<T, PermitError> {
        let _guard = self.check()?;
        Ok(project(&self.result))
    }

    /// Serialize a checked copy locally. Authorize the complete staged frame
    /// immediately before handing it over, with no guard held across I/O.
    pub(crate) fn stage<T>(&self, render: impl Fn(&ToolCallResult) -> T) -> T {
        let staged = self.project(Clone::clone).and_then(|projection| {
            let staged = render(&projection);
            drop(self.check()?);
            Ok(staged)
        });
        staged.unwrap_or_else(|reason| {
            // A post-dispatch refusal must not invite a retry of the effect.
            let reason = match reason {
                PermitError::Caller(caller) => caller.to_string(),
                PermitError::Refused(message) => message,
            };
            let mut refusal = ToolCallResult::err(format!(
                "The tool call ran, but its result was withheld. {reason}"
            ));
            refusal.error_code = Some(RESULT_WITHHELD.into());
            render(&refusal)
        })
    }

    fn audit_projection(&self) -> (&'static str, String, String) {
        match self.handoff {
            ToolHandoff::NotDispatched => ("not_dispatched", String::new(), String::new()),
            ToolHandoff::OutcomeUnknown => ("outcome_unknown", String::new(), String::new()),
            ToolHandoff::Returned(_) => self
                .project(|result| {
                    let decision = if result.error.is_none() {
                        "ok"
                    } else {
                        "error"
                    };
                    let (before, after) =
                        crate::broker::gate::revisions_from_output(result.output_json.as_deref());
                    (decision, before, after)
                })
                .unwrap_or_else(|_| (RESULT_WITHHELD, String::new(), String::new())),
        }
    }

    fn log_outcome(&self, name: &str, call_id: &str) {
        let disposition = self
            .project(|result| match self.handoff {
                ToolHandoff::NotDispatched => "not_dispatched".into(),
                ToolHandoff::OutcomeUnknown => "outcome_unknown".into(),
                ToolHandoff::Returned(_) => {
                    if result.error.is_some() {
                        result
                            .error_code
                            .as_deref()
                            .map(|code| {
                                format!("error code={}", crate::host::guest_text::shown(code))
                            })
                            .unwrap_or_else(|| "error".into())
                    } else {
                        "ok".into()
                    }
                }
            })
            .unwrap_or_else(|_| RESULT_WITHHELD.into());
        log::info!(
            "tool_dispatch: tool={} call_id={} disposition={disposition}",
            crate::host::guest_text::shown(name),
            crate::host::guest_text::shown(call_id),
        );
    }

    fn completion_projection(&self) -> serde_json::Value {
        self.project(|result| {
            serde_json::json!({
                "ok": result.error.is_none(),
                "error_code": result.error_code,
                "pending_request_id": result.pending_request_id,
                "output": result.output_json.as_deref().map(|out| {
                    serde_json::from_str::<serde_json::Value>(out)
                        .unwrap_or_else(|_| serde_json::Value::String(out.to_string()))
                }),
                "error": result.error,
            })
        })
        .unwrap_or_else(|_| serde_json::json!({ "error_code": RESULT_WITHHELD }))
    }
}

fn dispatch_refusal(error: PermitError) -> ToolCallResult {
    let code = match &error {
        PermitError::Caller(caller) => caller.reason(),
        PermitError::Refused(_) => "permission_denied",
    };
    log::info!("tool_dispatch: refused before execution: {error}");
    let mut result =
        ToolCallResult::err(format!("{code}: The tool call was not executed. {error}"));
    result.error_code = Some(code.into());
    result
}

struct PendingCall {
    owner: ViewInstanceKey,
    reply: Option<std::sync::mpsc::SyncSender<ToolCallResult>>,
}

pub(crate) fn resolve_from_view(
    emitter: crate::app::view_trait::ViewEmitter,
    call_id: &str,
    result: ToolCallResult,
) {
    resolve_from(ViewInstanceKey(Some(emitter)), call_id, result);
}

#[cfg(test)]
pub(crate) fn resolve_pending(call_id: &str, result: ToolCallResult) {
    resolve_from(ViewInstanceKey::detached(), call_id, result);
}

fn resolve_from(owner: ViewInstanceKey, call_id: &str, result: ToolCallResult) {
    let tx = global_registry()
        .lock()
        .unwrap()
        .pending
        .get_mut(call_id)
        .filter(|call| call.owner == owner)
        .and_then(|call| call.reply.take());
    if let Some(tx) = tx {
        let _ = tx.send(result);
    } else {
        log::warn!(
            "tool_dispatch: dropped unknown or mismatched ToolResult call_id={}",
            crate::host::guest_text::shown(call_id)
        );
    }
}

// ── ToolCallHooks ────────────────────────────────────────────────────────────

/// Per-call hooks the dispatching actor can install on its `ToolDispatcher`
/// snapshot (Phase D: the host Assistant gates ask-tier tools through the
/// permission sheet here). Hooks run on the broker worker thread;
/// `before_call` may block while a decision is collected on the UI thread.
/// Callers that install no hooks (PGAP plugins, `AgentHost`) are unaffected.
pub trait ToolCallHooks: Send + Sync {
    /// Called after the monitor admits the call, before it is sent. This
    /// cannot allow or deny the call.
    fn before_call(&self, name: &str, input_json: &str);

    /// Called with the call outcome (`error: None` = success, with the
    /// tool's `output_json` when one was produced — the Assistant lifts
    /// render payloads like file-edit diffs from it). Not called when
    /// `before_call` blocked the call or the tool was not found.
    fn after_call(&self, name: &str, error: Option<&str>, output_json: Option<&str>);
}

// ── ToolDispatcher ──────────────────────────────────────────────────────────

/// Snapshot of the tool registry for one broker invocation. Created by the
/// routing layer before spawning the broker thread. Passed into the broker
/// via `AiBrokerRequest::tool_dispatcher`.
///
/// Only contains tools reachable from the caller's context — cross-context
/// tools are excluded at construction time (via `evaluate_reach`) and never
/// visible to the dispatching plugin or the model it drives.
/// Who is dispatching. The monitor binds the grant to these fields.
#[derive(Debug, Clone)]
pub struct DispatchScope {
    pub caller_pane_id: u64,
    pub principal: crate::broker::principal::Principal,
    pub actor_scope: crate::broker::ActorScope,
    pub workspace_root: std::path::PathBuf,
    pub context_id: u64,
    pub trust_origin: String,
    pub(crate) subject: ToolSubject,
}

impl DispatchScope {
    pub fn new(
        caller_pane_id: u64,
        principal: crate::broker::principal::Principal,
        workspace_root: impl Into<std::path::PathBuf>,
        context_id: u64,
    ) -> Self {
        Self {
            caller_pane_id,
            principal,
            actor_scope: crate::broker::ActorScope::User,
            workspace_root: workspace_root.into(),
            context_id,
            trust_origin: "host".to_string(),
            subject: ToolSubject::Unbound(None),
        }
    }
}

/// Desktop sheet (or another in-process presenter). MCP, CLI, and socket
/// callers leave this empty and receive `permission_required`.
pub trait PermissionPresenter: Send + Sync {
    fn present(
        &self,
        pending_id: &str,
        tool: &str,
        summary: &str,
        actor: &str,
        resource: &str,
    ) -> Result<PresentedChoice, String>;
}

/// What a presenter came back with. A presenter that showed the ask itself
/// carries the evidence of the click; one that watched a decision the
/// desktop already committed carries none, and the monitor's record is the
/// fact (stint 1285).
#[derive(Debug)]
pub struct PresentedChoice {
    pub choice: crate::broker::gate::ApprovalChoice,
    pub evidence: Option<crate::broker::consent::DecisionEvidence>,
}

impl PresentedChoice {
    /// A decision already committed, or a plain refusal.
    pub fn observed(choice: crate::broker::gate::ApprovalChoice) -> Self {
        Self {
            choice,
            evidence: None,
        }
    }
}

pub struct ToolDispatcher {
    cancel: crate::plexi_ai::CancelToken,
    /// Snapshot: exposed_name → (provider_pane_id, provider_tool_name, AiTool).
    /// Already filtered to the caller's context.
    tools: HashMap<String, (u64, String, AiTool)>,
    /// Host-established package identity at snapshot time, not inferred from tool names.
    providers: HashMap<u64, Arc<Provider>>,
    /// Caller-local host tools. Dispatched through `host_handler`, never sent
    /// to a pane. Still admitted by the permission monitor.
    host_tools: HashMap<String, AiTool>,
    /// Handler for `host_tools` calls. Runs on the broker worker thread.
    host_handler: Option<HostToolHandler>,
    /// Refuses an invalid `host_tools` input before admission.
    host_input_check: Option<HostInputCheck>,
    /// Caller pane id for audit logging.
    caller_pane_id: u64,
    scope: DispatchScope,
    monitor: Arc<crate::broker::gate::PermissionMonitor>,
    /// Observation only. A hook cannot allow or deny a call.
    hooks: Option<Arc<dyn ToolCallHooks>>,
    presenter: Option<Arc<dyn PermissionPresenter>>,
}

/// Handler for caller-local host tools: `(tool_name, input_json) → result`.
pub type HostToolHandler = Arc<dyn Fn(&str, &str) -> ToolCallResult + Send + Sync>;

/// `(tool_name, input_json) → refusal`. It can only refuse: a call it passes
/// still goes through the permission monitor.
pub type HostInputCheck = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

impl std::fmt::Debug for ToolDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolDispatcher")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .field("host_tools", &self.host_tools.keys().collect::<Vec<_>>())
            .field("caller", &self.scope.principal.label())
            .field("caller_pane_id", &self.caller_pane_id)
            .field("hooks", &self.hooks.is_some())
            .field("presenter", &self.presenter.is_some())
            .finish()
    }
}

impl ToolDispatcher {
    /// Build a dispatcher scoped to `viewer_context_id` — the caller's own
    /// host-established context, never `router.active()` or a client-supplied
    /// path. Only tools reachable from that context are included.
    pub fn from_registry(
        scope: DispatchScope,
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
    ) -> Self {
        let registry = global_registry().lock().unwrap();
        let tools = registry.snapshot_for_caller(scope.context_id);
        let visible: Vec<&str> = tools.keys().map(|s| s.as_str()).collect();
        log::info!(
            "tool_dispatch: dispatcher for caller={} pane={} viewer_context={} — {} tool(s) visible: {}",
            scope.principal.label(),
            scope.caller_pane_id,
            scope.context_id,
            tools.len(),
            crate::host::guest_text::shown_list(
                &visible.iter().map(|name| name.to_string()).collect::<Vec<_>>()
            ),
        );
        Self::from_parts(scope, monitor, tools, &registry)
    }

    /// Build the context-scoped snapshot exposed by the singleton host MCP
    /// server. Definitions are namespaced `<plugin_id>__<tool>` while dispatch
    /// retains the provider's original tool name.
    pub(crate) fn from_namespaced_registry(
        scope: DispatchScope,
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
    ) -> Self {
        Self::namespaced_for(scope, monitor)
    }

    /// The same namespaced, context-scoped snapshot for a host-identified
    /// caller. The identity is stamped by the host, never by the caller.
    pub(crate) fn namespaced_for(
        scope: DispatchScope,
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
    ) -> Self {
        let registry = global_registry().lock().unwrap();
        let tools = registry.namespaced_snapshot_for_caller(scope.context_id);
        log::info!(
            "tool_dispatch: namespaced dispatcher caller={} viewer_context={} — {} tool(s) visible",
            scope.principal.label(),
            scope.context_id,
            tools.len(),
        );
        Self::from_parts(scope, monitor, tools, &registry)
    }

    fn from_parts(
        scope: DispatchScope,
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
        tools: HashMap<String, (u64, String, AiTool)>,
        registry: &ToolRegistry,
    ) -> Self {
        let caller_pane_id = scope.caller_pane_id;
        let providers = tools
            .values()
            .filter_map(|(pane, _, _)| {
                registry
                    .entries
                    .get(pane)
                    .map(|entry| (*pane, Arc::clone(&entry.provider)))
            })
            .collect();
        Self {
            tools,
            providers,
            host_tools: HashMap::new(),
            host_handler: None,
            host_input_check: None,
            cancel: crate::plexi_ai::CancelToken::new(),
            caller_pane_id,
            scope,
            monitor,
            hooks: None,
            presenter: None,
        }
    }

    /// Register caller-local host tools (Phase D3). They are visible in
    /// `all_tools()` and dispatched through `handler` on the broker worker
    /// thread — never routed to a pane. Hooks still observe these calls.
    pub fn add_host_tools(&mut self, tools: Vec<AiTool>, handler: HostToolHandler) {
        for tool in tools {
            log::info!(
                "tool_dispatch: caller={} registered host tool '{}'",
                self.scope.principal.label(),
                tool.name
            );
            self.host_tools.insert(tool.name.clone(), tool);
        }
        self.host_handler = Some(handler);
    }

    /// Set the check that refuses invalid host-tool input before admission,
    /// so a call that can never run raises no permission prompt.
    pub fn set_host_input_check(&mut self, check: HostInputCheck) {
        self.host_input_check = Some(check);
    }

    /// Observation and presentation only. Hooks cannot allow or deny a call;
    /// the permission monitor inside `dispatch_call` is the only authorizer.
    pub fn set_hooks(&mut self, hooks: Arc<dyn ToolCallHooks>) {
        self.hooks = Some(hooks);
    }

    pub(crate) fn set_cancel(&mut self, cancel: crate::plexi_ai::CancelToken) {
        self.cancel = cancel;
    }

    pub fn set_presenter(&mut self, presenter: Arc<dyn PermissionPresenter>) {
        self.presenter = Some(presenter);
    }

    /// All tools visible at snapshot time, for injection into the LLM request.
    pub fn all_tools(&self) -> Vec<AiTool> {
        self.tools
            .values()
            .map(|(_, _, tool)| tool.clone())
            .chain(self.host_tools.values().cloned())
            .collect()
    }

    /// Plugins and their tools visible to the caller's context — for `/plugins`.
    /// Returns `(plugin_id, tools)` pairs sorted by plugin_id.
    pub fn apps_for_context(viewer_context_id: u64) -> Vec<(String, Vec<AiTool>)> {
        global_registry()
            .lock()
            .unwrap()
            .apps_for_context(viewer_context_id)
    }

    /// Restrict the snapshot to `allowed` tool names (Phase C: the agent
    /// runtime applies broker `plugin_connector` decisions here). Removed tools
    /// are invisible to the model and `dispatch_call` returns
    /// `tool_not_found` for them — gating both visibility and invocation.
    pub fn retain_allowed(&mut self, allowed: &std::collections::HashSet<String>) {
        let before: Vec<String> = self.tools.keys().cloned().collect();
        self.tools.retain(|name, _| allowed.contains(name));
        for name in before {
            if !self.tools.contains_key(&name) {
                log::info!(
                    "tool_dispatch: caller={} pane={} — tool '{name}' removed by broker gate",
                    self.scope.principal.label(),
                    self.caller_pane_id,
                    name = crate::host::guest_text::shown(&name)
                );
            }
        }
    }

    /// Dispatch a single tool call. The permission monitor admits the call
    /// before any handler runs. Hooks only observe a call that was admitted.
    pub fn dispatch_call(&self, call_id: String, name: &str, input_json: String) -> ToolCallResult {
        self.dispatch_for_reply(call_id, name, input_json)
            .stage(Clone::clone)
    }

    pub(crate) fn dispatch_for_reply(
        &self,
        call_id: String,
        name: &str,
        input_json: String,
    ) -> ToolReply {
        if self.cancel.is_cancelled() {
            return ToolReply::refused(ToolCallResult::coded("cancelled", &call_id, None));
        }
        let pane = (self.scope.caller_pane_id != 0).then_some(self.scope.caller_pane_id);
        let context = Some(self.scope.context_id);
        log::info!(
            "tool_dispatch: requested call_id={call_id} caller={} tool={name}",
            self.scope.principal.label(),
            name = crate::host::guest_text::shown(name),
            call_id = crate::host::guest_text::shown(&call_id)
        );
        // The monitor's profile is the trace's address; an ephemeral monitor
        // has none and stays off disk. (Worker threads have no thread-local
        // `config_dir()` test override, so never use it here.)
        let profile = self.monitor.profile_dir().map(std::path::Path::to_path_buf);
        let trace = |kind: &str, call_id: &str, data: serde_json::Value| {
            if let Some(profile) = &profile {
                crate::host::flight_recorder::record_in(
                    profile,
                    kind,
                    context,
                    pane,
                    Some(call_id),
                    data,
                );
            }
        };
        trace(
            "tool_call_requested",
            &call_id,
            serde_json::json!({
                "caller": self.scope.principal.label(),
                "plugin_id": self.provider_of(name).0,
                "tool": name,
                "wait_approved": self.presenter.is_some(),
                "input": serde_json::from_str::<serde_json::Value>(&input_json)
                    .unwrap_or_else(|_| serde_json::Value::String(input_json.clone())),
            }),
        );
        let recorded_call_id = call_id.clone();
        let reply = self
            .dispatch_call_admitted(call_id, name, input_json)
            .unwrap_or_else(ToolReply::refused);
        trace(
            "tool_call_completed",
            &recorded_call_id,
            reply.completion_projection(),
        );
        reply
    }

    fn dispatch_call_admitted(
        &self,
        call_id: String,
        name: &str,
        input_json: String,
    ) -> Result<ToolReply, ToolCallResult> {
        let host_tool = self.host_tools.contains_key(name);
        if !host_tool && !self.tools.contains_key(name) {
            crate::broker::gate::trace_gate(format!(
                "tool_dispatch: tool_not_found caller={} tool={name} call_id={call_id}",
                self.scope.principal.label(),
                name = crate::host::guest_text::shown(name),
                call_id = crate::host::guest_text::shown(&call_id)
            ));
            return Err(ToolCallResult::err(format!(
                "tool_not_found: no tool named {name:?} in registry"
            )));
        }
        if host_tool {
            if let Some(message) = self
                .host_input_check
                .as_ref()
                .and_then(|check| check(name, &input_json))
            {
                log::info!(
                    "tool_dispatch: refused before admission caller={} tool={name} call_id={call_id}",
                    self.scope.principal.label(),
                    name = crate::host::guest_text::shown(name),
                    call_id = crate::host::guest_text::shown(&call_id)
                );
                return Err(ToolCallResult::err(message));
            }
        }
        let (plugin_id, instance) = self.provider_of(name);
        let package = if host_tool {
            "host"
        } else {
            &self.providers[&instance].package
        };
        let request = self.tool_request(&call_id, name, &input_json, package, instance);
        // A stale snapshot must not raise an ask or consume a fresh Once.
        // Repeat under the commit lock after any wait or intervening reload.
        let admit = || {
            if !host_tool {
                self.check_provider(&global_registry().lock().unwrap(), name, &call_id)?;
            }
            Ok::<_, ToolCallResult>(self.monitor.admit_tool(&request, &self.scope.subject))
        };
        let mut admission = admit()?;
        if let Err(ToolRefusal::Required(pending_request_id)) = &admission {
            if let Some(presenter) = &self.presenter {
                let (_, resource_id) = crate::broker::gate::resource_of(name, &input_json);
                let presented = match presenter.present(
                    pending_request_id,
                    name,
                    &input_json,
                    self.scope.principal.label(),
                    resource_id.as_deref().unwrap_or(""),
                ) {
                    Ok(presented) => presented,
                    Err(message) => {
                        log::error!(
                            "tool_dispatch: permission was not saved caller={} tool={name} call_id={call_id}: {message}",
                            self.scope.principal.label(), name = crate::host::guest_text::shown(name), call_id = crate::host::guest_text::shown(&call_id)
                        );
                        return Err(ToolCallResult::err(message));
                    }
                };
                let records = self.monitor.records_for(&self.scope.principal);
                let crate::plexi_ai::tool_dispatch::PresentedChoice { choice, evidence } =
                    presented;
                // Waiting desktop presenters observe a decision already committed by
                // the banner. Do not submit it a second time: the monitor rejects
                // duplicate decisions. Re-admission below still checks revocation.
                if self.cancel.is_cancelled() {
                    // A desktop Allow may already be committed. Cancellation
                    // must not overwrite that decision or attempt a second one.
                    if records.decision(pending_request_id).is_none() {
                        if let Err(error) = records.cancel(pending_request_id) {
                            // A concurrent decision can win between observation
                            // and cleanup. Only an unresolved cleanup is a fault.
                            if records.decision(pending_request_id).is_none() {
                                log::warn!("tool_dispatch: cancelled approval cleanup: {error}");
                            }
                        }
                    }
                    return Err(ToolCallResult::coded(
                        "cancelled",
                        &call_id,
                        Some(pending_request_id),
                    ));
                }
                let decided = if records.decision(pending_request_id) == Some(choice) {
                    Ok(())
                } else {
                    match evidence {
                        Some(evidence) => {
                            self.monitor.decide_pending(&evidence, pending_request_id, choice)
                        }
                        None if choice == crate::broker::gate::ApprovalChoice::Deny => {
                            records.cancel(pending_request_id)
                        }
                        None => Err(format!(
                            "permission_denied: {choice:?} on {pending_request_id} carries no desktop decision"
                        )),
                    }
                };
                if matches!(
                    choice,
                    crate::broker::gate::ApprovalChoice::Deny
                        | crate::broker::gate::ApprovalChoice::DenyAlways
                ) {
                    return Err(match decided {
                        Ok(()) => ToolCallResult::coded(
                            "permission_denied",
                            &call_id,
                            Some(pending_request_id),
                        ),
                        Err(error) => {
                            log::error!("tool_dispatch: {error}");
                            ToolCallResult::err(error)
                        }
                    });
                }
                if let Err(error) = decided {
                    log::error!("tool_dispatch: {error}");
                    return Err(ToolCallResult::err(error));
                }
                admission = admit()?;
            }
        }
        let ToolAdmission {
            dispatch,
            grant_id,
            fingerprint,
            resource_id,
            resource_scope,
            run,
        } = admission.map_err(|refusal| match refusal {
            ToolRefusal::Required(pending) => {
                ToolCallResult::coded("permission_required", &call_id, Some(&pending))
            }
            ToolRefusal::Denied(code) => ToolCallResult::coded(code, &call_id, None),
            ToolRefusal::Authority(error) => dispatch_refusal(error),
        })?;
        if self.cancel.is_cancelled() {
            return Err(ToolCallResult::coded("cancelled", &call_id, None));
        }
        let operation_id = crate::broker::gate::operation_id_of(&input_json);
        let resource = resource_id.clone().unwrap_or_default();
        if self
            .monitor
            .note_use(
                &crate::broker::principal::RecordOwner::requester(&self.scope.principal),
                &call_id,
                &grant_id,
                &fingerprint,
                &resource,
                &operation_id,
            )
            .is_err()
        {
            log::info!(
                "tool_dispatch: blocked before execution caller={} tool={name} call_id={call_id}",
                self.scope.principal.label(),
                name = crate::host::guest_text::shown(name),
                call_id = crate::host::guest_text::shown(&call_id)
            );
            return Err(ToolCallResult::coded("permission_denied", &call_id, None));
        }
        // Once use has been recorded, cancellation still closes its audit outcome.
        let mut observed_start = false;
        let attempt = (|| {
            if self.cancel.is_cancelled() {
                return Err(ToolCallResult::coded("cancelled", &call_id, None));
            }
            if let Some(hooks) = &self.hooks {
                observed_start = true;
                hooks.before_call(name, &input_json);
            }
            if self.cancel.is_cancelled() {
                return Err(ToolCallResult::coded("cancelled", &call_id, None));
            }
            if host_tool {
                self.dispatch_host_tool(&request, dispatch)
            } else {
                let envelope = authorization_envelope(
                    &grant_id,
                    self.scope.principal.actor_id(),
                    &plugin_id,
                    resource_id.as_deref(),
                    &call_id,
                    resource_scope,
                );
                self.dispatch_inner(&request, dispatch, envelope)
            }
        })();
        let mut reply = attempt.unwrap_or_else(ToolReply::refused);
        let (outcome, revision_before, revision_after) = reply.audit_projection();
        if self
            .monitor
            .note_outcome(
                run.as_ref(),
                &crate::broker::principal::RecordOwner::requester(&self.scope.principal),
                &call_id,
                &grant_id,
                &fingerprint,
                &resource,
                &operation_id,
                outcome,
                &revision_before,
                &revision_after,
            )
            .is_err()
        {
            let unknown = ToolCallResult::coded("outcome_unknown", &call_id, None);
            reply = if outcome == "not_dispatched" {
                ToolReply::refused(unknown)
            } else {
                ToolReply::after_handoff(unknown)
            };
        }
        reply.log_outcome(name, &call_id);
        // The observer can expose a preview in the Assistant. It must see
        // the same permitted result or refusal as the caller.
        if let Some(hooks) = self.hooks.as_ref().filter(|_| observed_start) {
            let result = reply.stage(Clone::clone);
            hooks.after_call(name, result.error.as_deref(), result.output_json.as_deref());
        }
        Ok(reply)
    }

    fn tool_request<'a>(
        &'a self,
        call_id: &'a str,
        name: &'a str,
        input_json: &'a str,
        package: &'a str,
        instance: u64,
    ) -> AdmitRequest<'a> {
        AdmitRequest {
            call_id,
            tool: name,
            input_json,
            principal: &self.scope.principal,
            actor_scope: self.scope.actor_scope,
            trust_origin: &self.scope.trust_origin,
            workspace_root: &self.scope.workspace_root,
            context_id: self.scope.context_id,
            package_id: package,
            instance_id: instance,
            target_type: if self.host_tools.contains_key(name) {
                crate::broker::TargetType::HostTool
            } else {
                crate::broker::TargetType::PluginConnector
            },
        }
    }

    fn dispatch_host_tool(
        &self,
        request: &AdmitRequest<'_>,
        dispatch: ToolDispatchPermit,
    ) -> Result<ToolReply, ToolCallResult> {
        let Some(handler) = &self.host_handler else {
            return Err(ToolCallResult::err(format!(
                "host_tool_unhandled: no handler for {:?}",
                request.tool,
            )));
        };
        // The handler may call back into the monitor or wait on the UI.
        drop(dispatch.commit(request, || ()).map_err(dispatch_refusal)?);
        let result = handler(request.tool, request.input_json);
        Ok(ToolReply::returned(result, dispatch.into_reply()))
    }

    /// Pick the exposed name for a plugin tool. One live instance keeps
    /// `<plugin>__<tool>`. Several instances require `<plugin>:<pane>__<tool>`.
    pub(crate) fn select_plugin_tool(
        &self,
        plugin_id: &str,
        tool: &str,
        target_pane: Option<u64>,
    ) -> Result<String, String> {
        let plain = format!("{plugin_id}__{tool}");
        if let Some(pane) = target_pane {
            let qualified = format!("{plugin_id}:{pane}__{tool}");
            if self.tools.contains_key(&qualified) {
                log::info!(
                    "tool_dispatch: routed {plain} to pane {pane}",
                    plain = crate::host::guest_text::shown(&plain)
                );
                return Ok(qualified);
            }
            if let Some((provider, _, _)) = self.tools.get(&plain) {
                if *provider == pane {
                    return Ok(plain);
                }
            }
            log::info!(
                "tool_dispatch: pane {pane} does not expose {plain}",
                plain = crate::host::guest_text::shown(&plain)
            );
            return Err(format!(
                "tool_not_found: pane {pane} does not expose {tool}"
            ));
        }
        if self.tools.contains_key(&plain) {
            return Ok(plain);
        }
        let prefix = format!("{plugin_id}:");
        let suffix = format!("__{tool}");
        let mut matches: Vec<String> = self
            .tools
            .keys()
            .filter(|name| name.starts_with(&prefix) && name.ends_with(&suffix))
            .cloned()
            .collect();
        matches.sort();
        if matches.is_empty() {
            return Ok(plain);
        }
        log::info!(
            "tool_dispatch: ambiguous {plain}; address one of {}",
            crate::host::guest_text::shown(&matches.join(", ")),
            plain = crate::host::guest_text::shown(&plain)
        );
        Err(format!(
            "ambiguous_instance: {plain} is live on multiple panes; address {}",
            matches.join(", ")
        ))
    }

    /// Keep the public name in the SDK envelope and flight recorder. Only the
    /// host uses the package key, which includes a local filesystem path.
    fn provider_of(&self, name: &str) -> (String, u64) {
        if !self.host_tools.contains_key(name) {
            if let Some((pane, _, _)) = self.tools.get(name) {
                return (self.providers[pane].plugin_id.clone(), *pane);
            }
        }
        ("host".to_string(), self.caller_pane_id)
    }

    fn check_provider(
        &self,
        registry: &ToolRegistry,
        name: &str,
        call_id: &str,
    ) -> Result<(), ToolCallResult> {
        let (pane, _, _) = &self.tools[name];
        let Some(entry) = registry.entries.get(pane) else {
            return Err(ToolCallResult::err(format!(
                "tool_pane_gone: pane {pane} for tool {name:?} is no longer registered"
            )));
        };
        // Every declaration installs a new immutable registration. A snapshot
        // pins its identity without keeping the old runtime or sender alive.
        if !Arc::ptr_eq(&self.providers[pane], &entry.provider)
            || entry.origin.context_id != self.scope.context_id
        {
            log::info!(
                "tool_dispatch: target changed before dispatch pane={pane} tool={} call_id={}",
                crate::host::guest_text::shown(name),
                crate::host::guest_text::shown(call_id)
            );
            return Err(ToolCallResult::coded("tool_target_changed", call_id, None));
        }
        Ok(())
    }

    fn dispatch_inner(
        &self,
        request: &AdmitRequest<'_>,
        dispatch: ToolDispatchPermit,
        authorization: String,
    ) -> Result<ToolReply, ToolCallResult> {
        let AdmitRequest {
            call_id,
            tool: name,
            input_json,
            ..
        } = *request;
        let (pane_id, provider_tool_name, tool) = &self.tools[name];

        let timeout_ms = tool.timeout_ms.unwrap_or(30_000);

        log::info!(
            "tool_dispatch: caller={} caller_pane={} → tool={name} provider_pane={pane_id} call_id={call_id}",
            self.scope.principal.label(), self.caller_pane_id, name = crate::host::guest_text::shown(name), call_id = crate::host::guest_text::shown(call_id)
        );

        let event = PlexiEvent::ToolCall {
            call_id: call_id.to_owned(),
            name: provider_tool_name.clone(),
            input_json: input_json.to_owned(),
            caller_id: self.scope.principal.actor_id().to_owned(),
            authorization: Some(authorization),
        };
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel::<ToolCallResult>(1);
        {
            // The broker lock comes first. Do not hold either lock while
            // waiting for the provider's ToolResult.
            let (_guard, mut registry) = dispatch
                .commit(request, || global_registry().lock().unwrap())
                .map_err(dispatch_refusal)?;
            if self.cancel.is_cancelled() {
                return Err(ToolCallResult::coded("cancelled", call_id, None));
            }
            self.check_provider(&registry, name, call_id)?;
            // Register before sending so even an immediate result has a receiver.
            let owner = self.providers[pane_id].owner;
            let std::collections::hash_map::Entry::Vacant(slot) =
                registry.pending.entry(call_id.to_owned())
            else {
                return Err(ToolCallResult::coded("operation_conflict", call_id, None));
            };
            slot.insert(PendingCall {
                owner,
                reply: Some(result_tx),
            });
            if let Err(error) = registry.entries[pane_id].sender.send_event(&event) {
                registry.pending.remove(call_id);
                log::warn!("tool_dispatch: provider pane {pane_id} rejected ToolCall: {error}");
                return Err(ToolCallResult::err(format!(
                    "tool_pane_gone: pane {pane_id} for tool {name:?} rejected the call"
                )));
            }
        }
        let reply = dispatch.into_reply();

        // Block until the plugin sends ToolResult or the timeout fires.
        let result = self
            .cancel
            .recv_timeout(&result_rx, Duration::from_millis(timeout_ms));
        global_registry().lock().unwrap().pending.remove(call_id);
        match result {
            Ok(result) => Ok(ToolReply::returned(result, reply)),
            Err(error) => {
                if self.cancel.is_cancelled() {
                    return Ok(ToolReply::after_handoff(ToolCallResult::coded(
                        "cancelled",
                        call_id,
                        None,
                    )));
                }
                if error == std::sync::mpsc::RecvTimeoutError::Disconnected {
                    return Ok(ToolReply::after_handoff(ToolCallResult::coded(
                        "outcome_unknown",
                        call_id,
                        None,
                    )));
                }
                log::warn!(
                    "tool_dispatch: tool {name} call_id={call_id} timed out after {timeout_ms}ms",
                    name = crate::host::guest_text::shown(name),
                    call_id = crate::host::guest_text::shown(call_id)
                );
                Ok(ToolReply::after_handoff(ToolCallResult::err(format!(
                    "tool_timeout: tool {name:?} did not respond within {timeout_ms}ms"
                ))))
            }
        }
    }
}

fn authorization_envelope(
    grant_id: &str,
    actor: &str,
    package: &str,
    resource_id: Option<&str>,
    call_id: &str,
    resource_scope: crate::broker::ResourceScope,
) -> String {
    serde_json::json!({
        "schema_version": 1,
        "grant_id": grant_id,
        "actor": actor,
        "package": package,
        "game_id": resource_id,
        "resource_scope": format!("{resource_scope:?}").to_ascii_lowercase(),
        "call_id": call_id,
        "human_interaction": false,
    })
    .to_string()
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use plexi_protocol::AiTool;
    use std::path::PathBuf;

    fn make_tool(name: &str) -> AiTool {
        AiTool {
            name: name.to_string(),
            description: format!("test tool {name}"),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(100),
            read_only: false,
        }
    }

    /// A minimal `ScopeOrigin` for tests that only care about `context_id` —
    /// every other field is a deterministic placeholder never inspected by
    /// `evaluate_reach` or `Scope::PluginInstance`.
    fn origin(context_id: u64, pane_id: u64) -> ScopeOrigin {
        ScopeOrigin {
            context_id,
            context_root: PathBuf::from(format!("/ctx-root-{context_id}")),
            window_id: context_id,
            pane_id,
            plugin_id: None,
        }
    }

    // ── ToolRegistry unit tests (private access via same-module #[cfg(test)]) ──

    #[test]
    fn same_context_tools_are_visible() {
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        reg.register(
            1,
            ViewInstanceKey::detached(),
            "search-app".to_string(),
            vec![make_tool("search")],
            PluginEventSender::Channel(tx),
            origin(10, 1),
        );

        let snap = reg.snapshot_for_caller(10);
        assert!(
            snap.contains_key("search"),
            "same-context tool must be visible"
        );
        assert_eq!(snap["search"].0, 1, "provider pane id must be 1");
    }

    #[test]
    fn cross_context_tools_are_hidden() {
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        reg.register(
            10,
            ViewInstanceKey::detached(),
            "attacker-app".to_string(),
            vec![make_tool("dangerous_tool")],
            PluginEventSender::Channel(tx.clone()),
            origin(100, 10),
        );
        reg.register(
            20,
            ViewInstanceKey::detached(),
            "victim-app".to_string(),
            vec![make_tool("safe_tool")],
            PluginEventSender::Channel(tx),
            origin(200, 20),
        );

        // Snapshot from the attacker's context must NOT see the victim's tools.
        let snap_attacker = reg.snapshot_for_caller(100);
        assert!(snap_attacker.contains_key("dangerous_tool"));
        assert!(
            !snap_attacker.contains_key("safe_tool"),
            "cross-context tool must be hidden from attacker"
        );

        // Snapshot from the victim's context must NOT see the attacker's tools.
        let snap_victim = reg.snapshot_for_caller(200);
        assert!(snap_victim.contains_key("safe_tool"));
        assert!(
            !snap_victim.contains_key("dangerous_tool"),
            "cross-context tool must be hidden from victim"
        );
    }

    #[test]
    fn unregistered_pane_tools_disappear() {
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        reg.register(
            5,
            ViewInstanceKey::detached(),
            "app-x".to_string(),
            vec![make_tool("tool_a")],
            PluginEventSender::Channel(tx),
            origin(1, 5),
        );

        assert!(reg.snapshot_for_caller(1).contains_key("tool_a"));
        reg.unregister(5);
        assert!(
            reg.snapshot_for_caller(1).is_empty(),
            "tools must disappear after pane unregisters"
        );
    }

    /// Stint 1324: views stacked on one pane id own their registrations
    /// separately. The overlay's release hands the pane back to the covered
    /// view; releasing a view that registered nothing changes nothing.
    #[test]
    fn stacked_views_release_only_their_own_tools() {
        let covered = ViewInstanceKey::fresh(7);
        let overlay = ViewInstanceKey::fresh(7);
        let silent = ViewInstanceKey::fresh(7);
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        assert_eq!(
            reg.register(
                7,
                covered,
                "chess".to_string(),
                vec![make_tool("chess.play")],
                PluginEventSender::Channel(tx.clone()),
                origin(1, 7),
            ),
            None
        );
        assert_eq!(reg.release(7, silent), Release::NotOwned);
        assert!(reg.snapshot_for_caller(1).contains_key("chess.play"));

        assert_eq!(
            reg.register(
                7,
                overlay,
                "snake".to_string(),
                vec![make_tool("snake.turn")],
                PluginEventSender::Channel(tx.clone()),
                origin(1, 7),
            ),
            Some("chess".to_string())
        );
        let live = reg.snapshot_for_caller(1);
        assert!(live.contains_key("snake.turn") && !live.contains_key("chess.play"));

        // Re-exposing from the same view replaces its tools, no extra shelf.
        assert_eq!(
            reg.register(
                7,
                overlay,
                "snake".to_string(),
                vec![make_tool("snake.reset")],
                PluginEventSender::Channel(tx),
                origin(1, 7),
            ),
            None
        );

        assert_eq!(
            reg.release(7, overlay),
            Release::Live {
                restored: Some("chess".to_string())
            }
        );
        let live = reg.snapshot_for_caller(1);
        assert!(live.contains_key("chess.play") && !live.contains_key("snake.reset"));

        assert_eq!(reg.release(7, covered), Release::Live { restored: None });
        assert!(reg.snapshot_for_caller(1).is_empty());
        assert!(reg.shelved.is_empty());
    }

    /// Stint 1324: a covered view dropped while still under an overlay (its
    /// tile closed) discards its shelved tools and leaves the overlay's live.
    #[test]
    fn releasing_a_covered_view_discards_its_shelved_tools() {
        let covered = ViewInstanceKey::fresh(8);
        let overlay = ViewInstanceKey::fresh(8);
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        reg.register(
            8,
            covered,
            "chess".to_string(),
            vec![make_tool("chess.play")],
            PluginEventSender::Channel(tx.clone()),
            origin(1, 8),
        );
        reg.register(
            8,
            overlay,
            "snake".to_string(),
            vec![make_tool("snake.turn")],
            PluginEventSender::Channel(tx),
            origin(1, 8),
        );
        assert_eq!(reg.release(8, covered), Release::Shelved);
        assert!(reg.shelved.is_empty());
        assert_eq!(reg.release(8, overlay), Release::Live { restored: None });
        assert!(reg.snapshot_for_caller(1).is_empty());
    }

    #[test]
    fn empty_snapshot_for_unknown_context() {
        let reg = ToolRegistry::new();
        let snap = reg.snapshot_for_caller(999_999);
        assert!(snap.is_empty());
    }

    /// Deliberate tightening vs. pre-Phase-C behavior (stint 0724 Phase C):
    /// two sibling contexts anchored at the SAME canonical root are no longer
    /// mutually visible. Before this phase, reachability was decided by
    /// path-equality on `ViewPane::workspace_root`, so two panes whose contexts
    /// happened to share a root were mutually reachable regardless of
    /// `context_id`. Reachability's runtime dimension is now `context_id`
    /// only — a tool registered from a pane in context A must stay invisible
    /// to a caller in a sibling context B that merely shares A's root, unless
    /// a `CrossContextGrant` (not wired until a later stint) says otherwise.
    #[test]
    fn connector_from_same_root_sibling_context_is_unreachable_without_grant() {
        let mut reg = ToolRegistry::new();
        let (tx, _rx) = std::sync::mpsc::channel();
        let shared_root = PathBuf::from("/workspace/shared-root");
        let context_a = 501u64;
        let context_b = 502u64; // sibling context, SAME canonical root as A
        let origin_a = ScopeOrigin {
            context_id: context_a,
            context_root: shared_root.clone(),
            window_id: 1,
            pane_id: 30,
            plugin_id: Some("root-app".to_string()),
        };
        reg.register(
            30,
            ViewInstanceKey::detached(),
            "root-app".to_string(),
            vec![make_tool("shared_root_tool")],
            PluginEventSender::Channel(tx),
            origin_a,
        );

        // Sanity: the owning context still sees its own tool.
        let snap_a = reg.snapshot_for_caller(context_a);
        assert!(snap_a.contains_key("shared_root_tool"));

        // The sibling context sharing the same root must NOT see it.
        let snap_b = reg.snapshot_for_caller(context_b);
        assert!(
            !snap_b.contains_key("shared_root_tool"),
            "same-root sibling context must not see another context's tool without a grant"
        );
    }

    // ── ToolDispatcher: unauthorized call returns tool_not_found ──────────────
    //
    // The authorization boundary is: cross-context tools are excluded from the
    // snapshot, so `dispatch_call` returns `tool_not_found` for them — the model
    // never learns they exist.

    #[test]
    fn dispatcher_excludes_cross_context_tools() {
        // Register a tool in context B.
        let (tx_b, _rx_b) = std::sync::mpsc::channel();
        register(
            999,
            ViewInstanceKey::detached(),
            "app-b".to_string(),
            vec![make_tool("secret_tool")],
            PluginEventSender::Channel(tx_b),
            origin(200, 999),
        );

        // Build a dispatcher for a caller in context A.
        let dispatcher = ToolDispatcher::from_registry(
            DispatchScope::new(
                1,
                crate::broker::principal::Principal::plugin_in_pane("app_a", 1),
                "/ws-a",
                100,
            ),
            crate::broker::gate::PermissionMonitor::ephemeral(),
        );

        // The tool must not appear in the visible set.
        let visible: Vec<String> = dispatcher.all_tools().into_iter().map(|t| t.name).collect();
        assert!(
            !visible.contains(&"secret_tool".to_string()),
            "cross-context tool must not appear in dispatcher: {visible:?}"
        );

        // A direct dispatch attempt must return tool_not_found.
        let result =
            dispatcher.dispatch_call("call-x".to_string(), "secret_tool", "{}".to_string());
        assert!(result.error.is_some());
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("tool_not_found"),
            "unauthorized call must return tool_not_found: {:?}",
            result.error
        );

        // Clean up global registry.
        unregister(999);
    }

    #[test]
    fn dispatch_rejects_provider_replaced_after_snapshot() {
        let pane = 9792;
        for (app, context, tool) in [
            ("replacement", 9792, "todo.list"),
            ("todo", 9793, "todo.list"),
            ("todo", 9792, "todo.other"),
            ("todo", 9792, "todo.list"), // Same names and pane, replacement guest.
        ] {
            let (original, _original_rx) = std::sync::mpsc::channel();
            register(
                pane,
                ViewInstanceKey::detached(),
                "todo".into(),
                vec![make_tool("todo.list")],
                PluginEventSender::Channel(original),
                origin(9792, pane),
            );
            let dispatcher = ToolDispatcher::namespaced_for(
                DispatchScope::new(
                    9791,
                    crate::broker::principal::Principal::agent("agent:provider-replaced").unwrap(),
                    "/ws",
                    9792,
                ),
                crate::broker::gate::PermissionMonitor::ephemeral(),
            );
            let name = "todo__todo.list";
            let request_id = format!("stale-{app}-{context}-{tool}");
            let pending = dispatcher.dispatch_call(request_id.clone(), name, "{}".into());
            let (replacement, replacement_rx) = std::sync::mpsc::channel();
            register(
                pane,
                ViewInstanceKey::detached(),
                app.into(),
                vec![make_tool(tool)],
                PluginEventSender::Channel(replacement),
                origin(context, pane),
            );
            dispatcher
                .monitor
                .approve_pending(
                    pending
                        .pending_request_id
                        .as_deref()
                        .expect("approval request"),
                    crate::broker::gate::ApprovalChoice::Once,
                )
                .unwrap();
            let result = dispatcher.dispatch_call(request_id, name, "{}".into());
            unregister(pane);
            assert!(
                replacement_rx.try_recv().is_err(),
                "stale call reached replacement provider"
            );
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("tool_target_changed"),
                "unexpected result: {:?}",
                result.error
            );
        }
    }

    /// Two panes exposing the same tool name stay addressable by pane id.
    /// The bare name is not offered, so dispatch cannot pick a winner.
    #[test]
    fn conflicting_tool_names_are_addressable_by_pane() {
        let mut reg = ToolRegistry::new();
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let (tx2, _rx2) = std::sync::mpsc::channel();
        reg.register(
            10,
            ViewInstanceKey::detached(),
            "app-conflict-1".to_string(),
            vec![make_tool("shared_tool"), make_tool("unique_a")],
            PluginEventSender::Channel(tx1),
            origin(50, 10),
        );
        reg.register(
            20,
            ViewInstanceKey::detached(),
            "app-conflict-2".to_string(),
            vec![make_tool("shared_tool"), make_tool("unique_b")],
            PluginEventSender::Channel(tx2),
            origin(50, 20),
        );

        let snap = reg.snapshot_for_caller(50);
        assert!(
            !snap.contains_key("shared_tool"),
            "the bare name must not pick a pane"
        );
        assert_eq!(snap["shared_tool@10"].0, 10);
        assert_eq!(snap["shared_tool@20"].0, 20);
        assert_eq!(snap["shared_tool@10"].1, "shared_tool");
        assert!(
            snap.contains_key("unique_a"),
            "non-conflicting tool from pane 10 must remain visible"
        );
        assert!(
            snap.contains_key("unique_b"),
            "non-conflicting tool from pane 20 must remain visible"
        );
    }

    /// Stint 1733: a development copy's overlay on a genuine instance's pane
    /// reuses that pane id but never its names or its broker package: its
    /// tools are always pane-addressed under `dev:<id>:<pane>`, the bundled
    /// names stay with the genuine pane, and a call carries the dev identity.
    #[test]
    fn a_dev_overlay_never_takes_a_genuine_instances_names_or_package() {
        let mut reg = ToolRegistry::new();
        let register = |reg: &mut ToolRegistry, pane: u64, identity: &str| {
            let (tx, _rx) = std::sync::mpsc::channel();
            reg.register(
                pane,
                ViewInstanceKey::detached(),
                identity.to_string(),
                vec![make_tool("chess.play")],
                PluginEventSender::Channel(tx),
                origin(70, pane),
            );
        };
        register(&mut reg, 7, "chess");
        register(&mut reg, 8, "chess");
        // The dev overlay covers pane 7; the genuine registration is shelved.
        register(&mut reg, 7, "dev:chess:7");

        let namespaced = reg.namespaced_snapshot_for_caller(70);
        assert_eq!(namespaced["chess__chess.play"].0, 8, "{namespaced:?}");
        assert_eq!(namespaced["dev:chess:7__chess.play"].0, 7);
        assert!(!namespaced.contains_key("chess:7__chess.play"));
        let bare = reg.snapshot_for_caller(70);
        assert_eq!(
            bare["chess.play"].0, 8,
            "the bare name stays with the genuine pane"
        );
        assert_eq!(bare["chess.play@7"].0, 7);

        let dispatcher = ToolDispatcher::from_parts(
            DispatchScope::new(
                0,
                crate::broker::principal::Principal::agent("agent:t1733").unwrap(),
                PathBuf::from("/tmp"),
                70,
            ),
            crate::broker::gate::PermissionMonitor::ephemeral(),
            namespaced,
            &reg,
        );
        assert_eq!(
            dispatcher.provider_of("dev:chess:7__chess.play"),
            ("dev:chess:7".to_string(), 7)
        );
        assert_eq!(
            dispatcher.provider_of("chess__chess.play"),
            ("chess".to_string(), 8)
        );
    }

    #[test]
    fn namespaced_snapshot_addresses_duplicate_view_instances_by_pane() {
        let mut reg = ToolRegistry::new();
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let (tx2, _rx2) = std::sync::mpsc::channel();
        reg.register(
            30,
            ViewInstanceKey::detached(),
            "same-app".to_string(),
            vec![make_tool("echo")],
            PluginEventSender::Channel(tx1),
            origin(60, 30),
        );
        reg.register(
            20,
            ViewInstanceKey::detached(),
            "same-app".to_string(),
            vec![make_tool("echo"), make_tool("unique")],
            PluginEventSender::Channel(tx2),
            origin(60, 20),
        );

        let snapshot = reg.namespaced_snapshot_for_caller(60);
        assert!(
            !snapshot.contains_key("same-app__echo"),
            "two live instances must not select an arbitrary provider"
        );
        assert_eq!(snapshot["same-app:30__echo"].0, 30);
        assert_eq!(snapshot["same-app:20__echo"].0, 20);
        let (pane_id, provider_name, tool) = &snapshot["same-app__unique"];
        assert_eq!(*pane_id, 20);
        assert_eq!(provider_name, "unique");
        assert_eq!(tool.name, "same-app__unique");
    }

    /// A `before_call` error must block the call and skip `after_call`;
    /// unknown tools must return `tool_not_found` without invoking hooks.
    #[test]
    fn hooks_block_calls_and_skip_unknown_tools() {
        struct ObserveHook {
            seen: std::sync::Mutex<u32>,
        }
        impl ToolCallHooks for ObserveHook {
            fn before_call(&self, _name: &str, _input: &str) {
                *self.seen.lock().unwrap() += 1;
            }
            fn after_call(&self, _name: &str, _error: Option<&str>, _output: Option<&str>) {}
        }

        let (tx, _rx) = std::sync::mpsc::channel();
        register(
            998,
            ViewInstanceKey::detached(),
            "hooks-app".to_string(),
            vec![make_tool("gated_tool")],
            PluginEventSender::Channel(tx),
            origin(70, 998),
        );
        let hook = Arc::new(ObserveHook {
            seen: std::sync::Mutex::new(0),
        });
        let mut dispatcher = ToolDispatcher::from_registry(
            DispatchScope::new(
                2,
                crate::broker::principal::Principal::agent("agent:assistant").unwrap(),
                "/ws-hooks",
                70,
            ),
            crate::broker::gate::PermissionMonitor::ephemeral(),
        );
        dispatcher.set_hooks(hook.clone());

        let blocked = dispatcher.dispatch_call("c1".to_string(), "gated_tool", "{}".to_string());
        assert_eq!(blocked.error_code.as_deref(), Some("permission_required"));
        assert_eq!(
            *hook.seen.lock().unwrap(),
            0,
            "a refused call is not observed as started"
        );

        let unknown = dispatcher.dispatch_call("c2".to_string(), "nope", "{}".to_string());
        assert!(
            unknown
                .error
                .as_deref()
                .unwrap_or("")
                .contains("tool_not_found"),
            "unknown tool must bypass hooks: {:?}",
            unknown.error
        );

        unregister(998);
    }

    struct DispatchFixture {
        pane: u64,
        monitor: Arc<crate::broker::gate::PermissionMonitor>,
        dispatcher: ToolDispatcher,
        sender: std::sync::mpsc::Sender<String>,
        provider: std::sync::mpsc::Receiver<String>,
    }

    impl DispatchFixture {
        fn new(pane: u64, duration: crate::broker::GrantDuration) -> Self {
            Self::with_monitor(
                pane,
                duration,
                crate::broker::gate::PermissionMonitor::ephemeral(),
            )
        }

        fn with_monitor(
            pane: u64,
            duration: crate::broker::GrantDuration,
            monitor: Arc<crate::broker::gate::PermissionMonitor>,
        ) -> Self {
            use crate::broker::{
                ActorScope, Decision, ExactBinding, GrantRecord, GrantSource, ResourceScope,
                TargetType,
            };
            let context = pane;
            let (sender, provider) = std::sync::mpsc::channel();
            let mut tool = make_tool("permit.probe");
            tool.timeout_ms =
                Some(crate::testing::load_aware_timeout(Duration::from_secs(2)).as_millis() as u64);
            register(
                pane,
                ViewInstanceKey::detached(),
                "permit".to_string(),
                vec![tool],
                PluginEventSender::Channel(sender.clone()),
                origin(context, pane),
            );
            let principal =
                crate::broker::principal::Principal::agent("agent:permit-test").unwrap();
            let workspace = PathBuf::from("/ws-dispatch-permit");
            let binding = ExactBinding {
                agent_run: None,
                actor: principal.clone().into(),
                actor_scope: ActorScope::User,
                trust_origin: "host".to_string(),
                workspace_root: workspace.clone(),
                target_type: TargetType::PluginConnector,
                target_id: "permit.probe".to_string(),
                resource_scope: ResourceScope::Workspace,
                resource_id: None,
                args_fingerprint: crate::broker::gate::fingerprint_args("{}").unwrap(),
                session_id: Some(monitor.session_id().to_string()),
                package_id: "permit".to_string(),
                instance_id: Some(pane),
                context_id: Some(context),
                call_id: String::new(),
                operation_id: String::new(),
            };
            monitor.seed_grants_for_test(
                [GrantRecord::from_binding(
                    &binding,
                    Decision::Allow,
                    duration,
                    GrantSource::Session,
                    "dispatch-permit-test",
                )],
                TestGrantSeed::Live,
            );
            let dispatcher = ToolDispatcher::from_registry(
                DispatchScope::new(0, principal, workspace, context),
                Arc::clone(&monitor),
            );
            Self {
                pane,
                monitor,
                dispatcher,
                sender,
                provider,
            }
        }

        fn receive(&self) -> String {
            self.provider
                .recv_timeout(crate::testing::load_aware_timeout(Duration::from_secs(2)))
                .unwrap()
        }

        fn call(&self, id: &str) -> ToolCallResult {
            self.dispatcher
                .dispatch_call(id.into(), "permit.probe", "{}".into())
        }

        fn accept(line: &str, result: ToolCallResult) {
            let PlexiEvent::ToolCall { call_id, .. } = serde_json::from_str(line).unwrap() else {
                panic!("expected ToolCall");
            };
            resolve_pending(&call_id, result);
        }
    }

    impl Drop for DispatchFixture {
        fn drop(&mut self) {
            unregister(self.pane);
        }
    }

    fn permissions_bridge(
        monitor: &crate::broker::gate::PermissionMonitor,
        action: Option<&str>,
    ) -> serde_json::Value {
        let message = match action {
            Some(action) => serde_json::json!({
                "type": "permission_decision", "action": action, "id": "dispatch-permit-test",
            }),
            None => serde_json::json!({"type": "read_permission_decisions"}),
        };
        crate::host::wasm_python::bundled_permission_bridge_for_test(monitor, &message)
    }

    fn permissions_grant(
        monitor: &crate::broker::gate::PermissionMonitor,
    ) -> Option<serde_json::Value> {
        permissions_bridge(monitor, None)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "dispatch-permit-test")
            .cloned()
    }

    #[test]
    fn dispatch_permit_permissions_revokes_once_at_provider_and_between_observers() {
        use crate::broker::GrantDuration;
        let mut inventory = Vec::new();
        for (pane, revoke_at_provider) in [(901_731, true), (901_732, false)] {
            let fixture = DispatchFixture::new(pane, GrantDuration::Once);
            assert_eq!(
                permissions_grant(&fixture.monitor).unwrap()["kind"],
                "allow"
            );
            let (held_row, first, reply, mutation, second) = std::thread::scope(|scope| {
                let dispatcher = &fixture.dispatcher;
                let worker = scope.spawn(move || {
                    dispatcher.dispatch_for_reply(
                        format!("permission-bridge-{pane}"),
                        "permit.probe",
                        "{}".into(),
                    )
                });
                let held = fixture.receive();
                let held_row = permissions_grant(&fixture.monitor);
                assert_eq!(
                    fixture
                        .call("bridge-competing-dispatch")
                        .error_code
                        .as_deref(),
                    Some("permission_required")
                );
                assert!(fixture.provider.try_recv().is_err());
                let revoked = revoke_at_provider
                    .then(|| permissions_bridge(&fixture.monitor, Some("revoke")));
                DispatchFixture::accept(&held, ToolCallResult::ok(r#"{"visible":true}"#));
                let reply = worker.join().unwrap();
                let first = reply.stage(Clone::clone);
                let staged_row = permissions_grant(&fixture.monitor);
                let mutation =
                    revoked.unwrap_or_else(|| permissions_bridge(&fixture.monitor, Some("revoke")));
                let second = reply.stage(Clone::clone);
                (held_row, first, (reply, staged_row), mutation, second)
            });
            let (reply, staged_row) = reply;
            inventory.push((held_row, staged_row, mutation));
            if !revoke_at_provider {
                assert_eq!(first.output_json.as_deref(), Some(r#"{"visible":true}"#));
            }
            assert_eq!(
                second.error_code.as_deref(),
                Some("result_withheld"),
                "{inventory:?}"
            );
            assert!(second.output_json.is_none());
            drop(reply);
            assert!(permissions_grant(&fixture.monitor).is_none());
        }
        for (index, (held, staged, mutation)) in inventory.iter().enumerate() {
            assert!(
                held.as_ref()
                    .is_some_and(|row| row["summary"].as_str().unwrap().contains("in use")),
                "{inventory:?}"
            );
            assert_eq!(staged.is_some(), index == 1);
            assert_eq!(mutation["status"], "applied", "{mutation}");
        }
    }

    #[derive(Default)]
    struct ResultHook(Mutex<Vec<(Option<String>, Option<String>)>>);

    impl ToolCallHooks for ResultHook {
        fn before_call(&self, _: &str, _: &str) {}

        fn after_call(&self, _: &str, error: Option<&str>, output: Option<&str>) {
            self.0
                .lock()
                .unwrap()
                .push((error.map(str::to_owned), output.map(str::to_owned)));
        }
    }

    #[test]
    fn dispatch_permit_withheld_provider_observations_are_neutral() {
        use crate::broker::gate::{ApprovalChoice, ContinuationState, PermissionMonitor};
        use crate::broker::GrantDuration;
        let _key = crate::broker::host_key::ExclusiveHostKey::acquire();
        for (pane, fail, revoke) in [
            (901_733, false, true),
            (901_734, true, true),
            (901_735, false, false),
        ] {
            let profile = tempfile::tempdir().unwrap();
            let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
            let mut fixture = DispatchFixture::with_monitor(pane, GrantDuration::Session, monitor);
            fixture
                .monitor
                .seed_grants_for_test([], TestGrantSeed::ReplaceLive);
            let call_id = format!("checked-projection-{pane}");
            let pending = fixture.call(&call_id).pending_request_id.unwrap();
            fixture
                .monitor
                .approve_pending(&pending, ApprovalChoice::Session)
                .unwrap();
            let grant = fixture
                .monitor
                .host_records()
                .entries()
                .into_iter()
                .find(|row| row.kind == "allow")
                .unwrap()
                .id;
            let hook = Arc::new(ResultHook::default());
            fixture.dispatcher.set_hooks(hook.clone());
            let output = r#"{"revision_before":{"PRIVATE_REVISION":[1,2]},"revision_after":["PRIVATE_REVISION"],"visible":true}"#;
            let (result, logs) = std::thread::scope(|scope| {
                let dispatcher = &fixture.dispatcher;
                let worker = scope.spawn(|| {
                    let capture = crate::testing::test_log::capture();
                    let result =
                        dispatcher.dispatch_call(call_id.clone(), "permit.probe", "{}".into());
                    (result, capture.lines())
                });
                let held = fixture.receive();
                if revoke {
                    assert!(fixture.monitor.revoke_grant_id(&grant).unwrap());
                }
                let mut result = ToolCallResult::ok(output);
                if fail {
                    result.error = Some("PRIVATE_ERROR".into());
                    result.error_code = Some("PRIVATE_CODE".into());
                }
                DispatchFixture::accept(&held, result);
                worker.join().unwrap()
            });
            let records = fixture
                .monitor
                .records_for(&fixture.dispatcher.scope.principal);
            let audit = records
                .audit()
                .into_iter()
                .find(|row| row.kind == "outcome" && row.call_id == call_id)
                .unwrap();
            let run = records.run(&pending).unwrap();
            assert!(records.runs(None, None, None).contains(&run));
            let audit_file =
                std::fs::read_to_string(profile.path().join("permission-audit.jsonl")).unwrap();
            let (flight, _) = crate::host::flight_recorder::read_session(
                profile.path(),
                fixture.monitor.session_id(),
            )
            .unwrap();
            let permission = flight
                .iter()
                .find(|row| {
                    row["call_id"] == call_id
                        && row["kind"] == "permission_audit"
                        && row["data"]["audit_kind"] == "outcome"
                })
                .unwrap();
            let completion = flight
                .iter()
                .find(|row| {
                    row["call_id"] == call_id
                        && row["kind"] == "tool_call_completed"
                        && row["data"]["error_code"] != "permission_required"
                })
                .unwrap();
            if revoke {
                assert_eq!(result.error_code.as_deref(), Some("result_withheld"));
                assert!(result.output_json.is_none());
                assert!(hook.0.lock().unwrap()[0].1.is_none());
                assert_eq!(audit.decision, "result_withheld", "{audit:?}");
                assert!(
                    audit.revision_before.is_empty() && audit.revision_after.is_empty(),
                    "{audit:?}"
                );
                assert_eq!(run.state, ContinuationState::OutcomeUnknown);
                assert_eq!(run.run_outcome.as_deref(), Some("outcome_unknown"));
                assert!(run
                    .receipt
                    .as_deref()
                    .unwrap()
                    .contains("decision=result_withheld"));
                assert!(!run.receipt.as_deref().unwrap().contains("rev_"));
                assert!(!audit_file.contains("PRIVATE_REVISION"));
                assert_eq!(permission["data"]["decision"], "result_withheld");
                assert_eq!(completion["data"]["error_code"], "result_withheld");
                assert!(logs
                    .iter()
                    .any(|line| line.contains("disposition=result_withheld")));
                for field in ["ok", "output", "error"] {
                    assert!(completion["data"].get(field).is_none(), "{completion}");
                }
                assert!(
                    !logs.iter().any(|line| line.contains("PRIVATE_")
                        || line.contains("disposition=ok")
                        || line.contains("disposition=error")),
                    "{logs:?}"
                );
            } else {
                assert_eq!(result.output_json.as_deref(), Some(output));
                assert_eq!(hook.0.lock().unwrap()[0].1.as_deref(), Some(output));
                assert_eq!(audit.decision, "ok");
                assert!(audit.revision_before.contains("PRIVATE_REVISION"));
                assert!(audit_file.contains("PRIVATE_REVISION"));
                assert_eq!(run.state, ContinuationState::Completed);
                assert_eq!(permission["data"]["decision"], "ok");
                assert_eq!(completion["data"]["ok"], true);
            }
        }
    }

    #[test]
    fn dispatch_permit_audit_failure_discards_output_before_observation() {
        let mut fixture = DispatchFixture::new(901_736, crate::broker::GrantDuration::Once);
        let hook = Arc::new(ResultHook::default());
        fixture.dispatcher.set_hooks(hook.clone());
        let result = std::thread::scope(|scope| {
            let dispatcher = &fixture.dispatcher;
            let worker = scope.spawn(|| {
                dispatcher.dispatch_call("failed-outcome-audit".into(), "permit.probe", "{}".into())
            });
            let held = fixture.receive();
            fixture.monitor.fail_audit(true);
            DispatchFixture::accept(&held, ToolCallResult::ok(r#"{"private":"audit-failed"}"#));
            worker.join().unwrap()
        });
        assert_eq!(result.error_code.as_deref(), Some("outcome_unknown"));
        assert!(result.output_json.is_none(), "{result:?}");
        assert!(hook.0.lock().unwrap()[0].1.is_none());
        assert!(permissions_grant(&fixture.monitor).is_none());
    }

    #[test]
    fn dispatch_permit_once_is_claimed_before_a_second_call_can_dispatch() {
        let fixture = DispatchFixture::new(901_716, crate::broker::GrantDuration::Once);
        let (count, second) = std::thread::scope(|scope| {
            // Borrow only the dispatcher on workers. The provider stays held on
            // this thread until the second attempt has reached a decision.
            let dispatcher = &fixture.dispatcher;
            let first = scope.spawn(|| {
                dispatcher.dispatch_call("once-first".into(), "permit.probe", "{}".into())
            });
            let held = fixture.receive();
            let done = fixture.sender.clone();
            let second = scope.spawn(move || {
                let result =
                    dispatcher.dispatch_call("once-second".into(), "permit.probe", "{}".into());
                done.send("done".to_string()).unwrap();
                result
            });
            let next = fixture.receive();
            let count = if next == "done" {
                1
            } else {
                DispatchFixture::accept(&next, ToolCallResult::ok("{}"));
                2
            };
            DispatchFixture::accept(&held, ToolCallResult::ok("{}"));
            assert!(first.join().unwrap().error.is_none());
            (count, second.join().unwrap())
        });
        assert_eq!(count, 1, "only one ToolCall may reach the provider");
        assert_eq!(second.error_code.as_deref(), Some("permission_required"));
    }

    #[test]
    fn dispatch_permit_rechecks_after_before_call_revokes_the_grant() {
        struct Revoke(Arc<crate::broker::gate::PermissionMonitor>);
        impl ToolCallHooks for Revoke {
            fn before_call(&self, _name: &str, _input: &str) {
                assert!(self.0.revoke_grant_id("dispatch-permit-test").unwrap());
            }
            fn after_call(&self, _name: &str, _error: Option<&str>, _output: Option<&str>) {}
        }

        let mut fixture = DispatchFixture::new(901_717, crate::broker::GrantDuration::Session);
        fixture
            .dispatcher
            .set_hooks(Arc::new(Revoke(Arc::clone(&fixture.monitor))));
        let result = fixture.call("revoke-before-dispatch");
        assert!(
            fixture.provider.try_recv().is_err(),
            "a revoked call reached the provider"
        );
        assert_eq!(result.error_code.as_deref(), Some("permission_denied"));
    }

    #[test]
    fn dispatch_permit_failed_call_spends_the_once_allow() {
        let fixture = DispatchFixture::new(901_718, crate::broker::GrantDuration::Once);
        // Permissions can grant Once from an existing tool-scoped denial.
        let mut rows = fixture.monitor.grant_store().records().to_vec();
        rows[0].tool_scoped = true;
        fixture
            .monitor
            .seed_grants_for_test(rows, TestGrantSeed::ReplaceLive);
        let result = std::thread::scope(|scope| {
            let dispatcher = &fixture.dispatcher;
            let failed = scope.spawn(|| {
                dispatcher.dispatch_call("once-failed".into(), "permit.probe", "{}".into())
            });
            DispatchFixture::accept(&fixture.receive(), ToolCallResult::err("provider failure"));
            failed.join().unwrap()
        });
        assert_eq!(result.error.as_deref(), Some("provider failure"));
        let retry = fixture.call("once-retry");
        assert!(
            fixture.provider.try_recv().is_err(),
            "the failed call's Once allow was reused"
        );
        assert_eq!(retry.error_code.as_deref(), Some("permission_required"));
    }

    #[test]
    fn tool_reload_between_admission_and_send_refuses_the_new_guest() {
        struct Reload(u64, std::sync::mpsc::Sender<String>);
        impl ToolCallHooks for Reload {
            fn before_call(&self, _: &str, _: &str) {
                register(
                    self.0,
                    ViewInstanceKey::fresh(self.0),
                    "permit".into(),
                    vec![make_tool("permit.probe")],
                    PluginEventSender::Channel(self.1.clone()),
                    origin(self.0, self.0),
                );
            }
            fn after_call(&self, _: &str, _: Option<&str>, _: Option<&str>) {}
        }

        let mut fixture = DispatchFixture::new(901_748, crate::broker::GrantDuration::Once);
        let reload = Reload(fixture.pane, fixture.sender.clone());
        fixture.dispatcher.set_hooks(Arc::new(reload));
        let result = fixture.call("reloaded-before-send");
        assert_eq!(result.error_code.as_deref(), Some("tool_target_changed"));
        assert!(fixture.provider.try_recv().is_err());
    }

    #[test]
    fn tool_reply_belongs_to_the_incarnation_that_received_the_call() {
        let fixture = DispatchFixture::new(901_747, crate::broker::GrantDuration::Session);
        let pane = fixture.pane;
        let owner = ViewInstanceKey::fresh(pane);
        let other = ViewInstanceKey::fresh(pane);
        register(
            pane,
            owner,
            "permit".into(),
            fixture.dispatcher.all_tools(),
            PluginEventSender::Channel(fixture.sender.clone()),
            origin(pane, pane),
        );
        let dispatcher = ToolDispatcher::from_registry(
            fixture.dispatcher.scope.clone(),
            Arc::clone(&fixture.monitor),
        );
        let call = |id: &str| dispatcher.dispatch_call(id.into(), "permit.probe", "{}".into());
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| call("owned-answer"));
            fixture.receive();
            resolve_from(other, "owned-answer", ToolCallResult::ok("wrong"));
            resolve_from(owner, "owned-answer", ToolCallResult::ok("right"));
            assert_eq!(worker.join().unwrap().output_json.as_deref(), Some("right"));

            let worker = scope.spawn(|| call("retired-answer"));
            fixture.receive();
            release_view(pane, owner, "permit");
            resolve_from(other, "retired-answer", ToolCallResult::ok("replacement"));
            resolve_from(owner, "retired-answer", ToolCallResult::ok("late"));
            let result = worker.join().unwrap();
            assert_eq!(result.error_code.as_deref(), Some("outcome_unknown"));
            assert!(result.output_json.is_none());
        });
    }

    #[test]
    fn dispatch_permit_withholds_the_reply_after_its_grant_is_revoked() {
        let fixture = DispatchFixture::new(901_722, crate::broker::GrantDuration::Session);
        let result = std::thread::scope(|scope| {
            let dispatcher = &fixture.dispatcher;
            let worker = scope.spawn(|| {
                dispatcher.dispatch_call("revoke-before-reply".into(), "permit.probe", "{}".into())
            });
            let held = fixture.receive();
            assert!(fixture
                .monitor
                .revoke_grant_id("dispatch-permit-test")
                .unwrap());
            DispatchFixture::accept(&held, ToolCallResult::ok(r#"{"private":"revoked"}"#));
            worker.join().unwrap()
        });
        assert!(
            result.output_json.is_none(),
            "disclosed revoked result: {result:?}"
        );
        assert_eq!(result.error_code.as_deref(), Some("result_withheld"));
        let error = result.error.unwrap();
        assert!(
            error.contains("ran, but its result was withheld"),
            "{error}"
        );
        assert!(error.contains("no longer allowed"), "{error}");
    }

    #[test]
    fn wasm_provider_receives_tool_call_and_returns_result() {
        let (sender, queue) = crate::host::wasm_pane::WasmInputSender::new_for_test();
        register(
            997,
            ViewInstanceKey::detached(),
            "wasm-tools".to_string(),
            vec![make_tool("wasm.echo")],
            PluginEventSender::Wasm(sender),
            origin(80, 997),
        );
        let input = r#"{"value":7}"#;
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        let fp = crate::broker::gate::fingerprint_args(input).unwrap();
        monitor.seed_grants_for_test(
            [crate::broker::GrantRecord::from_binding(
                &crate::broker::ExactBinding {
                    agent_run: None,
                    actor: crate::broker::principal::Principal::agent("agent:assistant")
                        .unwrap()
                        .into(),
                    actor_scope: crate::broker::ActorScope::User,
                    trust_origin: "host".to_string(),
                    workspace_root: PathBuf::from("/ws-wasm"),
                    target_type: crate::broker::TargetType::PluginConnector,
                    target_id: "wasm.echo".to_string(),
                    resource_scope: crate::broker::ResourceScope::Workspace,
                    resource_id: None,
                    args_fingerprint: fp,
                    session_id: Some(monitor.session_id().to_string()),
                    package_id: "wasm-tools".to_string(),
                    instance_id: Some(997),
                    context_id: Some(80),
                    call_id: "wasm-call-1".to_string(),
                    operation_id: String::new(),
                },
                crate::broker::Decision::Allow,
                crate::broker::GrantDuration::Always,
                crate::broker::GrantSource::User,
                "g-wasm",
            )],
            TestGrantSeed::Live,
        );
        let dispatcher = ToolDispatcher::from_registry(
            DispatchScope::new(
                2,
                crate::broker::principal::Principal::agent("agent:assistant").unwrap(),
                "/ws-wasm",
                80,
            ),
            monitor,
        );
        let worker = std::thread::spawn(move || {
            dispatcher.dispatch_call(
                "wasm-call-1".to_string(),
                "wasm.echo",
                r#"{"value":7}"#.to_string(),
            )
        });

        let event = (0..100)
            .find_map(|_| {
                let event = queue.pop();
                if event.is_none() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                event
            })
            .expect("WASM plugin must receive ToolCall");
        let crate::host::wasm_view::InputEvent::ToolCall(call) = event else {
            panic!("expected ToolCall, got {event:?}");
        };
        assert_eq!(call.call_id, "wasm-call-1");
        assert_eq!(call.name, "wasm.echo");
        assert_eq!(call.input_json, r#"{"value":7}"#);
        assert_eq!(call.caller_id, "agent:assistant");

        resolve_pending(&call.call_id, ToolCallResult::ok(r#"{"value":7}"#));
        let result = worker.join().unwrap();
        assert_eq!(result.output_json.as_deref(), Some(r#"{"value":7}"#));
        assert!(result.error.is_none());
        unregister(997);
    }

    #[test]
    fn denied_wasm_tool_call_never_reaches_the_guest() {
        let (sender, queue) = crate::host::wasm_pane::WasmInputSender::new_for_test();
        register(
            996,
            ViewInstanceKey::detached(),
            "wasm-denied".to_string(),
            vec![make_tool("wasm.write")],
            PluginEventSender::Wasm(sender),
            origin(90, 996),
        );
        let dispatcher = ToolDispatcher::from_registry(
            DispatchScope::new(
                2,
                crate::broker::principal::Principal::agent("agent:assistant").unwrap(),
                "/ws-denied",
                90,
            ),
            crate::broker::gate::PermissionMonitor::ephemeral(),
        );

        let result = dispatcher.dispatch_call(
            "wasm-call-denied".to_string(),
            "wasm.write",
            "{}".to_string(),
        );
        assert_eq!(result.error_code.as_deref(), Some("permission_required"));
        assert!(
            queue.is_empty(),
            "denied calls must not enter WASM update()"
        );
        unregister(996);
    }

    #[test]
    fn snapshot_tools_for_context_exposes_full_schema_and_disambiguates_duplicate_panes() {
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let (tx3, _rx3) = std::sync::mpsc::channel();
        let add_tool = AiTool {
            name: "calc.add".to_string(),
            description: "Add two numbers".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"]
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {"result": {"type": "number"}},
                "required": ["result"]
            }),
            timeout_ms: Some(4_000),
            read_only: false,
        };
        let state_tool = AiTool {
            name: "calc.state".to_string(),
            description: "Read calculator display".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {"display": {"type": "string"}},
                "required": ["display"]
            }),
            timeout_ms: None,
            read_only: true,
        };
        register(
            1901,
            ViewInstanceKey::detached(),
            "calc".to_string(),
            vec![add_tool.clone(), state_tool.clone()],
            PluginEventSender::Channel(tx1),
            origin(501, 1901),
        );
        register(
            1902,
            ViewInstanceKey::detached(),
            "calc".to_string(),
            vec![add_tool.clone()],
            PluginEventSender::Channel(tx2),
            origin(501, 1902),
        );
        register(
            1903,
            ViewInstanceKey::detached(),
            "other".to_string(),
            vec![make_tool("other.secret")],
            PluginEventSender::Channel(tx3),
            origin(502, 1903),
        );

        let snap = snapshot_tools_for_context(501);
        unregister(1901);
        unregister(1902);
        unregister(1903);

        assert_eq!(
            snap.len(),
            3,
            "expected 3 exposed entries in context 501: {snap:?}"
        );
        assert!(
            snap.iter()
                .all(|e| e.context_id == 501 && e.plugin_id == "calc"),
            "cross-context tools must never appear in context 501 snapshot: {snap:?}"
        );
        let add_1901 = snap
            .iter()
            .find(|e| e.name == "calc.add@1901")
            .expect("disambiguated calc.add@1901");
        assert_eq!(add_1901.provider_name, "calc.add");
        assert_eq!(add_1901.pane_id, 1901);
        assert_eq!(add_1901.description, "Add two numbers");
        assert_eq!(add_1901.input_schema, add_tool.input_schema);
        assert_eq!(add_1901.output_schema, add_tool.output_schema);
        assert_eq!(add_1901.timeout_ms, Some(4_000));
        assert!(!add_1901.read_only);

        let add_1902 = snap
            .iter()
            .find(|e| e.name == "calc.add@1902")
            .expect("disambiguated calc.add@1902");
        assert_eq!(add_1902.provider_name, "calc.add");
        assert_eq!(add_1902.pane_id, 1902);

        let state_entry = snap
            .iter()
            .find(|e| e.name == "calc.state")
            .expect("unqualified calc.state on single owner");
        assert_eq!(state_entry.provider_name, "calc.state");
        assert_eq!(state_entry.pane_id, 1901);
        assert!(state_entry.read_only);
    }
    #[test]
    fn dispatch_permit_once_inventory_lifetime_ends_on_cancel_unwind_or_reply_drop() {
        use crate::broker::gate::PermissionMonitor;
        use crate::broker::GrantDuration;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PanicAfterInventory {
            monitor: Arc<PermissionMonitor>,
            saw_in_use: AtomicBool,
        }
        impl ToolCallHooks for PanicAfterInventory {
            fn before_call(&self, _: &str, _: &str) {
                let row = permissions_grant(&self.monitor);
                self.saw_in_use.store(
                    row.is_some_and(|row| row["kind"] == "in use"),
                    Ordering::Relaxed,
                );
                panic!("test unwind after tool admission");
            }
            fn after_call(&self, _: &str, _: Option<&str>, _: Option<&str>) {}
        }

        let mut fixture = DispatchFixture::new(901_737, GrantDuration::Once);
        let panic_hook = Arc::new(PanicAfterInventory {
            monitor: Arc::clone(&fixture.monitor),
            saw_in_use: AtomicBool::new(false),
        });
        fixture.dispatcher.set_hooks(panic_hook.clone());
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.call("inventory-unwind")
        }));
        assert!(panic.is_err());
        assert!(fixture.provider.try_recv().is_err());
        assert!(permissions_grant(&fixture.monitor).is_none());

        let mut fixture = DispatchFixture::new(901_738, GrantDuration::Once);
        let cancel = crate::plexi_ai::CancelToken::new();
        fixture.dispatcher.set_cancel(cancel.clone());
        let (held, cancelled) = std::thread::scope(|scope| {
            let dispatcher = &fixture.dispatcher;
            let worker = scope.spawn(|| {
                dispatcher.dispatch_call("inventory-cancel".into(), "permit.probe", "{}".into())
            });
            let _ = fixture.receive();
            let held = permissions_grant(&fixture.monitor);
            cancel.cancel();
            (held, worker.join().unwrap())
        });
        assert_eq!(cancelled.error_code.as_deref(), Some("cancelled"));
        assert!(permissions_grant(&fixture.monitor).is_none());

        let mut returned_rows = Vec::new();
        for (pane, duration) in [
            (901_739, GrantDuration::Once),
            (901_746, GrantDuration::Session),
        ] {
            let fixture = DispatchFixture::new(pane, duration);
            let reply = std::thread::scope(|scope| {
                let dispatcher = &fixture.dispatcher;
                let worker = scope.spawn(move || {
                    dispatcher.dispatch_for_reply(
                        format!("inventory-drop-{pane}"),
                        "permit.probe",
                        "{}".into(),
                    )
                });
                DispatchFixture::accept(&fixture.receive(), ToolCallResult::ok("{}"));
                worker.join().unwrap()
            });
            returned_rows.push(permissions_grant(&fixture.monitor));
            drop(reply);
            assert_eq!(
                permissions_grant(&fixture.monitor).is_some(),
                duration == GrantDuration::Session
            );
        }
        assert!(panic_hook.saw_in_use.load(Ordering::Relaxed));
        assert_eq!(held.unwrap()["kind"], "in use");
        assert_eq!(returned_rows[0].as_ref().unwrap()["kind"], "in use");
        assert_eq!(returned_rows[1].as_ref().unwrap()["kind"], "allow");
    }
}
