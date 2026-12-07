//! Loopback OpenRouter relay for pane-owned Pi processes.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::broker::gate::PermissionMonitor;
use crate::broker::pane_authority::LivePaneAuthority;
use crate::config::PlexiConfig;
use crate::mcp_http::{self, RequestOutcome};

use super::backend::openrouter::{
    apply_usage_request, authorization_header, observe_chunk_usage, openrouter_endpoint,
};
use super::backend::BillingModel;
use super::broker::{resolve_pi_openrouter_key, PROXY_KEY_MISSING};
use super::ledger::{LedgerRow, RunTags};
use super::spend::{self, Caller};

const PORT_VAR: &str = "PLEXI_AI_PROXY_PORT";
const CHAT_PATH: &str = "/v1/chat/completions";
const PANE_CREDENTIAL: &str = "X-Plexi-Pane-Credential";
const MAX_CONNECTIONS: usize = spend::MAX_ACTIVE_CALLS * 2;
static PORT: OnceLock<u16> = OnceLock::new();

/// Publish the current host's port in an environment holding a fresh pane
/// credential. Assistant RPC launches call this with their own pane env.
pub(crate) fn configure_pane_env(env: &mut HashMap<String, String>) {
    env.remove(PORT_VAR);
    if let Some(port) = PORT
        .get()
        .filter(|_| env.contains_key("PLEXI_CALL_CREDENTIAL"))
    {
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

/// Start one host-owned relay. The endpoint is fixed by the OpenRouter backend.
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

fn connection(
    mut stream: TcpStream,
    monitor: &PermissionMonitor,
    endpoint: &str,
    resolve_key: impl FnOnce(&std::path::Path) -> Result<String, String>,
) -> io::Result<()> {
    let RequestOutcome::Json {
        body,
        auth: (pane, ledger_id),
    } = mcp_http::read_json_post(
        &stream,
        CHAT_PATH,
        Some(PANE_CREDENTIAL),
        mcp_http::DEFAULT_IO_TIMEOUT,
        |token| monitor.authenticate_pi_proxy(token),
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
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-:@".contains(&byte))
        })
        .map(str::to_owned);
    let (status, bytes) = match model.as_deref() {
        Some(model) => {
            let request = ProxyRequest {
                pane: &pane,
                ledger_id,
                model,
                endpoint,
            };
            match request.forward(&mut stream, body, resolve_key) {
                Ok(result) => result,
                Err(failure) => failure.write(&mut stream)?,
            }
        }
        None => Failure::new(
            400,
            "invalid_model",
            "OpenRouter requires a model identifier",
        )
        .write(&mut stream)?,
    };
    log::info!(
        "pi_proxy: pane={} model={} status={status} bytes={bytes}",
        pane.pane_id(),
        model.as_deref().unwrap_or("-")
    );
    Ok(())
}

struct ProxyRequest<'a> {
    pane: &'a LivePaneAuthority,
    ledger_id: &'static str,
    model: &'a str,
    endpoint: &'a str,
}

impl ProxyRequest<'_> {
    fn forward(
        &self,
        stream: &mut TcpStream,
        mut body: Value,
        resolve_key: impl FnOnce(&std::path::Path) -> Result<String, String>,
    ) -> Result<(u16, usize), Failure> {
        let scope = self.pane.scope();
        let config = PlexiConfig::load_with_workspace(Some(&scope.workspace_root))
            .ai
            .unwrap_or_default();
        let reservation = spend::reserve(self.ledger_id, Caller::HostTurn, &config)
            .map_err(|error| Failure::new(429, error.code(), error.to_string()))?;
        let key = resolve_key(&scope.workspace_root)
            .map_err(|error| Failure::new(503, "api_key_missing", error))?;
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
        apply_usage_request(&mut body);
        let started = Instant::now();
        let response = post_upstream(self.endpoint, &key, &body)?;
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
            "openrouter",
            BillingModel::Metered,
            Some(self.ledger_id.into()),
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
        if usage.cost.is_none() {
            if let Some(id) = generation_id.filter(|id| {
                id.len() <= 160
                    && id.starts_with("gen-")
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            }) {
                super::broker::queue_generation_cost(
                    reservation,
                    self.ledger_id.into(),
                    row_ts,
                    None,
                    id,
                    key,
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
                        "openrouter_response_failed",
                        "Plexi could not read the full OpenRouter response",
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

fn post_upstream(endpoint: &str, key: &str, body: &Value) -> Result<ureq::Response, Failure> {
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .build()
        .post(endpoint)
        .set("Content-Type", "application/json")
        .set("HTTP-Referer", "https://plexiapp.com")
        .set("X-Title", "Plexi")
        .set("Authorization", &authorization_header(key))
        .send_string(&body.to_string());
    match response {
        Ok(response) if response.status() == 200 => Ok(response),
        Err(ureq::Error::Status(401 | 403, _)) => Err(Failure::new(
            503,
            "provider_key_rejected",
            PROXY_KEY_MISSING,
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

    use crate::broker::gate::PermissionMonitor;
    use crate::broker::pane_authority::{
        CredentialScope, GrantRequest, GrantSource, LivePaneAuthority, PaneAuthority,
    };
    use crate::plexi_ai::broker::resolve_pi_key_from_store;
    use crate::workspace::secrets::{keychain_user_name, InMemoryKeychain, NonDestructiveStore};

    const FAKE_KEY: &str = "provider-fixture-2107";

    #[test]
    fn pi_proxy_authenticates_forwards_and_records_usage() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let pane = LivePaneAuthority::admitted(PaneAuthority::admit(
            profile.path(),
            GrantRequest {
                pane_id: 42,
                source: GrantSource::DesktopInput,
                parent: None,
                role: None,
                scope: CredentialScope {
                    context_id: 1,
                    workspace_root: profile.path().to_owned(),
                },
                workspace_secret_root: None,
                agent_command: true,
                spawned_by: "human".into(),
            },
        ));
        let credential = monitor.issue_pane_credential(&pane);
        let store = InMemoryKeychain::new();
        let account = keychain_user_name("openrouter-api-key");
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            upstream.local_addr().unwrap()
        );
        let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let post = |credential: Option<&str>| {
            let addr = proxy.local_addr().unwrap();
            let credential = credential.map(str::to_owned);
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
                match request.send_string(r#"{"model":"fake/model","stream":true,"messages":[]}"#) {
                    Ok(response) | Err(ureq::Error::Status(_, response)) => {
                        (response.status(), response.into_string().unwrap())
                    }
                    Err(error) => panic!("proxy request failed: {error}"),
                }
            });
            super::connection(proxy.accept().unwrap().0, &monitor, &url, |root| {
                resolve_pi_key_from_store(&monitor, root, &store)
            })
            .unwrap();
            client.join().unwrap()
        };
        assert_eq!(post(None).0, 401);
        assert_eq!(post(Some("fake-unknown-credential")).0, 401);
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
        assert_eq!(post(Some(&credential)).0, 401);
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
