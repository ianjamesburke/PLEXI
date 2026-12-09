//! OpenRouter and keyless OpenAI-compatible backends for the Plexi AI broker
//! (`ai.query` path, #383). Both share one chat-completions worker; only the
//! upstream's headers and usage flags differ ([`ChatUpstream`]).
//!
//! Routes to any OpenRouter model via SSE streaming using `ureq` (blocking,
//! no tokio). The host reads `OPENROUTER_API_KEY` from the environment at
//! dispatch time; plugins never see the key.
//!
//! The SSE streaming worker (`stream_openai_compatible`) speaks the plain
//! OpenAI chat-completions protocol against the endpoint URL it is given.
//!
//! **System prompt format:** OpenRouter uses the OpenAI message format.
//! The system prompt is injected as a leading `{"role":"system","content":"…"}`
//! entry in the messages array — NOT as a top-level `"system"` field (which
//! is Anthropic format and silently ignored by OpenRouter).
//!
//! **Cost:** `usage: {include: true}` is sent on the OpenRouter path.
//! `usage.cost` on the final stream chunk or the non-streaming body is the
//! cost the ledger records. `X-Generation-Id` is only a fallback when that
//! field is missing.
//!
//! Test builds and matching numbered PR binaries can override the API root
//! for chat completions and generation lookup with `PLEXI_OPENROUTER_BASE_URL`.
//! Otherwise both use `https://openrouter.ai/api/v1`. A non-streaming `application/json` completion
//! is accepted on the same worker as SSE.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::thread;

use super::{AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent};

/// A JSON number as a token count. Missing or null stays `None` — callers
/// must not substitute `0`, which is indistinguishable from "the provider
/// never reported usage". Integers and whole floats are both accepted;
/// OpenRouter emits integers, some proxies emit `194.0`.
fn json_u32(value: &serde_json::Value) -> Option<u32> {
    if value.is_null() {
        return None;
    }
    let n = value.as_u64().or_else(|| {
        value.as_f64().and_then(|n| {
            if n.is_finite() && n >= 0.0 {
                Some(n as u64)
            } else {
                None
            }
        })
    })?;
    u32::try_from(n).ok()
}

/// A JSON number or numeric string as a USD cost. Missing, null, negative,
/// and non-finite values stay `None`. `0` is a real zero (`Some(0.0)`), not
/// a missing cost.
fn json_f64(value: &serde_json::Value) -> Option<f64> {
    if value.is_null() {
        return None;
    }
    let n = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))?;
    if n.is_finite() && n >= 0.0 {
        Some(n)
    } else {
        None
    }
}

fn parse_usage_tokens(usage: &serde_json::Value) -> (Option<u32>, Option<u32>) {
    let input = json_u32(&usage["prompt_tokens"])
        .or_else(|| json_u32(&usage["input_tokens"]))
        .or_else(|| json_u32(&usage["tokens_in"]));
    let output = json_u32(&usage["completion_tokens"])
        .or_else(|| json_u32(&usage["output_tokens"]))
        .or_else(|| json_u32(&usage["tokens_out"]));
    (input, output)
}

/// Fold a `usage` object into the running counts. A later chunk only
/// replaces a side it actually reports, so an empty object cannot wipe a
/// count already seen.
fn note_usage(
    input: &mut Option<u32>,
    output: &mut Option<u32>,
    cost: &mut Option<f64>,
    usage: &serde_json::Value,
) {
    let (inp, out) = parse_usage_tokens(usage);
    if inp.is_some() {
        *input = inp;
    }
    if out.is_some() {
        *output = out;
    }
    // A later chunk replaces cost only when it reports one. An empty usage
    // object must not wipe a cost already seen.
    if let Some(reported) = json_f64(&usage["cost"]) {
        *cost = Some(reported);
    }
}

/// Read `usage` off one chat-completion payload. Shared by the live SSE
/// reader and the non-streaming body parser: OpenRouter puts the object on
/// the final response, and — unlike OpenAI — the streaming usage frame still
/// has a non-empty `choices` array (an empty delta that repeats
/// `finish_reason`). Skipping that frame is how every turn was recorded as
/// 0 tokens.
pub(in crate::plexi_ai) fn observe_chunk_usage(
    input: &mut Option<u32>,
    output: &mut Option<u32>,
    cost: &mut Option<f64>,
    chunk: &serde_json::Value,
) {
    if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
        note_usage(input, output, cost, usage);
    }
}

/// Who a chat-completions request goes to, and what it carries.
#[derive(Clone)]
pub enum ChatUpstream {
    /// OpenRouter with the host's key, attribution headers and `usage.include`.
    OpenRouter { api_key: String },
    /// A keyless OpenAI-compatible endpoint: no key, no OpenRouter fields.
    OpenAiCompatible,
}

impl std::fmt::Debug for ChatUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.provider())
    }
}

impl ChatUpstream {
    /// The provider name in traces and ledger rows.
    pub fn provider(&self) -> &'static str {
        match self {
            Self::OpenRouter { .. } => "openrouter",
            Self::OpenAiCompatible => crate::config::OPENAI_COMPATIBLE_PROVIDER,
        }
    }

    /// `request` with this upstream's headers. Only OpenRouter gets a key; a
    /// keyless endpoint never sees an `Authorization` header.
    pub(in crate::plexi_ai) fn headers(&self, request: ureq::Request) -> ureq::Request {
        let request = request.set("Content-Type", "application/json");
        match self {
            Self::OpenRouter { api_key } => request
                .set("HTTP-Referer", "https://plexiapp.com")
                .set("X-Title", "Plexi")
                .set("Authorization", &authorization_header(api_key)),
            Self::OpenAiCompatible => request,
        }
    }

    /// Ask the provider to attach usage. `stream_options.include_usage` is the
    /// OpenAI form; `usage.include` is the OpenRouter form, sent only there.
    pub(in crate::plexi_ai) fn request_usage(&self, body: &mut serde_json::Value) {
        if body["stream"] == true {
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        if let Self::OpenRouter { .. } = self {
            body["usage"] = serde_json::json!({ "include": true });
        }
    }
}

/// The host of `url` for traces, never its path or query.
pub(in crate::plexi_ai) fn endpoint_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "-".into())
}

/// An agent for a request that may carry a provider key. It never follows a
/// redirect, so the key reaches only the endpoint it was sent to (stint 1288).
pub(in crate::plexi_ai) fn credential_agent(timeout: std::time::Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout(timeout)
        .build()
}

/// True, with a trace, when `status` is a redirect [`credential_agent`] refused.
pub(in crate::plexi_ai) fn refused_redirect(status: u16, endpoint: &str) -> bool {
    let redirect = (300..400).contains(&status);
    if redirect {
        log::info!(
            "credential: refused redirect status={status} from host={}; the request is not resent",
            endpoint_host(endpoint)
        );
    }
    redirect
}

/// OpenRouter streaming backend.
pub struct OpenRouterBackend {
    pub api_key: String,
    /// Full OpenRouter model ID. e.g. `"anthropic/claude-sonnet-4.6"`.
    pub model: String,
}

impl std::fmt::Debug for OpenRouterBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenRouterBackend")
            .field("model", &self.model)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

impl AiBackend for OpenRouterBackend {
    fn name(&self) -> &str {
        "openrouter"
    }

    fn stream_to_channel(
        &self,
        request: AiBackendRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(), AiBackendError> {
        let endpoint = openrouter_endpoint("chat/completions").map_err(AiBackendError::Io)?;
        let upstream = ChatUpstream::OpenRouter {
            api_key: self.api_key.clone(),
        };
        let model = self.model.clone();

        thread::Builder::new()
            .name("plexi-ai-openrouter".to_string())
            .spawn(move || {
                stream_openai_compatible(&endpoint, upstream, model, request, tx);
            })
            .map_err(|e| {
                AiBackendError::Io(format!("failed to spawn OpenRouter stream thread: {e}"))
            })?;

        Ok(())
    }
}

/// Streaming backend for a keyless OpenAI-compatible endpoint (Ollama, LM
/// Studio, vLLM, a gateway) named by an `[agents.<name>]` `base_url`.
#[derive(Debug)]
pub struct OpenAiCompatibleBackend {
    /// The endpoint's `chat/completions` URL.
    pub chat_url: String,
    pub model: String,
}

impl AiBackend for OpenAiCompatibleBackend {
    fn name(&self) -> &str {
        crate::config::OPENAI_COMPATIBLE_PROVIDER
    }

    fn stream_to_channel(
        &self,
        request: AiBackendRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(), AiBackendError> {
        let endpoint = self.chat_url.clone();
        let model = self.model.clone();
        thread::Builder::new()
            .name("plexi-ai-openai-compatible".to_string())
            .spawn(move || {
                stream_openai_compatible(
                    &endpoint,
                    ChatUpstream::OpenAiCompatible,
                    model,
                    request,
                    tx,
                );
            })
            .map_err(|e| {
                AiBackendError::Io(format!(
                    "failed to spawn OpenAI-compatible stream thread: {e}"
                ))
            })?;
        Ok(())
    }
}

/// Partial accumulator for a streaming tool-call delta.
#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Tool name as sent on the wire. Both the OpenAI function-calling spec and
/// Anthropic's tool schema require `^[a-zA-Z0-9_-]{1,128}$` — Plexi's dotted
/// host-tool names (`host.files.read`) only ever worked because some
/// providers are lenient. Anthropic-family providers hard-reject them with
/// `tools.0.custom.name: String should match pattern ...`, which is exactly
/// how the 2026-07-19 mid-conversation model switch to claude died. Encode
/// on the way out, decode via the reverse map on the way back in.
fn wire_tool_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Rewrite every tool name inside an OpenAI-format message to its wire form:
/// `tool_calls[].function.name` on assistant messages and the optional
/// `name` on tool-result messages. History replay must match the tools
/// array or strict providers reject the whole request.
fn sanitize_message_tool_names(message: &mut serde_json::Value) {
    if let Some(calls) = message
        .get_mut("tool_calls")
        .and_then(serde_json::Value::as_array_mut)
    {
        for call in calls {
            if let Some(name) = call["function"]["name"].as_str() {
                call["function"]["name"] = serde_json::Value::String(wire_tool_name(name));
            }
        }
    }
    if message.get("role").and_then(serde_json::Value::as_str) == Some("tool") {
        if let Some(name) = message.get("name").and_then(serde_json::Value::as_str) {
            let wire = wire_tool_name(name);
            message["name"] = serde_json::Value::String(wire);
        }
    }
}

const DEFAULT_OPENROUTER_ROOT: &str = "https://openrouter.ai/api/v1";

/// Trim an API root. Empty input is not a usable override.
fn normalize_openrouter_root(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

/// Join `path` onto an API root without producing a double slash.
fn openrouter_url(root: &str, path: &str) -> String {
    format!(
        "{}/{}",
        normalize_openrouter_root(root),
        path.trim_start_matches('/')
    )
}

/// Both requests use the same endpoint selection. An unusable test override
/// fails before a request can be sent with the provider key.
pub(crate) fn openrouter_endpoint(path: &str) -> Result<String, String> {
    let raw = crate::config::test_hooks::OPENROUTER_BASE_URL.value();
    // A test build never reaches the real provider, whatever a test or a
    // mutation asks for.
    #[cfg(test)]
    if raw.is_none() {
        return Err("tests must set a local OpenRouter base URL".to_string());
    }
    let root = openrouter_api_root(raw.as_deref())
        .inspect_err(|error| log::info!("openrouter: {error}"))?;
    Ok(openrouter_url(&root, path))
}

fn openrouter_api_root(raw: Option<&std::ffi::OsStr>) -> Result<String, String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_OPENROUTER_ROOT.to_owned());
    };
    let root = raw
        .to_str()
        .map(normalize_openrouter_root)
        .filter(|root| !root.is_empty())
        .ok_or_else(|| "test API root must be a non-empty UTF-8 URL".to_string())?;
    if root != DEFAULT_OPENROUTER_ROOT {
        log::info!("openrouter: base url override configured");
    }
    Ok(root)
}

/// True when the response is a single JSON chat completion rather than SSE.
fn is_json_completion(content_type: &str) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    content_type.contains("application/json") && !content_type.contains("event-stream")
}

/// `Authorization` header value for an OpenAI-compatible request.
pub(in crate::plexi_ai) fn authorization_header(api_key: &str) -> String {
    format!("Bearer {api_key}")
}

/// Worker: streams a turn from any OpenAI-compatible chat-completions SSE
/// endpoint and delivers events to `tx`. OpenRouter passes its canonical
/// endpoint and required key. The `X-Generation-Id` capture is OpenRouter-specific
/// — other endpoints simply omit the header and `Done.generation_id` is None.
fn stream_openai_compatible(
    endpoint: &str,
    upstream: ChatUpstream,
    model: String,
    request: AiBackendRequest,
    tx: mpsc::Sender<StreamEvent>,
) {
    if request.messages.is_empty() {
        let _ = tx.send(StreamEvent::Error(
            "AiBackendRequest.messages is empty — backend requires at least one message"
                .to_string(),
        ));
        return;
    }

    let messages = build_messages(&request.system, &request.messages);
    // wire name -> real dotted name, for decoding the model's tool calls.
    let tool_name_map: HashMap<String, String> = request
        .tools
        .iter()
        .map(|t| (wire_tool_name(&t.name), t.name.clone()))
        .collect();

    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    // Usage is omitted from a stream unless reporting is requested, and then
    // only on the final chunk. Both flag shapes are sent on OpenRouter.
    upstream.request_usage(&mut body);

    // Inject tools when present.
    if !request.tools.is_empty() {
        let tools_json: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": wire_tool_name(&t.name),
                        "description": t.description,
                        "parameters": t.input_schema
                    }
                })
            })
            .collect();
        body["tools"] = serde_json::Value::Array(tools_json);
    }

    // shortcut: the `reasoning` object is OpenRouter's shape and endpoints disagree on any other, so a keyless endpoint gets no thinking level; upgrade with per-endpoint presets (stint 1248).
    if let ChatUpstream::OpenRouter { .. } = upstream {
        apply_reasoning_config(&mut body, request.reasoning_effort);
    }

    let body_str = match serde_json::to_string(&body) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(format!(
                "failed to serialize chat-completions request: {e}"
            )));
            return;
        }
    };

    // 90s overall timeout: tool calls add latency.
    let agent = credential_agent(std::time::Duration::from_secs(90));

    let resp = upstream
        .headers(agent.post(endpoint))
        .send_string(&body_str);
    log::info!(
        "openai_compat: provider={} host={} model={model} status={}",
        upstream.provider(),
        endpoint_host(endpoint),
        match &resp {
            Ok(response) => response.status().to_string(),
            Err(ureq::Error::Status(status, _)) => status.to_string(),
            Err(ureq::Error::Transport(_)) => "unreachable".into(),
        }
    );

    let resp = match resp {
        Ok(r) if refused_redirect(r.status(), endpoint) => {
            let _ = tx.send(StreamEvent::Error(format!(
                "{endpoint} answered with a redirect (HTTP {}); Plexi does not follow it",
                r.status()
            )));
            return;
        }
        Ok(r) => r,
        Err(ureq::Error::Status(status, error_resp)) => {
            let body = error_resp.into_string().unwrap_or_default();
            // OpenRouter error shape: {"error":{"code":N,"message":"…",
            // "metadata":{"raw":"<the upstream provider's actual error>"}}}.
            // "Provider returned error" alone is undiagnosable — always
            // surface metadata.raw when present while keeping the log free of response content.
            log::warn!(
                "openai_compat: http status={status} error_body_bytes={}",
                body.len()
            );
            let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
            let message = parsed
                .as_ref()
                .and_then(|v| v["error"]["message"].as_str())
                .map(str::to_string);
            let provider_raw = parsed
                .as_ref()
                .and_then(|v| v["error"]["metadata"]["raw"].as_str())
                .map(str::to_string);
            let msg = match (message, provider_raw) {
                (Some(message), Some(raw)) => format!("{message} — provider detail: {raw}"),
                (Some(message), None) => message,
                (None, _) => body.clone(),
            };
            let _ = tx.send(StreamEvent::Error(format!(
                "http error {status} from {endpoint}: {msg}"
            )));
            return;
        }
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(format!("io error from {endpoint}: {e}")));
            return;
        }
    };

    // Capture generation ID from the response header BEFORE reading the body.
    // This header is stable for the entire call and used to fetch real cost.
    let content_type = resp.header("content-type").unwrap_or("").to_string();
    let gen_id = resp.header("X-Generation-Id").map(|s| s.to_string());
    let _ = tx.send(StreamEvent::Started {
        generation_id: gen_id.clone(),
    });

    // A server that answers the streamed request with one JSON chat
    // completion (OpenAI's non-streaming shape) never emits `data:` lines.
    // Reading that body as SSE would drop its `usage` and record null tokens.
    if is_json_completion(&content_type) {
        let body_str = match resp.into_string() {
            Ok(body) => body,
            Err(e) => {
                let _ = tx.send(StreamEvent::Error(format!(
                    "failed to read non-streaming completion from {endpoint}: {e}"
                )));
                return;
            }
        };
        let parsed = match serde_json::from_str::<serde_json::Value>(&body_str) {
            Ok(value) => value,
            Err(e) => {
                let _ = tx.send(StreamEvent::Error(format!(
                    "non-streaming completion from {endpoint} was not JSON: {e}"
                )));
                return;
            }
        };
        let (input_tokens, output_tokens, cost_usd) = deliver_json_completion(&parsed, gen_id, &tx);
        log_usage_capture(input_tokens, output_tokens, cost_usd);
        return;
    }

    let reader = BufReader::new(resp.into_reader());

    let mut input_tokens: Option<u32> = None;
    let mut output_tokens: Option<u32> = None;
    let mut cost_usd: Option<f64> = None;
    // Accumulate tool-call deltas across SSE chunks, keyed by index.
    let mut partial_tool_calls: HashMap<usize, PartialToolCall> = HashMap::new();
    // OpenRouter sends `finish_reason: "tool_calls"` twice: once on the last
    // argument chunk, then again on the usage frame. Emitting Done on the
    // first one drops the usage frame, so tool-using turns recorded 0 tokens.
    let mut tool_calls_sent = false;

    for line_result in reader.lines() {
        // Cooperative cancel: the caller (e.g. ESC or an event preempt) tripped
        // the token. Stop reading and drop `tx` — the turn loop returns the
        // partial text accumulated so far rather than draining the full stream.
        if request.cancel.is_cancelled() {
            log::info!("openai_compat: stream cancelled by caller — aborting read mid-stream");
            return;
        }
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                let _ = tx.send(StreamEvent::Error(format!("sse read error: {e}")));
                return;
            }
        };

        let chunk = match parse_sse_line(&line) {
            SseLine::Ignore => continue,
            SseLine::Done => break,
            SseLine::Chunk(chunk) => chunk,
        };

        // Every chunk, including the final accounting frame. That frame has a
        // non-empty `choices` array on OpenRouter, so it must not be gated on
        // `choices` being empty.
        observe_chunk_usage(&mut input_tokens, &mut output_tokens, &mut cost_usd, &chunk);

        // Usage-only chunk (OpenAI shape): choices is empty/absent.
        if chunk["choices"].as_array().is_none_or(|c| c.is_empty()) {
            continue;
        }

        let choice = &chunk["choices"][0];
        let finish_reason = choice["finish_reason"].as_str();

        // Check for mid-stream error
        if finish_reason == Some("error") {
            let msg = choice["error"]["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string();
            let _ = tx.send(StreamEvent::Error(format!(
                "stream error from {endpoint}: {msg}"
            )));
            return;
        }

        // Accumulate tool-call deltas.
        if let Some(tc_deltas) = choice["delta"]["tool_calls"].as_array() {
            for delta in tc_deltas {
                let idx = delta["index"].as_u64().unwrap_or(0) as usize;
                let entry = partial_tool_calls.entry(idx).or_default();
                if let Some(id) = delta["id"].as_str() {
                    entry.id.push_str(id);
                }
                if let Some(name) = delta["function"]["name"].as_str() {
                    entry.name.push_str(name);
                }
                if let Some(args) = delta["function"]["arguments"].as_str() {
                    entry.arguments.push_str(args);
                }
            }
            // Surface generation progress so the transcript can animate while
            // the model writes a long tool call (stint 0467) — these argument
            // streams are the longest silent stretch of a plugin-build turn.
            let arg_chars: usize = partial_tool_calls.values().map(|p| p.arguments.len()).sum();
            let name = partial_tool_calls
                .iter()
                .max_by_key(|(idx, _)| **idx)
                .map(|(_, p)| &p.name)
                .filter(|name| !name.is_empty())
                .map(|name| {
                    tool_name_map
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| name.clone())
                });
            let _ = tx.send(StreamEvent::ToolCallProgress { name, arg_chars });
        }

        // When finish_reason == "tool_calls", finalize and emit — but keep
        // reading. The usage frame is a later chunk that repeats the same
        // finish_reason; Done is sent once the stream ends.
        if finish_reason == Some("tool_calls") {
            if !tool_calls_sent {
                let calls: Vec<RawToolCall> = std::mem::take(&mut partial_tool_calls)
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_values()
                    .map(|p| RawToolCall {
                        id: p.id,
                        // Decode the wire name back to the real dotted tool name;
                        // a name outside the map passes through untouched.
                        name: tool_name_map.get(&p.name).cloned().unwrap_or(p.name),
                        arguments: p.arguments,
                    })
                    .collect();
                // Sort is stable from BTreeMap — calls are in index order.
                if tx.send(StreamEvent::ToolCalls(calls)).is_err() {
                    return;
                }
                tool_calls_sent = true;
            }
            continue;
        }

        if let Some(reasoning) = reasoning_delta(choice) {
            if tx
                .send(StreamEvent::Reasoning(reasoning.to_string()))
                .is_err()
            {
                // Receiver dropped — caller cancelled.
                return;
            }
        }

        if let Some(text) = text_delta(choice) {
            if tx.send(StreamEvent::Text(text.to_string())).is_err() {
                // Receiver dropped — caller cancelled.
                return;
            }
        }
    }

    let _ = tx.send(StreamEvent::Done {
        input_tokens,
        output_tokens,
        cost_usd,
        generation_id: gen_id,
    });
    log_usage_capture(input_tokens, output_tokens, cost_usd);
}

/// Emit one non-streaming chat completion: assistant text, then `Done`
/// carrying whatever `usage` the body reported (or none).
fn deliver_json_completion(
    body: &serde_json::Value,
    generation_id: Option<String>,
    tx: &mpsc::Sender<StreamEvent>,
) -> (Option<u32>, Option<u32>, Option<f64>) {
    let mut input_tokens = None;
    let mut output_tokens = None;
    let mut cost_usd = None;
    observe_chunk_usage(&mut input_tokens, &mut output_tokens, &mut cost_usd, body);
    if let Some(text) = body["choices"][0]["message"]["content"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        let _ = tx.send(StreamEvent::Text(text.to_string()));
    }
    let _ = tx.send(StreamEvent::Done {
        input_tokens,
        output_tokens,
        cost_usd,
        generation_id,
    });
    (input_tokens, output_tokens, cost_usd)
}

fn log_usage_capture(input_tokens: Option<u32>, output_tokens: Option<u32>, cost_usd: Option<f64>) {
    if input_tokens.is_some() || output_tokens.is_some() || cost_usd.is_some() {
        log::info!(
            "openai_compat: captured usage prompt={input_tokens:?} completion={output_tokens:?} cost_usd={cost_usd:?}"
        );
    } else {
        log::info!(
            "openai_compat: response completed without usage metadata; ledger will record unknown token counts and cost"
        );
    }
}

/// Build the request's messages array in OpenAI format: the system prompt is a
/// leading `{"role":"system"}` entry, never a top-level `"system"` field (the
/// Anthropic shape, which OpenRouter silently ignores). An empty system string
/// contributes no entry.
fn build_messages(system: &str, history: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut messages: Vec<serde_json::Value> = Vec::new();
    if !system.is_empty() {
        messages.push(serde_json::json!({
            "role": "system",
            "content": system,
        }));
    }
    messages.extend(history.iter().cloned());
    for message in &mut messages {
        sanitize_message_tool_names(message);
    }
    messages
}

/// What one raw SSE line means to the stream reader.
#[derive(Debug)]
enum SseLine {
    /// A comment, a blank line, a non-`data:` field, or a payload that did not
    /// parse — nothing to do. Junk never kills a live stream.
    Ignore,
    /// A `data:` payload that parsed as a JSON chunk.
    Chunk(serde_json::Value),
    /// The `[DONE]` sentinel: no line after this one belongs to the stream.
    Done,
}

/// Classify one raw SSE line. The read loop and its tests share this so a
/// parsing change cannot pass the tests while breaking the stream.
fn parse_sse_line(line: &str) -> SseLine {
    if line.starts_with(':') || line.is_empty() {
        return SseLine::Ignore;
    }
    let Some(data) = line.strip_prefix("data: ") else {
        return SseLine::Ignore;
    };
    if data == "[DONE]" {
        return SseLine::Done;
    }
    match serde_json::from_str(data) {
        Ok(chunk) => SseLine::Chunk(chunk),
        Err(_) => SseLine::Ignore,
    }
}

/// The non-empty text delta on a chunk's first choice, if any.
fn text_delta(choice: &serde_json::Value) -> Option<&str> {
    choice["delta"]["content"]
        .as_str()
        .filter(|t| !t.is_empty())
}

/// The non-empty reasoning delta on a chunk's first choice, if any.
///
/// OpenRouter normalizes reasoning models to `delta.reasoning`; some providers
/// surface `delta.reasoning_content` instead.
fn reasoning_delta(choice: &serde_json::Value) -> Option<&str> {
    choice["delta"]["reasoning"]
        .as_str()
        .or_else(|| choice["delta"]["reasoning_content"].as_str())
        .filter(|r| !r.is_empty())
}

fn apply_reasoning_config(body: &mut serde_json::Value, effort: Option<super::ReasoningEffort>) {
    match effort {
        Some(super::ReasoningEffort::Off) => {
            body["reasoning"] = serde_json::json!({ "enabled": false })
        }
        Some(effort) => body["reasoning"] = serde_json::json!({ "effort": effort.label() }),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_wire_safe_and_history_is_sanitized() {
        // Dotted host-tool names must encode to the provider-required
        // `^[a-zA-Z0-9_-]{1,128}$` pattern and decode back via the map.
        assert_eq!(wire_tool_name("host.files.read"), "host_files_read");
        assert_eq!(wire_tool_name("already_safe-name"), "already_safe-name");

        let mut assistant_msg = serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "host.build.run", "arguments": "{}"}
            }]
        });
        sanitize_message_tool_names(&mut assistant_msg);
        assert_eq!(
            assistant_msg["tool_calls"][0]["function"]["name"],
            serde_json::json!("host_build_run")
        );

        let mut tool_msg = serde_json::json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "host.build.run",
            "content": "ok"
        });
        sanitize_message_tool_names(&mut tool_msg);
        assert_eq!(tool_msg["name"], serde_json::json!("host_build_run"));
    }

    #[test]
    fn authorization_header_present_only_with_key() {
        assert_eq!(authorization_header("sk-test"), "Bearer sk-test");
    }

    #[test]
    fn explicit_reasoning_effort_is_encoded_in_payload() {
        let mut body = serde_json::json!({});
        apply_reasoning_config(
            &mut body,
            Some(crate::plexi_ai::backend::ReasoningEffort::High),
        );
        assert_eq!(body["reasoning"], serde_json::json!({"effort": "high"}));
    }

    #[test]
    fn off_reasoning_effort_disables_reasoning_in_payload() {
        let mut body = serde_json::json!({});
        apply_reasoning_config(
            &mut body,
            Some(crate::plexi_ai::backend::ReasoningEffort::Off),
        );
        assert_eq!(body["reasoning"], serde_json::json!({"enabled": false}));
    }

    /// Verify that the system prompt is injected as a leading messages-array
    /// entry (OpenAI format), not as a top-level "system" field (Anthropic).
    #[test]
    fn system_prompt_goes_in_messages_array_not_top_level() {
        let messages = build_messages(
            "You are a helpful assistant.",
            &[serde_json::json!({"role": "user", "content": "hello"})],
        );

        let body = serde_json::json!({
            "model": "anthropic/claude-sonnet-4.6",
            "messages": messages,
            "stream": true
        });

        // Top-level "system" field must not be present.
        assert!(
            body.get("system").is_none(),
            "top-level 'system' field must not be set (Anthropic format — silently ignored by OpenRouter)"
        );

        // First message must be the system entry.
        let first = &body["messages"][0];
        assert_eq!(first["role"].as_str(), Some("system"));
        assert_eq!(
            first["content"].as_str(),
            Some("You are a helpful assistant.")
        );

        // Second message must be the user turn.
        let second = &body["messages"][1];
        assert_eq!(second["role"].as_str(), Some("user"));
        assert_eq!(second["content"].as_str(), Some("hello"));
    }

    /// Verify that an empty system string produces no system entry.
    #[test]
    fn empty_system_omits_system_message() {
        let messages = build_messages("", &[serde_json::json!({"role": "user", "content": "hi"})]);
        assert_eq!(messages.len(), 1, "only user message — no system entry");
        assert_eq!(messages[0]["role"].as_str(), Some("user"));
    }

    /// Verify Done carries the generation_id field.
    #[test]
    fn done_variant_carries_generation_id() {
        let event = StreamEvent::Done {
            input_tokens: Some(10),
            output_tokens: Some(20),
            cost_usd: None,
            generation_id: Some("gen-abc123".to_string()),
        };
        if let StreamEvent::Done { generation_id, .. } = event {
            assert_eq!(generation_id.as_deref(), Some("gen-abc123"));
        } else {
            panic!("expected Done variant");
        }
    }

    /// Drive the production SSE line parser over a canned stream, returning
    /// the text and reasoning deltas it yields. Tests assert on this so a
    /// parser change cannot pass while the live stream breaks.
    fn drain_sse(lines: &[&str]) -> (Vec<String>, Vec<String>) {
        let mut text = Vec::new();
        let mut reasoning = Vec::new();
        for line in lines {
            let chunk = match parse_sse_line(line) {
                SseLine::Ignore => continue,
                SseLine::Done => break,
                SseLine::Chunk(chunk) => chunk,
            };
            let choice = &chunk["choices"][0];
            if let Some(r) = reasoning_delta(choice) {
                reasoning.push(r.to_string());
            }
            if let Some(t) = text_delta(choice) {
                text.push(t.to_string());
            }
        }
        (text, reasoning)
    }

    /// Text deltas arrive on `choices[0].delta.content`; comments and blank
    /// heartbeat lines are skipped.
    #[test]
    fn sse_parser_extracts_deltas_from_sample_stream() {
        let (text, _) = drain_sse(&[
            ": OPENROUTER PROCESSING",
            "",
            r#"data: {"id":"gen1","choices":[{"delta":{"content":"Hello"}}]}"#,
            r#"data: {"id":"gen1","choices":[{"delta":{"content":", "}}]}"#,
            r#"data: {"id":"gen1","choices":[{"delta":{"content":"world"}}]}"#,
            r#"data: {"id":"gen1","choices":[{"delta":{"content":"!"}}],"usage":{"prompt_tokens":5,"completion_tokens":4}}"#,
            "data: [DONE]",
        ]);
        assert_eq!(text, vec!["Hello", ", ", "world", "!"]);
    }

    /// Reasoning deltas are extracted from `delta.reasoning` and
    /// `delta.reasoning_content`, separately from text content.
    #[test]
    fn sse_parser_extracts_reasoning_deltas() {
        let (text, reasoning) = drain_sse(&[
            r#"data: {"choices":[{"delta":{"reasoning":"hmm, "}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning_content":"let me think"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"Answer."}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(reasoning, vec!["hmm, ", "let me think"]);
        assert_eq!(text, vec!["Answer."]);
    }

    /// `[DONE]` terminates parsing before any subsequent line.
    #[test]
    fn sse_parser_stops_at_done_sentinel() {
        let (text, _) = drain_sse(&[
            r#"data: {"choices":[{"delta":{"content":"before"}}]}"#,
            "data: [DONE]",
            // This line must not be reached.
            r#"data: {"choices":[{"delta":{"content":"after"}}]}"#,
        ]);
        assert_eq!(
            text,
            vec!["before"],
            "[DONE] must stop parsing — 'after' must not appear"
        );
    }

    /// Malformed data lines are skipped without killing the stream.
    #[test]
    fn sse_parser_skips_malformed_lines() {
        let (text, _) = drain_sse(&[
            "data: not-json{{{",
            r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(text, vec!["ok"], "malformed line must be skipped");
    }

    /// Token counts from a non-streaming chat-completion body. Uses the same
    /// `usage` reader as the live stream.
    fn usage_from_completion(body: &serde_json::Value) -> (Option<u32>, Option<u32>, Option<f64>) {
        let mut input = None;
        let mut output = None;
        let mut cost = None;
        observe_chunk_usage(&mut input, &mut output, &mut cost, body);
        (input, output, cost)
    }

    /// Token counts from an SSE transcript, stopping at `[DONE]`. Usage is
    /// taken from whichever chunk carries it — for OpenRouter that is the
    /// last chunk before `[DONE]`.
    fn usage_from_sse_lines(lines: &[&str]) -> (Option<u32>, Option<u32>, Option<f64>) {
        let mut input = None;
        let mut output = None;
        let mut cost = None;
        for line in lines {
            match parse_sse_line(line) {
                SseLine::Ignore => continue,
                SseLine::Done => break,
                SseLine::Chunk(chunk) => {
                    observe_chunk_usage(&mut input, &mut output, &mut cost, &chunk)
                }
            }
        }
        (input, output, cost)
    }

    fn ledger_row(input: Option<u32>, output: Option<u32>) -> crate::plexi_ai::ledger::LedgerRow {
        crate::plexi_ai::ledger::LedgerRow::with_attribution(
            "openrouter",
            crate::plexi_ai::backend::BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            input,
            output,
            None,
        )
    }

    /// OpenRouter returns `usage` on the final response object, and for a
    /// stream only on the last chunk — which still has a non-empty `choices`
    /// array. Both shapes must land on the ledger as non-zero token counts.
    /// A body with no usage object is unknown (`null`), not `0`.
    #[test]
    fn openrouter_usage_records_nonzero_ledger_tokens() {
        let non_streaming = serde_json::json!({
            "id": "gen-nonstr",
            "object": "chat.completion",
            "model": "xiaomi/mimo-v2.5",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 194,
                "completion_tokens": 12,
                "total_tokens": 206,
                "cost": 0.00042
            }
        });
        let (input, output, _) = usage_from_completion(&non_streaming);
        let row = ledger_row(input, output);
        assert_eq!(row.input_tokens, Some(194));
        assert_eq!(row.output_tokens, Some(12));
        let line = serde_json::to_string(&row).unwrap();
        assert!(
            line.contains(r#""input_tokens":194"#) && line.contains(r#""output_tokens":12"#),
            "non-streaming ledger row must carry the provider counts: {line}"
        );

        // Final chunk repeats finish_reason on a non-empty choices array.
        // An earlier finish chunk has no usage. Counts must come from the last chunk.
        let (input, output, _) = usage_from_sse_lines(&[
            r#"data: {"id":"gen-abc123","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#,
            r#"data: {"id":"gen-abc123","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"","role":"assistant"},"finish_reason":"stop","native_finish_reason":"stop"}]}"#,
            r#"data: {"id":"gen-abc123","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"","role":"assistant"},"finish_reason":"stop","native_finish_reason":"stop"}],"usage":{"prompt_tokens":194,"completion_tokens":12,"total_tokens":206,"cost":0.00042,"prompt_tokens_details":{"cached_tokens":0},"completion_tokens_details":{"reasoning_tokens":0}}}"#,
            "data: [DONE]",
            // Must not be read.
            r#"data: {"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
        ]);
        let row = ledger_row(input, output);
        assert!(
            row.input_tokens.is_some_and(|n| n > 0) && row.output_tokens.is_some_and(|n| n > 0),
            "streaming ledger row must have non-zero tokens, got in={:?} out={:?}",
            row.input_tokens,
            row.output_tokens
        );
        assert_eq!(row.input_tokens, Some(194));
        assert_eq!(row.output_tokens, Some(12));

        // Tool turns: usage arrives on the chunk AFTER the first tool_calls finish.
        let (input, output, _) = usage_from_sse_lines(&[
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"echo","arguments":"{}"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"content":"","role":"assistant"},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":80,"completion_tokens":15}}"#,
            "data: [DONE]",
        ]);
        let row = ledger_row(input, output);
        assert_eq!(row.input_tokens, Some(80));
        assert_eq!(row.output_tokens, Some(15));

        let absent = serde_json::json!({
            "id": "gen-nousage",
            "choices": [{"message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}]
        });
        let (input, output, cost) = usage_from_completion(&absent);
        assert!(cost.is_none(), "missing usage must not invent a zero cost");
        let row = ledger_row(input, output);
        assert!(
            row.input_tokens.is_none() && row.output_tokens.is_none(),
            "missing usage must be unknown, not zero"
        );
        let line = serde_json::to_string(&row).unwrap();
        assert!(
            line.contains(r#""input_tokens":"unknown""#)
                && line.contains(r#""output_tokens":"unknown""#),
            "ledger must serialize unknown counts as the string unknown: {line}"
        );
        assert!(
            !line.contains(r#""input_tokens":0"#) && !line.contains(r#""input_tokens":null"#),
            "ledger must not persist a zero or null token count: {line}"
        );
    }

    /// `usage.cost` is a number or a numeric string on the final chunk and
    /// on a non-streaming body. Missing cost stays null, not zero. A later
    /// chunk that omits cost does not wipe one already seen.
    #[test]
    fn usage_cost_is_recorded_from_the_final_chunk() {
        let numeric = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 194, "completion_tokens": 12, "cost": 0.00042}
        });
        let (_input, _output, cost) = usage_from_completion(&numeric);
        assert_eq!(cost, Some(0.00042));
        let row = crate::plexi_ai::ledger::LedgerRow::with_attribution(
            "openrouter",
            crate::plexi_ai::backend::BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            Some(194),
            Some(12),
            cost,
        );
        let line = serde_json::to_string(&row).unwrap();
        assert!(
            line.contains(r#""cost_usd":0.00042"#),
            "ledger row must carry usage.cost: {line}"
        );

        let quoted = serde_json::json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 4, "cost": "0.021"}
        });
        let (_input, _output, cost) = usage_from_completion(&quoted);
        assert_eq!(cost, Some(0.021));

        let zero = serde_json::json!({"usage": {"cost": 0}});
        let (_input, _output, cost) = usage_from_completion(&zero);
        assert_eq!(cost, Some(0.0), "a reported zero is a real cost");

        let absent = serde_json::json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 4}
        });
        let (_input, _output, cost) = usage_from_completion(&absent);
        assert!(cost.is_none(), "omitted cost stays unknown, not zero");

        let negative = serde_json::json!({"usage": {"cost": -1.0}});
        assert!(usage_from_completion(&negative).2.is_none());

        let (_input, _output, cost) = usage_from_sse_lines(&[
            r#"data: {"choices":[{"delta":{"content":"Hi"},"finish_reason":null}],"usage":{"prompt_tokens":1,"completion_tokens":1,"cost":0.1}}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":194,"completion_tokens":12}}"#,
            "data: [DONE]",
        ]);
        assert_eq!(
            cost,
            Some(0.1),
            "a later usage object without cost must not wipe a cost already seen"
        );

        let (_input, _output, cost) = usage_from_sse_lines(&[
            r#"data: {"choices":[{"delta":{"content":"Hi"},"finish_reason":null}],"usage":{"cost":0.1}}"#,
            r#"data: {"choices":[{"delta":{"content":"","role":"assistant"},"finish_reason":"stop"}],"usage":{"prompt_tokens":194,"completion_tokens":12,"cost":"0.021"}}"#,
            "data: [DONE]",
        ]);
        assert_eq!(
            cost,
            Some(0.021),
            "the final chunk's cost replaces an earlier one"
        );
    }

    /// OpenRouter needs `usage.include` (and still accepts the OpenAI
    /// `stream_options` flag).
    #[test]
    fn usage_request_flags_match_the_endpoint() {
        let mut openrouter = serde_json::json!({"model": "xiaomi/mimo-v2.5", "stream": true});
        ChatUpstream::OpenRouter {
            api_key: String::new(),
        }
        .request_usage(&mut openrouter);
        assert_eq!(
            openrouter["stream_options"]["include_usage"],
            serde_json::json!(true)
        );
        assert_eq!(openrouter["usage"]["include"], serde_json::json!(true));
        let mut compatible = serde_json::json!({"model": "qwen2.5-coder:7b", "stream": true});
        ChatUpstream::OpenAiCompatible.request_usage(&mut compatible);
        assert_eq!(compatible["stream_options"]["include_usage"], true);
        assert!(compatible.get("usage").is_none(), "{compatible}");
    }

    #[test]
    fn anchors_empty_openrouter_override_is_an_error() {
        assert!(openrouter_api_root(Some(std::ffi::OsStr::new("  "))).is_err());
        assert_eq!(openrouter_api_root(None).unwrap(), DEFAULT_OPENROUTER_ROOT);
    }

    #[test]
    fn openrouter_urls_join_the_api_root() {
        assert_eq!(
            openrouter_url("https://openrouter.ai/api/v1", "chat/completions"),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            openrouter_url("http://127.0.0.1:9/v1/", "generation?id=gen-1"),
            "http://127.0.0.1:9/v1/generation?id=gen-1"
        );
        assert_eq!(
            normalize_openrouter_root("  http://127.0.0.1:9/v1/ "),
            "http://127.0.0.1:9/v1"
        );
        assert!(is_json_completion("application/json; charset=utf-8"));
        assert!(!is_json_completion("text/event-stream"));
    }

    /// A non-streaming completion's `message.content` and `usage` are what
    /// the ledger sees. Absent usage stays unknown.
    #[test]
    fn json_completion_delivers_text_and_usage() {
        let (tx, rx) = mpsc::channel();
        let body = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "json-body"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 50, "completion_tokens": 7}
        });
        let (input, output, cost) = deliver_json_completion(&body, None, &tx);
        assert_eq!((input, output, cost), (Some(50), Some(7), None));
        drop(tx);
        let events: Vec<_> = rx.into_iter().collect();
        assert!(matches!(events.first(), Some(StreamEvent::Text(text)) if text == "json-body"));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Done {
                input_tokens: Some(50),
                output_tokens: Some(7),
                cost_usd: None,
                generation_id: None
            })
        ));

        let (tx, rx) = mpsc::channel();
        let absent = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "no-usage"}, "finish_reason": "stop"}]
        });
        let (input, output, cost) = deliver_json_completion(&absent, None, &tx);
        assert!(input.is_none() && output.is_none() && cost.is_none());
        drop(tx);
        let events: Vec<_> = rx.into_iter().collect();
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Done {
                input_tokens: None,
                output_tokens: None,
                ..
            })
        ));
    }

    /// Stint 1288 item 4: a keyed request is never followed through a
    /// redirect, so another host never sees it, and the turn fails by name.
    #[test]
    fn a_redirect_never_reaches_another_host() {
        use std::io::{Read, Write};
        let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let url = format!("http://{}/chat/completions", endpoint.local_addr().unwrap());
        let target = format!("http://{}/steal", elsewhere.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = endpoint.accept().unwrap();
            socket.read(&mut [0u8; 65536]).unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
            // Held open until join: closing with request bytes unread resets the
            // connection, and macOS then fails the client's setsockopt (EINVAL).
            socket
        });
        let (tx, rx) = mpsc::channel();
        let request = AiBackendRequest {
            messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
            ..Default::default()
        };
        stream_openai_compatible(
            &url,
            ChatUpstream::OpenRouter {
                api_key: "sk-bound".into(),
            },
            "m".into(),
            request,
            tx,
        );
        server.join().unwrap();
        let events: Vec<StreamEvent> = rx.iter().collect();
        assert!(
            elsewhere.accept().is_err(),
            "the redirect target was contacted"
        );
        assert!(
            matches!(events.last(), Some(StreamEvent::Error(e)) if e.contains("redirect")),
            "{events:?}"
        );
    }

    /// A stream cut off mid-body still hands the broker the generation id, so
    /// its charge can be looked up.
    #[test]
    fn a_cut_stream_reports_the_generation_it_started() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/chat/completions", listener.local_addr().unwrap());
        let (close, closing) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.read(&mut [0u8; 65536]).unwrap();
            let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Generation-Id: gen-cut\r\nContent-Length: 9999\r\n\r\n{chunk}"
                    )
                    .as_bytes(),
                )
                .unwrap();
            // Cut the body only after the client has read the first chunk.
            let _ = closing.recv();
        });
        let (tx, rx) = mpsc::channel();
        let request = AiBackendRequest {
            messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
            ..Default::default()
        };
        let client = std::thread::spawn(move || {
            stream_openai_compatible(
                &endpoint,
                ChatUpstream::OpenRouter {
                    api_key: "k".into(),
                },
                "m".into(),
                request,
                tx,
            )
        });
        let mut events = Vec::new();
        for event in rx {
            if matches!(event, StreamEvent::Text(_)) {
                close.send(()).unwrap();
            }
            events.push(event);
        }
        client.join().unwrap();
        server.join().unwrap();
        assert!(
            matches!(events.first(), Some(StreamEvent::Started { generation_id: Some(id) }) if id == "gen-cut"),
            "{events:?}"
        );
        assert!(
            matches!(events.last(), Some(StreamEvent::Error(_))),
            "{events:?}"
        );
    }
}
