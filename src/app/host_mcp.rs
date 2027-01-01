//! Host-level MCP server — `stints 0214, 0653`.
//!
//! The native transport for MCP-aware agents (Claude Code, Codex). Unlike the
//! rejected per-plugin-server design, this is a single host-wide server started
//! once at boot. It exposes event subscription tools and the live plugin tools
//! registered through `ExposeTools`.
//!
//! Tools:
//! - `list_event_streams` — discover the `(plugin, stream)` pairs running plugins declare.
//! - `subscribe_and_wait` — broker-checked subscribe, block for the next event,
//!   return it, then drop the subscription. A long-poll, so an agent can "wait
//!   for the next event and report it" in one tool call.
//! - `<plugin_id>__<tool>` — workspace-scoped tools registered by live view panes.
//!
//! Discovery: the bound port + bearer token are injected into every pane's PTY
//! env as `PLEXI_HOST_MCP_PORT` / `PLEXI_HOST_MCP_TOKEN`, so an agent in a pane
//! can configure this server without a wrapper subprocess.
//!
//! Persistence: the port is stored in `config_dir/host_mcp.json` and reused on
//! every launch. Bearers are pane-scoped runtime credentials: the host binds
//! each one to the trusted pane id + workspace root while building that pane's
//! environment. Requests never accept a client-provided workspace path.
//!
//! The authenticated pane credential supplies the same lifetime principal used on the command socket.

use crate::app::ui_mailbox::UiMailbox;
#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use crate::broker::permit::DeliveryRefused;
use crate::host::event_subscriptions::{HostSubscribeReply, HostSubscribeRequest};
use crate::host::plugin_timeline::SubscriptionRecord;
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Hard cap on `subscribe_and_wait` blocking, kept under common MCP client
/// request timeouts. The client may request less via `timeout_secs`.
const MAX_WAIT_SECS: u64 = 55;
const DEFAULT_WAIT_SECS: u64 = 25;

/// Process-wide port for the singleton host MCP server.
static DISCOVERY: OnceLock<u16> = OnceLock::new();

fn discovery() -> Option<u16> {
    DISCOVERY.get().copied()
}

/// Port the host MCP listener bound, when the server is up.
pub(crate) fn bound_port() -> Option<u16> {
    discovery()
}

#[derive(Clone)]
struct McpCaller {
    pane_id: u64,
    /// Host-established context this pane lives in — stint 0724 Phase C.
    /// `from_namespaced_registry` resolves connector-tool reachability from
    /// this, never from `workspace_root` path-equality.
    context_id: u64,
    workspace_root: PathBuf,
    /// Set when the bearer is an agent run token rather than a pane credential.
    run_id: Option<String>,
    actor_id: Option<String>,
    /// The incarnation a pane bearer was registered from, or the pane a run
    /// token acts for (stint 1632). `context_id` and `workspace_root` are one
    /// snapshot of its scope at `scope_revision`.
    authority: Option<Arc<LivePaneAuthority>>,
    scope_revision: Option<u64>,
}

use crate::broker::pane_authority::{LivePaneAuthority, SealedAuthority};

/// Pane bearers by token. Each registration is its own entry under a token
/// minted for it, holding only its incarnation's handle: the token is the
/// registration's exact handle, so a second registration under the same pane
/// id gets a different token and only its owner can revoke it. Scope is read
/// through the handle at every request, never stored here (stint 1632).
static CREDENTIALS: OnceLock<Mutex<HashMap<String, Arc<LivePaneAuthority>>>> = OnceLock::new();

fn credentials() -> &'static Mutex<HashMap<String, Arc<LivePaneAuthority>>> {
    CREDENTIALS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The pane each team run token acts for, so a run-token request is bounded
/// by that pane's ceiling as well as the run's own limits.
static RUN_PANES: OnceLock<Mutex<HashMap<String, Arc<LivePaneAuthority>>>> = OnceLock::new();

fn run_panes() -> &'static Mutex<HashMap<String, Arc<LivePaneAuthority>>> {
    RUN_PANES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a new bearer for one pane incarnation.
fn register_pane_credential(binding: Arc<LivePaneAuthority>) -> String {
    let token = uuid::Uuid::new_v4().to_string();
    log::info!(
        "host_mcp: registered scoped credential pane={} incarnation={}",
        binding.pane_id(),
        binding.incarnation()
    );
    credentials().lock().unwrap().insert(token.clone(), binding);
    token
}

/// Register the bearer for a constructed pane from its incarnation handle
/// and return it with the endpoint. Only pane construction calls this
/// (`PaneCredentials::issue`).
pub(crate) fn register_pane_bearer(binding: &Arc<LivePaneAuthority>) -> Option<(u16, String)> {
    discovery().map(|port| (port, register_pane_credential(binding.clone())))
}

/// Record that the run `token` acts for the pane `binding` names.
pub(crate) fn associate_run_token(token: &str, binding: &Arc<LivePaneAuthority>) {
    log::info!(
        "host_mcp: run token acts for pane={} incarnation={}",
        binding.pane_id(),
        binding.incarnation()
    );
    run_panes()
        .lock()
        .unwrap()
        .insert(token.to_string(), binding.clone());
}

/// Revoke exactly the registration `token` names (a pane bearer, or a run
/// token's association with its pane). Another registration for the same
/// pane id is untouched.
pub(crate) fn revoke_pane_bearer(token: &str) {
    if let Some(binding) = credentials().lock().unwrap().remove(token) {
        log::info!(
            "host_mcp: revoked scoped credential pane={} incarnation={}",
            binding.pane_id(),
            binding.incarnation()
        );
    }
    if let Some(binding) = run_panes().lock().unwrap().remove(token) {
        log::info!("host_mcp: run token released pane={}", binding.pane_id());
    }
}

fn authenticate(token: &str) -> Option<McpCaller> {
    let pane = credentials().lock().unwrap().get(token).cloned();
    if let Some(binding) = pane {
        if binding.is_revoked() {
            log::warn!(
                "host_mcp: bearer for revoked pane {} incarnation {}; refused",
                binding.pane_id(),
                binding.incarnation()
            );
            return None;
        }
        let scope = binding.scope();
        return Some(McpCaller {
            pane_id: binding.pane_id(),
            context_id: scope.context_id,
            workspace_root: scope.workspace_root,
            run_id: None,
            actor_id: None,
            authority: Some(binding),
            scope_revision: Some(scope.revision),
        });
    }
    let auth = crate::agent::runs::authenticate_run_token(token)?;
    let pane = run_panes().lock().unwrap().get(token).cloned();
    if pane.as_ref().is_some_and(|p| p.is_revoked()) {
        log::warn!(
            "host_mcp: run {} acts for a revoked pane; refused",
            auth.run_id
        );
        return None;
    }
    log::info!(
        "host_mcp: authenticated agent run {} actor={} pane={:?}",
        auth.run_id,
        auth.actor_id,
        pane.as_ref().map(|p| p.pane_id())
    );
    Some(McpCaller {
        pane_id: 0,
        context_id: 0,
        workspace_root: auth.workspace,
        run_id: Some(auth.run_id),
        actor_id: Some(auth.actor_id),
        scope_revision: pane.as_ref().map(|p| p.scope().revision),
        authority: pane,
    })
}

/// Register a bearer for a test pane under a baseline grant.
#[cfg(test)]
pub(crate) fn register_pane_credential_for_test(
    pane_id: u64,
    context_id: u64,
    workspace_root: PathBuf,
) -> String {
    let grant = crate::broker::pane_authority::PaneAuthority::for_test(
        pane_id,
        crate::broker::pane_authority::Ceiling::Baseline,
        context_id,
        workspace_root,
    );
    register_pane_credential(LivePaneAuthority::admitted(grant))
}

/// Make sure an MCP endpoint is bound, so constructed panes get bearers.
#[cfg(test)]
pub(crate) fn ensure_test_discovery() {
    if discovery().is_some() {
        return;
    }
    let (tx, _rx) = UiMailbox::<HostSubscribeRequest>::channel(
        std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new()),
        "host-mcp-test-discovery",
    );
    let dir = tempfile::tempdir().expect("mcp profile dir");
    start_host_mcp_server(tx, dir.path()).expect("mcp test server");
    // The accept thread keeps using this directory.
    std::mem::forget(dir);
}

/// The ceiling an authenticated bearer is evaluated under.
#[cfg(test)]
pub(crate) fn authenticated_posture_for_test(
    token: &str,
) -> Option<Option<crate::broker::PermissionPosture>> {
    authenticate(token).map(|caller| caller.ceiling().ok().flatten())
}

#[cfg(test)]
pub(crate) fn authenticated_workspace_for_test(token: &str) -> Option<PathBuf> {
    authenticate(token).map(|caller| caller.workspace_root)
}

#[cfg(test)]
pub(crate) fn authenticated_context_for_test(token: &str) -> Option<u64> {
    authenticate(token).map(|caller| caller.context_id)
}

/// Persisted host-MCP endpoint (`config_dir/host_mcp.json`). Credentials are
/// deliberately runtime-only because they carry a live pane identity.
#[derive(serde::Serialize, serde::Deserialize)]
struct HostMcpIdentity {
    port: u16,
}

fn identity_path(config_dir: &Path) -> PathBuf {
    config_dir.join("host_mcp.json")
}

/// Load the persisted port if the file exists and parses. A corrupt file is
/// logged and ignored so the next launch rolls a fresh endpoint
/// rather than failing to start the transport.
fn load_identity(config_dir: &Path) -> Option<HostMcpIdentity> {
    let path = identity_path(config_dir);
    let bytes = std::fs::read(&path).ok()?;
    match serde_json::from_slice::<HostMcpIdentity>(&bytes) {
        Ok(id) => Some(id),
        Err(e) => {
            log::warn!("host_mcp: ignoring unparseable {}: {e}", path.display());
            None
        }
    }
}

/// Atomically persist the port. Best-effort: a write failure only means the
/// next launch rolls the endpoint, so it is logged rather than propagated.
fn save_identity(config_dir: &Path, port: u16) {
    let path = identity_path(config_dir);
    let body = match serde_json::to_vec_pretty(&HostMcpIdentity { port }) {
        Ok(b) => b,
        Err(e) => {
            log::warn!("host_mcp: could not serialize identity: {e}");
            return;
        }
    };
    if let Err(e) = crate::platform::fs::atomic_write_with_mode(&path, &body, 0o600) {
        log::warn!("host_mcp: could not write {}: {e}", path.display());
    }
}

/// Start the host MCP server. `subscribe_tx` routes subscribe requests to the
/// UI thread (which owns the grant store); the mailbox wakes the UI so it
/// drains the subscribe channel promptly even while idle. `config_dir` is the
/// profile dir where the port is persisted across restarts.
/// Idempotent at the discovery level — the first successful bind wins.
pub fn start_host_mcp_server(
    subscribe_tx: UiMailbox<HostSubscribeRequest>,
    config_dir: &Path,
) -> std::io::Result<u16> {
    let persisted = load_identity(config_dir);
    // Reuse the persisted port so a static MCP URL keeps resolving. Fall back to
    // an OS-assigned port if it is taken (e.g. another channel grabbed it while
    // this instance was down) and re-persist whatever we actually bound.
    let listener = match persisted.as_ref().map(|id| id.port) {
        Some(p) => TcpListener::bind(("127.0.0.1", p)).or_else(|e| {
            log::warn!(
                "host_mcp: persisted port {p} unavailable ({e}); falling back to an ephemeral port"
            );
            TcpListener::bind("127.0.0.1:0")
        })?,
        None => TcpListener::bind("127.0.0.1:0")?,
    };
    let port = listener.local_addr()?.port();

    save_identity(config_dir, port);

    let _ = DISCOVERY.set(port);
    // The directory this server was started with is the grant profile. Callers
    // pass `config_dir()` in production. Connection threads must not call
    // `config_dir()` themselves: a test's profile override is thread-local.
    let profile = config_dir.to_path_buf();

    std::thread::Builder::new()
        .name(format!("host-mcp-accept-{port}"))
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let subscribe_tx = subscribe_tx.clone();
                        let profile = profile.clone();
                        std::thread::Builder::new()
                            .name("host-mcp-conn".to_string())
                            .spawn(move || {
                                if let Err(e) = handle_connection(stream, &subscribe_tx, &profile) {
                                    log::warn!("host_mcp: connection error: {e}");
                                }
                            })
                            .ok();
                    }
                    Err(e) => {
                        log::warn!("host_mcp: accept error: {e}");
                        break;
                    }
                }
            }
        })
        .map_err(std::io::Error::other)?;

    log::info!("host_mcp: started on 127.0.0.1:{port}");
    Ok(port)
}

fn tool_defs(dispatcher: &crate::plexi_ai::tool_dispatch::ToolDispatcher) -> serde_json::Value {
    let mut tools = vec![
        serde_json::json!({
            "name": "permissions_list",
            "description": "List live permission decisions from the permission monitor. Same rows as `plexi permissions list`.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        serde_json::json!({
            "name": "permissions_revoke",
            "description": "Remove an allow or refuse a pending ask. Narrows authority.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "permissions_reset",
            "description": "Ask to clear a stored denial. An MCP caller files Needs you and does not clear it.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "permissions_allow",
            "description": "Ask to allow a denial or a pending ask. An MCP caller files Needs you and does not grant it.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "list_event_streams",
            "description": "List the event streams currently declared by running Plexi plugins. Returns an array of {plugin_id, stream} pairs.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        serde_json::json!({
            "name": "subscribe_and_wait",
            "description": "Subscribe to a Plexi plugin's event stream and block until the next event arrives (or the timeout elapses), then return it. The subscription is dropped when the call returns.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plugin_id": { "type": "string", "description": "App that publishes the stream, e.g. event-probe." },
                    "stream": { "type": "string", "description": "Stream name, e.g. probe.tick. Omit with all=true to subscribe to every stream." },
                    "all": { "type": "boolean", "description": "Subscribe to all of the plugin's declared streams." },
                    "payload": { "type": "string", "enum": ["off", "summary", "full", "state_ref"], "description": "How much of the event to deliver (default full)." },
                    "timeout_secs": { "type": "integer", "description": "Max seconds to wait for the next event (default 25, max 55)." }
                },
                "required": ["plugin_id"],
                "additionalProperties": false
            }
        }),
    ];
    let mut plugin_tools = dispatcher.all_tools();
    plugin_tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools.extend(plugin_tools.into_iter().map(|tool| {
        serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.input_schema,
            "outputSchema": tool.output_schema,
        })
    }));
    tools.extend(crate::agent::runs::mcp_tool_defs());
    serde_json::Value::Array(tools)
}

enum McpToolReply {
    Text(String),
    Tool(crate::plexi_ai::tool_dispatch::ToolReply),
    Event(Box<crate::host::plugin_timeline::EventDelivery>),
    EventTimeout {
        timeout_secs: u64,
        subscription: Option<Box<SubscriptionRecord>>,
    },
}

fn encode_tool_reply(id: &serde_json::Value, result: Result<&str, &str>) -> Vec<u8> {
    let (text, is_error) = match result {
        Ok(text) => (text, false),
        Err(message) => (message, true),
    };
    serde_json::json!({
        "jsonrpc": "2.0", "id": id,
        "result": { "content": [{ "type": "text", "text": text }], "isError": is_error }
    })
    .to_string()
    .into_bytes()
}

fn stage_event_reply(
    id: &serde_json::Value,
    text: &str,
    recheck: impl FnOnce() -> Result<(), DeliveryRefused>,
) -> Vec<u8> {
    let staged = encode_tool_reply(id, Ok(text));
    match recheck() {
        Ok(()) => staged,
        Err(stale) => {
            log::info!("host_mcp: withheld event reply before socket write: {stale}");
            encode_tool_reply(id, Err(&stale.to_string()))
        }
    }
}

impl McpToolReply {
    fn stage(&self, id: &serde_json::Value) -> Vec<u8> {
        match self {
            Self::Text(text) => encode_tool_reply(id, Ok(text)),
            Self::Tool(reply) => reply.stage(|result| {
                let content = match result.error.as_deref() {
                    Some(error) => Err(error),
                    None => Ok(result.output_json.as_deref().unwrap_or("null")),
                };
                encode_tool_reply(id, content)
            }),
            Self::Event(d) => {
                let text = serde_json::json!({
                    "plugin_id": d.plugin_id,
                    "event": d.event,
                    "event_id": d.event_id,
                    "resource_id": d.resource_id,
                    "summary": d.summary,
                    "payload": d.payload,
                    "state_ref": d.state_ref,
                    "created_at": d.created_at,
                })
                .to_string();
                stage_event_reply(id, &text, || d.recheck())
            }
            Self::EventTimeout {
                timeout_secs,
                subscription,
            } => {
                let text =
                    format!("{{\"timeout\":true,\"message\":\"no event within {timeout_secs}s\"}}");
                stage_event_reply(id, &text, || {
                    subscription.as_deref().ok_or(DeliveryRefused)?.recheck()
                })
            }
        }
    }
}

#[cfg(test)]
pub(super) fn stage_event_for_test(
    delivery: crate::host::plugin_timeline::EventDelivery,
) -> serde_json::Value {
    serde_json::from_slice(&McpToolReply::Event(Box::new(delivery)).stage(&serde_json::json!(1)))
        .unwrap()
}

#[cfg(unix)]
fn tcp_peer_connected(stream: &std::net::TcpStream) -> bool {
    crate::platform::ipc::peer_connected(stream)
}

/// Windows IPC is a named pipe, so `ipc::peer_connected` does not take a TCP
/// stream. A short peek answers the same question without consuming data.
#[cfg(windows)]
fn tcp_peer_connected(stream: &std::net::TcpStream) -> bool {
    use std::io::ErrorKind;
    let previous = stream.read_timeout().ok().flatten();
    if stream
        .set_read_timeout(Some(std::time::Duration::from_millis(1)))
        .is_err()
    {
        return false;
    }
    let connected = match stream.peek(&mut [0u8; 1]) {
        Ok(read) => read > 0,
        Err(error) => matches!(
            error.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
        ),
    };
    if let Err(error) = stream.set_read_timeout(previous) {
        log::warn!("host_mcp: could not restore the read timeout: {error}");
    }
    connected
}

fn handle_connection(
    stream: std::net::TcpStream,
    subscribe_tx: &UiMailbox<HostSubscribeRequest>,
    profile: &std::path::Path,
) -> std::io::Result<()> {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let connection = stream.try_clone()?;
    crate::mcp_http::handle_connection(stream, authenticate, |json, caller| {
        let Some(principal) = caller.principal() else {
            log::info!("host_mcp: refused bearer without a requester principal");
            return serde_json::json!({"jsonrpc":"2.0","id":json.get("id"),"error":{"code":-32001,"message":"missing requester"}}).to_string().into_bytes();
        };
        let dispatcher = crate::plexi_ai::tool_dispatch::ToolDispatcher::from_namespaced_registry(
            crate::plexi_ai::tool_dispatch::DispatchScope {
                subject: caller.tool_subject(),
                ..crate::plexi_ai::tool_dispatch::DispatchScope::new(
                    caller.pane_id,
                    principal,
                    caller.workspace_root.clone(),
                    caller.context_id,
                )
            },
            // Host only (stint 1291); elsewhere a diskless monitor that grants nothing.
            crate::broker::gate::PermissionMonitor::for_profile(profile).unwrap_or_else(|error| {
                log::error!("host_mcp: diskless permission monitor: {error}");
                crate::broker::gate::PermissionMonitor::ephemeral()
            }),
        );

        let id = json.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method_name = json.get("method").and_then(|m| m.as_str()).unwrap_or("");

        let response_body = match method_name {
            "initialize" => serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "plexi-host", "version": "1.0.0" }
                }
            }),
            "notifications/initialized" => serde_json::json!({
                "jsonrpc": "2.0", "id": serde_json::Value::Null, "result": serde_json::Value::Null
            }),
            "tools/list" => serde_json::json!({
                "jsonrpc": "2.0", "id": id, "result": { "tools": tool_defs(&dispatcher) }
            }),
            "tools/call" => {
                let params = json.get("params").cloned().unwrap_or_default();
                let tool_name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::Value::Object(Default::default()));
                log::info!(
                    "host_mcp: tool_call caller_pane={} workspace={} tool={tool_name} peer={peer}",
                    caller.pane_id,
                    caller.workspace_root.display()
                );
                let result = call_route(
                    McpRoute::parse(tool_name),
                    &arguments,
                    &caller,
                    &dispatcher,
                    subscribe_tx,
                    profile,
                    connection,
                );
                return match result {
                    Ok(reply) => reply.stage(&id),
                    Err(message) => encode_tool_reply(&id, Err(&message)),
                };
            }
            other => serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };

        response_body.to_string().into_bytes()
    })
}

impl McpCaller {
    fn principal(&self) -> Option<crate::broker::principal::Principal> {
        if self.run_id.is_some() {
            return crate::broker::principal::Principal::agent(self.actor_id.as_ref()?);
        }
        Some(crate::broker::principal::Principal::Pane(
            self.authority.as_ref()?.principal(),
        ))
    }

    fn tool_subject(&self) -> crate::broker::permit::ToolSubject {
        use crate::broker::permit::ToolSubject;
        use crate::host::plugin_timeline::AdmittedScope;
        if self.run_id.is_none() {
            if let (Some(authority), Some(revision)) = (&self.authority, self.scope_revision) {
                return ToolSubject::Pane(AdmittedScope {
                    authority: authority.clone(),
                    revision,
                });
            }
        }
        ToolSubject::Unbound(self.ceiling().ok().flatten())
    }

    /// The pane ceiling every route of this caller is bounded by: the
    /// posture of the grant its bearer (or run token) acts for. `Ok(None)`
    /// for a baseline grant or a run with no pane; a sealed grant refuses.
    fn ceiling(&self) -> Result<Option<crate::broker::PermissionPosture>, SealedAuthority> {
        match &self.authority {
            Some(authority) => authority.grant().posture().map(|p| p.cloned()),
            None => Ok(None),
        }
    }
}

/// Every `tools/call` route of the host MCP server, and how the caller's
/// pane ceiling bounds it (stint 1632). [`call_route`] matches it
/// exhaustively, so a new route cannot be added without deciding:
///
/// - A route the broker admits (`subscribe_and_wait`, `agents.*`, every
///   dispatched tool) takes the ceiling into that admission, where
///   `GrantStore::evaluate_at` applies it with its grant precedence: an
///   explicit deny beats every grant; a deny default yields only to an exact
///   allow grant.
/// - A route the broker does not admit (`permissions_*`,
///   `list_event_streams`) is refused when the ceiling denies its tool name,
///   explicitly or by a deny default; there is no grant for it to yield to.
///   An `ask` or `allow` leaves it to the route's own rules: it raises no
///   prompt of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpRoute<'a> {
    Permissions(PermissionsOp),
    ListEventStreams,
    SubscribeAndWait,
    Agents(&'a str),
    Dispatched(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionsOp {
    List,
    Revoke,
    Reset,
    Allow,
}

impl<'a> McpRoute<'a> {
    fn parse(tool: &'a str) -> Self {
        match tool {
            "permissions_list" => Self::Permissions(PermissionsOp::List),
            "permissions_revoke" => Self::Permissions(PermissionsOp::Revoke),
            "permissions_reset" => Self::Permissions(PermissionsOp::Reset),
            "permissions_allow" => Self::Permissions(PermissionsOp::Allow),
            "list_event_streams" => Self::ListEventStreams,
            "subscribe_and_wait" => Self::SubscribeAndWait,
            agents if agents.starts_with("agents.") => Self::Agents(agents),
            other => Self::Dispatched(other),
        }
    }

    /// The tool name a ceiling names this route by, when the broker does
    /// not admit the route; `None` when it does.
    fn unbrokered_target(self) -> Option<&'static str> {
        match self {
            Self::Permissions(PermissionsOp::List) => Some("permissions_list"),
            Self::Permissions(PermissionsOp::Revoke) => Some("permissions_revoke"),
            Self::Permissions(PermissionsOp::Reset) => Some("permissions_reset"),
            Self::Permissions(PermissionsOp::Allow) => Some("permissions_allow"),
            Self::ListEventStreams => Some("list_event_streams"),
            Self::SubscribeAndWait | Self::Agents(_) | Self::Dispatched(_) => None,
        }
    }
}

/// The one gate every MCP tool call passes: bound `route` by the caller's
/// ceiling (see [`McpRoute`]), then run it.
fn call_route(
    route: McpRoute<'_>,
    arguments: &serde_json::Value,
    caller: &McpCaller,
    dispatcher: &crate::plexi_ai::tool_dispatch::ToolDispatcher,
    subscribe_tx: &UiMailbox<HostSubscribeRequest>,
    profile: &std::path::Path,
    connection: std::net::TcpStream,
) -> Result<McpToolReply, String> {
    let ceiling = caller.ceiling().map_err(|sealed| {
        log::info!("host_mcp: pane {} is sealed; refused", caller.pane_id);
        serde_json::json!({"ok": false, "error_code": "permission_denied", "error": sealed.to_string()})
            .to_string()
    })?;
    if let (Some(target), Some(posture)) = (route.unbrokered_target(), ceiling.as_ref()) {
        if posture.denies(target) {
            log::info!(
                "host_mcp: {target} refused by the ceiling of pane {}",
                caller.pane_id
            );
            return Err(
                serde_json::json!({"ok": false, "error_code": "permission_denied", "tool": target})
                    .to_string(),
            );
        }
    }
    match route {
        McpRoute::Permissions(op) => {
            tool_permissions(op, arguments, profile, caller).map(McpToolReply::Text)
        }
        McpRoute::ListEventStreams => tool_list_event_streams(caller).map(McpToolReply::Text),
        McpRoute::SubscribeAndWait => {
            tool_subscribe_and_wait(arguments, subscribe_tx, caller, Some(connection))
        }
        McpRoute::Agents(tool) => {
            let input_json = serde_json::to_string(arguments)
                .map_err(|error| format!("serialize tool arguments: {error}"))?;
            let auth = crate::agent::runs::McpAuth {
                acting_for: caller.authority.as_ref().map(|live| live.principal()),
                principal: caller.principal().ok_or("missing requester")?,
                workspace: caller.workspace_root.clone(),
                run_id: caller.run_id.clone(),
                actor_id: caller.actor_id.clone(),
                pane_id: caller.pane_id,
                context_id: caller.context_id,
                posture: ceiling,
            };
            crate::agent::runs::mcp_call(&auth, tool, &input_json).map(McpToolReply::Text)
        }
        McpRoute::Dispatched(tool) => {
            let input_json = serde_json::to_string(arguments)
                .map_err(|error| format!("serialize tool arguments: {error}"))?;
            let call_id = format!("mcp-{}", uuid::Uuid::new_v4());
            Ok(McpToolReply::Tool(
                dispatcher.dispatch_for_reply(call_id, tool, input_json),
            ))
        }
    }
}

/// Permission-monitor tools. MCP callers are agents: revoke narrows, reset and
/// allow file Needs you and change nothing.
fn tool_permissions(
    op: PermissionsOp,
    arguments: &serde_json::Value,
    profile: &std::path::Path,
    caller: &McpCaller,
) -> Result<String, String> {
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(profile)
        .map_err(|error| error.to_string())?;
    let op = match op {
        PermissionsOp::List => "list",
        PermissionsOp::Revoke => "revoke",
        PermissionsOp::Reset => "reset",
        PermissionsOp::Allow => "allow",
    };
    if op == "list" {
        let principal = caller.principal().ok_or("missing requester")?;
        let entries = monitor.records_for(&principal).entries();
        log::info!(
            "host_mcp: permissions_list count={} pane={}",
            entries.len(),
            caller.pane_id
        );
        return serde_json::to_string(&serde_json::json!({"ok": true, "entries": entries}))
            .map_err(|error| error.to_string());
    }
    let id = arguments
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let outcome = monitor.mutate_entry(
        id,
        op,
        &crate::broker::gate::PermissionCaller {
            owner: crate::broker::principal::RecordOwner::requester(
                &caller.principal().ok_or("missing requester")?,
            ),
            revoke_scope: crate::broker::gate::RevokeScope::Own,
        },
    );
    log::info!("host_mcp: permissions_{op} id={id} pane={}", caller.pane_id);
    let mut body = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
    let ok = matches!(
        outcome,
        crate::broker::gate::PermissionMutation::Applied { .. }
    );
    if let Some(map) = body.as_object_mut() {
        map.insert("ok".to_string(), serde_json::json!(ok));
    }
    let text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    if ok {
        Ok(text)
    } else {
        Err(text)
    }
}

/// `list_event_streams` — read declared streams from the global timeline,
/// filtered to the caller's own context (stint 0724 Phase D): a stream
/// declared only in another context can never be subscribed to from here
/// anyway (no cross-context grant exists), so listing it would be
/// misleading.
fn tool_list_event_streams(caller: &McpCaller) -> Result<String, String> {
    let streams = crate::host::plugin_timeline::global()
        .lock()
        .unwrap()
        .all_declared_streams();
    let arr: Vec<serde_json::Value> = streams
        .iter()
        .filter(|(context_id, _, _)| *context_id == caller.context_id)
        .map(|(_, a, s)| serde_json::json!({ "plugin_id": a, "stream": s }))
        .collect();
    serde_json::to_string(&serde_json::json!({ "streams": arr }))
        .map_err(|e| format!("serialize failed: {e}"))
}

/// `subscribe_and_wait` — broker-checked subscribe, block for the next event,
/// return it, then clear the subscription.
fn tool_subscribe_and_wait(
    args: &serde_json::Value,
    subscribe_tx: &UiMailbox<HostSubscribeRequest>,
    caller: &McpCaller,
    connection: Option<std::net::TcpStream>,
) -> Result<McpToolReply, String> {
    let plugin_id = args
        .get("plugin_id")
        .and_then(|v| v.as_str())
        .ok_or("missing required argument: plugin_id")?
        .to_string();
    let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    let stream = args.get("stream").and_then(|v| v.as_str());
    let event_names: Vec<String> = match (all, stream) {
        (true, _) => vec![],
        (false, Some(s)) => vec![s.to_string()],
        (false, None) => {
            return Err("provide a stream name or set all=true".to_string());
        }
    };
    let payload_mode = match args.get("payload").and_then(|v| v.as_str()) {
        Some("off") => plexi_protocol::PayloadMode::Off,
        Some("summary") => plexi_protocol::PayloadMode::Summary,
        Some("state_ref") => plexi_protocol::PayloadMode::StateRef,
        _ => plexi_protocol::PayloadMode::Full,
    };
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_WAIT_SECS)
        .clamp(1, MAX_WAIT_SECS);

    // Route the broker-checked subscribe through the UI thread.
    //
    // The authenticated pane identity owns both broker provenance and workspace
    // scope. A unique delivery suffix prevents concurrent waiters from
    // cross-talking or tearing each other down.
    let principal = caller.principal().ok_or("missing requester")?;
    let actor_id = principal.actor_id().to_owned();
    let delivery_id = format!("{actor_id}:{}", uuid::Uuid::new_v4());
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<HostSubscribeReply>(1);
    let req = HostSubscribeRequest {
        publisher_plugin_id: plugin_id.clone(),
        event_names,
        payload_mode,
        trigger_mode: plexi_protocol::TriggerMode::Conversation,
        resource_id: None,
        from_pane_id: Some(caller.pane_id),
        subscriber_override: Some(delivery_id),
        principal,
        workspace_root_override: Some(caller.workspace_root.clone()),
        subscriber_authority: match &caller.authority {
            Some(authority) => crate::host::event_subscriptions::SubscriberAuthority::Pane(
                crate::host::plugin_timeline::AdmittedScope {
                    authority: authority.clone(),
                    revision: caller.scope_revision.unwrap_or_default(),
                },
            ),
            None => crate::host::event_subscriptions::SubscriberAuthority::Run,
        },
        context_id_override: Some(caller.context_id),
        // The authenticated bearer credential already establishes this
        // caller's identity (bound to `caller.pane_id`/`context_id` at
        // registration — see `register_pane_credential`); there is no raw
        // socket peer to independently verify here.
        socket_caller: None,
        cancelled: connection.map(|stream| {
            Box::new(move || !tcp_peer_connected(&stream))
                as Box<dyn Fn() -> bool + Send>
        }),
        reply: reply_tx,
    };
    subscribe_tx
        .send(req)
        .map_err(|_| "host not accepting subscriptions".to_string())?;

    // Consent follows the caller. The requested event timeout starts after approval.
    let (subscription_id, subscriber_type, subscriber_id) = match reply_rx.recv() {
        Ok(HostSubscribeReply::Ok {
            subscription_id,
            subscriber_type,
            subscriber_id,
        }) => (subscription_id, subscriber_type, subscriber_id),
        Ok(HostSubscribeReply::Err { message }) => return Err(message),
        Err(_) => return Err("host subscription service stopped".to_string()),
    };

    // Long-poll the global timeline for the next delivery.
    let timeline = crate::host::plugin_timeline::global();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut first = None;
    while Instant::now() < deadline {
        let deliveries = timeline
            .lock()
            .unwrap()
            .take_deliveries_for(subscriber_type, &subscriber_id);
        if let Some(d) = deliveries.into_iter().next() {
            first = Some(d);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Keep the authority for the response through staging, even after cleanup.
    let mut timeline = timeline.lock().unwrap();
    let reply = match first {
        Some(delivery) => McpToolReply::Event(Box::new(delivery)),
        None => McpToolReply::EventTimeout {
            timeout_secs,
            subscription: timeline.subscription(&subscription_id).cloned().map(Box::new),
        },
    };
    timeline.clear_subscriber(subscriber_type, &subscriber_id);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    const TEST_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

    fn parse_http_response(resp: &[u8]) -> (u16, Vec<u8>) {
        let s = String::from_utf8_lossy(resp);
        let status_line = s
            .lines()
            .next()
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| {
                panic!("host_mcp test helper: empty HTTP status line (raw bytes: {resp:?})")
            });
        let mut parts = status_line.split_whitespace();
        let http_version = parts.next().unwrap_or("");
        if !http_version.starts_with("HTTP/1.") {
            panic!(
                "host_mcp test helper: invalid HTTP version in status line {status_line:?} (raw bytes: {resp:?})"
            );
        }
        let status_token = parts.next().unwrap_or_else(|| {
            panic!(
                "host_mcp test helper: missing status code in HTTP status line {status_line:?} (raw bytes: {resp:?})"
            )
        });
        let status: u16 = status_token.parse().unwrap_or_else(|e| {
            panic!(
                "host_mcp test helper: unparseable HTTP status {status_token:?} in line {status_line:?}: {e} (raw bytes: {resp:?})"
            )
        });
        let start = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| i + 4)
            .unwrap_or(resp.len());
        (status, resp[start..].to_vec())
    }

    fn send_raw_with_timeout(
        port: u16,
        wire: &[u8],
        shutdown_write: bool,
        timeout: Duration,
    ) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap_or_else(|e| {
            panic!("host_mcp test helper: connect to 127.0.0.1:{port} failed: {e}")
        });
        stream
            .set_read_timeout(Some(timeout))
            .expect("set_read_timeout on test client stream");
        stream
            .set_write_timeout(Some(timeout))
            .expect("set_write_timeout on test client stream");
        if !wire.is_empty() {
            stream.write_all(wire).unwrap_or_else(|e| {
                panic!("host_mcp test helper: write_all to 127.0.0.1:{port} failed: {e}")
            });
            stream.flush().unwrap_or_else(|e| {
                panic!("host_mcp test helper: flush to 127.0.0.1:{port} failed: {e}")
            });
        }
        if shutdown_write {
            stream
                .shutdown(std::net::Shutdown::Write)
                .unwrap_or_else(|e| {
                    panic!("host_mcp test helper: shutdown(Write) to 127.0.0.1:{port} failed: {e}")
                });
        }
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap_or_else(|e| {
            panic!(
                "host_mcp test helper: read_to_end from 127.0.0.1:{port} failed: {e} (partial text: {:?}, raw bytes: {resp:?})",
                String::from_utf8_lossy(&resp)
            )
        });
        parse_http_response(&resp)
    }

    fn post_with_timeout(
        port: u16,
        token: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> (u16, Vec<u8>) {
        let auth = match token {
            Some(t) => format!("Authorization: Bearer {t}\r\n"),
            None => String::new(),
        };
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut wire = req.into_bytes();
        wire.extend_from_slice(body);
        send_raw_with_timeout(port, &wire, false, timeout)
    }

    fn post(port: u16, token: Option<&str>, body: &[u8]) -> (u16, Vec<u8>) {
        post_with_timeout(port, token, body, TEST_HTTP_TIMEOUT)
    }

    /// A test server whose subscribe channel is serviced by a granted service
    /// bound to the global timeline (the production wiring, minus the UI loop).
    fn start_test_server(grant_target: Option<&str>) -> (u16, String, std::path::PathBuf) {
        static NEXT_PANE_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(900_000_000);
        use crate::broker::{ActorScope, GrantDuration, GrantRecord, GrantSource};
        let pane_id = NEXT_PANE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let workspace_root = PathBuf::from(format!("/workspace/host-mcp-test-{pane_id}"));
        let (tx, rx) = UiMailbox::<HostSubscribeRequest>::channel(
            std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new()),
            "host_mcp_test",
        );
        let token = register_pane_credential_for_test(pane_id, 1, workspace_root.clone());
        let actor = authenticate(&token).unwrap().principal().unwrap();
        let grants = grant_target.map(|target| {
            GrantRecord::event_stream_allow(
                &actor,
                ActorScope::User,
                target,
                &workspace_root,
                GrantDuration::Always,
                GrantSource::User,
                None,
            )
        });
        let svc = crate::host::event_subscriptions::HostSubscriptionService::new_for_test(
            grants,
            crate::host::plugin_timeline::global(),
        );
        std::thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                // Pre-granted in these tests, so classify answers immediately;
                // an `Ask` would return a parked consent we have no UI to
                // resolve, so it is dropped (the transport sees a closed reply).
                let _ = svc.classify_subscribe_request(req);
            }
        });
        // Each test server gets an isolated profile dir so its persisted
        // endpoint never collides with a sibling test's port.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().to_path_buf();
        let port = start_host_mcp_server(tx, &profile).unwrap();
        // The accept thread keeps using this directory after the test returns.
        std::mem::forget(dir);
        (port, token, profile)
    }

    #[test]
    fn identity_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        save_identity(dir.path(), 4242);
        let loaded = load_identity(dir.path()).expect("identity file written");
        assert_eq!(loaded.port, 4242);
    }

    fn live(
        pane_id: u64,
        default_posture: crate::broker::Decision,
        deny: &[&str],
        root: &Path,
    ) -> Arc<LivePaneAuthority> {
        LivePaneAuthority::admitted(crate::broker::pane_authority::PaneAuthority::for_test(
            pane_id,
            crate::broker::pane_authority::Ceiling::Posture {
                posture: crate::broker::PermissionPosture {
                    default_posture,
                    allow: Vec::new(),
                    ask: Vec::new(),
                    deny: deny.iter().map(|d| d.to_string()).collect(),
                },
            },
            1,
            root.to_path_buf(),
        ))
    }

    fn posture_of(live: &LivePaneAuthority) -> Option<crate::broker::PermissionPosture> {
        live.grant().posture().ok().flatten().cloned()
    }

    /// A pane bearer resolves the grant its incarnation carries; a revoked
    /// incarnation or registration authenticates nothing (stint 1632).
    #[test]
    fn pane_bearer_carries_its_grant_and_refuses_once_revoked() {
        let root = PathBuf::from("/workspace/unbound");
        let binding = live(
            65_300_310,
            crate::broker::Decision::Deny,
            &["tool.secret"],
            &root,
        );
        let token = register_pane_credential(binding.clone());
        assert_eq!(
            authenticated_posture_for_test(&token),
            Some(posture_of(&binding))
        );
        binding.revoke();
        assert!(
            authenticate(&token).is_none(),
            "a revoked incarnation is refused"
        );
        let fresh = live(65_300_310, crate::broker::Decision::Deny, &[], &root);
        let token = register_pane_credential(fresh);
        revoke_pane_bearer(&token);
        assert!(authenticate(&token).is_none(), "revoked bearer refused");
    }

    /// Round 3 item 3a: each registration is its own handle. A second
    /// registration under a reused pane id gets a different token; the first
    /// bearer keeps resolving its own incarnation, and revoking either leaves
    /// the other intact.
    #[test]
    fn pane_bearer_registrations_are_exact_handles() {
        let pane_id = 900_100_002u64;
        let root = PathBuf::from("/workspace/host-mcp-reuse");
        let first = live(pane_id, crate::broker::Decision::Deny, &[], &root);
        let second = live(pane_id, crate::broker::Decision::Ask, &[], &root);
        let first_token = register_pane_credential(first.clone());
        let second_token = register_pane_credential(second.clone());
        assert_ne!(
            first_token, second_token,
            "a reused pane id gets a new token"
        );
        assert_eq!(
            authenticated_posture_for_test(&first_token),
            Some(posture_of(&first)),
            "the first bearer still resolves its own incarnation"
        );
        revoke_pane_bearer(&second_token);
        assert_eq!(
            authenticated_posture_for_test(&first_token),
            Some(posture_of(&first)),
            "the second owner's revocation leaves the first registration"
        );
        let third_token = register_pane_credential(second.clone());
        revoke_pane_bearer(&first_token);
        assert!(authenticate(&first_token).is_none());
        assert_eq!(
            authenticated_posture_for_test(&third_token),
            Some(posture_of(&second)),
            "the first owner's revocation leaves the later registration"
        );
        revoke_pane_bearer(&third_token);
    }

    #[test]
    fn persisted_endpoint_contains_no_bearer() {
        let dir = tempfile::tempdir().unwrap();
        save_identity(dir.path(), 4242);
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(identity_path(dir.path())).unwrap()).unwrap();
        assert_eq!(json["port"], 4242);
        assert!(json.get("token").is_none());
    }

    #[test]
    fn no_auth_returns_401() {
        let (port, _t, _profile) = start_test_server(None);
        let (status, _) = post(
            port,
            None,
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        );
        assert_eq!(status, 401);
    }

    #[test]
    fn tools_list_exposes_subscription_tools() {
        let (port, token, _profile) = start_test_server(None);
        let (status, body) = post(
            port,
            Some(&token),
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        );
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"list_event_streams"));
        assert!(names.contains(&"subscribe_and_wait"));
    }

    /// A `ScopeOrigin` for a tool provider pane — mirrors
    /// `tool_dispatch::tests::origin` (private to that module), duplicated
    /// here since this test lives in a different module. Only `context_id`
    /// and `pane_id` matter to `evaluate_reach`.
    fn test_provider_origin(context_id: u64, pane_id: u64) -> crate::host::scope::ScopeOrigin {
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: PathBuf::from(format!("/ctx-root-{context_id}")),
            window_id: context_id,
            pane_id,
            plugin_id: None,
        }
    }

    #[test]
    fn pane_credential_lists_and_calls_only_context_view_tools() {
        use crate::plexi_ai::tool_dispatch::{self, PluginEventSender, ToolCallResult};
        use plexi_protocol::{AiTool, PlexiEvent};

        let (port, _test_token, profile) = start_test_server(None);
        let context_a = 900_000_100u64;
        let context_b = 900_000_200u64; // a different context — must stay unreachable
        let caller_pane = 900_007_001u64;
        let provider_a_pane = 900_007_002u64;
        let provider_b_pane = 900_007_003u64;
        let workspace_a = PathBuf::from("/workspace/host-mcp-a");
        let caller_token =
            register_pane_credential_for_test(caller_pane, context_a, workspace_a.clone());
        let (provider_tx, provider_rx) = std::sync::mpsc::channel();
        let (other_tx, _other_rx) = std::sync::mpsc::channel();
        let tool = |name: &str| AiTool {
            name: name.to_string(),
            description: format!("test tool {name}"),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(1_000),
            read_only: true,
        };
        tool_dispatch::register(
            provider_a_pane,
            tool_dispatch::ViewInstanceKey::detached(),
            "workspace-a-app".to_string(),
            vec![tool("echo")],
            PluginEventSender::Channel(provider_tx),
            test_provider_origin(context_a, provider_a_pane),
        );
        tool_dispatch::register(
            provider_b_pane,
            tool_dispatch::ViewInstanceKey::detached(),
            "workspace-b-app".to_string(),
            vec![tool("secret")],
            PluginEventSender::Channel(other_tx),
            test_provider_origin(context_b, provider_b_pane),
        );

        let (status, body) = post(
            port,
            Some(&caller_token),
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        );
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"workspace-a-app__echo"));
        assert!(!names.contains(&"workspace-b-app__secret"));

        let (status, body) = post(
            port,
            Some(&caller_token),
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"workspace-b-app__secret","arguments":{"workspace_root":"/workspace/host-mcp-b"}}}"#,
        );
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["result"]["isError"], true);
        assert!(
            json["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("tool_not_found"),
            "client arguments cannot override credential workspace: {json}"
        );

        {
            use crate::broker::{
                ActorScope, Decision, ExactBinding, GrantDuration, GrantRecord, GrantSource,
                ResourceScope, TargetType,
            };
            let args = r#"{"value":7}"#;
            let binding = ExactBinding {
                agent_run: None,
                actor: authenticate(&caller_token)
                    .unwrap()
                    .principal()
                    .unwrap()
                    .into(),
                actor_scope: ActorScope::User,
                trust_origin: "host".to_string(),
                workspace_root: workspace_a.clone(),
                target_type: TargetType::PluginConnector,
                target_id: "workspace-a-app__echo".to_string(),
                resource_scope: ResourceScope::Workspace,
                resource_id: None,
                args_fingerprint: crate::broker::gate::fingerprint_args(args).unwrap(),
                session_id: None,
                package_id: "workspace-a-app".to_string(),
                instance_id: Some(provider_a_pane),
                context_id: Some(context_a),
                call_id: String::new(),
                operation_id: String::new(),
            };
            crate::broker::gate::PermissionMonitor::for_profile(&profile)
                .unwrap()
                .seed_grants_for_test(
                    [GrantRecord::from_binding(
                        &binding,
                        Decision::Allow,
                        GrantDuration::Always,
                        GrantSource::User,
                        "grant-mcp-echo",
                    )],
                    TestGrantSeed::Live,
                );
        }
        let expected_caller_id = authenticate(&caller_token)
            .unwrap()
            .principal()
            .unwrap()
            .actor_id()
            .to_owned();
        let responder = std::thread::spawn(move || {
            let line = provider_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("provider receives ToolCall");
            let event: PlexiEvent = serde_json::from_str(line.trim()).unwrap();
            let PlexiEvent::ToolCall {
                call_id,
                name,
                input_json,
                caller_id,
                authorization: _,
            } = event
            else {
                panic!("expected ToolCall");
            };
            assert_eq!(name, "echo");
            assert_eq!(input_json, r#"{"value":7}"#);
            assert_eq!(caller_id, expected_caller_id);
            tool_dispatch::resolve_pending(&call_id, ToolCallResult::ok(r#"{"echo":7}"#));
        });
        let (status, body) = post(
            port,
            Some(&caller_token),
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"workspace-a-app__echo","arguments":{"value":7}}}"#,
        );
        responder.join().unwrap();
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["result"]["content"][0]["text"],
            serde_json::json!(r#"{"echo":7}"#)
        );
        assert_eq!(json["result"]["isError"], false);

        tool_dispatch::unregister(provider_a_pane);
        tool_dispatch::unregister(provider_b_pane);
        revoke_pane_bearer(&caller_token);
        let (status, _) = post(
            port,
            Some(&caller_token),
            br#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#,
        );
        assert_eq!(status, 401, "closed-pane credentials must be revoked");
    }

    #[test]
    fn dispatch_permit_withholds_mcp_reply_after_caller_scope_changes() {
        use crate::broker::{
            ActorScope, Decision, ExactBinding, GrantDuration, GrantRecord, GrantSource,
            ResourceScope, TargetType,
        };
        use crate::plexi_ai::tool_dispatch::{self, PluginEventSender, ToolCallResult};
        use plexi_protocol::{AiTool, PlexiEvent};

        let (port, _, profile) = start_test_server(None);
        let context = 901_719;
        let provider = 901_720;
        let workspace = PathBuf::from("/workspace/dispatch-permit-mcp");
        let token = register_pane_credential_for_test(901_721, context, workspace.clone());
        let caller = authenticate(&token).unwrap();
        let authority = caller.authority.clone().unwrap();
        let principal = caller.principal().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let timeout = crate::testing::load_aware_timeout(Duration::from_secs(3));
        tool_dispatch::register(
            provider,
            tool_dispatch::ViewInstanceKey::detached(),
            "reply-permit".to_string(),
            vec![AiTool {
                name: "inspect".into(),
                description: "Inspect a protected value".into(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(timeout.as_millis() as u64),
                read_only: true,
            }],
            PluginEventSender::Channel(tx),
            test_provider_origin(context, provider),
        );
        let monitor = crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
        monitor.seed_grants_for_test(
            [GrantRecord::from_binding(
                &ExactBinding {
                    agent_run: None,
                    actor: principal.into(),
                    actor_scope: ActorScope::User,
                    trust_origin: "host".into(),
                    workspace_root: workspace,
                    target_type: TargetType::PluginConnector,
                    target_id: "reply-permit__inspect".into(),
                    resource_scope: ResourceScope::Workspace,
                    resource_id: None,
                    args_fingerprint: crate::broker::gate::fingerprint_args("{}").unwrap(),
                    session_id: Some(monitor.session_id().to_string()),
                    package_id: "reply-permit".into(),
                    instance_id: Some(provider),
                    context_id: Some(context),
                    call_id: String::new(),
                    operation_id: String::new(),
                },
                Decision::Allow,
                GrantDuration::Session,
                GrantSource::Session,
                "reply-permit-mcp",
            )],
            TestGrantSeed::Live,
        );

        let reply = std::thread::scope(|scope| {
            let request = scope.spawn(|| tool_call(port, &token, "reply-permit__inspect", "{}"));
            let raw = rx
                .recv_timeout(timeout)
                .expect("provider received ToolCall");
            let PlexiEvent::ToolCall { call_id, .. } = serde_json::from_str(&raw).unwrap() else {
                panic!("expected ToolCall");
            };
            authority.publish_scope(PathBuf::from("/workspace/dispatch-permit-moved"));
            tool_dispatch::resolve_pending(
                &call_id,
                ToolCallResult::ok(r#"{"private":"before-move"}"#),
            );
            request.join().unwrap()
        });
        revoke_pane_bearer(&token);
        tool_dispatch::unregister(provider);

        let (is_error, text) = reply;
        assert!(is_error, "MCP returned the protected result: {text}");
        assert!(text.contains("ran") && text.contains("withheld"), "{text}");
        assert!(
            text.contains("scope changed") && !text.contains("before-move"),
            "{text}"
        );
        assert!(!text.contains("send the request again"), "{text}");
    }

    /// End-to-end proof the MCP adapter is wired, not just that a host test can
    /// route in-process: subscribe via the tool, emit on the timeline, and the
    /// tool returns the event.
    #[test]
    fn subscribe_and_wait_delivers_emitted_event() {
        use crate::host::plugin_timeline::EmittedEvent;
        use plexi_protocol::{EventStreamDecl, PluginEventActor};
        let app = "mcp-it-app";
        let stream = "it.tick";
        // `start_test_server` registers its pane credential with `context_id
        // = 1` (see `register_pane_credential(pane_id, 1, ...)` below), so
        // the stream must be declared under that same context for the
        // subscribe to see it as declared (stint 0724 Phase D).
        crate::host::plugin_timeline::global()
            .lock()
            .unwrap()
            .declare_streams(
                1,
                app,
                vec![EventStreamDecl {
                    name: stream.to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    description: None,
                }],
            )
            .unwrap();
        let (port, token, _profile) = start_test_server(Some(&format!("{app}::{stream}")));

        // Emit shortly after the tool call begins its long-poll.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            crate::host::plugin_timeline::global()
                .lock()
                .unwrap()
                .record_event(
                    1,
                    app,
                    1,
                    EmittedEvent {
                        event: stream.to_string(),
                        actor: PluginEventActor::User,
                        actor_id: None,
                        caused_by: None,
                        summary: "it tick 1".to_string(),
                        resource_id: "it-session".to_string(),
                        resource_scope: Some("document".to_string()),
                        revision_after: "tick-1".to_string(),
                        payload: Some(serde_json::json!({"count": 1})),
                        state_ref: None,
                        revision_before: None,
                        rollback_token: None,
                        changed_resources: vec![],
                        suggested_trigger: None,
                    },
                )
                .unwrap();
        });

        let call = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"subscribe_and_wait","arguments":{{"plugin_id":"{app}","stream":"{stream}","timeout_secs":5}}}}}}"#
        );
        let (status, body) = post(port, Some(&token), call.as_bytes());
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let text = json["result"]["content"][0]["text"].as_str().unwrap();
        let event: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(event["event"], stream);
        assert_eq!(event["summary"], "it tick 1");
        assert_eq!(event["payload"]["count"], 1);
    }

    #[test]
    fn mcp_subscription_lives_until_the_client_disconnects() {
        use crate::host::event_subscriptions::HostSubscriptionService;
        use crate::host::plugin_timeline::PluginTimeline;
        use std::net::{TcpListener, TcpStream};

        let context = crate::testing::reserve_test_context_id();
        let pane = crate::testing::reserve_pane_id_block();
        let workspace = tempfile::tempdir().unwrap();
        let token = register_pane_credential_for_test(pane, context, workspace.path().into());
        let caller = authenticate(&token).unwrap();
        let mut timeline = PluginTimeline::default();
        timeline
            .declare_streams(
                context,
                "build",
                vec![plexi_protocol::EventStreamDecl {
                    name: "done".into(),
                    schema: serde_json::json!({}),
                    description: None,
                }],
            )
            .unwrap();
        let service = HostSubscriptionService::new_for_test([], Arc::new(Mutex::new(timeline)));
        let (subscribe, requests) = UiMailbox::channel(
            Arc::new(crate::app::ui_mailbox::RecordingWake::new()),
            "mcp-disconnect",
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let worker = std::thread::spawn(move || {
            tool_subscribe_and_wait(
                &serde_json::json!({"plugin_id":"build", "stream":"done"}),
                &subscribe,
                &caller,
                Some(server),
            )
            .is_err()
        });
        let consent = service
            .classify_subscribe_request(requests.recv().unwrap())
            .unwrap();
        assert!(!consent.is_cancelled());
        drop(client);
        let limit = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(2));
        while !consent.is_cancelled() {
            assert!(
                Instant::now() < limit,
                "disconnected MCP caller still waiting"
            );
            std::thread::yield_now();
        }
        drop(consent);
        assert!(worker.join().unwrap());
        revoke_pane_bearer(&token);
    }

    #[test]
    fn dispatch_permit_rechecks_mcp_timeout_after_subscription_cleanup() {
        use crate::broker::{ActorScope, GrantDuration, GrantRecord, GrantSource};
        use crate::host::event_subscriptions::HostSubscriptionService;
        use crate::host::plugin_timeline;
        use plexi_protocol::EventStreamDecl;
        use serde_json::json;

        let app = "mcp-timeout-proof";
        let context = crate::testing::reserve_test_context_id();
        let pane = crate::testing::reserve_pane_id_block();
        let workspace = tempfile::tempdir().unwrap();
        let token = register_pane_credential_for_test(pane, context, workspace.path().into());
        let caller = authenticate(&token).unwrap();
        let principal = caller.principal().unwrap();
        let timeline = plugin_timeline::global();
        let mut grants = Vec::new();
        let mut grant_ids = Vec::new();
        let streams = ["one", "two"].map(|stream| {
            let grant = GrantRecord::event_stream_allow(
                &principal,
                ActorScope::User,
                &format!("{app}::{stream}"),
                workspace.path(),
                GrantDuration::Always,
                GrantSource::User,
                None,
            );
            grant_ids.push(grant.grant_id.clone());
            grants.push(grant);
            EventStreamDecl {
                name: stream.into(),
                schema: json!({"type": "object"}),
                description: None,
            }
        });
        timeline
            .lock()
            .unwrap()
            .declare_streams(context, app, Vec::from(streams))
            .unwrap();
        let service = HostSubscriptionService::new_for_test(grants, Arc::clone(&timeline));
        let (subscribe, requests) = UiMailbox::channel(
            Arc::new(crate::app::ui_mailbox::RecordingWake::new()),
            "mcp-timeout-proof",
        );
        let worker = std::thread::spawn(move || {
            tool_subscribe_and_wait(
                &json!({"plugin_id":app, "all":true, "timeout_secs":1}),
                &subscribe,
                &caller,
                None,
            )
            .unwrap()
        });
        let request = requests.recv().unwrap();
        let subscriber = request.subscriber_override.clone().unwrap();
        assert!(service.classify_subscribe_request(request).is_none());
        let reply = worker.join().unwrap();
        assert!(timeline
            .lock()
            .unwrap()
            .subscriptions()
            .iter()
            .all(|sub| sub.subscriber_id != subscriber));
        let id = json!(1);
        let allowed = reply.stage(&id);
        assert_eq!(
            allowed,
            encode_tool_reply(&id, Ok(r#"{"timeout":true,"message":"no event within 1s"}"#))
        );
        assert!(service.monitor().revoke_grant_id(&grant_ids[0]).unwrap());
        assert_eq!(
            reply.stage(&id),
            encode_tool_reply(&id, Err("Event delivery is no longer allowed."))
        );
        revoke_pane_bearer(&token);
    }

    /// A second bearer for the pane `token` belongs to, under `posture`.
    fn bearer_with_ceiling(token: &str, posture: crate::broker::PermissionPosture) -> String {
        let caller = authenticate(token).expect("live bearer");
        let binding =
            LivePaneAuthority::admitted(crate::broker::pane_authority::PaneAuthority::for_test(
                caller.pane_id,
                crate::broker::pane_authority::Ceiling::Posture { posture },
                caller.context_id,
                caller.workspace_root,
            ));
        register_pane_credential(binding)
    }

    fn tool_call(port: u16, token: &str, name: &str, arguments: &str) -> (bool, String) {
        let call = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
        );
        let (status, body) = post(port, Some(token), call.as_bytes());
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        (
            json["result"]["isError"] == true,
            json["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    /// Round 3 item 4: the pane ceiling bounds every MCP route, not only the
    /// dispatcher. A subscription the host has granted is still refused
    /// when the pane's ceiling explicitly denies its stream; the routes the
    /// broker does not admit are refused under a deny default.
    #[test]
    fn mcp_ceiling_bounds_every_route() {
        use plexi_protocol::EventStreamDecl;
        let app = "mcp-ceiling-app";
        let stream = "ceiling.tick";
        let target = format!("{app}::{stream}");
        crate::host::plugin_timeline::global()
            .lock()
            .unwrap()
            .declare_streams(
                1,
                app,
                vec![EventStreamDecl {
                    name: stream.to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    description: None,
                }],
            )
            .unwrap();
        let (port, token, _profile) = start_test_server(Some(&target));
        let posture = |default_posture, deny: Vec<String>| crate::broker::PermissionPosture {
            default_posture,
            allow: Vec::new(),
            ask: Vec::new(),
            deny,
        };
        let subscribe = format!(r#"{{"plugin_id":"{app}","stream":"{stream}","timeout_secs":1}}"#);

        let (error, text) = tool_call(port, &token, "subscribe_and_wait", &subscribe);
        assert!(
            !error,
            "fixture: the grant admits an unrestricted pane: {text}"
        );
        let denying = bearer_with_ceiling(
            &token,
            posture(crate::broker::Decision::Ask, vec![target.clone()]),
        );
        let (error, text) = tool_call(port, &denying, "subscribe_and_wait", &subscribe);
        assert!(error, "an explicit pane deny beats the host grant: {text}");
        assert!(text.contains("deny"), "{text}");

        let deny_default =
            bearer_with_ceiling(&token, posture(crate::broker::Decision::Deny, vec![]));
        for name in ["list_event_streams", "permissions_list"] {
            let (error, text) = tool_call(port, &token, name, "{}");
            assert!(
                !error,
                "fixture: {name} serves an unrestricted pane: {text}"
            );
            let (error, text) = tool_call(port, &deny_default, name, "{}");
            assert!(error, "{name} is bounded by a deny default: {text}");
            assert!(text.contains("permission_denied"), "{name}: {text}");
        }
        // `agents.*` is admitted by the broker under the pane's ceiling.
        let agents_denied = bearer_with_ceiling(
            &token,
            posture(
                crate::broker::Decision::Ask,
                vec!["agents.list".to_string()],
            ),
        );
        let (_, text) = tool_call(port, &token, "agents.list", "{}");
        assert!(
            text.contains("permission_required"),
            "fixture: an unrestricted pane is asked: {text}"
        );
        let (error, text) = tool_call(port, &agents_denied, "agents.list", "{}");
        assert!(
            error && text.contains("permission_denied"),
            "agents.* is bounded by the pane's explicit deny: {text}"
        );
        for bearer in [&token, &denying, &deny_default, &agents_denied] {
            revoke_pane_bearer(bearer);
        }
    }

    #[test]
    fn parse_http_response_fails_loudly_with_raw_bytes_on_bad_status_lines() {
        let cases: &[(&str, &[u8])] = &[
            ("empty response", b""),
            ("invalid http version", b"GARBAGE 200 OK\r\n\r\n"),
            ("missing status token", b"HTTP/1.1\r\n\r\n"),
            ("non-numeric status token", b"HTTP/1.1 nope Bad\r\n\r\n"),
        ];
        for (label, raw) in cases {
            let err = std::panic::catch_unwind(|| parse_http_response(raw))
                .expect_err("bad HTTP status line must panic instead of defaulting to 0");
            let msg = err
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| err.downcast_ref::<&str>().copied())
                .unwrap_or("");
            let expected_raw = format!("raw bytes: {raw:?}");
            assert!(
                msg.contains(&expected_raw),
                "{label}: panic message {msg:?} must name {expected_raw:?}"
            );
        }
    }

    #[test]
    fn post_propagates_read_to_end_timeout_instead_of_coercing_to_status_zero() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall listener");
        let port = listener.local_addr().expect("local_addr").port();
        let _server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            std::thread::sleep(Duration::from_millis(400));
        });

        let err = std::panic::catch_unwind(|| {
            post_with_timeout(port, None, b"{}", Duration::from_millis(80))
        })
        .expect_err("timed-out read_to_end must panic with I/O error text");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(
            msg.contains("read_to_end from 127.0.0.1:") && msg.contains("raw bytes:"),
            "panic message must include descriptive read_to_end error text and raw bytes: {msg:?}"
        );
    }

    #[test]
    fn host_mcp_returns_400_on_empty_and_malformed_requests() {
        let (port, token, _profile) = start_test_server(None);

        let (status, _) = send_raw_with_timeout(port, b"", true, TEST_HTTP_TIMEOUT);
        assert_eq!(status, 400, "empty request must return 400");

        let (status, _) = send_raw_with_timeout(port, b"NOT_HTTP\r\n\r\n", true, TEST_HTTP_TIMEOUT);
        assert_eq!(status, 400, "malformed request line must return 400");

        let (status, _) = send_raw_with_timeout(
            port,
            b"POST /mcp HTTP/1.1\r\nHost: localhost\r\n",
            true,
            TEST_HTTP_TIMEOUT,
        );
        assert_eq!(status, 400, "truncated headers must return 400");

        let (status, _) = post(port, Some(&token), b"");
        assert_eq!(status, 400, "empty POST /mcp body must return 400");

        let (status, _) = post(port, Some(&token), b"{invalid-json");
        assert_eq!(status, 400, "invalid JSON body must return 400");
    }
}
