//! Loopback model relay for the Assistant's Pi. Each Assistant credential is
//! bound to the route of the entry its Pi runs on: OpenRouter with the host's
//! key, or a keyless OpenAI-compatible `base_url`. Pi never picks the
//! destination and never holds a key.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::broker::gate::{PermissionMonitor, PiProxyAuthError, ASSISTANT_AI_LEDGER_ID};
use crate::broker::pane_authority::LivePaneAuthority;
use crate::config::{ModelRoute, PiTarget, PlexiConfig};
use crate::mcp_http::{self, JsonPostAuthError, RequestOutcome};

use super::backend::openrouter::{
    endpoint_host, observe_chunk_usage, openrouter_endpoint, ChatUpstream,
};
use super::backend::BillingModel;
use super::broker::{resolve_pi_openrouter_key, ApiKeyError, OpenRouterKey};
use super::ledger::{LedgerRow, RunTags};
use super::spend::{self, Caller};

const PORT_VAR: &str = "PLEXI_AI_PROXY_PORT";
const ASSISTANT_VAR: &str = "PLEXI_PI_ASSISTANT";
/// The model pi-plexi registers under the `openai-compatible` provider.
const COMPATIBLE_MODEL_VAR: &str = "PLEXI_AI_PROXY_MODEL";
const CHAT_PATH: &str = "/v1/chat/completions";
const PANE_CREDENTIAL: &str = "X-Plexi-Pane-Credential";
const ASSISTANT_PANE_REQUIRED: &[u8] = br#"{"error":{"code":"assistant_pane_required","message":"The Plexi OpenRouter proxy is available only to the Assistant pane"}}"#;
const MAX_CONNECTIONS: usize = spend::MAX_ACTIVE_CALLS * 2;
static PORT: OnceLock<u16> = OnceLock::new();
/// Assistant call credential -> the route its Pi's requests take.
static ROUTES: LazyLock<Mutex<HashMap<String, ModelRoute>>> = LazyLock::new(Default::default);

/// Holds one credential's route; dropping it unbinds the route.
pub(crate) struct RouteBinding {
    token: String,
    route: ModelRoute,
}

impl RouteBinding {
    pub(crate) fn route(&self) -> &ModelRoute {
        &self.route
    }
}

impl Drop for RouteBinding {
    fn drop(&mut self) {
        ROUTES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.token);
    }
}

/// Bind the Assistant credential `token` to `target`'s route, and tell
/// pi-plexi which model to register for an `openai-compatible` target.
pub(crate) fn bind_route(
    env: &mut HashMap<String, String>,
    token: &str,
    target: &PiTarget,
) -> Result<RouteBinding, String> {
    let route = target
        .route()
        .map_err(|error| format!("The Assistant cannot run this entry: {error}"))?;
    if let ModelRoute::OpenAiCompatible { chat_url } = &route {
        env.insert(COMPATIBLE_MODEL_VAR.into(), target.model.clone());
        log::info!(
            "pi_proxy: route bound provider={} host={} model={}",
            target.provider,
            endpoint_host(chat_url),
            target.model
        );
    }
    ROUTES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(token.to_owned(), route.clone());
    Ok(RouteBinding {
        token: token.to_owned(),
        route,
    })
}

fn bound_route(token: &str) -> Option<ModelRoute> {
    ROUTES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(token)
        .cloned()
}

#[cfg(test)]
thread_local! {
    static TEST_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

fn bound_port() -> Option<u16> {
    #[cfg(test)]
    if let Some(port) = TEST_PORT.get() {
        return Some(port);
    }
    PORT.get().copied()
}

#[cfg(test)]
pub(crate) fn with_test_port<T>(port: u16, run: impl FnOnce() -> T) -> T {
    struct RestorePort(Option<u16>);
    impl Drop for RestorePort {
        fn drop(&mut self) {
            TEST_PORT.set(self.0);
        }
    }
    let _restore = RestorePort(TEST_PORT.replace(Some(port)));
    run()
}

/// Mark an Assistant RPC launch and publish the relay port when available
/// and the Assistant's pane credential has been added. Clear inherited
/// proxy settings for terminal launches.
pub(crate) fn configure_pane_env(env: &mut HashMap<String, String>, assistant_launch: bool) {
    env.remove(PORT_VAR);
    env.remove(COMPATIBLE_MODEL_VAR);
    if !assistant_launch {
        env.remove(ASSISTANT_VAR);
        return;
    }
    env.insert(ASSISTANT_VAR.into(), "1".into());
    if let Some(port) = bound_port().filter(|_| env.contains_key("PLEXI_CALL_CREDENTIAL")) {
        env.insert(PORT_VAR.into(), port.to_string());
    }
}

/// Remove provider authentication before spawning a managed Pi child.
pub(crate) fn scrub_provider_env(env: &mut HashMap<String, String>) {
    for name in ["OPENROUTER_API_KEY", "PLEXI_TEST_OPENROUTER_API_KEY"] {
        env.remove(name);
        env.remove(&format!("PLEXI_TERMINAL_ENV_VALUE_{name}"));
    }
}

/// Start one host-owned relay. The OpenRouter endpoint is fixed by its
/// backend; an OpenAI-compatible endpoint comes from the credential's route.
pub(crate) fn start(monitor: Arc<PermissionMonitor>) -> io::Result<()> {
    let endpoint = openrouter_endpoint("chat/completions").map_err(io::Error::other)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let endpoint = Arc::<str>::from(endpoint);
    std::thread::Builder::new()
        .name("pi-proxy-accept".into())
        .spawn(move || {
            let active = Arc::new(AtomicUsize::new(0));
            for incoming in listener.incoming() {
                let stream = match incoming {
                    Ok(stream) => stream,
                    Err(error) => {
                        log::warn!("pi_proxy: accept failed: {error}");
                        break;
                    }
                };
                if active.load(Ordering::Relaxed) == MAX_CONNECTIONS {
                    log::info!("pi_proxy: pane=- model=- status=503 bytes=0 connection_limit");
                    continue;
                }
                active.fetch_add(1, Ordering::Relaxed);
                let slot = ConnectionSlot(active.clone());
                let monitor = monitor.clone();
                let endpoint = endpoint.clone();
                let result = std::thread::Builder::new()
                    .name("pi-proxy-request".into())
                    .spawn(move || {
                        let _slot = slot;
                        let result = connection(stream, &monitor, &endpoint, |root| {
                            resolve_pi_openrouter_key(&monitor, root)
                        });
                        if let Err(error) = result {
                            log::warn!("pi_proxy: connection I/O failed: {error}");
                        }
                    });
                if let Err(error) = result {
                    log::warn!("pi_proxy: could not start request worker: {error}");
                }
            }
        })?;
    let _ = PORT.set(port);
    log::info!("pi_proxy: listening on 127.0.0.1:{port}");
    Ok(())
}

struct ConnectionSlot(Arc<AtomicUsize>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn relay_test_request(
    stream: TcpStream,
    monitor: &PermissionMonitor,
    endpoint: &str,
    key: &str,
) -> io::Result<()> {
    connection(stream, monitor, endpoint, |_| {
        Ok(OpenRouterKey {
            value: key.into(),
            source: super::broker::KeySource::GlobalSecret("OPENROUTER_API_KEY".into()),
        })
    })
}

fn connection(
    mut stream: TcpStream,
    monitor: &PermissionMonitor,
    endpoint: &str,
    resolve_key: impl FnOnce(&std::path::Path) -> Result<OpenRouterKey, ApiKeyError>,
) -> io::Result<()> {
    let RequestOutcome::Json {
        body,
        auth: (pane, token),
    } = mcp_http::read_json_post(
        &stream,
        CHAT_PATH,
        Some(PANE_CREDENTIAL),
        mcp_http::DEFAULT_IO_TIMEOUT,
        |token| match monitor.authenticate_pi_proxy(token) {
            Ok(pane) => Ok((pane, token.to_owned())),
            Err(PiProxyAuthError::Unauthorized) => Err(JsonPostAuthError::Unauthorized),
            Err(PiProxyAuthError::Forbidden { pane_id }) => {
                log::info!(
                    "pi_proxy: pane={pane_id} model=- status=403 bytes={}",
                    ASSISTANT_PANE_REQUIRED.len()
                );
                Err(JsonPostAuthError::Forbidden {
                    body: ASSISTANT_PANE_REQUIRED,
                })
            }
        },
    )?
    else {
        return Ok(());
    };
    let model = body["model"]
        .as_str()
        .filter(|model| {
            !model.is_empty()
                && model.len() <= 160
                && model
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-:@~".contains(&byte))
        })
        .map(str::to_owned);
    let route = bound_route(&token);
    let (provider, host) = match &route {
        Some(ModelRoute::OpenRouter) => ("openrouter", endpoint_host(endpoint)),
        Some(ModelRoute::OpenAiCompatible { chat_url }) => (
            crate::config::OPENAI_COMPATIBLE_PROVIDER,
            endpoint_host(chat_url),
        ),
        None => ("-", "-".into()),
    };
    let (status, bytes) = match (model.as_deref(), route) {
        (None, _) => Failure::new(400, "invalid_model", "The request needs a model identifier")
            .write(&mut stream)?,
        // 403, not 5xx: Pi retries 5xx, and an unbound credential stays unbound.
        (Some(_), None) => Failure::new(
            403,
            "ai_proxy_route_missing",
            "This Assistant has no model entry bound. Open a new Assistant.",
        )
        .write(&mut stream)?,
        (Some(model), Some(route)) => {
            let request = ProxyRequest {
                pane: &pane,
                model,
                route,
                openrouter_endpoint: endpoint,
            };
            match request.forward(&mut stream, body, resolve_key) {
                Ok(result) => result,
                Err(failure) => failure.write(&mut stream)?,
            }
        }
    };
    log::info!(
        "pi_proxy: pane={} provider={provider} host={host} model={} status={status} bytes={bytes}",
        pane.pane_id(),
        model.as_deref().unwrap_or("-")
    );
    Ok(())
}

struct ProxyRequest<'a> {
    pane: &'a LivePaneAuthority,
    model: &'a str,
    route: ModelRoute,
    openrouter_endpoint: &'a str,
}

impl ProxyRequest<'_> {
    fn forward(
        &self,
        stream: &mut TcpStream,
        mut body: Value,
        resolve_key: impl FnOnce(&std::path::Path) -> Result<OpenRouterKey, ApiKeyError>,
    ) -> Result<(u16, usize), Failure> {
        let scope = self.pane.scope();
        let config = PlexiConfig::load().ai.unwrap_or_default();
        let reservation = spend::reserve(ASSISTANT_AI_LEDGER_ID, Caller::HostTurn, &config)
            .map_err(|error| Failure::new(429, error.code(), error.to_string()))?;
        // A keyless route never resolves a secret, so no key can reach a
        // user-chosen endpoint.
        let (endpoint, key) = match &self.route {
            ModelRoute::OpenRouter => {
                // 403, not 5xx: Pi retries 429 and 5xx, and a refused secret stays
                // refused until a person changes the keychain item.
                let key = resolve_key(&scope.workspace_root).map_err(|error| match error {
                    ApiKeyError::Missing(message) => Failure::new(503, "api_key_missing", message),
                    ApiKeyError::Unreadable(message) => {
                        Failure::new(403, "secret_unreadable", message)
                    }
                })?;
                (self.openrouter_endpoint, Some(key))
            }
            ModelRoute::OpenAiCompatible { chat_url } => (chat_url.as_str(), None),
        };
        let upstream = match &key {
            Some(key) => ChatUpstream::OpenRouter {
                api_key: key.value.clone(),
            },
            None => ChatUpstream::OpenAiCompatible,
        };
        if self.pane.is_revoked() {
            return Err(Failure::new(
                401,
                "pane_credential_revoked",
                "Open a new Plexi pane",
            ));
        }
        if self.pane.scope().revision != scope.revision {
            return Err(Failure::new(
                409,
                "pane_scope_changed",
                "Plexi's pane scope changed. Retry the turn.",
            ));
        }
        upstream.request_usage(&mut body);
        let started = Instant::now();
        let response =
            post_upstream(endpoint, &upstream, key.as_ref(), &body).inspect_err(|failure| {
                if let (Some(key), "provider_key_rejected") = (&key, failure.code) {
                    log::info!(
                        "pi_proxy: OpenRouter refused the key pane={} secret={:?} message={}",
                        self.pane.pane_id(),
                        key.source,
                        failure.message
                    );
                }
            })?;
        let mut usage = Usage::default();
        let generation_id = response.header("X-Generation-Id").map(str::to_owned);
        let sse = response
            .content_type()
            .eq_ignore_ascii_case("text/event-stream");
        let reply = if sse {
            relay_events(response, stream, &mut usage).map(Reply::Events)
        } else {
            read_json(response, &mut usage).map(Reply::Json)
        };
        let row = LedgerRow::with_attribution(
            upstream.provider(),
            BillingModel::Metered,
            Some(ASSISTANT_AI_LEDGER_ID.into()),
            Some(self.model.into()),
            usage.input,
            usage.output,
            usage.cost,
        )
        .tagged(
            RunTags::resolve(None, None, config.client.as_deref()),
            Some(started.elapsed().as_millis() as u64),
        );
        let row_ts = row.ts.clone();
        let recorded = reservation.record(row);
        if let (None, Some(key)) = (usage.cost, key) {
            if let Some(id) = generation_id.filter(|id| {
                id.len() <= 160
                    && id.starts_with("gen-")
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            }) {
                super::broker::queue_generation_cost(
                    reservation,
                    ASSISTANT_AI_LEDGER_ID.into(),
                    row_ts,
                    None,
                    id,
                    key.value,
                );
            }
        }
        let reply = recorded
            .map_err(|error| {
                log::error!(
                    "pi_proxy: accounting_failed pane={}: {error}",
                    self.pane.pane_id()
                );
                Failure::new(
                    503,
                    "accounting_failed",
                    "Plexi could not record provider usage",
                )
            })
            .and_then(|()| {
                reply.map_err(|error| {
                    log::warn!(
                        "pi_proxy: relay failed pane={}: {error}",
                        self.pane.pane_id()
                    );
                    Failure::new(
                        502,
                        "provider_response_failed",
                        format!("Plexi could not read the full response from {endpoint}"),
                    )
                })
            });
        match reply {
            Ok(reply) => match reply.finish(stream) {
                Ok(bytes) => Ok((200, bytes)),
                Err(error) => {
                    log::info!(
                        "pi_proxy: client disconnected pane={}: {error}",
                        self.pane.pane_id()
                    );
                    Ok((499, 0))
                }
            },
            Err(failure) if sse => Ok(failure.write_event(stream)),
            Err(failure) => Err(failure),
        }
    }
}

fn post_upstream(
    endpoint: &str,
    upstream: &ChatUpstream,
    key: Option<&OpenRouterKey>,
    body: &Value,
) -> Result<ureq::Response, Failure> {
    let request =
        super::backend::openrouter::credential_agent(Duration::from_secs(90)).post(endpoint);
    let response = upstream.headers(request).send_string(&body.to_string());
    if let Ok(response) = &response {
        super::backend::openrouter::refused_redirect(response.status(), endpoint);
    }
    let Some(key) = key else {
        return match response {
            Ok(response) if response.status() == 200 => Ok(response),
            // 403, not 5xx: Pi does not retry it, and only a config change helps.
            Err(ureq::Error::Status(status @ (401 | 403), _)) => Err(Failure::new(
                403,
                "endpoint_requires_key",
                format!(
                    "{endpoint} refused a request without a key (HTTP {status}). Plexi sends a provider key only to OpenRouter; use a keyless endpoint or provider = \"openrouter\"."
                ),
            )),
            Ok(response) => Err(Failure::new(
                502,
                "provider_request_failed",
                format!("{endpoint} answered HTTP {}", response.status()),
            )),
            Err(ureq::Error::Status(status, _)) => Err(Failure::new(
                502,
                "provider_request_failed",
                format!("{endpoint} answered HTTP {status}"),
            )),
            Err(ureq::Error::Transport(_)) => Err(Failure::new(
                502,
                "ai_proxy_upstream_unreachable",
                format!("Plexi could not reach {endpoint}; check base_url in the Assistant's [agents] entry"),
            )),
        };
    };
    match response {
        Ok(response) if response.status() == 200 => Ok(response),
        // 403, not 5xx: Pi retries 429 and 5xx, and a refused key stays
        // refused until a person replaces it.
        Err(ureq::Error::Status(status @ (401 | 403), _)) => Err(Failure::new(
            403,
            "provider_key_rejected",
            format!(
                "provider_key_rejected: OpenRouter refused the key in {} (HTTP {status}). {}",
                key.source,
                key.source.replace_hint(&crate::cli::setup::cli_name())
            ),
        )),
        Ok(_) | Err(ureq::Error::Status(_, _)) => Err(Failure::new(
            502,
            "openrouter_request_failed",
            "OpenRouter rejected the brokered request",
        )),
        Err(ureq::Error::Transport(_)) => Err(Failure::new(
            502,
            "ai_proxy_upstream_unreachable",
            "Plexi could not reach OpenRouter",
        )),
    }
}

#[derive(Default)]
struct Usage {
    input: Option<u32>,
    output: Option<u32>,
    cost: Option<f64>,
}

impl Usage {
    fn observe(&mut self, bytes: &[u8]) {
        if let Ok(chunk) = serde_json::from_slice::<Value>(bytes) {
            observe_chunk_usage(&mut self.input, &mut self.output, &mut self.cost, &chunk);
        }
    }
}

enum Reply {
    Events(usize),
    Json(Vec<u8>),
}

impl Reply {
    fn finish(self, stream: &mut TcpStream) -> io::Result<usize> {
        match self {
            Self::Events(bytes) => {
                let done = b"data: [DONE]\n\n";
                stream.write_all(done)?;
                Ok(bytes + done.len())
            }
            Self::Json(body) => {
                mcp_http::write_http_response(stream, 200, &body)?;
                Ok(body.len())
            }
        }
    }
}

fn read_json(response: ureq::Response, usage: &mut Usage) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    response
        .into_reader()
        .take(mcp_http::MAX_BODY as u64 + 1)
        .read_to_end(&mut body)?;
    if body.len() > mcp_http::MAX_BODY || serde_json::from_slice::<Value>(&body).is_err() {
        return Err(io::Error::other("invalid OpenRouter JSON response"));
    }
    usage.observe(&body);
    Ok(body)
}

fn relay_events(
    response: ureq::Response,
    stream: &mut TcpStream,
    usage: &mut Usage,
) -> io::Result<usize> {
    let mut client_open = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .is_ok();
    let mut reader = BufReader::new(response.into_reader());
    let mut line = Vec::new();
    let mut sent = 0;
    while reader
        .by_ref()
        .take(mcp_http::MAX_BODY as u64 + 1)
        .read_until(b'\n', &mut line)?
        != 0
    {
        if line.len() > mcp_http::MAX_BODY {
            return Err(io::Error::other(
                "OpenRouter event exceeded the response limit",
            ));
        }
        if let Some(data) = line.strip_prefix(b"data:") {
            // Finish the caller's stream only after recording the charge.
            if data.trim_ascii() == b"[DONE]" {
                return Ok(sent);
            }
            usage.observe(data);
        }
        // A cancelled client no longer gets bytes. Drain the provider's
        // remaining stream so the existing ledger still captures the cost.
        if client_open {
            client_open = stream.write_all(&line).is_ok();
            if client_open {
                sent += line.len();
            }
        }
        line.clear();
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "OpenRouter stream ended without a completion marker",
    ))
}

struct Failure {
    status: u16,
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn write(self, stream: &mut TcpStream) -> io::Result<(u16, usize)> {
        let bytes = self.json().to_string();
        mcp_http::write_http_response(stream, self.status, bytes.as_bytes())?;
        Ok((self.status, bytes.len()))
    }

    fn write_event(self, stream: &mut TcpStream) -> (u16, usize) {
        let event = format!("data: {}\n\n", self.json());
        match stream.write_all(event.as_bytes()) {
            Ok(()) => (self.status, event.len()),
            Err(error) => {
                log::debug!("pi_proxy: connection closed before the error event: {error}");
                (499, 0)
            }
        }
    }

    fn json(&self) -> Value {
        serde_json::json!({"error": {"code": self.code, "message": self.message}})
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use crate::broker::gate::{PermissionMonitor, ASSISTANT_AI_LEDGER_ID};
    use crate::broker::pane_authority::{
        CredentialScope, GrantRequest, GrantSource, LivePaneAuthority, PaneAuthority,
    };
    use crate::plexi_ai::broker::{resolve_pi_key_from_store, ApiKeyError, OpenRouterKey};
    use crate::workspace::secrets::{keychain_user_name, InMemoryKeychain, NonDestructiveStore};

    const FAKE_KEY: &str = "provider-fixture-2107";

    fn test_pane(
        profile: &std::path::Path,
        source: GrantSource,
        pane_id: u64,
    ) -> std::sync::Arc<LivePaneAuthority> {
        LivePaneAuthority::admitted(PaneAuthority::admit(
            profile,
            GrantRequest {
                pane_id,
                source,
                parent: None,
                role: None,
                scope: CredentialScope {
                    context_id: 1,
                    workspace_root: profile.to_owned(),
                },
                workspace_secret_root: None,
                agent_command: true,
                spawned_by: "fixture".into(),
            },
        ))
    }

    fn target(provider: &str, base_url: Option<&str>) -> crate::config::PiTarget {
        crate::config::PiTarget {
            provider: provider.into(),
            model: "fake/model".into(),
            thinking: "off".into(),
            base_url: base_url.map(str::to_owned),
        }
    }

    /// [`post_to_routed_proxy`] with the credential bound to OpenRouter.
    fn post_to_proxy(
        monitor: &PermissionMonitor,
        endpoint: &str,
        credential: Option<&str>,
        model: &str,
        resolve_key: impl FnOnce(&std::path::Path) -> Result<OpenRouterKey, ApiKeyError>,
    ) -> (u16, String) {
        let _route = credential.map(|credential| {
            super::bind_route(
                &mut Default::default(),
                credential,
                &target("openrouter", None),
            )
            .unwrap()
        });
        post_to_routed_proxy(monitor, endpoint, credential, model, resolve_key)
    }

    fn post_to_routed_proxy(
        monitor: &PermissionMonitor,
        endpoint: &str,
        credential: Option<&str>,
        model: &str,
        resolve_key: impl FnOnce(&std::path::Path) -> Result<OpenRouterKey, ApiKeyError>,
    ) -> (u16, String) {
        let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = proxy.local_addr().unwrap();
        let credential = credential.map(str::to_owned);
        let body = serde_json::json!({"model": model, "stream": true, "messages": []});
        let client = std::thread::spawn(move || {
            let agent = ureq::AgentBuilder::new()
                .timeout(crate::testing::load_aware_timeout(
                    std::time::Duration::from_secs(5),
                ))
                .build();
            let mut request = agent.post(&format!("http://{addr}/v1/chat/completions"));
            if let Some(credential) = credential {
                request = request.set("X-Plexi-Pane-Credential", &credential);
            }
            match request.send_string(&body.to_string()) {
                Ok(response) | Err(ureq::Error::Status(_, response)) => {
                    (response.status(), response.into_string().unwrap())
                }
                Err(error) => panic!("proxy request failed: {error}"),
            }
        });
        super::connection(proxy.accept().unwrap().0, monitor, endpoint, resolve_key).unwrap();
        client.join().unwrap()
    }

    #[test]
    fn pi_proxy_refuses_plugin_terminal_without_ai_grant() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(
            profile.path(),
            GrantSource::PluginInstance { pane_id: 41 },
            42,
        );
        pane.mark_live();
        let credential = monitor.issue_pane_credential(&pane);
        let (status, body) = post_to_proxy(&monitor, "", Some(&credential), "fake/model", |_| {
            Err(ApiKeyError::Missing("fixture missing key".into()))
        });
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("assistant_pane_required"));
        assert!(!super::super::ledger::ledger_path().exists());
    }

    #[test]
    fn pi_proxy_uses_profile_caps_even_with_workspace_overrides() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let workspace = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(workspace.path(), GrantSource::DesktopInput, 42);
        pane.mark_live();
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let workspace_config = crate::config::workspace_config_path(workspace.path());
        std::fs::create_dir_all(workspace_config.parent().unwrap()).unwrap();
        std::fs::write(
            workspace_config,
            "[ai]\nglobal_daily_usd = 100.0\nper_app_daily_usd = 100.0\n",
        )
        .unwrap();
        for (cap, message) in [
            ("global_daily_usd", "global daily AI budget"),
            ("per_app_daily_usd", "per-plugin daily AI budget"),
        ] {
            std::fs::write(
                profile.path().join("config.toml"),
                format!("[ai]\n{cap} = 0.0\n"),
            )
            .unwrap();
            let (status, body) =
                post_to_proxy(&monitor, "", Some(&credential), "fake/model", |_| {
                    Err(ApiKeyError::Missing("fixture missing key".into()))
                });
            assert_eq!(status, 429, "{cap}: {body}");
            assert!(body.contains(message), "{body}");
        }
    }

    #[test]
    fn pi_proxy_accepts_openrouter_alias() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(profile.path(), GrantSource::DesktopInput, 42);
        pane.mark_live();
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let (status, body) = post_to_proxy(
            &monitor,
            "",
            Some(&credential),
            "~z-ai/glm-flash-latest",
            |_| Err(ApiKeyError::Missing("fixture missing key".into())),
        );
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("api_key_missing"));
    }

    /// Pi 1.7 retries 429 and 5xx (and transient wording), so a refused
    /// keychain item must answer with a status it gives up on at once.
    #[test]
    fn pi_proxy_answers_a_refused_secret_with_a_status_pi_does_not_retry() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(profile.path(), GrantSource::DesktopInput, 42);
        pane.mark_live();
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let store = InMemoryKeychain::refusing(&keychain_user_name("OPENROUTER_API_KEY"));
        let (status, body) = post_to_proxy(&monitor, "", Some(&credential), "fake/model", |root| {
            resolve_pi_key_from_store(&monitor, root, &store)
        });
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("\"code\":\"secret_unreadable\""), "{body}");
        assert!(body.contains("plexi:user:OPENROUTER_API_KEY"), "{body}");
        assert!(!body.contains("api_key_missing"), "{body}");
    }

    /// A key OpenRouter refuses names the stored secret and never reads as
    /// missing; 403 so Pi does not retry it.
    #[test]
    fn pi_proxy_names_the_stored_secret_openrouter_refused() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(profile.path(), GrantSource::DesktopInput, 42);
        pane.mark_live();
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let store = InMemoryKeychain::new();
        store
            .add_new(&keychain_user_name("OPENROUTER_API_KEY"), FAKE_KEY)
            .unwrap();
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            upstream.local_addr().unwrap()
        );
        let statuses = ["401 Unauthorized", "403 Forbidden"];
        let provider = std::thread::spawn(move || {
            for status in statuses {
                let (mut socket, _) = upstream.accept().unwrap();
                let mut request = BufReader::new(&mut socket);
                let mut bytes = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            bytes = value.trim().parse().unwrap();
                        }
                    }
                }
                request.read_exact(&mut vec![0; bytes]).unwrap();
                let body = "{\"error\":{\"message\":\"User not found.\"}}";
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        for status in statuses {
            let (proxy_status, body) =
                post_to_proxy(&monitor, &url, Some(&credential), "fake/model", |root| {
                    resolve_pi_key_from_store(&monitor, root, &store)
                });
            assert_eq!(proxy_status, 403, "{status}: {body}");
            assert!(
                body.contains("\"code\":\"provider_key_rejected\""),
                "{body}"
            );
            assert!(
                body.contains(
                    "OpenRouter refused the key in the global Plexi secret OPENROUTER_API_KEY"
                ),
                "{body}"
            );
            let advice = format!(
                "`{} secret set OPENROUTER_API_KEY --global`",
                crate::cli::setup::cli_name()
            );
            assert!(body.contains(&advice), "{body}");
            assert!(!body.contains("api_key_missing"), "{body}");
            assert!(!body.contains(FAKE_KEY), "{body}");
        }
        provider.join().unwrap();
    }

    #[test]
    fn rejected_key_advice_uses_the_channel_cli() {
        use crate::plexi_ai::broker::KeySource;
        for bin in ["plexi", "plexi-alpha", "plexi-beta", "plexi-pr-3555"] {
            assert_eq!(
                KeySource::GlobalSecret("OPENROUTER_API_KEY".into()).replace_hint(bin),
                format!("Replace it with `{bin} secret set OPENROUTER_API_KEY --global`.")
            );
            assert_eq!(
                KeySource::WorkspaceSecret("openrouter_personal".into()).replace_hint(bin),
                format!("Replace it with `{bin} secret set openrouter_personal` in this folder.")
            );
        }
    }

    #[test]
    fn pi_proxy_authenticates_forwards_and_records_usage() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(
            profile.path(),
            GrantSource::PluginInstance { pane_id: 42 },
            42,
        );
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let store = InMemoryKeychain::new();
        let account = keychain_user_name("openrouter-api-key");
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            upstream.local_addr().unwrap()
        );
        let post = |credential: Option<&str>| {
            post_to_proxy(&monitor, &url, credential, "fake/model", |root| {
                resolve_pi_key_from_store(&monitor, root, &store)
            })
        };
        assert_eq!(post(None).0, 401);
        assert_eq!(post(Some("fake-unknown-credential")).0, 401);
        assert_eq!(post(Some(&credential)).0, 401);
        pane.mark_live();
        assert!(!super::super::ledger::ledger_path().exists());
        let (status, body) = post(Some(&credential));
        assert_eq!(status, 503);
        assert!(body.contains("api_key_missing"));
        assert!(body.contains("plexi secret set openrouter-api-key --global"));
        assert_eq!(
            std::fs::read(super::super::ledger::ledger_path()).unwrap(),
            b""
        );
        store.add_new(&account, FAKE_KEY).unwrap();

        upstream.set_nonblocking(true).unwrap();
        assert_eq!(
            upstream.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        upstream.set_nonblocking(false).unwrap();
        let provider = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut request = BufReader::new(&mut socket);
            let mut bytes = 0;
            let mut auth_seen = false;
            loop {
                let mut line = String::new();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        bytes = value.trim().parse().unwrap();
                    }
                }
                assert!(!line
                    .to_ascii_lowercase()
                    .starts_with("x-plexi-pane-credential:"));
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    auth_seen = true;
                    assert_eq!(
                        line.split_once(':').unwrap().1.trim(),
                        format!("Bearer {FAKE_KEY}")
                    );
                }
            }
            assert!(auth_seen, "the fake provider must receive Authorization");
            let mut body = vec![0; bytes];
            request.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["stream_options"]["include_usage"], true);
            let response = "data: {\"id\":\"gen-fake\",\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"cost\":0.02}}\n\ndata: [DONE]\n\n";
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{response}", response.len()).unwrap();
        });
        let (status, body) = post(Some(&credential));
        assert_eq!(status, 200);
        assert!(body.contains("data: [DONE]"));
        assert!(!body.contains(FAKE_KEY));
        provider.join().unwrap();

        let rows = std::fs::read_to_string(super::super::ledger::ledger_path()).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(row["plugin_id"], ASSISTANT_AI_LEDGER_ID);
        assert_eq!(row["model"], "fake/model");
        assert_eq!(row["input_tokens"], 7);
        assert_eq!(row["output_tokens"], 3);
        assert_eq!(row["cost_usd"], 0.02);
        std::fs::write(
            profile.path().join("config.toml"),
            "[ai]\nglobal_daily_usd = 0.01\n",
        )
        .unwrap();
        let (status, body) = post(Some(&credential));
        assert_eq!(status, 429);
        assert!(body.contains("budget_exceeded"));
        pane.revoke();
        let replacement = test_pane(
            profile.path(),
            GrantSource::PluginInstance { pane_id: 42 },
            42,
        );
        let replacement_token =
            monitor.issue_pane_credential_for(&replacement, ASSISTANT_AI_LEDGER_ID);
        replacement.mark_live();
        assert_eq!(post(Some(&credential)).0, 401);
        assert_eq!(post(Some(&replacement_token)).0, 429);
        monitor.revoke_credential(&replacement_token);
        assert_eq!(post(Some(&replacement_token)).0, 401);
    }

    /// Stint 2119: a credential bound to an `openai-compatible` entry streams
    /// from that entry's `base_url`. No secret is resolved and no
    /// `Authorization` header is sent; a 401 names the stint key-bearing
    /// endpoints wait on; an unbound credential is refused, never sent to
    /// OpenRouter.
    #[test]
    fn pi_proxy_streams_from_a_keyless_openai_compatible_base_url() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = test_pane(profile.path(), GrantSource::DesktopInput, 4219);
        pane.mark_live();
        let credential = monitor.issue_pane_credential_for(&pane, ASSISTANT_AI_LEDGER_ID);
        let no_key = |_: &std::path::Path| -> Result<OpenRouterKey, ApiKeyError> {
            panic!("a keyless route must never resolve a secret")
        };

        let (status, body) =
            post_to_routed_proxy(&monitor, "", Some(&credential), "local-model", no_key);
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("ai_proxy_route_missing"), "{body}");

        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base_url = format!("http://{}/v1", upstream.local_addr().unwrap());
        let mut env = std::collections::HashMap::new();
        let route = super::bind_route(
            &mut env,
            &credential,
            &target("openai-compatible", Some(&base_url)),
        )
        .unwrap();
        assert_eq!(
            env.get("PLEXI_AI_PROXY_MODEL").map(String::as_str),
            Some("fake/model")
        );
        let provider = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for reply in [
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string(),
                {
                    let events = "data: {\"choices\":[{\"delta\":{\"content\":\"local hello\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{events}", events.len())
                },
            ] {
                let (mut socket, _) = upstream.accept().unwrap();
                let mut request = BufReader::new(&mut socket);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                paths.push(line);
                let mut bytes = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    assert!(!lower.starts_with("authorization:"), "{line}");
                    assert!(!lower.starts_with("x-plexi-pane-credential:"), "{line}");
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        bytes = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; bytes];
                request.read_exact(&mut body).unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["model"], "local-model");
                assert_eq!(body["stream_options"]["include_usage"], true);
                assert!(body.get("usage").is_none(), "{body}");
                socket.write_all(reply.as_bytes()).unwrap();
            }
            paths
        });
        let (status, body) =
            post_to_routed_proxy(&monitor, "", Some(&credential), "local-model", no_key);
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("endpoint_requires_key"), "{body}");
        assert!(body.contains("only to OpenRouter"), "{body}");

        let (status, body) =
            post_to_routed_proxy(&monitor, "", Some(&credential), "local-model", no_key);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("local hello"), "{body}");
        assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
        for path in provider.join().unwrap() {
            assert!(path.starts_with("POST /v1/chat/completions "), "{path}");
        }
        let rows = std::fs::read_to_string(super::super::ledger::ledger_path()).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(row["backend"], "openai-compatible", "{row}");
        assert_eq!(row["model"], "local-model");
        assert_eq!(row["input_tokens"], 5);

        drop(route);
        let (status, body) =
            post_to_routed_proxy(&monitor, "", Some(&credential), "local-model", no_key);
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("ai_proxy_route_missing"), "{body}");
    }

    #[test]
    fn pi_proxy_env_is_reserved_for_assistant_launches() {
        use crate::pane_ops::construct::{probes, McpBearer, TerminalLaunch};
        use crate::pane_ops::create::PaneContextEnv;

        let port = 41234;
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let _host_env =
            crate::host::env::set_test_env(crate::host::env::HostEnv::resolve([], None, None));
        let env = probes::env_at_backend_entry(TerminalLaunch {
            authority: test_pane(profile.path(), GrantSource::OutsideProcess, 42),
            context: PaneContextEnv {
                context_id: 1,
                name: "fixture".into(),
                description: String::new(),
                root: None,
                depth: 0,
            },
            cwd: None,
            command: None,
            ephemeral: false,
            env: vec![
                ("PLEXI_AI_PROXY_PORT".into(), "41235".into()),
                ("PLEXI_PI_ASSISTANT".into(), "1".into()),
            ],
            mcp: McpBearer::Pane,
            profile_dir: profile.path().to_owned(),
        });
        assert!(env.contains_key("PLEXI_CALL_CREDENTIAL"));
        assert!(!env.contains_key("PLEXI_AI_PROXY_PORT"));
        assert!(!env.contains_key("PLEXI_PI_ASSISTANT"));

        let mut assistant_env = std::collections::HashMap::from([(
            "PLEXI_CALL_CREDENTIAL".into(),
            "fake-pane-credential".into(),
        )]);
        super::with_test_port(port, || super::configure_pane_env(&mut assistant_env, true));
        assert_eq!(
            assistant_env.get("PLEXI_AI_PROXY_PORT"),
            Some(&port.to_string())
        );
        assert_eq!(
            assistant_env.get("PLEXI_PI_ASSISTANT").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn pi_proxy_child_env_withholds_provider_keys() {
        let mut env = std::collections::HashMap::from([
            ("OPENROUTER_API_KEY".into(), FAKE_KEY.into()),
            ("PLEXI_TEST_OPENROUTER_API_KEY".into(), FAKE_KEY.into()),
            (
                "PLEXI_TERMINAL_ENV_VALUE_OPENROUTER_API_KEY".into(),
                FAKE_KEY.into(),
            ),
            (
                "PLEXI_CALL_CREDENTIAL".into(),
                "fake-pane-credential".into(),
            ),
        ]);
        super::scrub_provider_env(&mut env);
        let mut command = std::process::Command::new("pi");
        command.env_clear().envs(env);
        assert!(command
            .get_envs()
            .all(|(_, value)| value != Some(std::ffi::OsStr::new(FAKE_KEY))));
        assert!(command
            .get_envs()
            .any(|(name, _)| name == "PLEXI_CALL_CREDENTIAL"));
    }
}
