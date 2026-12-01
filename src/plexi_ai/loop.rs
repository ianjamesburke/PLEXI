//! Turn loop driver — stream → collect text → ledger → return.
//!
//! Drives a single user→assistant exchange against an `AiBackend`. The loop:
//!   1. Builds an `AiBackendRequest`.
//!   2. Opens an mpsc channel and calls `backend.stream_to_channel(request, tx)`.
//!   3. Drains `StreamEvent`s from the receiver, accumulating text.
//!   4. On `Done`, returns the assembled text plus optional token counts.
//!   5. On `Error`, returns `Err` so the caller can surface it.
//!
//! Tool dispatch and cost-ledger writes both live in the broker (`broker.rs`);
//! the turn loop is the lower-level primitive for "one streaming exchange".
//!
//! NOTE: the file is named `loop.rs` to match the spec, but `loop` is a
//! Rust keyword, so `mod.rs` mounts it as `pub mod turn_loop` via
//! `#[path = "loop.rs"]`.

use std::sync::mpsc;

use crate::plexi_ai::backend::{
    AiBackend, AiBackendError, AiBackendRequest, RawToolCall, StreamEvent,
};

/// Outcome of a completed turn.
pub struct TurnResult {
    /// Full assistant response text accumulated from streamed chunks.
    /// Empty when the turn ended with tool calls.
    pub text: String,
    /// Input token count — `Some` only for metered (native API) backend.
    pub input_tokens: Option<u32>,
    /// Output token count — `Some` only for metered (native API) backend.
    pub output_tokens: Option<u32>,
    /// USD cost from the provider's `usage.cost`. `None` when that field
    /// was absent. A reported zero is `Some(0.0)`.
    pub cost_usd: Option<f64>,
    /// OpenRouter generation ID from `X-Generation-Id` response header.
    /// `Some` when the OpenRouter backend is used; `None` otherwise.
    /// The broker queries it only when `cost_usd` is missing.
    pub generation_id: Option<String>,
    /// Tool calls requested by the model during this turn. Non-empty only when
    /// the backend sent `StreamEvent::ToolCalls`. The broker dispatches these
    /// and runs another turn with the results appended.
    pub tool_calls: Vec<RawToolCall>,
}

/// One streamed increment delivered to `run_turn`'s callback.
#[derive(Debug, Clone, Copy)]
pub enum TurnDelta<'a> {
    /// Answer text.
    Text(&'a str),
    /// Reasoning ("thinking") text from a reasoning model. Never part of
    /// `TurnResult::text`.
    Reasoning(&'a str),
    /// The model is generating a tool call: name once known, cumulative
    /// argument chars so far. Lets the UI animate the longest otherwise
    /// silent stretch of a turn (stint 0467).
    ToolCallProgress {
        name: Option<&'a str>,
        arg_chars: usize,
    },
}

/// Error variants for a failed turn.
#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    /// Backend could not start streaming.
    #[error("backend error: {0}")]
    BackendError(#[from] AiBackendError),
    /// Streaming started but the backend reported an error mid-stream.
    #[error("stream error: {0}")]
    StreamError(String),
    /// The stream channel closed unexpectedly before `Done` was received.
    #[error("stream channel closed unexpectedly")]
    ChannelClosed,
}

/// A turn that did not finish. `started` means the provider accepted the
/// request, so it may be charged; `generation_id` finds that charge.
#[derive(Debug)]
pub struct FailedTurn {
    pub error: TurnError,
    pub started: bool,
    pub generation_id: Option<String>,
}

/// Run a single user turn through the backend and return the full response.
///
/// Synchronous — blocks until the backend delivers `StreamEvent::Done` or
/// `StreamEvent::Error`. For UI use, call from a dedicated worker thread.
///
/// `messages` is the full structured conversation history as `serde_json::Value`
/// objects. Normal user/assistant turns, tool-call assistant turns, and tool
/// result turns all flow as JSON values.
///
/// `on_delta` is called with each text or reasoning chunk as it arrives.
/// Pass a no-op closure if streaming is not needed (e.g. in tests).
pub fn run_turn(
    backend: &dyn AiBackend,
    request: AiBackendRequest,
    mut on_delta: impl FnMut(TurnDelta<'_>),
) -> Result<TurnResult, FailedTurn> {
    let (tx, rx) = mpsc::channel::<StreamEvent>();

    backend
        .stream_to_channel(request, tx)
        .map_err(|error| FailedTurn {
            error: TurnError::BackendError(error),
            started: false,
            generation_id: None,
        })?;

    let mut text = String::new();
    let mut input_tokens: Option<u32> = None;
    let mut output_tokens: Option<u32> = None;
    let mut cost_usd: Option<f64> = None;
    let mut generation_id: Option<String> = None;
    let mut started = false;
    let mut tool_calls: Vec<RawToolCall> = Vec::new();

    loop {
        match rx.recv() {
            Ok(StreamEvent::Started { generation_id: id }) => {
                started = true;
                generation_id = id;
            }
            Ok(StreamEvent::Text(chunk)) => {
                started = true;
                on_delta(TurnDelta::Text(&chunk));
                text.push_str(&chunk);
            }
            Ok(StreamEvent::Reasoning(chunk)) => {
                started = true;
                on_delta(TurnDelta::Reasoning(&chunk));
            }
            Ok(StreamEvent::ToolCalls(calls)) => {
                tool_calls = calls;
            }
            Ok(StreamEvent::ToolCallProgress { name, arg_chars }) => {
                on_delta(TurnDelta::ToolCallProgress {
                    name: name.as_deref(),
                    arg_chars,
                });
            }
            Ok(StreamEvent::Done {
                input_tokens: in_tok,
                output_tokens: out_tok,
                cost_usd: cost,
                generation_id: gen_id,
            }) => {
                input_tokens = in_tok;
                output_tokens = out_tok;
                cost_usd = cost;
                generation_id = gen_id;
                break;
            }
            Ok(StreamEvent::Error(msg)) => {
                return Err(FailedTurn {
                    error: TurnError::StreamError(msg),
                    started,
                    generation_id,
                });
            }
            Err(_) => {
                // Sender dropped without sending Done — treat as unexpected close.
                if text.is_empty() && tool_calls.is_empty() {
                    return Err(FailedTurn {
                        error: TurnError::ChannelClosed,
                        started,
                        generation_id,
                    });
                }
                log::warn!("plexi_ai: stream channel closed before Done; returning partial result");
                break;
            }
        }
    }

    Ok(TurnResult {
        text,
        input_tokens,
        output_tokens,
        cost_usd,
        generation_id,
        tool_calls,
    })
}
