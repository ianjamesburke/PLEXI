//! `ai.query` capability broker — issue #284, #383.
//!
//! The broker is the host-side bridge between a plugin's `DrawCommand::AiQuery`
//! and the live Plexi AI backend. The capability gate, agent entry resolution,
//! ledger append, and outbound `PlexiEvent::AiResponse` are all funnelled
//! through this module so:
//!
//!   1. Tests can replace `LiveAiBroker` with a canned `AiBroker` mock and
//!      drive `host::wasm_pane` deterministically (no real LLM).
//!   2. Any PGAP plugin with `ai.query` can reuse the same broker — the turn
//!      loop is owned by the plugin, which calls into `LiveAiBroker` over PGAP.
//!
//! Today the broker drives the synchronous `turn_loop::run_turn` path (which
//! itself spawns a worker thread inside the backend) so we never hit the UI
//! thread with a blocking call. The broker's `dispatch` method is therefore
//! expected to be invoked from a worker thread spawned by the routing layer.

#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use std::sync::{Arc, OnceLock, RwLock};

use crate::config::{AgentEntries, AiConfig, ModelRoute, PiTarget};
use crate::host::event_log::{self, HostEvent};
use crate::platform::text;
use crate::plexi_ai::backend::openrouter::{OpenAiCompatibleBackend, OpenRouterBackend};
use crate::plexi_ai::backend::{AiBackend, AiBackendRequest, BillingModel};
pub use crate::plexi_ai::backend::ReasoningEffort;
use crate::plexi_ai::ledger::{LedgerRow, RunKind, RunTags};
use crate::plexi_ai::spend::{self, SpendReservation};
use crate::plexi_ai::tool_dispatch::ToolDispatcher;
use crate::plexi_ai::turn_loop::{self, TurnError};
use crate::plexi_ai::CancelToken;
use plexi_protocol::{AiMessage, AiTool};

/// Lightweight context for a single open pane (injected into system prompt).
#[derive(Debug, Clone)]
pub struct PaneContext {
    pub type_id: String,
    pub pane_id: u64,
}

// ── Global pane context snapshot ────────────────────────────────────────────

/// Singleton holding a snapshot of all open panes across all windows.
/// Written by `PlexiApp::update()` each frame; read by `route_command` when
/// dispatching `AiQuery` so the broker receives the full workspace context.
///
/// The inner `Arc<Vec<PaneContext>>` is swapped atomically on each update.
/// Readers hold only a read-lock long enough to clone the Arc pointer
/// (not the vector contents); the RwLock allows concurrent snapshot reads
/// while the single per-frame writer holds an exclusive write-lock briefly.
static PANE_SNAPSHOT: OnceLock<RwLock<Arc<Vec<PaneContext>>>> = OnceLock::new();

fn pane_snapshot() -> &'static RwLock<Arc<Vec<PaneContext>>> {
    PANE_SNAPSHOT.get_or_init(|| RwLock::new(Arc::new(Vec::new())))
}

/// Replace the global pane context snapshot. Called once per frame by the host.
pub fn update_pane_snapshot(panes: Vec<PaneContext>) {
    *pane_snapshot().write().unwrap() = Arc::new(panes);
}

/// Read the current pane context snapshot. Called by routing on `AiQuery`.
/// Returns an `Arc` pointer — callers pay only for a reference-count increment,
/// not a full vector copy. Concurrent reads do not block each other.
pub fn get_pane_snapshot() -> Arc<Vec<PaneContext>> {
    pane_snapshot().read().unwrap().clone()
}

/// One brokered request — what the routing layer hands to a broker. `plugin_id`
/// is required so the ledger can attribute spend per-plugin.
#[derive(Debug, Clone)]
pub struct AiBrokerRequest {
    pub plugin_id: String,
    /// Who the call is charged to. Never inferred from the rest of the
    /// request.
    pub caller: spend::Caller,
    /// The `[agents.<name>]` Pi entry to run on. `None` uses `default`.
    pub agent: Option<String>,
    /// Optional agent-selected reasoning effort over the entry's thinking.
    pub reasoning_effort: Option<ReasoningEffort>,
    pub system: String,
    pub messages: Vec<AiMessage>,
    pub tools: Vec<AiTool>,
    /// Workspace root for host-context injection. When `Some`, the broker
    /// prepends a compact workspace context block to the system prompt.
    pub workspace_root: Option<std::path::PathBuf>,
    /// Currently open panes — listed in the host context block.
    /// `Arc`-wrapped so callers share the snapshot pointer rather than copying
    /// the full vector on every dispatch.
    pub open_panes: Arc<Vec<PaneContext>>,
    /// Tool dispatcher snapshot. When `Some`, the broker runs a tool loop
    /// and dispatches any tool calls the model makes.
    pub tool_dispatcher: Option<std::sync::Arc<ToolDispatcher>>,
    /// Cooperative cancellation handle for this turn. The broker checks it at
    /// each tool-loop boundary and threads a clone into the backend so a
    /// tripped token aborts both the network stream and any further tool
    /// rounds. Callers with no interrupt UI pass `CancelToken::new()`.
    pub cancel: CancelToken,
    /// Override for the default tool-call round cap (see
    /// `MAX_TOOL_ITERATIONS_DEFAULT`). Callers that expect a turn to need many
    /// rounds (e.g. the assistant's plugin-build skill) set a higher value so the
    /// turn pauses gracefully later instead of being cut short. `None` uses
    /// the default.
    pub max_tool_iterations: Option<usize>,
    /// Ledger client tag. Blank or `None` uses `[ai] client`.
    pub client: Option<String>,
    /// Ledger run kind. `None` means `output`.
    pub kind: Option<RunKind>,
}

/// Broker outcome. Either `content` is `Some` (success) or `error` is `Some`
/// (failure). Token counts default to `0` when the upstream backend doesn't
/// report them (e.g. subscription billing).
#[derive(Debug, Clone)]
pub struct AiBrokerResponse {
    pub content: Option<String>,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub error: Option<String>,
}

impl AiBrokerResponse {
    pub fn ok(content: String, tokens_in: u32, tokens_out: u32) -> Self {
        Self {
            content: Some(content),
            tokens_in,
            tokens_out,
            error: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            content: None,
            tokens_in: 0,
            tokens_out: 0,
            error: Some(message.into()),
        }
    }
}

/// The contract every broker must satisfy. Implementations must be `Send + Sync`
/// because routing dispatches off the UI thread.
pub trait AiBroker: Send + Sync {
    /// Synchronously dispatch a brokered query. Implementations should not
    /// block the caller forever — the routing layer always invokes this from
    /// a dedicated worker thread, but slow networks and stalled backends can
    /// still tie that thread up. Implementations should bound their own waits.
    ///
    /// `on_delta` receives every streamed text/reasoning increment as it
    /// arrives, on the calling thread, so the routing layer can forward live
    /// `PlexiEvent::AiStreamChunk` events while the turn is still running.
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse;
}

/// Production broker: reads config from `AiConfig`, routes by the entry's
/// provider (OpenRouter, or a keyless OpenAI-compatible `base_url`), fetches
/// real per-call cost (OpenRouter only), writes the ledger, and emits
/// `HostEvent::AgentTurn`.
///
/// `AiConfig` is cloned at construction from `PlexiConfig::load().ai`.
/// If the config section is absent, `dispatch` fails fast with a clear error.
pub struct LiveAiBroker {
    /// AI broker configuration loaded from `config.toml [ai]`.
    /// `None` when the section is absent; `dispatch` fails fast in that case.
    ai_config: Option<AiConfig>,
    agents: AgentEntries,
    /// Test backend that replaces the configured provider after every gate
    /// (config, budget, entry resolution) has run, so plugin tests exercise the
    /// real gates and ledger without a network call.
    #[cfg(test)]
    test_backend: Option<Arc<dyn AiBackend>>,
}

impl LiveAiBroker {
    /// Test-only constructor with one `default` Pi entry.
    #[cfg(test)]
    pub fn new(ai_config: Option<AiConfig>) -> Self {
        Self::with_agents(ai_config, test_agent_entries())
    }

    pub fn with_agents(ai_config: Option<AiConfig>, agents: AgentEntries) -> Self {
        Self {
            ai_config,
            agents,
            #[cfg(test)]
            test_backend: None,
        }
    }

    /// The broker plugin panes use: `[ai]` and `[agents.<name>]` from the
    /// current config.
    pub fn from_current_config() -> Self {
        let config = crate::config::PlexiConfig::load();
        let agents = config.agent_entries();
        Self::with_agents(config.ai, agents)
    }

    #[cfg(test)]
    pub fn with_test_backend(
        ai_config: Option<AiConfig>,
        agents: AgentEntries,
        backend: Arc<dyn AiBackend>,
    ) -> Self {
        Self {
            test_backend: Some(backend),
            ..Self::with_agents(ai_config, agents)
        }
    }
}

/// One `default` Pi entry for tests that do not care which model runs.
#[cfg(test)]
pub(crate) fn test_agent_entries() -> AgentEntries {
    AgentEntries::from_toml(
        "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"test/default\"\nthinking = \"low\"\n",
    )
}

impl AiBroker for LiveAiBroker {
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        let ai_config = match &self.ai_config {
            Some(c) => c,
            None => {
                let msg = "ai_config_missing: add [ai] and an [agents.default] entry with harness = \"pi\" to config.toml";
                log::warn!(
                    "ai_broker[{}]: dispatch failed — {}",
                    request.plugin_id,
                    msg
                );
                return AiBrokerResponse::err(msg);
            }
        };

        let configured = match self.agents.pi(request.agent.as_deref()) {
            Ok(target) => target,
            Err(error) => {
                log::warn!(
                    "ai_broker[{}]: dispatch failed: agent entry: {error}",
                    request.plugin_id
                );
                return AiBrokerResponse::err(format!("agent_entry_invalid: {error}"));
            }
        };
        log::info!(
            "ai_broker[{}]: agent entry {} -> {}/{}",
            request.plugin_id,
            request
                .agent
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_AGENT_ENTRY),
            configured.provider,
            configured.model
        );
        let reservation = match admit(&request, ai_config) {
            Ok(reservation) => reservation,
            Err(refusal) => return refusal,
        };
        #[cfg(test)]
        if let Some(backend) = &self.test_backend {
            let mut request = request;
            fill_run_tags(&mut request, ai_config.client.as_deref());
            return run_turn_and_respond(
                request,
                backend.as_ref(),
                BillingModel::Metered,
                configured.model.clone(),
                String::new(),
                reservation,
                on_delta,
            );
        }
        match configured.route() {
            Ok(ModelRoute::OpenRouter) => {
                dispatch_openrouter(request, ai_config, &configured, reservation, on_delta)
            }
            Ok(ModelRoute::OpenAiCompatible { chat_url }) => dispatch_openai_compatible(
                request,
                ai_config,
                &configured,
                chat_url,
                reservation,
                on_delta,
            ),
            Err(error) => {
                log::warn!(
                    "ai_broker[{}]: dispatch failed: agent entry: {error}",
                    request.plugin_id
                );
                AiBrokerResponse::err(format!("agent_entry_invalid: {error}"))
            }
        }
    }
}

fn fill_run_tags(request: &mut AiBrokerRequest, config_client: Option<&str>) {
    let tags = RunTags::resolve(request.client.as_deref(), request.kind, config_client);
    request.client = tags.client;
    request.kind = Some(tags.kind);
}

/// Refuse `request`, tracing plugin, workspace and reason. Prompt content is
/// never logged.
fn refuse(
    plugin_id: &str,
    workspace_root: Option<&std::path::Path>,
    code: &str,
    detail: &str,
) -> AiBrokerResponse {
    log::info!(
        "ai_broker[{plugin_id}]: refused workspace={} reason={code}",
        workspace_root.map_or_else(|| "-".to_string(), |root| root.display().to_string())
    );
    AiBrokerResponse::err(format!("{code}: {detail}"))
}

/// Hold budget for `request` before anything is sent, or the refusal to return.
fn admit(
    request: &AiBrokerRequest,
    ai_config: &AiConfig,
) -> Result<SpendReservation, AiBrokerResponse> {
    spend::reserve(&request.plugin_id, request.caller, ai_config).map_err(|denial| {
        refuse(
            &request.plugin_id,
            request.workspace_root.as_deref(),
            denial.code(),
            &denial.to_string(),
        )
    })
}

/// Dispatch through the OpenRouter backend.
fn dispatch_openrouter(
    mut request: AiBrokerRequest,
    ai_config: &AiConfig,
    configured: &PiTarget,
    reservation: SpendReservation,
    on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
) -> AiBrokerResponse {
    let model_id = configured.model.clone();
    if request.reasoning_effort.is_none() {
        request.reasoning_effort = ReasoningEffort::parse(&configured.thinking).ok();
    }
    let api_key = match resolve_openrouter_api_key(request.workspace_root.as_deref()) {
        Ok(key) => key,
        Err(msg) => return AiBrokerResponse::err(msg),
    };
    fill_run_tags(&mut request, ai_config.client.as_deref());
    let backend = OpenRouterBackend {
        api_key: api_key.clone(),
        model: model_id.clone(),
    };
    run_turn_and_respond(
        request,
        &backend,
        BillingModel::Metered,
        model_id,
        api_key,
        reservation,
        on_delta,
    )
}

/// Dispatch to a keyless OpenAI-compatible endpoint. No secret is resolved,
/// so no key can reach the user-chosen URL.
fn dispatch_openai_compatible(
    mut request: AiBrokerRequest,
    ai_config: &AiConfig,
    configured: &PiTarget,
    chat_url: String,
    reservation: SpendReservation,
    on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
) -> AiBrokerResponse {
    fill_run_tags(&mut request, ai_config.client.as_deref());
    let backend = OpenAiCompatibleBackend {
        chat_url,
        model: configured.model.clone(),
    };
    run_turn_and_respond(
        request,
        &backend,
        BillingModel::Metered,
        configured.model.clone(),
        String::new(),
        reservation,
        on_delta,
    )
}

/// Env var carrying the AI broker API key on disposable `pr-<N>` test channels.
///
/// **Never read on `main`, `alpha`, or `beta`.** Every `plexi-pr-<N>` build is a
/// differently-signed binary, so its first Keychain read raises a macOS access
/// dialog only a human can click — which stalls unattended PR validation. This
/// var is the escape hatch for exactly that case, gated by
/// [`crate::config::is_test_channel`]. That gate requires a compile-time PR
/// marker matching the runtime channel, so a leaked env var or renamed
/// production binary cannot redirect a real user build's credentials.
pub const TEST_CHANNEL_API_KEY_ENV: &str = "PLEXI_TEST_OPENROUTER_API_KEY";

/// Resolve the broker API key from the test-channel escape hatch.
///
/// Returns `None` — leaving the normal workspace-secrets → Keychain path fully
/// intact — unless the running build is a `pr-<N>` channel *and*
/// [`TEST_CHANNEL_API_KEY_ENV`] is set to a non-empty value. `lookup` is
/// injected so this stays testable without mutating process env.
fn test_channel_api_key(
    channel: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    test_channel_api_key_if(crate::config::is_test_channel(channel), lookup)
}

fn test_channel_api_key_if(
    is_test_channel: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if !is_test_channel {
        return None;
    }
    lookup(TEST_CHANNEL_API_KEY_ENV).filter(|v| !v.is_empty())
}

fn resolve_openrouter_api_key(workspace_root: Option<&std::path::Path>) -> Result<String, String> {
    const API_KEY_NAME: &str = "OPENROUTER_API_KEY";
    // Test channels only: take the key straight from the environment so the
    // Keychain (and its human-only access dialog) is never touched.
    let channel = crate::config::build_channel();
    if let Some(key) = test_channel_api_key(channel.as_deref(), crate::host::env::var) {
        log::info!(
            "ai_broker: resolved API key from {TEST_CHANNEL_API_KEY_ENV} (test channel {}) — Keychain skipped",
            channel.as_deref().unwrap_or("?")
        );
        return Ok(key);
    }

    // An empty value is treated as unset so it falls through to the keychain.
    let process_env = crate::host::env::var(API_KEY_NAME).filter(|v| !v.is_empty());

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        let host = crate::broker::custody::host_process()?;
        let store = crate::workspace::secrets::system_store(&host);
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())?;
        match resolve_openrouter_api_key_from_store(
            &monitor,
            API_KEY_NAME,
            workspace_root,
            process_env.as_deref(),
            store,
        ) {
            Ok(Some(key)) => return Ok(key.value),
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    if let Some(k) = process_env {
        log::info!("ai_broker: resolved {API_KEY_NAME} from process env");
        return Ok(k);
    }

    Err(
        "api_key_missing: OPENROUTER_API_KEY not set — export it in your shell profile or run `plexi secret set OPENROUTER_API_KEY --global`"
            .to_string(),
    )
}

/// An OpenRouter key and where the lookup read it, so a refusal can name it.
pub(crate) struct OpenRouterKey {
    pub(crate) value: String,
    pub(crate) source: KeySource,
}

impl std::fmt::Debug for OpenRouterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenRouterKey")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Which stored value an OpenRouter key came from, by name only.
#[derive(Debug)]
pub(crate) enum KeySource {
    GlobalSecret(String),
    WorkspaceSecret(String),
    Env(String),
}

impl KeySource {
    /// How the person puts a different key in its place with the CLI `bin`.
    pub(crate) fn replace_hint(&self, bin: &str) -> String {
        match self {
            Self::GlobalSecret(name) => {
                format!("Replace it with `{bin} secret set {name} --global`.")
            }
            Self::WorkspaceSecret(name) => {
                format!("Replace it with `{bin} secret set {name}` in this folder.")
            }
            Self::Env(name) => format!("Change {name} in your shell profile."),
        }
    }
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GlobalSecret(name) => write!(f, "the global Plexi secret {name}"),
            Self::WorkspaceSecret(name) => write!(f, "this folder's Plexi secret {name}"),
            Self::Env(name) => write!(f, "the environment variable {name}"),
        }
    }
}

const PROXY_KEY_MISSING: &str = "api_key_missing: set the Plexi OpenRouter secret with `plexi secret set openrouter-api-key --global`";

/// Why the brokered provider key is not available.
#[derive(Debug)]
pub(crate) enum ApiKeyError {
    /// No key is stored, or workspace policy withholds it.
    Missing(String),
    /// A key is stored but the secret store refused to read it. Setting the
    /// secret again does not fix this, so it must never read as missing.
    Unreadable(String),
}

impl std::fmt::Display for ApiKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(message) | Self::Unreadable(message) => f.write_str(message),
        }
    }
}

fn unreadable(account: &str, error: crate::workspace::secrets::SecretError) -> ApiKeyError {
    log::warn!("ai_broker: secret {account} is stored but unreadable: {error}");
    ApiKeyError::Unreadable(format!("secret_unreadable: {error}"))
}

/// The Pi gateway takes its key from broker-owned secret storage only.
pub(super) fn resolve_pi_openrouter_key(
    monitor: &crate::broker::gate::PermissionMonitor,
    workspace_root: &std::path::Path,
) -> Result<OpenRouterKey, ApiKeyError> {
    let host = crate::broker::custody::host_process()
        .map_err(|_| ApiKeyError::Missing(PROXY_KEY_MISSING.to_string()))?;
    let store = crate::workspace::secrets::system_store(&host);
    resolve_pi_key_from_store(monitor, workspace_root, store)
}

pub(super) fn resolve_pi_key_from_store(
    monitor: &crate::broker::gate::PermissionMonitor,
    workspace_root: &std::path::Path,
    store: &dyn crate::workspace::secrets::NonDestructiveStore,
) -> Result<OpenRouterKey, ApiKeyError> {
    let missing = || ApiKeyError::Missing(PROXY_KEY_MISSING.to_string());
    match resolve_openrouter_api_key_from_store(
        monitor,
        "OPENROUTER_API_KEY",
        Some(workspace_root),
        None,
        store,
    ) {
        Ok(Some(key)) => Ok(key),
        Ok(None) | Err(ApiKeyError::Missing(_)) => Err(missing()),
        Err(unreadable @ ApiKeyError::Unreadable(_)) => Err(unreadable),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn resolve_openrouter_api_key_from_store(
    monitor: &crate::broker::gate::PermissionMonitor,
    api_key_env: &str,
    workspace_root: Option<&std::path::Path>,
    process_env: Option<&str>,
    store: &dyn crate::workspace::secrets::NonDestructiveStore,
) -> Result<Option<OpenRouterKey>, ApiKeyError> {
    use crate::workspace::secrets::{
        bind_workspace, keychain_user_name, resolve_with_source, FolderAccess,
        ResolveWithSourceOutcome, ResolvedSecretSource, WorkspaceConfig, WorkspaceSecrets,
    };

    // Set when `resolve_with_source`'s user-scope fallback step already read
    // `plexi:user:<api_key_env>` — the loop below must not read it again, or
    // the same Keychain item raises its ACL prompt twice for one init.
    let mut user_canonical_already_probed = false;

    if let Some(root) = workspace_root {
        match (WorkspaceConfig::load(root), WorkspaceSecrets::load(root)) {
            (Ok(Some(cfg)), Ok(Some(router))) => {
                let workspace =
                    match bind_workspace(monitor, store, &cfg.id, root, 0).map_err(|error| {
                        ApiKeyError::Missing(format!("api_key_missing: {api_key_env}: {error}"))
                    })? {
                        FolderAccess::Bound(workspace) => Some(workspace),
                        FolderAccess::Empty { .. } => None,
                        FolderAccess::Held(held) => {
                            held.ask_in_passing(monitor);
                            log::info!(
                                "ai_broker: workspace secrets held back, folder not approved"
                            );
                            return Err(ApiKeyError::Missing(format!(
                                "api_key_missing: {api_key_env}: {}",
                                held.message(monitor)
                            )));
                        }
                    };
                let resolved =
                    resolve_with_source(workspace.as_ref(), "host", api_key_env, &router, store)
                        .map_err(|error| unreadable(api_key_env, error))?;
                match resolved {
                    ResolveWithSourceOutcome::Found(found) => {
                        log::info!(
                            "ai_broker: resolved {api_key_env} from workspace secrets source={:?}",
                            found.source
                        );
                        let source = match found.source {
                            ResolvedSecretSource::GlobalCanonical => {
                                KeySource::GlobalSecret(api_key_env.into())
                            }
                            ResolvedSecretSource::WorkspaceCanonical => {
                                KeySource::WorkspaceSecret(api_key_env.into())
                            }
                            ResolvedSecretSource::WorkspaceRoute => KeySource::WorkspaceSecret(
                                router
                                    .route_for("host", api_key_env)
                                    .unwrap_or(api_key_env)
                                    .into(),
                            ),
                        };
                        return Ok(Some(OpenRouterKey {
                            value: found.value.to_string(),
                            source,
                        }));
                    }
                    ResolveWithSourceOutcome::PromptUser => {
                        if router.route_for("host", api_key_env).is_some() || !router.fallback {
                            return Err(ApiKeyError::Missing(format!(
                                "api_key_missing: {api_key_env} missing from workspace secret policy"
                            )));
                        }
                        // No route means `resolve_with_source`'s Step 3 already
                        // probed `keychain_user_name(api_key_env)` as its
                        // user-scope fallback read.
                        user_canonical_already_probed = true;
                        log::info!(
                            "ai_broker: workspace secret {api_key_env} missing; checking fallback sources"
                        );
                    }
                    ResolveWithSourceOutcome::HardMissing { reason } => {
                        log::warn!(
                            "ai_broker: workspace secret {api_key_env} unavailable: {reason}"
                        );
                        return Err(ApiKeyError::Missing(format!(
                            "api_key_missing: {api_key_env} blocked by workspace secret policy: {reason}"
                        )));
                    }
                }
            }
            (Err(e), _) => {
                log::warn!(
                    "ai_broker: failed to load workspace.toml for secret resolution at {}: {e}",
                    root.display()
                );
                return Err(ApiKeyError::Missing(format!(
                    "api_key_missing: {api_key_env} blocked because workspace secret policy could not load: {e}"
                )));
            }
            (_, Err(e)) => {
                log::warn!(
                    "ai_broker: failed to load secrets.toml for secret resolution at {}: {e}",
                    root.display()
                );
                return Err(ApiKeyError::Missing(format!(
                    "api_key_missing: {api_key_env} blocked because workspace secret policy could not load: {e}"
                )));
            }
            _ => {
                log::info!(
                    "ai_broker: workspace secret context missing at {}; checking fallback sources",
                    root.display()
                );
            }
        }
    }

    // Process env (adopted from the user's login shell at host startup) wins over
    // the keychain fallback — it avoids the keychain-access prompt entirely.
    if let Some(env_val) = process_env {
        log::info!("ai_broker: resolved {api_key_env} from process env");
        return Ok(Some(OpenRouterKey {
            value: env_val.to_string(),
            source: KeySource::Env(api_key_env.into()),
        }));
    }

    if api_key_env == "OPENROUTER_API_KEY" {
        for name in ["OPENROUTER_API_KEY", "openrouter-api-key"] {
            if name == api_key_env && user_canonical_already_probed {
                continue;
            }
            let account = keychain_user_name(name);
            let stored = store
                .get(&account)
                .map_err(|error| unreadable(&account, error))?;
            if let Some(key) = stored {
                if !key.is_empty() {
                    log::info!(
                        "ai_broker: resolved OpenRouter key from global Plexi secret {name}"
                    );
                    return Ok(Some(OpenRouterKey {
                        value: key.to_string(),
                        source: KeySource::GlobalSecret(name.into()),
                    }));
                }
            }
        }
    }

    Ok(None)
}

/// Character budget for one recent-event line in the context prefix.
const CONTEXT_EVENT_LINE_CHARS: usize = 200;
/// Character cap for the whole context prefix (~2000 tokens at 4 chars/token).
const CONTEXT_PREFIX_CHARS: usize = 8000;

/// Build a compact host context block to prepend to the system prompt.
/// Budget: ≤2000 tokens (~8000 chars). Skipped when the system prompt
/// starts with `# no-host-context`.
fn build_context_prefix(workspace_root: &std::path::Path, open_panes: &[PaneContext]) -> String {
    let mut out = String::new();
    out.push_str("# Host context\n");
    out.push_str(&format!("workspace: {}\n", workspace_root.display()));
    if !open_panes.is_empty() {
        out.push_str("open panes:");
        for p in open_panes {
            out.push_str(&format!(" {}(pane_id={})", p.type_id, p.pane_id));
        }
        out.push('\n');
    }

    // Append up to 20 recent workspace events (~8000 chars budget).
    let events_path = workspace_root
        .join(crate::config::workspace_channel_dir())
        .join("events.jsonl");
    let recent = crate::host::event_log::read_recent(&events_path, 20);
    if !recent.is_empty() {
        out.push_str("recent events:\n");
        for ev in &recent {
            let line = serde_json::to_string(ev).unwrap_or_default();
            out.push_str(&text::head_tail(
                &line,
                CONTEXT_EVENT_LINE_CHARS,
                text::Style::Head,
            ));
            out.push('\n');
        }
    }
    out.push_str("---\n");
    if out.chars().count() > CONTEXT_PREFIX_CHARS {
        out = text::head_tail(&out, CONTEXT_PREFIX_CHARS, text::Style::Head);
        out.push_str("\n---\n");
    }
    out
}

/// Convert `Vec<AiMessage>` to `Vec<serde_json::Value>` for the backend.
fn messages_to_json(messages: &[AiMessage]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
        .collect()
}

/// Run a turn through the given backend and build an `AiBrokerResponse`.
/// The `api_key` is only needed for the cost-fetch step (OpenRouter); pass
/// an empty string for other backends.
fn run_turn_and_respond(
    request: AiBrokerRequest,
    backend: &dyn AiBackend,
    billing: BillingModel,
    model_id: String,
    api_key: String,
    reservation: SpendReservation,
    on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
) -> AiBrokerResponse {
    let started = std::time::Instant::now();
    // Build effective system prompt (optionally prepend host context).
    // Wrap in `Arc<str>` immediately so each tool-loop iteration clones only
    // the pointer rather than the full string.
    let system: Arc<str> = if request.system.starts_with("# no-host-context") {
        Arc::from(request.system)
    } else if let Some(root) = &request.workspace_root {
        let prefix = build_context_prefix(root, &request.open_panes);
        Arc::from(format!("{prefix}{}", request.system))
    } else {
        Arc::from(request.system)
    };

    // Collect tools: from request AND from global registry via dispatcher.
    // Move request.tools (no clone) then extend with registry tools, then
    // freeze into an Arc<[_]> so each tool-loop iteration clones only the pointer.
    let registry_tools = request
        .tool_dispatcher
        .as_ref()
        .map(|d| d.all_tools())
        .unwrap_or_default();
    let mut all_tools_vec: Vec<AiTool> = request.tools;
    for t in registry_tools {
        if !all_tools_vec.iter().any(|existing| existing.name == t.name) {
            all_tools_vec.push(t);
        }
    }
    let tool_names: Vec<&str> = all_tools_vec.iter().map(|t| t.name.as_str()).collect();
    log::info!(
        "ai_broker[{}]: model={model_id}, tools={tool_names:?}",
        request.plugin_id,
    );
    let all_tools: Arc<[AiTool]> = all_tools_vec.into();

    // Convert messages to JSON values for the backend.
    let mut conv: Vec<serde_json::Value> = messages_to_json(&request.messages);

    // High enough for multi-step host workflows (e.g. the build-plexi-plugin
    // pipeline pairs every terminal command with a host.terminals.read).
    // Callers expecting longer turns (plugin-build skill) raise this via
    // `AiBrokerRequest::max_tool_iterations`.
    const MAX_TOOL_ITERATIONS_DEFAULT: usize = 30;
    let max_tool_iterations = request
        .max_tool_iterations
        .unwrap_or(MAX_TOOL_ITERATIONS_DEFAULT);
    // `None` until a provider actually reports a count. A missing usage
    // object must stay unknown — substituting 0 made every OpenRouter turn
    // look free in the ledger.
    let mut total_tokens_in: Option<u32> = None;
    let mut total_tokens_out: Option<u32> = None;
    let mut turn_cost = TurnCost::default();
    let mut final_text = String::new();
    // A round that fails after the provider accepted work is still recorded.
    let mut failure: Option<String> = None;

    for iteration in 0..=max_tool_iterations {
        // Cancelled between rounds (ESC / event preempt): stop before starting
        // another turn. `final_text` holds whatever the last completed round
        // produced — committed as the (possibly empty) partial reply.
        if request.cancel.is_cancelled() {
            log::info!(
                "ai_broker[{}]: turn cancelled before iteration {iteration} — folding partial ({} chars)",
                request.plugin_id,
                final_text.len()
            );
            break;
        }
        if iteration == max_tool_iterations {
            log::warn!(
                "ai_broker[{}]: tool loop hit max iterations ({max_tool_iterations}), pausing gracefully",
                request.plugin_id
            );
            // Never end the turn silently, and never just truncate mid-build:
            // ask the model for one more, tool-free round summarizing what it
            // completed and what remains, so the reply is a real handoff the
            // user can act on rather than a canned stub.
            final_text = summarize_progress_on_pause(
                backend,
                &conv,
                &system,
                max_tool_iterations,
                &request.plugin_id,
                request.reasoning_effort,
                &request.cancel,
                &mut total_tokens_in,
                &mut total_tokens_out,
                &mut turn_cost,
                &mut *on_delta,
            );
            break;
        }

        let backend_req = AiBackendRequest {
            messages: conv.clone(),
            system: Arc::clone(&system),
            tools: Arc::clone(&all_tools),
            reasoning_effort: request.reasoning_effort,
            cancel: request.cancel.clone(),
        };

        // Forward every streamed increment live so the plugin sees tokens as
        // they arrive — including reasoning deltas and text from tool-call
        // turns (assistant commentary between tool rounds).
        let turn = turn_loop::run_turn(backend, backend_req, &mut *on_delta);

        match turn {
            Err(failed) => {
                if failed.started {
                    turn_cost.note(None, failed.generation_id);
                }
                let e = failed.error;
                // A cancel that races the stream surfaces as ChannelClosed
                // (backend dropped `tx` mid-read). That is a clean interrupt,
                // not a failure — fold the partial instead of an error row.
                if request.cancel.is_cancelled() {
                    log::info!(
                        "ai_broker[{}]: stream cancelled mid-turn — folding partial ({} chars)",
                        request.plugin_id,
                        final_text.len()
                    );
                    break;
                }
                log::warn!(
                    "ai_broker[{}]: turn failed error_chars={}",
                    request.plugin_id,
                    e.to_string().chars().count()
                );
                failure = Some(match e {
                    TurnError::BackendError(be) => format!("backend error: {be}"),
                    TurnError::StreamError(s) => format!("stream error: {s}"),
                    TurnError::ChannelClosed => "stream closed before completion".to_string(),
                });
                break;
            }
            Ok(result) => {
                add_reported_tokens(&mut total_tokens_in, result.input_tokens);
                add_reported_tokens(&mut total_tokens_out, result.output_tokens);
                turn_cost.note(result.cost_usd, result.generation_id);

                // Cancelled while this round streamed: commit whatever text the
                // model produced and stop — do not dispatch tools or loop again.
                if request.cancel.is_cancelled() {
                    final_text = result.text;
                    log::info!(
                        "ai_broker[{}]: turn cancelled after stream — folding partial ({} chars)",
                        request.plugin_id,
                        final_text.len()
                    );
                    break;
                }

                if result.tool_calls.is_empty() {
                    // No tool calls — done.
                    final_text = result.text;
                    break;
                }

                // Append assistant tool-call message. Build tc_json while the
                // tool_calls vec is still intact, then consume it below.
                let tool_calls = result.tool_calls;
                let tc_json: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments
                            }
                        })
                    })
                    .collect();
                conv.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": tc_json
                }));

                // Dispatch each tool call and append tool result messages.
                let dispatcher = match &request.tool_dispatcher {
                    Some(d) => d,
                    None => {
                        log::warn!(
                            "ai_broker[{}]: model requested tool calls but no dispatcher available",
                            request.plugin_id
                        );
                        // Append error result for each call so the model can recover.
                        for tc in &tool_calls {
                            conv.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tc.id,
                                "content": "error: tool_dispatch_unavailable"
                            }));
                        }
                        continue;
                    }
                };

                // Consume tool_calls so we can move tc.arguments directly into
                // dispatch_call without cloning (sequential dispatch — parallel
                // would need threads + join, adding complexity for marginal gain
                // on typical 1-2 call batches).
                for (i, tc) in tool_calls.into_iter().enumerate() {
                    let call_id = format!("{}-{}", tc.id, i + 1);
                    log::debug!(
                        "ai_broker[{}]: dispatching tool '{}' call_id={call_id}",
                        request.plugin_id,
                        tc.name,
                    );
                    let tool_result = dispatcher.dispatch_call(call_id, &tc.name, tc.arguments);
                    let content = if let Some(out) = tool_result.output_json {
                        out
                    } else {
                        format!(
                            "error: {}",
                            tool_result.error.unwrap_or_else(|| "unknown".to_string())
                        )
                    };
                    conv.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": content
                    }));
                }
            }
        }
    }

    if turn_cost.rounds == 0 {
        // The provider accepted nothing, so there is nothing to record.
        if let Some(message) = failure {
            return AiBrokerResponse::err(message);
        }
    }

    // Write the ledger row before returning. The generation record appears
    // several seconds after the stream ends; waiting for it (or writing the
    // row on that background thread) drops the row when the host stops in
    // the gap. Stream `usage.cost` is the cost. The generation lookup only
    // fills a still-null cost afterwards and does not touch tokens.
    let lookup = turn_cost.lookup(&api_key);
    let cost_usd = match lookup {
        Some(_) => None,
        None => turn_cost.known(),
    };
    let wall_ms = Some(elapsed_ms(started));
    let tags = RunTags {
        client: request.client.clone(),
        kind: request.kind.unwrap_or(RunKind::Output),
    };
    log::info!(
        "ai_broker[{}]: recording ledger usage prompt={:?} completion={:?} cost_usd={cost_usd:?} client={:?} kind={} wall_ms={wall_ms:?}",
        request.plugin_id,
        total_tokens_in,
        total_tokens_out,
        tags.client,
        tags.kind.as_str(),
    );
    let row = LedgerRow::with_attribution(
        backend.name(),
        billing,
        Some(request.plugin_id.clone()),
        Some(model_id),
        total_tokens_in,
        total_tokens_out,
        cost_usd,
    )
    .tagged(tags, wall_ms);
    let row_ts = row.ts.clone();
    let recorded = reservation.record(row);
    let cost_cents = cost_cents(cost_usd);
    // Free function with no `PlexiApp`/router access and `pane_id: None`
    // already — no origin is resolvable here without a new ambient lookup.
    // Billing reads the ledger, so a later cost patch does not emit again.
    if failure.is_none() {
        event_log::emit_scoped(
            HostEvent::AgentTurn {
                pane_id: None,
                tokens_in: total_tokens_in.unwrap_or(0),
                tokens_out: total_tokens_out.unwrap_or(0),
                cost_cents,
                timestamp: event_log::now_timestamp(),
            },
            None,
        );
    }
    if let Some(gen_id) = lookup {
        let plugin_id = request.plugin_id.clone();
        log::info!(
            "ai_broker[{plugin_id}]: usage had no cost; generation lookup will fill row ts={row_ts} gen_id={gen_id}"
        );
        queue_generation_cost(
            reservation,
            plugin_id,
            row_ts,
            turn_cost.known(),
            gen_id,
            api_key,
        );
    }
    if let Err(error) = recorded {
        return refuse(
            &request.plugin_id,
            request.workspace_root.as_deref(),
            "accounting_failed",
            &format!(
                "this call's charge could not be recorded ({error}); AI calls are refused until the ledger accepts it"
            ),
        );
    }
    if let Some(message) = failure {
        return AiBrokerResponse::err(message);
    }
    AiBrokerResponse::ok(
        final_text,
        total_tokens_in.unwrap_or(0),
        total_tokens_out.unwrap_or(0),
    )
}

pub(super) fn queue_generation_cost(
    reservation: SpendReservation,
    plugin_id: String,
    row_ts: String,
    priced_usd: Option<f64>,
    gen_id: String,
    api_key: String,
) {
    let pending = PendingCost {
        reservation: Some(reservation),
        plugin_id,
        row_ts,
        priced_usd,
    };
    let result = std::thread::Builder::new()
        .name("plexi-ai-metrics".to_string())
        .spawn(move || {
            let metrics = fetch_generation_metrics(&gen_id, &api_key);
            pending.finish(&gen_id, metrics);
        });
    if let Err(error) = result {
        log::error!("ai_broker: failed to spawn generation cost lookup: {error}");
    }
}

/// A recorded row whose last cost is being looked up. The reservation holds
/// the call's budget until that cost is in the ledger or given up on; giving
/// up, by any route, still charges the rounds that were priced.
struct PendingCost {
    reservation: Option<SpendReservation>,
    plugin_id: String,
    row_ts: String,
    /// What the priced rounds add up to, `None` when there were none.
    priced_usd: Option<f64>,
}

impl PendingCost {
    fn finish(mut self, gen_id: &str, metrics: Option<GenerationMetrics>) {
        let plugin_id = &self.plugin_id;
        let Some(metrics) = metrics else {
            log::info!("ai_broker[{plugin_id}]: generation {gen_id} lookup failed");
            return;
        };
        let Some(cost) = metrics.cost_usd else {
            let tokens_usable = generation_metrics_usable(&metrics);
            log::info!(
                "ai_broker[{plugin_id}]: generation {gen_id} returned no cost (tokens_usable={tokens_usable})"
            );
            return;
        };
        log::info!(
            "ai_broker[{plugin_id}]: generation {gen_id} cost_usd={cost} cached={:?} reasoning={:?}",
            metrics.cached_tokens,
            metrics.reasoning_tokens,
        );
        self.settle(self.priced_usd.unwrap_or(0.0) + cost);
    }

    fn settle(&mut self, total: f64) {
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        let (plugin_id, row_ts) = (&self.plugin_id, &self.row_ts);
        match reservation.settle(row_ts, total) {
            Ok(()) => {
                log::info!("ai_broker[{plugin_id}]: settled cost_usd={total} on row ts={row_ts}")
            }
            Err(error) => log::info!(
                "ai_broker[{plugin_id}]: accounting_failed cost_usd={total} for row ts={row_ts}; AI calls are refused until the ledger accepts it: {error}"
            ),
        }
    }
}

impl Drop for PendingCost {
    fn drop(&mut self) {
        if self.reservation.is_none() {
            return;
        }
        match self.priced_usd {
            Some(priced_usd) => self.settle(priced_usd),
            None => log::info!(
                "ai_broker[{}]: row ts={} keeps an unknown cost",
                self.plugin_id,
                self.row_ts
            ),
        }
    }
}

/// Running USD cost across tool rounds.
#[derive(Default)]
struct TurnCost {
    /// What the rounds that reported a cost add up to.
    sum: f64,
    priced: u32,
    rounds: u32,
    /// The last round that reported no cost and can still be looked up. Never
    /// a priced round's id: its cost is already in `sum`.
    unpriced_generation: Option<String>,
}

impl TurnCost {
    fn note(&mut self, reported: Option<f64>, generation_id: Option<String>) {
        self.rounds += 1;
        match reported {
            Some(n) => {
                self.sum += n;
                self.priced += 1;
            }
            None => {
                self.unpriced_generation = generation_id
                    .filter(|id| !id.is_empty())
                    .or(self.unpriced_generation.take());
            }
        }
    }

    /// The generation to look up for a cost the stream did not carry. `None`
    /// when every round was priced, or nothing identifies the missing one, or
    /// there is no key to ask with.
    fn lookup(&self, api_key: &str) -> Option<String> {
        self.unpriced_generation
            .clone()
            .filter(|_| !api_key.is_empty())
    }

    /// The cost of the priced rounds, `None` when there were none. A reported
    /// zero is a real cost. With an unpriced round that cannot be looked up
    /// this is a lower bound: a known charge still counts against the caps.
    fn known(&self) -> Option<f64> {
        (self.priced > 0).then_some(self.sum)
    }
}

fn cost_cents(cost_usd: Option<f64>) -> u64 {
    cost_usd
        .map(|usd| (usd * 100.0).round().max(0.0) as u64)
        .unwrap_or(0)
}

/// Add a provider-reported count into a running total. `None` and `Some(0)`
/// leave the total unchanged, so a missing or zero reading stays unknown.
fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn add_reported_tokens(total: &mut Option<u32>, reported: Option<u32>) {
    if let Some(n) = reported.filter(|n| *n > 0) {
        *total = Some(total.unwrap_or(0).saturating_add(n));
    }
}

/// Hitting `max_tool_iterations` must never strand a half-finished turn on a
/// canned stub. Ask the model for one more, tool-free round that summarizes
/// what it completed and what remains, so the reply is a real handoff the
/// user can act on. Tools are omitted from this round so it cannot itself
/// loop — the model can only reply with text.
#[allow(clippy::too_many_arguments)]
fn summarize_progress_on_pause(
    backend: &dyn AiBackend,
    conv: &[serde_json::Value],
    system: &Arc<str>,
    max_tool_iterations: usize,
    plugin_id: &str,
    reasoning_effort: Option<ReasoningEffort>,
    cancel: &CancelToken,
    total_tokens_in: &mut Option<u32>,
    total_tokens_out: &mut Option<u32>,
    turn_cost: &mut TurnCost,
    on_delta: &mut dyn FnMut(turn_loop::TurnDelta<'_>),
) -> String {
    let fallback = || {
        format!(
            "Paused after {max_tool_iterations} tool calls without a final answer. \
             Ask me to continue to pick up where I left off."
        )
    };
    if cancel.is_cancelled() {
        return fallback();
    }

    let mut pause_messages = conv.to_vec();
    pause_messages.push(serde_json::json!({
        "role": "user",
        "content": "You've reached the maximum number of tool calls allowed for this turn. \
                    Do not call any more tools. Reply now with a concise summary of what you \
                    completed and what remains, so the user can ask you to continue in the next turn."
    }));
    let pause_request = AiBackendRequest {
        messages: pause_messages,
        system: Arc::clone(system),
        tools: Vec::<AiTool>::new().into(),
        reasoning_effort,
        cancel: cancel.clone(),
    };

    match turn_loop::run_turn(backend, pause_request, on_delta) {
        Ok(result) => {
            add_reported_tokens(total_tokens_in, result.input_tokens);
            add_reported_tokens(total_tokens_out, result.output_tokens);
            turn_cost.note(result.cost_usd, result.generation_id);
            if result.text.is_empty() {
                fallback()
            } else {
                result.text
            }
        }
        Err(failed) => {
            log::warn!(
                "ai_broker[{plugin_id}]: pause-summary turn failed: {} — falling back to canned message",
                failed.error
            );
            turn_cost.note(None, failed.generation_id);
            fallback()
        }
    }
}

/// A generation row with neither side above zero is not a real reading.
/// OpenRouter's record is eventually consistent and can appear as `0/0`
/// before token counts are filled in; accepting that row writes the ledger
/// as zero and never retries.
fn generation_metrics_usable(metrics: &GenerationMetrics) -> bool {
    metrics.prompt_tokens.is_some_and(|n| n > 0) || metrics.completion_tokens.is_some_and(|n| n > 0)
}

/// Fetch USD cost from the OpenRouter generation endpoint. Used only when
/// the stream response omitted `usage.cost`.
///
/// **Endpoint:** `GET {openrouter api root}/generation?id=<gen_id>`
/// (test builds can override the root used for both chat and generation lookup).
///
/// **Response shape:**
/// ```json
/// {"data":{"total_cost":"0.00492","tokens_prompt":24,"tokens_completion":29}}
/// ```
///
/// Eventual consistency: if the generation is not yet queryable, OpenRouter
/// returns 404 or a 200 with `data` absent/null. Three attempts: after 2s,
/// 5s, and 8s (15s total). Gemini models via OpenRouter are the slowest;
/// their records appear ~30s post-stream but well within the 35s plugin timeout.
/// If still unavailable after all attempts, logs a warning and returns `None`.
#[derive(Debug, Clone, Copy, Default)]
struct GenerationMetrics {
    cost_usd: Option<f64>,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    cached_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
}

fn fetch_generation_metrics(gen_id: &str, api_key: &str) -> Option<GenerationMetrics> {
    let url = crate::plexi_ai::backend::openrouter::openrouter_endpoint(&format!(
        "generation?id={gen_id}"
    ))
    .ok()?;

    let agent =
        crate::plexi_ai::backend::openrouter::credential_agent(std::time::Duration::from_secs(30));

    let try_fetch = |attempt: u32| -> Option<GenerationMetrics> {
        let result = agent
            .get(&url)
            .set("Authorization", &format!("Bearer {api_key}"))
            .call();

        let resp = match result {
            Ok(r) if crate::plexi_ai::backend::openrouter::refused_redirect(r.status(), &url) => {
                return None
            }
            Ok(r) => r,
            Err(ureq::Error::Status(status, _)) => {
                log::debug!(
                    "ai_broker: generation fetch attempt {attempt} returned {status} for gen_id={gen_id}"
                );
                return None;
            }
            Err(e) => {
                log::debug!(
                    "ai_broker: generation fetch attempt {attempt} failed for gen_id={gen_id}: {e}"
                );
                return None;
            }
        };

        let body_str = match resp.into_string() {
            Ok(s) => s,
            Err(e) => {
                log::debug!("ai_broker: generation response read error: {e}");
                return None;
            }
        };
        let body: serde_json::Value = match serde_json::from_str(&body_str) {
            Ok(v) => v,
            Err(e) => {
                log::debug!(
                    "ai_broker: generation response parse error: {e} body_bytes={}",
                    body_str.len()
                );
                return None;
            }
        };
        let data = match body.get("data") {
            Some(d) if !d.is_null() => d,
            _ => {
                log::debug!(
                    "ai_broker: generation response missing 'data' field body_bytes={}",
                    body_str.len()
                );
                return None;
            }
        };
        // OpenRouter returns total_cost as a float for most models but as a
        // quoted string for some (e.g. "0.00492"). Try numeric first.
        let total_cost = &data["total_cost"];
        let cost_usd = total_cost
            .as_f64()
            .or_else(|| total_cost.as_str().and_then(|s| s.parse::<f64>().ok()));
        let as_u32 = |v: &serde_json::Value| -> Option<u32> {
            v.as_u64()
                .or_else(|| {
                    v.as_f64()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .map(|n| n as u64)
                })
                .and_then(|n| u32::try_from(n).ok())
        };
        let prompt_tokens = as_u32(&data["tokens_prompt"]);
        let completion_tokens = as_u32(&data["tokens_completion"]);
        let cached_tokens = data["native_tokens_cached"]
            .as_u64()
            .or_else(|| data["tokens_cached"].as_u64())
            .map(|n| n as u32);
        let reasoning_tokens = data["native_tokens_reasoning"]
            .as_u64()
            .or_else(|| data["reasoning_tokens"].as_u64())
            .map(|n| n as u32);
        Some(GenerationMetrics {
            cost_usd,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            reasoning_tokens,
        })
    };

    // OpenRouter has eventual consistency — the generation record may not be
    // queryable immediately after the stream completes. Gemini models via
    // OpenRouter are especially slow: manually confirmed at ~30s. Use three
    // attempts: wait 2s, wait 5s, wait 8s (15s total sleep, well within
    // the 35s plugin timeout). A 200 whose token counts are still 0 is treated
    // as "not ready" and retried; the stream's own usage is the fallback.
    let mut last_without_tokens: Option<GenerationMetrics> = None;
    for (attempt, delay_secs) in [(1u32, 2u64), (2, 5), (3, 8)] {
        std::thread::sleep(std::time::Duration::from_secs(delay_secs));
        if let Some(metrics) = try_fetch(attempt) {
            if generation_metrics_usable(&metrics) {
                return Some(metrics);
            }
            log::debug!("ai_broker: generation {gen_id} attempt {attempt} has no token counts yet");
            last_without_tokens = Some(metrics);
        }
    }

    if last_without_tokens.is_some() {
        log::info!(
            "ai_broker: generation {gen_id} never reported token counts; stream usage will be recorded"
        );
        return last_without_tokens;
    }

    log::warn!(
        "ai_broker: generation metrics unavailable for gen_id={gen_id} — cost/tokens fallback unavailable"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AiConfig;
    use crate::plexi_ai::ledger;
    use std::sync::{Arc, Mutex};

    /// The lookup for a folder the person approved.
    #[cfg(target_os = "macos")]
    fn resolve_openrouter_api_key_from_store(
        api_key_env: &str,
        workspace_root: Option<&std::path::Path>,
        process_env: Option<&str>,
        store: &dyn crate::workspace::secrets::NonDestructiveStore,
    ) -> Result<Option<String>, String> {
        resolve_typed(api_key_env, workspace_root, process_env, store)
            .map(|key| key.map(|key| key.value))
            .map_err(|e| e.to_string())
    }

    #[cfg(target_os = "macos")]
    fn resolve_typed(
        api_key_env: &str,
        workspace_root: Option<&std::path::Path>,
        process_env: Option<&str>,
        store: &dyn crate::workspace::secrets::NonDestructiveStore,
    ) -> Result<Option<super::OpenRouterKey>, ApiKeyError> {
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        if let Some((root, cfg)) = workspace_root.and_then(|root| {
            let cfg = crate::workspace::secrets::WorkspaceConfig::load(root).ok()??;
            Some((root, cfg))
        }) {
            monitor.allow_secret_folder_for_test(root, &cfg.id);
        }
        super::resolve_openrouter_api_key_from_store(
            &monitor,
            api_key_env,
            workspace_root,
            process_env,
            store,
        )
    }

    /// Test broker: records every request and returns a canned response.
    pub struct CannedBroker {
        pub seen: Arc<Mutex<Vec<AiBrokerRequest>>>,
        pub response: AiBrokerResponse,
    }

    impl CannedBroker {
        pub fn ok(content: &str) -> Self {
            Self {
                seen: Arc::new(Mutex::new(Vec::new())),
                response: AiBrokerResponse::ok(content.to_string(), 7, 3),
            }
        }
    }

    impl AiBroker for CannedBroker {
        fn dispatch(
            &self,
            request: AiBrokerRequest,
            _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
        ) -> AiBrokerResponse {
            self.seen.lock().unwrap().push(request);
            self.response.clone()
        }
    }

    fn request_for(agent: Option<&str>) -> AiBrokerRequest {
        AiBrokerRequest {
            plugin_id: "test".to_string(),
            caller: spend::Caller::Plugin,
            agent: agent.map(str::to_string),
            reasoning_effort: None,
            system: String::new(),
            messages: Vec::new(),
            tools: vec![],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel: CancelToken::new(),
            max_tool_iterations: None,
            client: None,
            kind: None,
        }
    }

    #[test]
    fn broker_refuses_unknown_command_and_missing_default_entries_before_spending() {
        let entries = AgentEntries::from_toml(
            "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"m\"\nthinking = \"low\"\n[agents.claude]\ncommand = \"claude\"\n",
        );
        let broker = LiveAiBroker::with_agents(Some(AiConfig::default()), entries);
        let error = |agent| {
            broker
                .dispatch(request_for(agent), &mut |_| {})
                .error
                .unwrap()
        };
        assert!(
            error(Some("nope")).contains("no [agents.nope] entry"),
            "{}",
            error(Some("nope"))
        );
        assert!(error(Some("claude")).contains("[agents.claude] is a command entry"));
        let empty = LiveAiBroker::with_agents(Some(AiConfig::default()), AgentEntries::default());
        let missing = empty
            .dispatch(request_for(None), &mut |_| {})
            .error
            .unwrap();
        assert!(
            missing.starts_with("agent_entry_invalid: no [agents.default] entry"),
            "{missing}"
        );
        // The plugin's error carries the paste-ready entry and the file.
        assert!(
            missing.ends_with(&format!(
                "{}; none are configured. Add this to it:\n{}",
                crate::config::config_path().display(),
                crate::config::agent_snippet(crate::config::DEFAULT_AGENT_ENTRY)
            )),
            "{missing}"
        );
    }

    /// Stint 2119: plugin AI on an `openai-compatible` entry reaches its
    /// `base_url` with no key, and a provider only Pi can reach is refused by
    /// name instead of falling back to OpenRouter.
    #[test]
    fn broker_routes_openai_compatible_entries_to_their_base_url_without_a_key() {
        use std::io::{BufRead, BufReader, Read, Write};
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let upstream = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base_url = format!("http://{}/gateway/v1", upstream.local_addr().unwrap());
        let provider = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut bytes = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                assert!(!lower.starts_with("authorization:"), "{line}");
                if let Some(value) = lower.strip_prefix("content-length:") {
                    bytes = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; bytes];
            reader.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let chunk = r#"{"choices":[{"delta":{"content":"local hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#;
            let reply = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            (request_line, body)
        });
        let entries = AgentEntries::from_toml(&format!(
            "[agents.default]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"qwen2.5-coder:7b\"\nthinking = \"low\"\nbase_url = \"{base_url}\"\n\
             [agents.pi-own]\nharness = \"pi\"\nprovider = \"anthropic\"\nmodel = \"big\"\nthinking = \"low\"\n"
        ));
        let broker = LiveAiBroker::with_agents(Some(AiConfig::default()), entries);
        let request = |agent: Option<&str>| AiBrokerRequest {
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            ..request_for(agent)
        };
        let refused = broker.dispatch(request(Some("pi-own")), &mut |_| {});
        let error = refused.error.unwrap();
        assert!(
            error.starts_with("agent_entry_invalid: provider \"anthropic\""),
            "{error}"
        );

        let response = broker.dispatch(request(None), &mut |_| {});
        assert_eq!(response.error, None);
        assert_eq!(response.content.as_deref(), Some("local hello"));
        let (request_line, body) = provider.join().unwrap();
        assert!(
            request_line.starts_with("POST /gateway/v1/chat/completions "),
            "{request_line}"
        );
        assert_eq!(body["model"], "qwen2.5-coder:7b");
        assert!(
            body.get("usage").is_none() && body.get("reasoning").is_none(),
            "{body}"
        );
        let rows = std::fs::read_to_string(super::super::ledger::ledger_path()).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(row["backend"], "openai-compatible", "{row}");
        assert_eq!(row["model"], "qwen2.5-coder:7b");
    }

    #[test]
    fn configured_thinking_levels_keep_their_wire_meaning() {
        assert_eq!(ReasoningEffort::parse("off").unwrap(), ReasoningEffort::Off);
        assert_eq!(
            ReasoningEffort::parse("minimal").unwrap().label(),
            "minimal"
        );
        assert_eq!(ReasoningEffort::parse("xhigh").unwrap().label(), "xhigh");
    }

    #[test]
    fn broker_accepts_structured_messages_after_widening() {
        // Multi-turn conversations flow as `Vec<AiMessage>` through the broker
        // (PGAP wire format). This test pins the contract: `AiBrokerRequest`
        // accepts the structured form unchanged.
        let broker = CannedBroker::ok("response");
        let messages = vec![
            AiMessage {
                role: "user".to_string(),
                content: "first".to_string(),
            },
            AiMessage {
                role: "assistant".to_string(),
                content: "ok".to_string(),
            },
            AiMessage {
                role: "user".to_string(),
                content: "second".to_string(),
            },
        ];
        let resp = broker.dispatch(
            AiBrokerRequest {
                plugin_id: "test".to_string(),
                caller: spend::Caller::Plugin,
                agent: None,
                reasoning_effort: None,
                system: "be helpful".to_string(),
                messages: messages.clone(),
                tools: vec![],
                workspace_root: None,
                open_panes: Arc::new(Vec::new()),
                tool_dispatcher: None,
                cancel: CancelToken::new(),
                max_tool_iterations: None,
                client: None,
                kind: None,
            },
            &mut |_| {},
        );
        assert_eq!(resp.content.as_deref(), Some("response"));
        let seen = broker.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "broker should have seen exactly one request");
        assert_eq!(
            seen[0].messages, messages,
            "messages must round-trip unchanged"
        );
        assert_eq!(seen[0].system, "be helpful");
    }

    #[test]
    fn test_channel_env_key_is_used_only_on_pr_channels() {
        let present = |name: &str| {
            assert_eq!(name, TEST_CHANNEL_API_KEY_ENV);
            Some("stub-value".to_string())
        };

        assert_eq!(
            test_channel_api_key_if(true, present).as_deref(),
            Some("stub-value"),
            "a verified pr-<N> build must take the key from the env escape hatch"
        );

        for production in [None, Some("alpha"), Some("beta"), Some("main")] {
            assert!(
                test_channel_api_key(production, present).is_none(),
                "production channel {production:?} must never read {TEST_CHANNEL_API_KEY_ENV}"
            );
        }

        for forged in ["pr-1", "pr-", "pr-evil", "pr-12a", "PR-1"] {
            assert!(
                test_channel_api_key(Some(forged), present).is_none(),
                "a normal build renamed to '{forged}' must not qualify as a test channel"
            );
        }
    }

    #[test]
    fn test_channel_env_key_falls_through_when_unset_or_empty() {
        assert!(
            test_channel_api_key_if(true, |_| None).is_none(),
            "unset env var must fall through to the Keychain path"
        );
        assert!(
            test_channel_api_key_if(true, |_| Some(String::new())).is_none(),
            "empty env var must fall through to the Keychain path"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_resolves_from_workspace_before_global_or_env() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let env_name = "OPENROUTER_API_KEY";

        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        write_secret_workspace(ws_a.path(), "ws-a");
        write_secret_workspace(ws_b.path(), "ws-b");

        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-a:OPENROUTER_API_KEY", "sk-workspace-a")
            .unwrap();
        store
            .set("plexi:ws-b:OPENROUTER_API_KEY", "sk-workspace-b")
            .unwrap();
        store
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();

        // Even with a process-env value present, an explicit workspace route wins.
        let a = resolve_openrouter_api_key_from_store(
            env_name,
            Some(ws_a.path()),
            Some("sk-env"),
            &store,
        )
        .expect("workspace A lookup")
        .expect("workspace A key");
        let b = resolve_openrouter_api_key_from_store(
            env_name,
            Some(ws_b.path()),
            Some("sk-env"),
            &store,
        )
        .expect("workspace B lookup")
        .expect("workspace B key");

        assert_eq!(a, "sk-workspace-a");
        assert_eq!(b, "sk-workspace-b");
    }

    /// Stint 1878: an unapproved folder's policy and values are not used.
    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_is_not_read_from_an_unapproved_folder() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};
        let ws = tempfile::tempdir().unwrap();
        write_secret_workspace(ws.path(), "ws-unapproved");
        let backing = InMemoryKeychain::new();
        backing
            .set("plexi:ws-unapproved:OPENROUTER_API_KEY", "sk-workspace")
            .unwrap();
        backing
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();
        let store = CountingStore::new(&backing);
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        let error = || {
            super::resolve_openrouter_api_key_from_store(
                &monitor,
                "OPENROUTER_API_KEY",
                Some(ws.path()),
                None,
                &store,
            )
            .expect_err("held")
            .to_string()
        };
        let waiting = error();
        assert!(waiting.contains("held back"), "{waiting}");
        assert!(waiting.contains("Needs you"), "{waiting}");
        assert!(store.calls.lock().unwrap().is_empty(), "no value was read");
        let pending = monitor.host_records().pending();
        assert_eq!(pending.len(), 1);

        // After a Deny nothing is filed, so the error points at what asks again.
        monitor
            .approve_pending(
                &pending[0].pending_request_id,
                crate::broker::gate::ApprovalChoice::Deny,
            )
            .unwrap();
        let denied = error();
        assert!(!denied.contains("Needs you"), "{denied}");
        assert!(denied.contains("open Secrets in that folder"), "{denied}");
        assert!(monitor.host_records().pending().is_empty());
        assert!(store.calls.lock().unwrap().is_empty(), "no value was read");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_prefers_process_env_over_keychain() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let store = InMemoryKeychain::new();
        store
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();

        // env set → env wins over the keychain fallback (no keychain prompt).
        let resolved = resolve_openrouter_api_key_from_store(
            "OPENROUTER_API_KEY",
            None,
            Some("sk-env"),
            &store,
        )
        .expect("env lookup")
        .expect("env key");
        assert_eq!(resolved, "sk-env");

        // env absent → falls through to the keychain global secret.
        let fallback =
            resolve_openrouter_api_key_from_store("OPENROUTER_API_KEY", None, None, &store)
                .expect("keychain lookup")
                .expect("keychain key");
        assert_eq!(fallback, "sk-global");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_falls_back_to_legacy_global_secret() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let store = InMemoryKeychain::new();
        store
            .set("plexi:user:openrouter-api-key", "sk-legacy")
            .unwrap();

        let resolved =
            resolve_openrouter_api_key_from_store("OPENROUTER_API_KEY", None, None, &store)
                .expect("global lookup")
                .expect("legacy global key");

        assert_eq!(resolved, "sk-legacy");
    }

    /// Wraps a [`crate::workspace::secrets::NonDestructiveStore`] and counts
    /// `get` calls per account, so a resolution can assert it read each
    /// Keychain item at most once — a second read of the same account is a
    /// second ACL prompt for what the user experiences as one credential.
    #[cfg(target_os = "macos")]
    struct CountingStore<'a> {
        inner: &'a dyn crate::workspace::secrets::NonDestructiveStore,
        calls: std::sync::Mutex<std::collections::HashMap<String, u32>>,
    }

    #[cfg(target_os = "macos")]
    impl<'a> CountingStore<'a> {
        fn new(inner: &'a dyn crate::workspace::secrets::NonDestructiveStore) -> Self {
            Self {
                inner,
                calls: std::sync::Mutex::new(std::collections::HashMap::new()),
            }
        }

        fn get_calls(&self, account: &str) -> u32 {
            self.calls
                .lock()
                .unwrap()
                .get(account)
                .copied()
                .unwrap_or(0)
        }
    }

    #[cfg(target_os = "macos")]
    impl<'a> crate::workspace::secrets::NonDestructiveStore for CountingStore<'a> {
        fn get(
            &self,
            account: &str,
        ) -> Result<Option<zeroize::Zeroizing<String>>, crate::workspace::secrets::SecretError>
        {
            *self
                .calls
                .lock()
                .unwrap()
                .entry(account.to_string())
                .or_insert(0) += 1;
            self.inner.get(account)
        }

        fn add_new(
            &self,
            account: &str,
            value: &str,
        ) -> Result<(), crate::workspace::secrets::SecretError> {
            self.inner.add_new(account, value)
        }

        fn delete_if_value(
            &self,
            account: &str,
            expected: &str,
        ) -> Result<(), crate::workspace::secrets::SecretError> {
            self.inner.delete_if_value(account, expected)
        }

        fn list_with_prefix(&self, prefix: &str) -> Vec<String> {
            self.inner.list_with_prefix(prefix)
        }

        fn scan_accounts(&self) -> Result<Vec<String>, crate::workspace::secrets::SecretError> {
            self.inner.scan_accounts()
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_reads_the_user_scope_account_at_most_once() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let ws = tempfile::tempdir().unwrap();
        write_secret_workspace(ws.path(), "ws-count");

        let backing = InMemoryKeychain::new();
        backing
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();
        let store = CountingStore::new(&backing);

        let resolved = resolve_openrouter_api_key_from_store(
            "OPENROUTER_API_KEY",
            Some(ws.path()),
            None,
            &store,
        )
        .expect("keychain lookup")
        .expect("keychain key");

        assert_eq!(resolved, "sk-global");
        assert_eq!(
            store.get_calls("plexi:user:OPENROUTER_API_KEY"),
            1,
            "the same Keychain item must be read at most once per resolution — \
             every extra read is another ACL prompt for one credential"
        );
    }

    /// A refused item is a stored key this binary may not read: it must stop
    /// resolution with its own error, read no other name, and never become
    /// `api_key_missing` (which tells the person to set a key they already set).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_openrouter_key_is_unreadable_not_missing() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let refused = "plexi:user:OPENROUTER_API_KEY";
        let backing = InMemoryKeychain::refusing(refused);
        backing
            .set("plexi:user:openrouter-api-key", "sk-other-name")
            .unwrap();
        let store = CountingStore::new(&backing);
        let error = resolve_typed("OPENROUTER_API_KEY", None, None, &store).unwrap_err();
        let ApiKeyError::Unreadable(message) = &error else {
            panic!("a keychain refusal must not read as missing: {error:?}");
        };
        assert!(message.starts_with("secret_unreadable:"), "{message}");
        assert!(message.contains(refused), "{message}");
        assert!(message.contains("/test/login.keychain-db"), "{message}");
        assert!(!message.contains("api_key_missing"), "{message}");
        assert_eq!(store.get_calls("plexi:user:openrouter-api-key"), 0);

        let ws = tempfile::tempdir().unwrap();
        write_secret_workspace(ws.path(), "ws-refused");
        let routed = resolve_typed("OPENROUTER_API_KEY", Some(ws.path()), None, &store);
        assert!(
            matches!(routed, Err(ApiKeyError::Unreadable(_))),
            "the workspace resolver's user-scope read must keep the refusal: {routed:?}"
        );

        let bare = tempfile::tempdir().unwrap();
        let monitor = crate::broker::gate::PermissionMonitor::ephemeral();
        let pi = resolve_pi_key_from_store(&monitor, bare.path(), &backing);
        assert!(matches!(pi, Err(ApiKeyError::Unreadable(_))), "{pi:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_honors_workspace_fallback_false() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let env_name = "OPENROUTER_API_KEY";

        let ws = tempfile::tempdir().unwrap();
        let dir = ws.path().join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.toml"), "id = \"ws-no-fallback\"\n").unwrap();
        std::fs::write(dir.join("secrets.toml"), "fallback = false\n").unwrap();

        let store = InMemoryKeychain::new();
        store
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();

        let store_err =
            resolve_openrouter_api_key_from_store(env_name, Some(ws.path()), None, &store)
                .expect_err("fallback=false must block global keychain fallback");

        assert!(store_err.contains("blocked by workspace secret policy"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_does_not_bypass_missing_explicit_route() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let ws = tempfile::tempdir().unwrap();
        let dir = ws.path().join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.toml"), "id = \"ws-route\"\n").unwrap();
        std::fs::write(
            dir.join("secrets.toml"),
            "fallback = true\n\n[default]\nOPENROUTER_API_KEY = \"openrouter_team\"\n",
        )
        .unwrap();

        let store = InMemoryKeychain::new();
        store
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();

        let err = resolve_openrouter_api_key_from_store(
            "OPENROUTER_API_KEY",
            Some(ws.path()),
            None,
            &store,
        )
        .expect_err("missing explicit route must block global fallback");

        assert!(err.contains("missing from workspace secret policy"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn openrouter_key_fails_closed_when_workspace_policy_is_invalid() {
        use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

        let ws = tempfile::tempdir().unwrap();
        let dir = ws.path().join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.toml"), "id = \"ws-invalid\"\n").unwrap();
        std::fs::write(
            dir.join("secrets.toml"),
            "[default]\nOPENROUTER_API_KEY = \"x\"\n",
        )
        .unwrap();

        let store = InMemoryKeychain::new();
        store
            .set("plexi:user:OPENROUTER_API_KEY", "sk-global")
            .unwrap();

        let err = resolve_openrouter_api_key_from_store(
            "OPENROUTER_API_KEY",
            Some(ws.path()),
            None,
            &store,
        )
        .expect_err("invalid workspace policy must block global fallback");

        assert!(err.contains("workspace secret policy could not load"));
    }

    #[cfg(target_os = "macos")]
    fn write_secret_workspace(root: &std::path::Path, workspace_id: &str) {
        let dir = root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("workspace.toml"),
            format!("id = \"{workspace_id}\"\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("secrets.toml"),
            "fallback = true\n\n[terminal.env]\ninject = [\"OPENROUTER_API_KEY\"]\n",
        )
        .unwrap();
    }

    #[test]
    fn live_broker_errors_when_ai_config_missing() {
        let broker = LiveAiBroker::new(None);
        let resp = broker.dispatch(
            AiBrokerRequest {
                plugin_id: "test".to_string(),
                caller: spend::Caller::Plugin,
                agent: None,
                reasoning_effort: None,
                system: String::new(),
                messages: vec![AiMessage {
                    role: "user".to_string(),
                    content: "hi".to_string(),
                }],
                tools: vec![],
                workspace_root: None,
                open_panes: Arc::new(Vec::new()),
                tool_dispatcher: None,
                cancel: CancelToken::new(),
                max_tool_iterations: None,
                client: None,
                kind: None,
            },
            &mut |_| {},
        );
        assert!(resp.error.is_some());
        assert!(
            resp.error
                .as_deref()
                .unwrap_or("")
                .contains("ai_config_missing"),
            "missing config error must surface the ai_config_missing tag"
        );
    }

    /// Stint 1312: while only an old-name ledger exists, spend cannot be
    /// recorded, so the broker refuses with its own code, never as a budget
    /// overrun, and leaves the ledger untouched.
    #[test]
    fn live_broker_refuses_with_ledger_unavailable_while_an_old_name_ledger_exists() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let old = profile.path().join("agent-ledger.jsonl");
        let original = "{\"ts\":\"2026-09-01T00:00:00Z\",\"cost_usd\":0.5}\n";
        std::fs::write(&old, original).unwrap();
        let broker = LiveAiBroker::new(Some(AiConfig::default()));
        let resp = broker.dispatch(
            AiBrokerRequest {
                plugin_id: "test".to_string(),
                caller: spend::Caller::Plugin,
                agent: None,
                reasoning_effort: None,
                system: String::new(),
                messages: vec![AiMessage {
                    role: "user".to_string(),
                    content: "hi".to_string(),
                }],
                tools: vec![],
                workspace_root: None,
                open_panes: Arc::new(Vec::new()),
                tool_dispatcher: None,
                cancel: CancelToken::new(),
                max_tool_iterations: None,
                client: None,
                kind: None,
            },
            &mut |_| {},
        );
        let error = resp.error.expect("the request must be refused");
        assert!(error.starts_with("ledger_unavailable: "), "{error}");
        assert!(!error.contains("budget_exceeded"), "{error}");
        assert!(error.contains("Rename it to"), "{error}");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), original);
        assert!(!profile.path().join("ai-ledger.jsonl").exists());
    }

    /// Verify the tool loop: a backend that returns one tool call on the first
    /// turn and a text reply on the second. Confirms that `system` and `tools`
    /// are consistent across iterations (pointer-equality for Arc fields) and
    /// that the broker accumulates token counts and conversation history
    /// correctly across both turns.
    #[test]
    fn tool_loop_builds_conversation_correctly() {
        use crate::plexi_ai::backend::{
            AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
        };
        use plexi_protocol::AiTool;
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        /// Backend that returns a tool call on turn 1, final text on turn 2.
        /// Clones the Arc itself (not raw pointers) from each invocation so the
        /// test can compare allocations with `Arc::ptr_eq` after the call.
        struct ToolThenTextBackend {
            calls: Arc<Mutex<u32>>,
            seen_systems: Arc<Mutex<Vec<Arc<str>>>>,
            seen_tools: Arc<Mutex<Vec<Arc<[AiTool]>>>>,
        }

        impl AiBackend for ToolThenTextBackend {
            fn name(&self) -> &str {
                "tool-then-text"
            }

            fn stream_to_channel(
                &self,
                req: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                let call_num = {
                    let mut c = self.calls.lock().unwrap();
                    *c += 1;
                    *c
                };
                // Clone the Arc itself so we can check pointer identity later.
                self.seen_systems
                    .lock()
                    .unwrap()
                    .push(Arc::clone(&req.system));
                self.seen_tools.lock().unwrap().push(Arc::clone(&req.tools));

                assert_eq!(&*req.system, "sys");
                assert_eq!(req.tools.len(), 1);
                assert_eq!(req.tools[0].name, "echo");

                if call_num == 1 {
                    let _ = tx.send(StreamEvent::ToolCalls(vec![RawToolCall {
                        id: "c1".to_string(),
                        name: "echo".to_string(),
                        arguments: "{\"msg\":\"hello\"}".to_string(),
                    }]));
                    let _ = tx.send(StreamEvent::Done {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cost_usd: None,
                        generation_id: None,
                    });
                } else {
                    let _ = tx.send(StreamEvent::Text("final answer".to_string()));
                    let _ = tx.send(StreamEvent::Done {
                        input_tokens: Some(20),
                        output_tokens: Some(8),
                        cost_usd: None,
                        generation_id: None,
                    });
                }
                Ok(())
            }
        }

        let seen_systems: Arc<Mutex<Vec<Arc<str>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_tools: Arc<Mutex<Vec<Arc<[AiTool]>>>> = Arc::new(Mutex::new(Vec::new()));
        let backend = ToolThenTextBackend {
            calls: Arc::new(Mutex::new(0)),
            seen_systems: Arc::clone(&seen_systems),
            seen_tools: Arc::clone(&seen_tools),
        };

        let tool = AiTool {
            name: "echo".to_string(),
            description: "echoes back".to_string(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: None,
            read_only: false,
        };
        // No dispatcher: the broker appends an error tool result and continues to
        // the next iteration, where the backend returns the final text.
        let request = AiBrokerRequest {
            plugin_id: "test".to_string(),
            caller: spend::Caller::Plugin,
            agent: None,
            reasoning_effort: None,
            system: "sys".to_string(),
            messages: vec![plexi_protocol::AiMessage {
                role: "user".to_string(),
                content: "go".to_string(),
            }],
            tools: vec![tool],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel: CancelToken::new(),
            max_tool_iterations: None,
            client: None,
            kind: None,
        };

        let billing = crate::plexi_ai::backend::BillingModel::Subscription;
        let resp = run_turn_and_respond(
            request,
            &backend,
            billing,
            "test-model".to_string(),
            String::new(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );
        assert!(
            resp.content.is_some(),
            "broker must return final text after tool round-trip"
        );
        assert_eq!(resp.content.as_deref(), Some("final answer"));
        assert_eq!(
            resp.tokens_in, 30,
            "token counts must accumulate across iterations"
        );
        assert_eq!(resp.tokens_out, 13);

        // Both iterations must have received the same Arc allocation — no deep copy.
        let ss = seen_systems.lock().unwrap();
        assert_eq!(ss.len(), 2, "backend must be called exactly twice");
        assert!(
            Arc::ptr_eq(&ss[0], &ss[1]),
            "system Arc must be the same allocation on both iterations"
        );
        let st = seen_tools.lock().unwrap();
        assert!(
            Arc::ptr_eq(&st[0], &st[1]),
            "tools Arc must be the same allocation on both iterations"
        );
    }

    #[test]
    fn dispatch_permit_model_sees_only_outcome_unknown_on_audit_failure() {
        use crate::broker::gate::{fingerprint_args, PermissionMonitor};
        use crate::broker::principal::Principal;
        use crate::broker::{
            ActorScope, Decision, ExactBinding, GrantDuration, GrantRecord, GrantSource,
            ResourceScope, TargetType,
        };
        use crate::plexi_ai::backend::{
            AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
        };
        use crate::plexi_ai::tool_dispatch::{DispatchScope, ToolCallResult, ToolDispatcher};
        use std::sync::{mpsc, Mutex};

        #[derive(Default)]
        struct RecordingModel(Mutex<Option<serde_json::Value>>);

        impl AiBackend for RecordingModel {
            fn name(&self) -> &str {
                "recording-model"
            }

            fn stream_to_channel(
                &self,
                request: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                match request
                    .messages
                    .iter()
                    .find(|message| message["role"] == "tool")
                {
                    None => tx
                        .send(StreamEvent::ToolCalls(vec![RawToolCall {
                            id: "audit-proof".into(),
                            name: "probe.audit".into(),
                            arguments: "{}".into(),
                        }]))
                        .unwrap(),
                    Some(message) => {
                        *self.0.lock().unwrap() = Some(message.clone());
                        tx.send(StreamEvent::Text("done".into())).unwrap();
                    }
                }
                tx.send(StreamEvent::Done {
                    input_tokens: None,
                    output_tokens: None,
                    cost_usd: None,
                    generation_id: None,
                })
                .unwrap();
                Ok(())
            }
        }

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let monitor = PermissionMonitor::ephemeral();
        let principal = Principal::agent("agent:model-audit-test").unwrap();
        let workspace = profile.path().join("workspace");
        let scope = DispatchScope::new(0, principal.clone(), workspace.clone(), 901_747);
        monitor.seed_grants_for_test(
            [GrantRecord::from_binding(
                &ExactBinding {
                    agent_run: None,
                    actor: principal.into(),
                    actor_scope: ActorScope::User,
                    trust_origin: "host".into(),
                    workspace_root: workspace,
                    target_type: TargetType::HostTool,
                    target_id: "probe.audit".into(),
                    resource_scope: ResourceScope::Workspace,
                    resource_id: None,
                    args_fingerprint: fingerprint_args("{}").unwrap(),
                    session_id: Some(monitor.session_id().into()),
                    package_id: "host".into(),
                    instance_id: Some(0),
                    context_id: Some(scope.context_id),
                    call_id: String::new(),
                    operation_id: String::new(),
                },
                Decision::Allow,
                GrantDuration::Once,
                GrantSource::Session,
                "model-outcome-audit",
            )],
            TestGrantSeed::Live,
        );
        let mut dispatcher = ToolDispatcher::from_registry(scope, Arc::clone(&monitor));
        dispatcher.add_host_tools(
            vec![plexi_protocol::AiTool {
                name: "probe.audit".into(),
                description: "return a sentinel before the audit write".into(),
                input_schema: serde_json::json!({"type":"object"}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: None,
                read_only: false,
            }],
            Arc::new(move |_, _| {
                monitor.fail_audit(true);
                ToolCallResult::ok(r#"{"PRIVATE_MODEL_OUTPUT":true}"#)
            }),
        );
        let model = RecordingModel::default();
        let response = run_turn_and_respond(
            AiBrokerRequest {
                plugin_id: "model-outcome-audit".into(),
                caller: spend::Caller::HostTurn,
                agent: None,
                reasoning_effort: None,
                system: "# no-host-context".into(),
                messages: vec![],
                tools: vec![],
                workspace_root: None,
                open_panes: Arc::new(vec![]),
                tool_dispatcher: Some(Arc::new(dispatcher)),
                cancel: CancelToken::new(),
                max_tool_iterations: Some(2),
                client: None,
                kind: None,
            },
            &model,
            BillingModel::Subscription,
            "test-model".into(),
            String::new(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );
        assert_eq!(response.content.as_deref(), Some("done"));
        let message = model
            .0
            .into_inner()
            .unwrap()
            .expect("model received a tool message");
        let content = message["content"].as_str().unwrap();
        assert!(content.contains("outcome_unknown"), "{content}");
        assert!(!content.contains("PRIVATE_MODEL_OUTPUT"), "{content}");
    }

    /// Hitting `max_tool_iterations` must never truncate the turn on a bare
    /// canned stub — the broker asks the model for one more, tool-free round
    /// and uses that reply. A backend that always requests a tool call when
    /// given tools, but returns real summary text once the round is called
    /// with an empty tool list (the pause round), pins this contract. Also
    /// verifies `max_tool_iterations` overrides the default cap.
    #[test]
    fn tool_loop_pauses_gracefully_after_max_iterations() {
        use crate::plexi_ai::backend::{
            AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
        };
        use plexi_protocol::AiTool;
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        struct NeverConvergesBackend {
            calls: Arc<Mutex<u32>>,
        }

        impl AiBackend for NeverConvergesBackend {
            fn name(&self) -> &str {
                "never-converges"
            }

            fn stream_to_channel(
                &self,
                req: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                *self.calls.lock().unwrap() += 1;
                if req.tools.is_empty() {
                    // The pause round: tools omitted, so the model must reply
                    // with text instead of looping forever.
                    let _ = tx.send(StreamEvent::Text("done: file A, remaining: file B".into()));
                } else {
                    let _ = tx.send(StreamEvent::ToolCalls(vec![RawToolCall {
                        id: "c".to_string(),
                        name: "echo".to_string(),
                        arguments: "{}".to_string(),
                    }]));
                }
                let _ = tx.send(StreamEvent::Done {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    generation_id: None,
                    cost_usd: None,
                });
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(0u32));
        let backend = NeverConvergesBackend {
            calls: Arc::clone(&calls),
        };
        let tool = AiTool {
            name: "echo".to_string(),
            description: "echoes back".to_string(),
            input_schema: serde_json::json!({"type":"object"}),
            output_schema: serde_json::json!({"type":"object"}),
            timeout_ms: None,
            read_only: false,
        };
        let request = AiBrokerRequest {
            plugin_id: "test".to_string(),
            caller: spend::Caller::Plugin,
            agent: None,
            reasoning_effort: None,
            system: "sys".to_string(),
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "build me a plugin".to_string(),
            }],
            tools: vec![tool],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel: CancelToken::new(),
            max_tool_iterations: Some(2),
            client: None,
            kind: None,
        };

        let resp = run_turn_and_respond(
            request,
            &backend,
            BillingModel::Subscription,
            "test-model".to_string(),
            String::new(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );

        assert!(resp.error.is_none(), "a paused turn is not an error");
        assert_eq!(
            resp.content.as_deref(),
            Some("done: file A, remaining: file B"),
            "the pause round's real reply must be used, not a canned stub"
        );
        // 2 tool-forcing rounds (iterations 0 and 1) + 1 pause round with no tools.
        assert_eq!(
            *calls.lock().unwrap(),
            3,
            "must stop at the overridden cap, not the 30-iteration default"
        );
    }

    /// A pre-tripped cancel token must short-circuit the tool loop before the
    /// backend is ever called — the turn ends as a clean empty reply, not an
    /// error, and no network round-trip happens.
    #[test]
    fn pretripped_cancel_skips_all_backend_calls() {
        use crate::plexi_ai::backend::{
            AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
        };
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        /// Always asks for a tool call, so an un-cancelled loop would spin.
        struct CountingBackend {
            calls: Arc<Mutex<u32>>,
        }
        impl AiBackend for CountingBackend {
            fn name(&self) -> &str {
                "counting"
            }
            fn stream_to_channel(
                &self,
                _req: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                *self.calls.lock().unwrap() += 1;
                let _ = tx.send(StreamEvent::ToolCalls(vec![RawToolCall {
                    id: "c1".to_string(),
                    name: "x".to_string(),
                    arguments: "{}".to_string(),
                }]));
                let _ = tx.send(StreamEvent::Done {
                    input_tokens: None,
                    output_tokens: None,
                    generation_id: None,
                    cost_usd: None,
                });
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(0u32));
        let backend = CountingBackend {
            calls: Arc::clone(&calls),
        };
        let cancel = CancelToken::new();
        cancel.cancel();
        let request = AiBrokerRequest {
            plugin_id: "test".to_string(),
            caller: spend::Caller::Plugin,
            agent: None,
            reasoning_effort: None,
            system: "sys".to_string(),
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "go".to_string(),
            }],
            tools: vec![],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel,
            max_tool_iterations: None,
            client: None,
            kind: None,
        };
        let resp = run_turn_and_respond(
            request,
            &backend,
            BillingModel::Subscription,
            "m".to_string(),
            String::new(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );
        assert_eq!(
            *calls.lock().unwrap(),
            0,
            "pre-tripped cancel must skip the backend entirely"
        );
        assert!(resp.error.is_none(), "cancel is a clean stop, not an error");
        assert_eq!(resp.content.as_deref(), Some(""));
    }

    /// A cancel tripped mid-stream (e.g. ESC after some text arrived) must
    /// commit the partial text and stop — it must NOT dispatch the tool call
    /// emitted in that same round or start a second iteration.
    #[test]
    fn cancel_during_stream_commits_partial_and_stops() {
        use crate::plexi_ai::backend::{
            AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
        };
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        struct CancelMidStreamBackend {
            calls: Arc<Mutex<u32>>,
            cancel: CancelToken,
        }
        impl AiBackend for CancelMidStreamBackend {
            fn name(&self) -> &str {
                "cancel-mid-stream"
            }
            fn stream_to_channel(
                &self,
                _req: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                *self.calls.lock().unwrap() += 1;
                let _ = tx.send(StreamEvent::Text("partial answer".to_string()));
                // The user hits ESC: trip the token before finishing the round.
                self.cancel.cancel();
                let _ = tx.send(StreamEvent::ToolCalls(vec![RawToolCall {
                    id: "c1".to_string(),
                    name: "should_not_dispatch".to_string(),
                    arguments: "{}".to_string(),
                }]));
                let _ = tx.send(StreamEvent::Done {
                    input_tokens: Some(3),
                    output_tokens: Some(2),
                    generation_id: None,
                    cost_usd: None,
                });
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(0u32));
        let cancel = CancelToken::new();
        let backend = CancelMidStreamBackend {
            calls: Arc::clone(&calls),
            cancel: cancel.clone(),
        };
        let request = AiBrokerRequest {
            plugin_id: "test".to_string(),
            caller: spend::Caller::Plugin,
            agent: None,
            reasoning_effort: None,
            system: "sys".to_string(),
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "go".to_string(),
            }],
            tools: vec![],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel,
            max_tool_iterations: None,
            client: None,
            kind: None,
        };
        let resp = run_turn_and_respond(
            request,
            &backend,
            BillingModel::Subscription,
            "m".to_string(),
            String::new(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "cancel must stop the loop after one round — no second iteration"
        );
        assert!(resp.error.is_none(), "mid-stream cancel is a clean stop");
        assert_eq!(
            resp.content.as_deref(),
            Some("partial answer"),
            "the partial text streamed before cancel must be committed"
        );
    }

    /// Missing provider usage stays `None` across rounds; reported counts add.
    /// A generation row of 0/0 is not a usable reading.
    #[test]
    fn absent_usage_stays_unknown_and_reported_counts_add() {
        let mut total: Option<u32> = None;
        add_reported_tokens(&mut total, None);
        assert!(
            total.is_none(),
            "a round with no usage must not become zero"
        );
        add_reported_tokens(&mut total, Some(194));
        add_reported_tokens(&mut total, Some(12));
        assert_eq!(total, Some(206));
        add_reported_tokens(&mut total, Some(0));
        assert_eq!(
            total,
            Some(206),
            "a zero reading must not change a real total"
        );
        let mut zeroed: Option<u32> = None;
        add_reported_tokens(&mut zeroed, Some(0));
        assert!(
            zeroed.is_none(),
            "a lone zero reading must stay unknown, not Some(0)"
        );

        assert!(!generation_metrics_usable(&GenerationMetrics {
            prompt_tokens: Some(0),
            completion_tokens: Some(0),
            ..GenerationMetrics::default()
        }));
        assert!(generation_metrics_usable(&GenerationMetrics {
            prompt_tokens: Some(24),
            completion_tokens: Some(29),
            ..GenerationMetrics::default()
        }));
    }

    /// Verify `fetch_generation_cost` parses total_cost as string or float.
    /// OpenRouter returns a quoted string for most models but a raw float for
    /// Gemini (e.g. 9.075e-05). The parser must handle both.
    #[test]
    fn fetch_generation_cost_parses_total_cost_string() {
        let parse_cost = |v: &serde_json::Value| -> Option<f64> {
            v["data"]["total_cost"].as_f64().or_else(|| {
                v["data"]["total_cost"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
            })
        };

        let string_response = serde_json::json!({
            "data": { "total_cost": "0.00492", "tokens_prompt": 24, "tokens_completion": 29 }
        });
        let parsed = parse_cost(&string_response).expect("string total_cost must parse");
        assert!(
            (parsed - 0.00492).abs() < 1e-9,
            "string total_cost must parse to 0.00492"
        );

        let float_response = serde_json::json!({
            "data": { "total_cost": 9.075e-05_f64, "tokens_prompt": 60, "tokens_completion": 67 }
        });
        let parsed = parse_cost(&float_response).expect("float total_cost must parse");
        assert!(
            (parsed - 9.075e-05).abs() < 1e-12,
            "float total_cost must parse to 9.075e-05"
        );
    }

    /// A reported stream cost is the ledger cost. The generation id does not
    /// delay the row or start a lookup.
    #[test]
    fn stream_cost_is_recorded_before_return_even_with_generation_id() {
        use crate::plexi_ai::backend::{AiBackend, AiBackendError, AiBackendRequest, StreamEvent};
        use std::sync::mpsc;

        struct CostBackend;
        impl AiBackend for CostBackend {
            fn name(&self) -> &str {
                "openrouter"
            }
            fn stream_to_channel(
                &self,
                _req: AiBackendRequest,
                tx: mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                let _ = tx.send(StreamEvent::Text("priced".to_string()));
                let _ = tx.send(StreamEvent::Done {
                    input_tokens: Some(3463),
                    output_tokens: Some(14),
                    cost_usd: Some(0.021),
                    generation_id: Some("gen-priced".to_string()),
                });
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new().expect("temp profile dir");
        let _guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        let request = AiBrokerRequest {
            plugin_id: "assistant".to_string(),
            caller: spend::Caller::HostTurn,
            agent: None,
            reasoning_effort: None,
            system: String::new(),
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            tools: vec![],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel: CancelToken::new(),
            max_tool_iterations: None,
            client: Some("narrative".to_string()),
            kind: Some(RunKind::Output),
        };
        let started = std::time::Instant::now();
        let resp = run_turn_and_respond(
            request,
            &CostBackend,
            BillingModel::Metered,
            "xiaomi/mimo-v2.5".to_string(),
            "sk-test".to_string(),
            crate::plexi_ai::spend::SpendReservation::detached(),
            &mut |_| {},
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "recording the row must not wait on the generation endpoint"
        );
        assert_eq!(resp.content.as_deref(), Some("priced"));
        assert_eq!(resp.tokens_in, 3463);
        assert_eq!(resp.tokens_out, 14);
        let body = std::fs::read_to_string(ledger::ledger_path()).unwrap_or_default();
        assert!(
            body.contains(r#""input_tokens":3463"#)
                && body.contains(r#""output_tokens":14"#)
                && body.contains(r#""cost_usd":0.021"#)
                && body.contains(r#""client":"narrative""#),
            "the row must be on disk before the turn returns: {body}"
        );
    }

    /// Each `(cost, generation id)` round of a turn.
    fn turn_cost(rounds: &[(Option<f64>, Option<&str>)]) -> TurnCost {
        let mut cost = TurnCost::default();
        for (reported, id) in rounds {
            cost.note(*reported, id.map(str::to_string));
        }
        cost
    }

    #[test]
    fn generation_lookup_runs_only_when_stream_cost_is_missing() {
        let lookup = |cost, id, key: &str| turn_cost(&[(cost, id)]).lookup(key);
        let id = Some("gen-1");
        assert_eq!(lookup(None, id, "sk-test").as_deref(), id);
        assert!(lookup(Some(0.021), id, "sk-test").is_none());
        assert!(
            lookup(Some(0.0), id, "sk-test").is_none(),
            "a reported zero is a real cost"
        );
        assert!(lookup(None, id, "").is_none());
        assert!(lookup(None, None, "sk-test").is_none());
        assert!(lookup(None, Some(""), "sk-test").is_none());
    }

    /// The lookup prices the round that reported nothing. A priced round's id
    /// is never looked up, which would charge it a second time.
    #[test]
    fn a_priced_round_is_never_looked_up_and_charged_again() {
        for (rounds, looked_up) in [
            // The unpriced round is not the last one.
            (
                &[(None, Some("gen-1")), (Some(0.3), Some("gen-2"))][..],
                Some("gen-1"),
            ),
            (
                &[(Some(0.3), Some("gen-1")), (None, Some("gen-2"))],
                Some("gen-2"),
            ),
            // The unpriced round has no id: only the priced one could be found.
            (&[(Some(0.3), Some("gen-1")), (None, None)], None),
        ] {
            let cost = turn_cost(rounds);
            assert_eq!(cost.lookup("sk-test").as_deref(), looked_up, "{rounds:?}");
            assert_eq!(cost.sum, 0.3);
            assert_eq!(cost.known(), Some(0.3), "a reported charge still counts");
        }
    }

    /// A workspace event whose 200th byte falls inside an emoji is truncated on
    /// a character boundary instead of panicking the turn worker.
    #[test]
    fn context_prefix_truncates_multibyte_event_on_a_char_boundary() {
        let _channel = crate::config::set_test_channel("test");
        let ws = tempfile::tempdir().unwrap();
        let channel_dir = ws.path().join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&channel_dir).unwrap();
        // Serialized as `{"k":"` (6 bytes) + 193 ASCII bytes, so the emoji
        // occupies bytes 199..203 and byte 200 is inside it.
        let value = format!("{}{}", "a".repeat(193), "🎉".repeat(50));
        let line = serde_json::json!({ "k": value }).to_string();
        assert!(
            !line.is_char_boundary(200),
            "fixture must split a char at byte 200"
        );
        std::fs::write(channel_dir.join("events.jsonl"), format!("{line}\n")).unwrap();

        let prefix = build_context_prefix(ws.path(), &[]);

        let event_line = prefix
            .lines()
            .find(|l| l.starts_with("{\"k\""))
            .expect("event line present");
        assert!(event_line.chars().count() <= 200, "{event_line}");
        assert!(event_line.contains("chars omitted"), "{event_line}");
    }

    /// The 8000-character cap cuts on a character boundary. Four paddings
    /// guarantee that, before the fix, at least one run splits a 4-byte char.
    #[test]
    fn context_prefix_caps_multibyte_context_on_a_char_boundary() {
        let root = std::path::Path::new("/plexi-test-context-prefix-without-workspace");
        for pad in 0..4 {
            let panes = [PaneContext {
                type_id: format!("{}{}", "a".repeat(pad), "🎉".repeat(8400)),
                pane_id: 1,
            }];

            let prefix = build_context_prefix(root, &panes);

            assert!(prefix.ends_with("\n---\n"), "pad={pad}");
            assert!(prefix.contains("chars omitted"), "pad={pad}");
            assert!(
                prefix.chars().count() <= 8000 + "\n---\n".len(),
                "pad={pad}: {} chars",
                prefix.chars().count()
            );
        }
    }

    // ── Spend integrity (stint 1691) ─────────────────────────────────────────

    use crate::plexi_ai::backend::{AiBackendError, StreamEvent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn spend_request(plugin_id: &str) -> AiBrokerRequest {
        AiBrokerRequest {
            plugin_id: plugin_id.to_string(),
            caller: spend::Caller::Plugin,
            agent: None,
            reasoning_effort: None,
            system: String::new(),
            messages: vec![AiMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            tools: vec![],
            workspace_root: None,
            open_panes: Arc::new(Vec::new()),
            tool_dispatcher: None,
            cancel: CancelToken::new(),
            max_tool_iterations: None,
            client: None,
            kind: None,
        }
    }

    /// Admission and the run, with `backend` in place of the provider.
    fn admit_and_run(
        plugin_id: &str,
        ai_config: &AiConfig,
        backend: &dyn AiBackend,
    ) -> AiBrokerResponse {
        let request = spend_request(plugin_id);
        match admit(&request, ai_config) {
            Ok(reservation) => run_turn_and_respond(
                request,
                backend,
                BillingModel::Metered,
                "test/model".to_string(),
                String::new(),
                reservation,
                &mut |_| {},
            ),
            Err(refusal) => refusal,
        }
    }

    fn caps(per_plugin: f64, global: f64) -> AiConfig {
        AiConfig {
            per_plugin_daily_usd: Some(per_plugin),
            global_daily_usd: Some(global),
            ..Default::default()
        }
    }

    /// Counts calls, optionally waits for `gate`, runs `on_call`, then streams
    /// `events`.
    struct ScriptedBackend {
        calls: AtomicUsize,
        gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
        on_call: Box<dyn Fn() + Send + Sync>,
        events: Vec<StreamEvent>,
    }

    impl ScriptedBackend {
        fn priced(cost_usd: Option<f64>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                gate: None,
                on_call: Box::new(|| {}),
                events: vec![
                    StreamEvent::Text("paid".to_string()),
                    StreamEvent::Done {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cost_usd,
                        generation_id: None,
                    },
                ],
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl AiBackend for ScriptedBackend {
        fn name(&self) -> &str {
            "openrouter"
        }
        fn stream_to_channel(
            &self,
            _req: AiBackendRequest,
            tx: std::sync::mpsc::Sender<StreamEvent>,
        ) -> Result<(), AiBackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                let mut open = gate.0.lock().unwrap();
                while !*open {
                    open = gate.1.wait(open).unwrap();
                }
            }
            (self.on_call)();
            for event in &self.events {
                let _ = tx.send(event.clone());
            }
            Ok(())
        }
    }

    fn isolated_profile() -> (tempfile::TempDir, crate::config::TestProfileDirGuard) {
        let profile = tempfile::tempdir().unwrap();
        let guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        (profile, guard)
    }

    #[cfg(unix)]
    fn set_ledger_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Four calls race a cap that fits one. Without a hold they all pass the
    /// same completed-spend check.
    #[test]
    fn concurrent_plugin_calls_over_the_cap_are_refused_before_dispatch() {
        const CALLS: usize = 4;
        let (profile, _guard) = isolated_profile();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let backend = Arc::new(ScriptedBackend {
            gate: Some(Arc::clone(&gate)),
            ..ScriptedBackend::priced(Some(0.6))
        });
        let finished = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..CALLS)
            .map(|_| {
                let (profile, backend, finished) = (
                    profile.path().to_path_buf(),
                    Arc::clone(&backend),
                    Arc::clone(&finished),
                );
                std::thread::spawn(move || {
                    let _guard = crate::config::set_test_profile_dir(profile);
                    let response = admit_and_run("racer", &caps(1.0, 100.0), &*backend);
                    finished.fetch_add(1, Ordering::SeqCst);
                    response
                })
            })
            .collect();
        // Admitted calls stay inside the provider until every worker has been
        // admitted or refused, so all of them race admission.
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
        while backend.calls() + finished.load(Ordering::SeqCst) < CALLS {
            assert!(std::time::Instant::now() < deadline, "workers stuck");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let refused: Vec<String> = workers
            .into_iter()
            .filter_map(|worker| worker.join().unwrap().error)
            .collect();
        assert_eq!(backend.calls(), 1, "{refused:?}");
        assert_eq!(refused.len(), CALLS - 1);
        assert!(
            refused.iter().all(|error| error.starts_with("ai_busy: ")),
            "{refused:?}"
        );
        let spent = ledger::today_spend().unwrap().global_usd;
        assert!(spent <= 1.0, "settled ${spent} passes the $1.00 cap");
    }

    /// The caller is what the request says, whatever tools it carries: a
    /// plugin call with a dispatcher still holds its budget, and a host turn
    /// without one holds none.
    #[test]
    fn the_caller_is_the_requests_own_and_never_inferred_from_its_tools() {
        let (_profile, _guard) = isolated_profile();
        let config = caps(1.0, 10.0);
        let dispatcher = Arc::new(ToolDispatcher::from_registry(
            crate::plexi_ai::tool_dispatch::DispatchScope::new(
                1,
                crate::broker::principal::Principal::plugin_in_pane("app1", 1),
                "/ws-caller",
                100,
            ),
            crate::broker::gate::PermissionMonitor::ephemeral(),
        ));
        let plugin = AiBrokerRequest {
            tool_dispatcher: Some(dispatcher),
            ..spend_request("app1")
        };
        let _held = admit(&plugin, &config).ok().expect("first plugin call");
        let error = admit(&plugin, &config).err().expect("busy").error.unwrap();
        assert!(error.starts_with("ai_busy: "), "{error}");

        let host = AiBrokerRequest {
            caller: spend::Caller::HostTurn,
            ..spend_request("app1")
        };
        let _one = admit(&host, &config).ok().expect("first host turn");
        let _two = admit(&host, &config).ok().expect("second host turn");
    }

    /// A round cut off before its id arrived, after a priced one: the ledger
    /// keeps the charge the provider reported, once.
    #[test]
    fn a_cut_round_without_an_id_keeps_the_priced_rounds_charge() {
        struct CutOnSecondRound(AtomicUsize);
        impl AiBackend for CutOnSecondRound {
            fn name(&self) -> &str {
                "openrouter"
            }
            fn stream_to_channel(
                &self,
                _req: AiBackendRequest,
                tx: std::sync::mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                let events = match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => vec![
                        StreamEvent::ToolCalls(vec![crate::plexi_ai::backend::RawToolCall {
                            id: "t".into(),
                            name: "none".into(),
                            arguments: "{}".into(),
                        }]),
                        StreamEvent::Done {
                            input_tokens: None,
                            output_tokens: None,
                            cost_usd: Some(0.3),
                            generation_id: Some("gen-priced".into()),
                        },
                    ],
                    _ => vec![
                        StreamEvent::Started {
                            generation_id: None,
                        },
                        StreamEvent::Error("cut".into()),
                    ],
                };
                for event in events {
                    let _ = tx.send(event);
                }
                Ok(())
            }
        }
        let (_profile, _guard) = isolated_profile();
        let response = admit_and_run(
            "app1",
            &caps(1.0, 10.0),
            &CutOnSecondRound(AtomicUsize::new(0)),
        );
        assert!(response.error.is_some());
        assert_eq!(ledger::today_spend().unwrap().per_plugin["app1"], 0.3);
    }

    /// One priced and one unpriced round: the priced one is charged on every
    /// way the lookup of the other can be given up.
    #[test]
    fn a_lookup_that_is_given_up_settles_the_priced_rounds() {
        struct PricedThenCut(AtomicUsize);
        impl AiBackend for PricedThenCut {
            fn name(&self) -> &str {
                "openrouter"
            }
            fn stream_to_channel(
                &self,
                _req: AiBackendRequest,
                tx: std::sync::mpsc::Sender<StreamEvent>,
            ) -> Result<(), AiBackendError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = tx.send(StreamEvent::ToolCalls(vec![
                        crate::plexi_ai::backend::RawToolCall {
                            id: "t".into(),
                            name: "none".into(),
                            arguments: "{}".into(),
                        },
                    ]));
                }
                let first = self.0.load(Ordering::SeqCst) == 1;
                let _ = tx.send(StreamEvent::Done {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    cost_usd: first.then_some(0.3),
                    generation_id: Some(if first { "gen-1" } else { "gen-2" }.into()),
                });
                Ok(())
            }
        }
        let (_profile, _guard) = isolated_profile();
        let config = caps(100.0, 1000.0);
        let spent = |plugin: &str| {
            ledger::today_spend()
                .unwrap()
                .per_plugin
                .get(plugin)
                .copied()
                .unwrap_or(0.0)
        };

        // The lookup fails: a test build has no provider host to ask.
        let request = spend_request("app1");
        let reservation = admit(&request, &config).ok().expect("admitted");
        run_turn_and_respond(
            request,
            &PricedThenCut(AtomicUsize::new(0)),
            BillingModel::Metered,
            "test/model".to_string(),
            "sk-test".to_string(),
            reservation,
            &mut |_| {},
        );
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
        while spent("app1") != 0.3 {
            assert!(
                std::time::Instant::now() < deadline,
                "spent {}",
                spent("app1")
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // The rest of the ways out, on the same pending cost.
        let pending = |plugin: &str| {
            let reservation = admit(&spend_request(plugin), &config).ok().unwrap();
            let row = LedgerRow::with_attribution(
                "openrouter",
                BillingModel::Metered,
                Some(plugin.to_string()),
                None,
                None,
                None,
                None,
            );
            let row_ts = row.ts.clone();
            reservation.record(row).unwrap();
            PendingCost {
                reservation: Some(reservation),
                plugin_id: plugin.to_string(),
                row_ts,
                priced_usd: Some(0.3),
            }
        };
        pending("no-cost").finish("gen", Some(GenerationMetrics::default()));
        assert_eq!(spent("no-cost"), 0.3);
        // What a failed spawn or a panicking lookup does to it.
        drop(pending("dropped"));
        assert_eq!(spent("dropped"), 0.3);
        let found = GenerationMetrics {
            cost_usd: Some(0.2),
            ..GenerationMetrics::default()
        };
        pending("found").finish("gen", Some(found));
        assert_eq!(spent("found"), 0.5, "both rounds, once each");
        let mut unpriced = pending("unpriced");
        unpriced.priced_usd = None;
        unpriced.finish("gen", None);
        let rows = std::fs::read_to_string(ledger::ledger_path()).unwrap();
        let row = rows.lines().find(|line| line.contains("unpriced")).unwrap();
        assert!(row.contains(r#""cost_usd":null"#), "{row}");
    }

    /// Unreadable, unwritable and damaged ledgers each deny before dispatch.
    #[cfg(unix)]
    #[test]
    fn a_ledger_that_cannot_account_denies_before_dispatch() {
        let (_profile, _guard) = isolated_profile();
        let path = ledger::ledger_path();
        let backend = ScriptedBackend::priced(Some(0.01));
        let refused = |why: &str| {
            let error = admit_and_run("app1", &caps(1.0, 10.0), &backend)
                .error
                .unwrap_or_else(|| panic!("{why} ledger must refuse"));
            assert!(error.starts_with("ledger_unavailable: "), "{why}: {error}");
            assert!(
                error.contains(&path.display().to_string()),
                "{why}: {error}"
            );
        };
        std::fs::write(&path, "").unwrap();
        set_ledger_mode(&path, 0o222);
        refused("unreadable");
        set_ledger_mode(&path, 0o444);
        refused("unwritable");
        set_ledger_mode(&path, 0o644);
        std::fs::write(&path, "{\"ts\":\"20").unwrap();
        refused("damaged");
        assert_eq!(backend.calls(), 0);

        std::fs::write(&path, "").unwrap();
        let ok = admit_and_run("app1", &caps(1.0, 10.0), &backend);
        assert_eq!(ok.content.as_deref(), Some("paid"), "{:?}", ok.error);
    }

    /// A paid call the ledger refuses is an error, blocks the next call, and
    /// is recorded exactly once when the ledger accepts it again.
    #[cfg(unix)]
    #[test]
    fn a_failed_append_after_a_paid_call_is_an_error_and_blocks_the_next_call() {
        let (_profile, _guard) = isolated_profile();
        let path = ledger::ledger_path();
        std::fs::write(&path, "").unwrap();
        let paid = ScriptedBackend {
            on_call: {
                let path = path.clone();
                Box::new(move || set_ledger_mode(&path, 0o444))
            },
            ..ScriptedBackend::priced(Some(0.4))
        };
        let config = caps(1.0, 10.0);
        let error = admit_and_run("app1", &config, &paid)
            .error
            .expect("an unrecorded charge is an error");
        assert!(error.starts_with("accounting_failed: "), "{error}");

        // Every principal is blocked, not only the one that paid.
        let next = ScriptedBackend::priced(Some(0.4));
        let error = admit_and_run("app2", &config, &next)
            .error
            .expect("blocked");
        assert!(error.starts_with("accounting_failed: "), "{error}");
        assert_eq!(next.calls(), 0);

        set_ledger_mode(&path, 0o644);
        let ok = admit_and_run("app2", &config, &next);
        assert_eq!(ok.content.as_deref(), Some("paid"), "{:?}", ok.error);
        let spend = ledger::today_spend().unwrap();
        assert_eq!(spend.per_plugin["app1"], 0.4);
        assert_eq!(spend.per_plugin["app2"], 0.4);
    }

    /// Once the provider accepts a request it may charge for it, so a stream
    /// that breaks afterwards is recorded. One it never accepted is not.
    #[test]
    fn a_stream_that_breaks_after_the_provider_accepted_it_is_recorded() {
        let (_profile, _guard) = isolated_profile();
        let config = caps(1.0, 10.0);
        let rows = || {
            std::fs::read_to_string(ledger::ledger_path())
                .unwrap()
                .lines()
                .count()
        };
        let broken = |events| ScriptedBackend {
            events,
            ..ScriptedBackend::priced(None)
        };
        let refused = broken(vec![StreamEvent::Error("http error 402".into())]);
        assert!(admit_and_run("app1", &config, &refused).error.is_some());
        assert_eq!(rows(), 0);
        let cut = broken(vec![
            StreamEvent::Started {
                generation_id: Some("gen-1".into()),
            },
            StreamEvent::Error("sse read error".into()),
        ]);
        let response = admit_and_run("app1", &config, &cut);
        assert_eq!(
            response.error.as_deref(),
            Some("stream error: sse read error")
        );
        assert_eq!(rows(), 1);
    }

    /// A call that costs nothing, reported as zero or not at all, never uses
    /// up a budget.
    #[test]
    fn zero_cost_calls_keep_working() {
        let (_profile, _guard) = isolated_profile();
        for cost in [Some(0.0), None] {
            let backend = ScriptedBackend::priced(cost);
            for _ in 0..3 {
                let response = admit_and_run("app1", &caps(0.01, 0.01), &backend);
                assert_eq!(response.error, None);
            }
        }
        assert_eq!(ledger::today_spend().unwrap().global_usd, 0.0);
    }
}
