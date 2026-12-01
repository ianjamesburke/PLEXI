//! AI backend abstraction for the Plexi AI broker.
//!
//! Concrete backend: `OpenRouterBackend` (SSE streaming via OpenRouter). The
//! host reads API keys from the environment at dispatch time; plugins never see
//! keys.
//!
//! Backends deliver events through an `mpsc::Sender<StreamEvent>` so the
//! caller can drain a receiver each frame without blocking the UI.

pub mod openrouter;

use std::sync::{mpsc, Arc};

use plexi_protocol::ModelTier;

/// Provider-neutral concrete model route selected by an Assistant agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcreteModelRoute {
    pub provider: String,
    pub model: String,
}

/// Provider-neutral reasoning effort selected by an Assistant agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            other => Err(format!(
                "invalid effort '{other}' (expected low | medium | high)"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

/// Whether the backend is billed per-token or via a flat subscription.
/// Drives the cost ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingModel {
    /// Per-token USD. Pre-flight enforcement against a dollar envelope.
    Metered,
    /// Flat-rate upstream (e.g. Claude Code subscription). Rate limits are
    /// enforced by the provider, not Plexi AI.
    Subscription,
}

/// Streaming event delivered to the turn loop.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// The provider accepted the request, so the round may be charged even if
    /// the stream never finishes. Carries the `X-Generation-Id` header.
    Started { generation_id: Option<String> },
    /// Incremental text chunk — append to the pane's output buffer.
    Text(String),
    /// Incremental reasoning ("thinking") chunk from a reasoning model.
    /// Displayed separately from the answer text; never part of `TurnResult::text`.
    Reasoning(String),
    /// The model is generating a tool call (stint 0467). `name` is the
    /// decoded tool name once the stream has delivered it; `arg_chars` is the
    /// total argument chars accumulated so far across the in-flight calls.
    /// Purely informational — the finished calls still arrive via
    /// `ToolCalls`.
    ToolCallProgress {
        name: Option<String>,
        arg_chars: usize,
    },
    /// Turn complete. Token counts are `Some` only for metered backends.
    /// `cost_usd` is the provider's `usage.cost` when the response included
    /// it. `generation_id` is the `X-Generation-Id` header; the broker looks
    /// the generation up only when `cost_usd` is missing.
    Done {
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        /// USD cost from `usage.cost` on the final chunk or non-streaming
        /// body. `None` when the provider omitted it — including a real
        /// zero, which is `Some(0.0)`.
        cost_usd: Option<f64>,
        /// OpenRouter generation ID captured from the `X-Generation-Id`
        /// response header before reading the body. Fallback for cost when
        /// `usage.cost` was not on the response.
        generation_id: Option<String>,
    },
    /// The model requested one or more tool calls. The turn loop stores these
    /// and returns them in `TurnResult`; the broker dispatches them and runs
    /// another turn with the results appended.
    ToolCalls(Vec<RawToolCall>),
    /// Terminal error. Surface in the conversation buffer.
    Error(String),
}

/// One tool call as received from the backend (pre-parsed SSE deltas).
#[derive(Debug, Clone)]
pub struct RawToolCall {
    /// Provider-assigned call ID (e.g. `"call_abc123"`).
    pub id: String,
    /// Tool name (e.g. `"increment"`).
    pub name: String,
    /// Raw JSON arguments string (e.g. `"{\"n\": 3}"`).
    pub arguments: String,
}

/// Conversation turn passed to `AiBackend::stream_to_channel`.
///
/// `messages` carries the full conversation history as `serde_json::Value`
/// objects so the broker can inject multi-turn tool-call/tool-result messages
/// directly without an intermediate AiMessage type that can't represent them.
/// Backends forward the array as-is into the request body.
///
/// `system` is the system prompt; injected on every call. Empty string =
/// no system prompt.
#[derive(Debug, Clone, Default)]
pub struct AiBackendRequest {
    /// Full structured conversation history as JSON values.
    /// Normal turns: `{"role": "user"|"assistant", "content": "…"}`.
    /// Tool-call turns: `{"role": "assistant", "content": null, "tool_calls": […]}`.
    /// Tool-result turns: `{"role": "tool", "content": "…", "tool_call_id": "…"}`.
    pub messages: Vec<serde_json::Value>,
    /// System prompt (injected on every call for the native API). Shared via
    /// `Arc<str>` so repeated tool-loop iterations clone only the pointer.
    pub system: Arc<str>,
    /// Tools to inject into the request when non-empty. Shared via `Arc<[_]>`
    /// so tool-loop iterations clone only the pointer.
    pub tools: Arc<[plexi_protocol::AiTool]>,
    /// Model tier from the broker request. Used by backends to apply
    /// tier-specific request parameters (e.g. disabling reasoning for Low).
    pub model_tier: Option<ModelTier>,
    /// Provider-neutral reasoning effort requested by an Assistant agent.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Cooperative cancellation handle. The streaming read loop checks this
    /// each chunk and aborts (drops `tx`) when tripped, so an interrupted turn
    /// stops consuming the network stream instead of running to completion.
    pub cancel: crate::plexi_ai::CancelToken,
}

/// Error returned when a backend call cannot start.
/// Individual stream failures are delivered as `StreamEvent::Error`.
#[derive(Debug, thiserror::Error)]
pub enum AiBackendError {
    /// I/O failure before streaming began.
    #[error("I/O error: {0}")]
    Io(String),
}

/// The core backend contract.
///
/// `stream_to_channel` spawns background work and delivers `StreamEvent`s
/// into `tx`. The caller (turn loop) holds the receiver and drains it
/// each UI frame, so the main thread is never blocked.
pub trait AiBackend: Send + Sync {
    /// Human-readable backend name for logs and the pane-header badge.
    fn name(&self) -> &str;

    /// Start streaming a turn. Returns immediately; events arrive on `tx`.
    fn stream_to_channel(
        &self,
        request: AiBackendRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(), AiBackendError>;
}
