//! Host Assistant — Phase 1 of `docs/assistant-host-plugin.md`.
//!
//! The Assistant is a first-party host plugin: a `Pane::App(ViewRuntime::Builtin)`
//! pane, not a PGAP process. It is split into pure state (`model`), slash
//! command parsing (`commands`), disk persistence (`store`), and egui
//! rendering (`render`); this module is the pane shell that wires those to
//! the `App` trait and runs model turns on worker threads — the same
//! dispatch-on-worker / outcome-channel pattern as `crate::agent::AgentHost`.

pub mod audit;
pub mod build_exec;
pub mod commands;
#[cfg(test)]
pub mod harness;
pub mod model;
mod pi_events;
mod pi_runtime;
mod pi_ui;
#[cfg(test)]
mod pi_rpc_proof;
pub mod render;
#[cfg(test)]
mod send_tests;
pub mod settings;
pub mod skills;
pub mod store;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};

use crate::agent::{AgentDefinition, AgentRegistry, AgentSource};
use crate::app::view_trait::ViewCommand;
use crate::app::view_trait::{KeyDisposition, View, ViewRenderContext};
use crate::broker::gate::{AssistantGrantSave, AssistantGrantWrite, AssistantRevoke};
use crate::broker::{
    ActorScope, ActorType, Decision, ExactBinding, GrantDuration, GrantSource, GrantStore,
    PermissionRequest, TargetType,
};
#[cfg(test)]
use crate::broker::{GrantRecord, ResourceScope};
use crate::host::plugin_timeline::PluginTimeline;
use crate::platform::text;
use crate::plexi_ai::broker::{AiBroker, AiBrokerRequest, ReasoningEffort};
use crate::plexi_ai::turn_loop::TurnDelta;
use crate::plexi_ai::CancelToken;
use plexi_protocol::{AiMessage, AiTool, PayloadMode, TriggerMode};

/// Owned streaming delta forwarded from the broker worker thread to the UI
/// thread (`TurnDelta` borrows from the stream buffer and cannot cross the
/// channel).
enum StreamDelta {
    Answer(String),
    Reasoning(String),
    /// The model is generating a tool call (name once known, cumulative
    /// argument chars) — drives the transcript's generation-progress row.
    ToolProgress {
        name: Option<String>,
        arg_chars: usize,
    },
}
use crate::plexi_ai::tool_dispatch::{
    HostToolHandler, ToolCallHooks, ToolCallResult, ToolDispatcher,
};

use audit::{AuditEvent, AuditLog};
use model::{
    AgentChoice, AssistantEffect, AssistantModel, AssistantOverlay, GrantRow, PermissionChoice,
    TurnRole,
};
use render::{AssistantRenderer, ComposerEvent, MarkdownTextCache};
use settings::{AssistantSettings, SessionOverrides, SettingsLoadError, SettingsLoader};
use skills::{SkillDefinition, SkillRegistry};
use store::AssistantStore;

/// Host tool names the Assistant injects into its dispatcher snapshot.
const HOST_TOOL_SUBSCRIBE: &str = "host.events.subscribe";
const HOST_TOOL_UNSUBSCRIBE: &str = "host.events.unsubscribe";
const HOST_TOOL_PANES_LIST: &str = "host.panes.list";
const HOST_TOOL_PANES_STATE: &str = "host.panes.state";
const HOST_TOOL_PANES_OPEN: &str = "host.panes.open";
const HOST_TOOL_PANES_FOCUS: &str = "host.panes.focus";
const HOST_TOOL_PANES_CLOSE: &str = "host.panes.close";
const HOST_TOOL_APPS_OPEN: &str = "host.views.open";
const HOST_TOOL_TERMINALS_OPEN: &str = "host.terminals.open";
const HOST_TOOL_TERMINALS_RUN: &str = "host.terminals.run";
const HOST_TOOL_TERMINALS_READ: &str = "host.terminals.read";
const HOST_TOOL_FILES_READ: &str = "host.files.read";
const HOST_TOOL_FILES_WRITE: &str = "host.files.write";
const HOST_TOOL_FILES_EDIT: &str = "host.files.edit";
const HOST_TOOL_FILES_GREP: &str = "host.files.grep";
const HOST_TOOL_FILES_LIST: &str = "host.files.list";
const HOST_TOOL_BUILD_RUN: &str = "host.build.run";
const HOST_TOOL_INTROSPECT: &str = "host.introspect";

/// The Assistant may name a Plexi control only after a tool result in this
/// turn returned that text. Appended to every turn prompt.
pub(crate) const GROUNDING_RULE: &str = "\
Name a Plexi control, command, or setting only when a tool result in this turn returned that exact text. \
Call host.introspect to read the live CLI, installed plugins and their tools, open panes, and permission decisions. \
If this turn's tool results do not name it, say you are not sure and offer to open the relevant pane.";

pub(crate) fn push_grounding(system: &mut String) {
    system.push_str("\n\n");
    system.push_str(GROUNDING_RULE);
}
use crate::app::assistant_host_tools::HOST_TOOL_NET_FETCH;

/// Broker identity for the Assistant: actor id at the permission tiers,
/// `agent:assistant` as the `ToolDispatcher` caller id (Phase C convention).
const ASSISTANT_ACTOR_ID: &str = "assistant";

/// The Assistant's own persona. It used to be the agent registry's built-in
/// `default`; that name now resolves to the workspace's launchable Pi agent, so
/// the persona lives with the paused Assistant surface it belongs to
/// (stint 1035).
pub const ASSISTANT_AGENT_PROMPT: &str = include_str!("AGENT.md");

/// Shown on the desktop permission sheet when the ask came from a CLI turn.
const EXTERNAL_TURN_SOURCE: &str = "CLI";

/// Outcome of one completed Assistant turn, sent back from the worker thread.
struct TurnOutcome {
    conversation_id: String,
    /// The user turn this outcome answers. External replies are delivered
    /// only when this matches the turn `submit_external_turn` registered.
    turn_id: String,
    text: Option<String>,
    error: Option<String>,
}

/// One `plexi assistant send` waiting on a specific turn.
struct ExternalWait {
    voice: Option<crate::host::voice::Ticket>,
    request_id: String,
    response_file: String,
    conversation_id: String,
    /// The caller already got its one reply, the `waiting_for_permission`
    /// ack. It reads the outcome by turn id, so the finished turn writes
    /// nothing to this waiter.
    acked: bool,
}

/// Isolated external turn that opened the desktop permission sheet.
struct IsolatedPermissionOwner {
    turn_id: String,
    conversation_id: String,
}

/// Ledger client and kind for one model turn.
struct LedgerTags {
    client: Option<String>,
    kind: Option<String>,
}

/// An isolated `assistant send` waiting for the one in-flight side turn to finish.
struct QueuedIsolated {
    conversation_id: String,
    text: String,
    request_id: String,
    response_file: String,
    client: Option<String>,
    kind: Option<String>,
}

fn safe_conversation_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Broker history for one transcript. Slash-command rows are next-turn
/// context only: they drop out after the assistant has answered them.
fn turns_to_messages(turns: &[model::Turn]) -> Vec<AiMessage> {
    let last_assistant = turns
        .iter()
        .rposition(|turn| turn.role == TurnRole::Assistant);
    turns
        .iter()
        .enumerate()
        .filter_map(|(index, turn)| match turn.role {
            TurnRole::User => Some(AiMessage {
                role: "user".to_string(),
                content: turn.text.clone(),
            }),
            TurnRole::Event => Some(AiMessage {
                role: "user".to_string(),
                content: format!("Plugin event delivered to you: {}", turn.text),
            }),
            TurnRole::Assistant => Some(AiMessage {
                role: "assistant".to_string(),
                content: turn.text.clone(),
            }),
            TurnRole::Command if last_assistant.is_none_or(|at| index > at) => Some(AiMessage {
                role: "user".to_string(),
                content: format!(
                    "Output of a slash command the user ran in this session:\n{}",
                    turn.text
                ),
            }),
            TurnRole::Command => None,
            TurnRole::Tool | TurnRole::Error | TurnRole::Local => None,
        })
        .collect()
}

fn waiting_for_permission_json(
    request_id: &str,
    turn_id: Option<&str>,
    pending_request_id: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "request_id": request_id,
        "state": "waiting_for_permission",
        "status": "waiting for approval on desktop",
        "pending_request_id": pending_request_id,
    });
    if let Some(turn_id) = turn_id {
        body["turn_id"] = serde_json::Value::String(turn_id.to_string());
    }
    body
}

/// The worker's answer channel for one ask-gated tool call.
enum PermissionReply {
    /// Run the call. The monitor records an exact grant for this choice.
    Allow {
        choice: model::PermissionChoice,
        /// The click, unless a durable choice already spent it on the monitor.
        evidence: Option<crate::broker::consent::DecisionEvidence>,
    },
    Deny,
    /// A durable choice did not reach disk. The call does not run, and the
    /// audit does not record an allow.
    NotSaved {
        message: String,
    },
}

/// Tool-flow notifications from the broker worker thread to the pane.
enum ToolFlowEvent {
    /// A tool call is about to run (passed the gate). `input_summary` is a
    /// compact one-line summary of the call input for the running row.
    Started {
        tool: String,
        input_summary: String,
        cancel: CancelToken,
    },
    /// A tool call finished (`error: None` = success). `detail` is an
    /// optional render payload lifted from the tool output — the unified
    /// diff of a `host.files.edit`/`host.files.write`, shown in the
    /// transcript so the user watches the plugin change. `input_summary` and
    /// `output_preview` feed the row's caret dropdown (stint 0455).
    Finished {
        cancel: CancelToken,
        completed_before_cancel: bool,
        tool: String,
        error: Option<String>,
        detail: Option<String>,
        input_summary: Option<String>,
        output_preview: Option<String>,
    },
    /// An ask-gated tool needs a user decision. The worker is blocked on
    /// `reply` until the sheet resolves (or the pane drops the sender).
    Ask {
        cancel: CancelToken,
        tool: String,
        input_json: String,
        actor_id: String,
        actor_scope: ActorScope,
        pending_request_id: String,
        resource_id: String,
        reply: SyncSender<PermissionReply>,
    },
    /// A host tool call (`host.events.*`) for the pane to execute on the UI
    /// thread, where the grant store and timeline live. The worker blocks on
    /// `reply`; an ask-gated subscribe holds the reply until the sheet
    /// resolves.
    HostCall {
        cancel: CancelToken,
        tool: String,
        input_json: String,
        reply: SyncSender<ToolCallResult>,
    },
}

impl ToolFlowEvent {
    /// Reject at the queue consumer, not only at the worker that enqueued it.
    fn reject_cancelled(&self) -> bool {
        // Completion is an observation, not permission to execute. Preserve
        // it after cancellation; the consumer checks turn ownership.
        if matches!(self, Self::Finished { .. }) {
            return false;
        }
        let cancel = match self {
            Self::Started { cancel, .. }
            | Self::Finished { cancel, .. }
            | Self::Ask { cancel, .. }
            | Self::HostCall { cancel, .. } => cancel,
        };
        if !cancel.is_cancelled() {
            return false;
        }
        match self {
            Self::Ask { reply, .. } => {
                let _ = reply.try_send(PermissionReply::Deny);
            }
            Self::HostCall { reply, .. } => {
                let _ = reply.try_send(ToolCallResult::err("cancelled: turn ended"));
            }
            _ => {}
        }
        true
    }
}

/// The Assistant's per-turn ask-gate, installed on the turn's
/// `ToolDispatcher` snapshot. Runs on the broker worker thread; `Ask` blocks
/// until the UI thread answers. PGAP and `AgentHost` dispatchers install no
/// hooks and are unaffected.
struct AssistantToolHooks {
    cancel: CancelToken,
    /// Input summary per in-flight tool, stashed in `before_call` so
    /// `after_call` (which is not handed the input) can attach it to the
    /// finished row. Keyed by tool name — calls within one turn run
    /// sequentially, so a name is in flight at most once.
    in_flight_inputs: Mutex<HashMap<String, String>>,
    flow_tx: Sender<ToolFlowEvent>,
}

/// The broker's name for a sheet choice.
fn approval_of(choice: model::PermissionChoice) -> crate::broker::gate::ApprovalChoice {
    use crate::broker::gate::ApprovalChoice;
    match choice {
        model::PermissionChoice::AllowOnce => ApprovalChoice::Once,
        model::PermissionChoice::AllowSession => ApprovalChoice::Session,
        model::PermissionChoice::AllowAlways => ApprovalChoice::Always,
        model::PermissionChoice::Deny => ApprovalChoice::Deny,
        model::PermissionChoice::DenyAlways => ApprovalChoice::DenyAlways,
    }
}

struct AssistantPresenter {
    cancel: CancelToken,
    flow_tx: Sender<ToolFlowEvent>,
    actor_scope: ActorScope,
}

struct PreparedHostCall {
    owner: CancelToken,
    result: ToolCallResult,
}

impl crate::plexi_ai::tool_dispatch::PermissionPresenter for AssistantPresenter {
    fn present(
        &self,
        pending_id: &str,
        tool: &str,
        summary: &str,
        actor: &str,
        resource: &str,
    ) -> Result<crate::plexi_ai::tool_dispatch::PresentedChoice, String> {
        use crate::plexi_ai::tool_dispatch::PresentedChoice;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .flow_tx
            .send(ToolFlowEvent::Ask {
                cancel: self.cancel.clone(),
                tool: tool.to_string(),
                input_json: summary.to_string(),
                actor_id: actor.to_string(),
                actor_scope: self.actor_scope,
                pending_request_id: pending_id.to_string(),
                resource_id: resource.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return Ok(PresentedChoice::observed(crate::broker::gate::ApprovalChoice::Deny));
        }
        match self.cancel.recv(&reply_rx) {
            Some(PermissionReply::Allow { choice, evidence }) => Ok(PresentedChoice {
                choice: approval_of(choice),
                evidence,
            }),
            Some(PermissionReply::NotSaved { message }) => Err(message),
            _ => Ok(PresentedChoice::observed(crate::broker::gate::ApprovalChoice::Deny)),
        }
    }
}

impl ToolCallHooks for AssistantToolHooks {
    fn before_call(&self, name: &str, input_json: &str) {
        // Observation only. Authorization is the permission monitor.
        let input_summary = summarize_input(input_json);
        self.in_flight_inputs
            .lock()
            .unwrap()
            .insert(name.to_string(), tool_input_detail(input_json));
        let _ = self.flow_tx.send(ToolFlowEvent::Started {
            cancel: self.cancel.clone(),
            tool: name.to_string(),
            input_summary,
        });
    }

    fn after_call(&self, name: &str, error: Option<&str>, output_json: Option<&str>) {
        let _ = self.flow_tx.send(ToolFlowEvent::Finished {
            cancel: self.cancel.clone(),
            completed_before_cancel: !self.cancel.is_cancelled(),
            tool: name.to_string(),
            error: error.map(str::to_string),
            detail: tool_render_detail(name, output_json),
            input_summary: self.in_flight_inputs.lock().unwrap().remove(name),
            output_preview: output_json
                .map(tool_output_preview)
                .filter(|preview| !preview.is_empty()),
        });
    }
}

/// Character budget for a finished tool row's output preview (stint 0455).
const TOOL_OUTPUT_PREVIEW_BUDGET: usize = 600;

/// Render payload for a finished tool call: the unified diff a file
/// edit/write reports. Everything else renders as a plain trail line.
fn tool_render_detail(name: &str, output_json: Option<&str>) -> Option<String> {
    if !matches!(name, HOST_TOOL_FILES_EDIT | HOST_TOOL_FILES_WRITE) {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(output_json?).ok()?;
    parsed
        .get("diff")
        .and_then(serde_json::Value::as_str)
        .filter(|diff| !diff.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod render_detail_tests {
    use super::tool_render_detail;

    #[test]
    fn file_edit_diffs_are_lifted_and_everything_else_is_ignored() {
        let output =
            r#"{"ok": true, "path": "x", "diff": "--- a/x\n+++ b/x\n@@ -1,1 +1,1 @@\n-a\n+b\n"}"#;
        let detail = tool_render_detail(super::HOST_TOOL_FILES_EDIT, Some(output)).unwrap();
        assert!(detail.starts_with("--- a/x"));
        assert!(tool_render_detail(super::HOST_TOOL_FILES_WRITE, Some(output)).is_some());

        // Empty diffs, other tools, and absent/malformed output lift nothing.
        assert!(tool_render_detail(
            super::HOST_TOOL_FILES_EDIT,
            Some(r#"{"ok": true, "diff": ""}"#)
        )
        .is_none());
        assert!(tool_render_detail(super::HOST_TOOL_BUILD_RUN, Some(output)).is_none());
        assert!(tool_render_detail(super::HOST_TOOL_FILES_EDIT, None).is_none());
        assert!(tool_render_detail(super::HOST_TOOL_FILES_EDIT, Some("not json")).is_none());
    }
}

#[cfg(test)]
mod output_preview_tests {
    use super::tool_output_preview;

    #[test]
    fn lifts_string_fields_with_real_newlines_and_falls_back_to_raw_json() {
        let output =
            r#"{"ok": true, "exit_code": 1, "stdout": "line one\nline two", "stderr": "boom"}"#;
        let preview = tool_output_preview(output);
        assert_eq!(preview, "stdout: line one\nline two\nstderr: boom");

        // No liftable string fields → one decoded `key: value` line per entry.
        let fallback = tool_output_preview(r#"{"ok": true, "count": 3}"#);
        assert_eq!(fallback, "count: 3\nok: true");

        // Input detail: one key per line, string values unquoted.
        let detail = super::tool_input_detail(r#"{"path": "/tmp/x.py", "sizes": [480, 320]}"#);
        assert_eq!(detail, "path: /tmp/x.py\nsizes: [480,320]");

        // Oversized output keeps head and tail lines around a marker line.
        let big = format!(r#"{{"stdout": "{}"}}"#, "x\\n".repeat(2000));
        let bounded = tool_output_preview(&big);
        assert!(bounded.chars().count() <= super::TOOL_OUTPUT_PREVIEW_BUDGET + 40);
        assert!(bounded.contains("chars omitted"));
    }

    /// Stint 0466: the three transcript render paths all decode JSON strings at
    /// every depth. Before the shared helper, `summarize_input` never parsed at
    /// all, `tool_input_detail` decoded only top-level strings, and
    /// `tool_output_preview`'s fallback re-escaped everything it printed.
    #[test]
    fn every_render_path_decodes_nested_strings() {
        let nested = r#"{"edits": [{"body": "line one\nline two"}], "note": "he said \"hi\""}"#;

        let summary = super::summarize_input(nested);
        assert!(
            !summary.contains("\\n") && !summary.contains("\\\""),
            "summary must not carry raw escape sequences: {summary}"
        );
        assert!(summary.contains("line one line two"), "{summary}");
        assert!(summary.contains(r#"he said "hi""#), "{summary}");

        let detail = super::tool_input_detail(nested);
        assert!(
            !detail.contains("\\n") && !detail.contains("\\\""),
            "detail must not carry raw escape sequences: {detail}"
        );
        assert!(detail.contains("line one\nline two"), "{detail}");

        // Output fallback: no liftable top-level field, so the nested string is
        // reached only through the recursive renderer.
        let preview = tool_output_preview(r#"{"result": {"body": "line one\nline two"}}"#);
        assert!(
            !preview.contains("\\n"),
            "output fallback must not re-escape nested strings: {preview}"
        );
        assert!(preview.contains("line one\nline two"), "{preview}");
    }
}

/// Renders a JSON value as the text a human reads, with every string decoded at
/// every depth.
///
/// `serde_json::Value`'s `Display` re-serialises, so any string it renders comes
/// back escaped — a nested `"line one\nline two"` reaches the transcript as the
/// literal characters `\` and `n`. Every assistant render path funnels through
/// this one helper so decoding never depends on how deep a string happens to sit
/// (stint 0466).
fn render_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => {
            let rendered = items
                .iter()
                .map(render_json_value)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{rendered}]")
        }
        serde_json::Value::Object(map) => {
            let rendered = map
                .iter()
                .map(|(key, value)| format!("{key}: {}", render_json_value(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{rendered}}}")
        }
        other => other.to_string(),
    }
}

/// Renders a JSON object as one decoded `key: value` line per entry. Returns
/// `None` when the text is not a non-empty JSON object, leaving the caller to
/// decide its own fallback.
fn render_json_object_lines(json: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(map)) if !map.is_empty() => Some(
            map.iter()
                .map(|(key, value)| format!("{key}: {}", render_json_value(value)))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// Compact single-line summary of a tool input for sheets and audit lines.
fn summarize_input(input_json: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(input_json) {
        let app = value.get("plugin").and_then(|item| item.as_str());
        let event = value.get("event").and_then(|item| item.as_str());
        if let (Some(app), Some(event)) = (app, event) {
            return format!("{app}::{event}");
        }
    }
    let decoded = serde_json::from_str::<serde_json::Value>(input_json)
        .map(|value| render_json_value(&value))
        .unwrap_or_else(|_| input_json.to_string());
    let flat: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 120 {
        let truncated: String = flat.chars().take(117).collect();
        format!("{truncated}…")
    } else {
        flat
    }
}

fn format_setting_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "none".to_string()
    } else {
        ids.iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Human-readable preview of a tool call's output: meaningful string fields
/// lifted out of the result JSON with their real newlines preserved (a
/// command's stdout reads as the lines it printed, not one flattened run of
/// `\n` escapes), falling back to the raw JSON when nothing liftable exists.
fn tool_output_preview(output_json: &str) -> String {
    const FIELDS: &[&str] = &["stdout", "stderr", "content", "text", "message", "error"];
    let parsed = serde_json::from_str::<serde_json::Value>(output_json).ok();
    let mut sections = Vec::new();
    if let Some(value) = &parsed {
        for field in FIELDS {
            if let Some(text) = value.get(field).and_then(serde_json::Value::as_str) {
                if !text.trim().is_empty() {
                    sections.push(format!("{field}: {}", text.trim_end()));
                }
            }
        }
    }
    // No liftable string field: render one decoded `key: value` line per entry
    // so it breaks into lines instead of one endless run that overflows the
    // pane — and so nested strings arrive decoded rather than re-escaped by a
    // pretty-printer.
    let raw = if sections.is_empty() {
        render_json_object_lines(output_json).unwrap_or_else(|| {
            parsed
                .as_ref()
                .map(render_json_value)
                .unwrap_or_else(|| output_json.to_string())
        })
    } else {
        sections.join("\n")
    };
    text::head_tail(&raw, TOOL_OUTPUT_PREVIEW_BUDGET, text::Style::Block)
}

/// Multi-line `key: value` rendering of a tool call's input for the caret
/// body — string values keep their real newlines, non-strings print as
/// compact JSON. Falls back to the raw input when it isn't a JSON object.
fn tool_input_detail(input_json: &str) -> String {
    let detail = render_json_object_lines(input_json).unwrap_or_else(|| input_json.to_string());
    text::head_tail(&detail, TOOL_OUTPUT_PREVIEW_BUDGET, text::Style::Block)
}

fn deterministic_context_summary(turns: &[model::Turn], budget: usize) -> String {
    let mut out = String::new();
    for (index, turn) in turns.iter().enumerate() {
        let remaining = budget.saturating_sub(out.chars().count());
        let turns_left = turns.len() - index;
        let label = format!("- {:?}: ", turn.role);
        let fair_share = (remaining / turns_left).min(640);
        if fair_share <= label.chars().count() + 1 {
            let omitted = turns.len() - index;
            let marker = format!("- [{omitted} older turn(s) omitted; see raw checkpoint]");
            let available = budget.saturating_sub(out.chars().count());
            out.push_str(&text::head_tail(&marker, available, text::Style::Inline));
            break;
        }
        let content_budget = fair_share - label.chars().count() - 1;
        out.push_str(&label);
        out.push_str(&text::head_tail(
            &turn.text,
            content_budget,
            text::Style::Inline,
        ));
        out.push('\n');
    }
    out.truncate(
        out.char_indices()
            .nth(budget)
            .map(|(index, _)| index)
            .unwrap_or(out.len()),
    );
    out
}

/// One scripted tool call per model turn. The call runs through the turn's
/// real dispatcher, so the permission monitor still admits it.
#[cfg(test)]
struct ScriptedToolBroker {
    queue: Arc<Mutex<VecDeque<(String, String)>>>,
}

#[cfg(test)]
impl AiBroker for ScriptedToolBroker {
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(TurnDelta<'_>),
    ) -> crate::plexi_ai::broker::AiBrokerResponse {
        let Some(dispatcher) = request.tool_dispatcher.clone() else {
            return crate::plexi_ai::broker::AiBrokerResponse::err(
                "no tool dispatcher".to_string(),
            );
        };
        let Some((name, input)) = self
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
        else {
            return crate::plexi_ai::broker::AiBrokerResponse::ok(
                "no scripted tool call".to_string(),
                0,
                0,
            );
        };
        log::info!("assistant: scripted model calling {name}");
        let result =
            dispatcher.dispatch_call(format!("script-{}", uuid::Uuid::new_v4()), &name, input);
        let text = result
            .error
            .clone()
            .or(result.output_json)
            .unwrap_or_default();
        crate::plexi_ai::broker::AiBrokerResponse::ok(text, 0, 0)
    }
}

/// The host Assistant pane: model + store + broker + grant wiring.
pub struct AssistantView {
    pi: Option<pi_runtime::PiSession>,
    pub(crate) model: AssistantModel,
    store: AssistantStore,
    broker: Arc<dyn AiBroker>,
    workspace_root: PathBuf,
    /// The host context this pane lives in, captured once at construction —
    /// stint 0724 Phase C. `gated_dispatcher`/`apps_for_context` resolve
    /// connector-tool reachability from this, never from `workspace_root`
    /// path-equality or ambient focus state. Set from the host-observed
    /// window `context_id` the caller passed to `new`/`new_with_timeline`
    /// (see `restore_assistant_pane`/`open_assistant_pane_at`), not
    /// re-derived later.
    context_id: u64,
    /// Source of the open-pane snapshot. The host's process-global snapshot
    /// in production; tests inject their own so parallel host frames cannot
    /// overwrite what they read (stint 1736).
    pane_snapshot: fn() -> Arc<Vec<crate::plexi_ai::broker::PaneContext>>,
    /// Source of the `[agents.<name>]` entries for a workspace root. The live
    /// config in production; tests inject their own.
    agent_entries: fn(&Path) -> crate::config::AgentEntries,
    profile_dir: PathBuf,
    agent_registry: AgentRegistry,
    skill_registry: SkillRegistry,
    pending_skill: Option<SkillDefinition>,
    /// Crate-visible so `HostHarness` can seed an outbound command and prove the
    /// host still drains it on a hidden (logic-only) pass — the seam
    /// `assistant_mut` already exists for (stint 0688).
    pub(crate) pending_commands: Vec<ViewCommand>,
    settings_loader: SettingsLoader,
    settings_watches: Vec<(PathBuf, crate::host::path_watch::PathWatch)>,
    settings_watch_retry_at: Option<std::time::Instant>,
    session_overrides: SessionOverrides,
    settings: AssistantSettings,
    settings_errors: Vec<SettingsLoadError>,
    /// Exact-grant monitor. Also the grant store for this profile.
    monitor: std::sync::Arc<crate::broker::gate::PermissionMonitor>,
    audit: AuditLog,
    outcome_tx: Sender<TurnOutcome>,
    outcome_rx: Receiver<TurnOutcome>,
    /// External waits keyed by the turn id they must be answered by.
    external_replies: HashMap<String, Vec<ExternalWait>>,
    host_pane_id: Option<u64>,
    voice: crate::host::voice::Owner,
    /// Caller-owned transcripts. The desktop conversation stays in `model`.
    side_transcripts: HashMap<String, Vec<model::Turn>>,
    side_outcome_tx: Sender<TurnOutcome>,
    side_outcome_rx: Receiver<TurnOutcome>,
    side_flow_tx: Sender<ToolFlowEvent>,
    side_flow_rx: Receiver<ToolFlowEvent>,
    /// Turn id of the isolated turn currently in the broker, if any.
    side_in_flight: Option<String>,
    /// Conversation id of `side_in_flight`.
    side_conversation: Option<String>,
    /// External turn that owns the open permission sheet, when the desktop
    /// conversation did not open it.
    permission_owner: Option<IsolatedPermissionOwner>,
    pending_permission_cancel: Option<CancelToken>,
    /// Armed for the ask the permission sheet shows (stint 1285).
    permission_guard: crate::broker::consent::ConsentGuard,
    /// Armed for the open permissions manager.
    permissions_manager_guard: crate::broker::consent::ConsentGuard,
    /// Turn ids a caller was told are `waiting_for_permission`.
    outcome_interest: HashSet<String>,
    /// The host-tool handler was entered from an isolated external turn.
    host_call_from_isolated: bool,
    external_outcomes: HashMap<String, serde_json::Value>,
    side_queue: VecDeque<QueuedIsolated>,
    /// Live deltas from the in-flight turn's worker thread.
    delta_rx: Option<Receiver<StreamDelta>>,
    flow_tx: Sender<ToolFlowEvent>,
    flow_rx: Receiver<ToolFlowEvent>,
    /// Reply channel for the worker blocked on the pending permission sheet.
    pending_reply: Option<SyncSender<PermissionReply>>,
    pending_connector_actor: Option<(String, ActorScope)>,
    /// Raw input of the tool call parked on the permission sheet.
    pending_tool_input: Option<String>,
    /// Subscribe results prepared on the UI thread when the sheet resolves.
    /// The host-tool handler returns one of these so the worker does not
    /// wait for a second gate.
    prepared_host_calls: Arc<Mutex<HashMap<String, PreparedHostCall>>>,
    /// Shared plugin event timeline (production: the global instance).
    timeline: Arc<Mutex<PluginTimeline>>,
    /// Live event-stream subscriptions: `(target_id, subscription_id)` where
    /// `target_id` is `"<plugin>::<event>"`.
    live_subs: Vec<(String, String)>,
    /// Pending ask-gated `host.events.subscribe`: the stream target plus the
    /// blocked worker's reply channel. Resolved by the permission sheet.
    pending_subscribe: Option<PendingSubscribe>,
    /// Trigger lines for non-self-caused deliveries that arrived while a
    /// turn was in flight — folded into the next dispatched turn.
    queued_event_lines: Vec<String>,
    /// Cancellation handle for the in-flight turn. A fresh token is installed
    /// at each `start_turn`; ESC and event-preempt trip it to abort the
    /// streaming turn and fold queued context into an immediate follow-up.
    turn_cancel: CancelToken,
    side_cancel: CancelToken,
    /// Cached layout state for `egui_commonmark` markdown rendering of
    /// assistant replies. Persists across frames for performance.
    commonmark_cache: egui_commonmark::CommonMarkCache,
    /// Cached soft-break conversion for committed markdown turns.
    markdown_text_cache: MarkdownTextCache,
    /// `/compact` yields once so the renderer can show its progress row before
    /// the existing synchronous storage operation starts.
    compact_pending: bool,
    /// Binary the embedded `host.build.run` surface executes — the running
    /// host binary in production (host and CLI are one binary, so the channel
    /// is inherently correct). Tests point it at a stub.
    pub(crate) build_exe: PathBuf,
    /// Calls a scene or harness queues for the scripted model. Production
    /// turns never read it.
    #[cfg(test)]
    scripted_tools: Arc<Mutex<std::collections::VecDeque<(String, String)>>>,
}

/// An ask-gated subscribe waiting on the permission sheet.
struct PendingSubscribe {
    app: String,
    event: String,
    target: String,
    reply: SyncSender<ToolCallResult>,
}

/// The refusal for a `*` event on the Assistant's event tools, naming the
/// streams to ask for instead. These tools take exact stream names only.
fn wildcard_stream_refusal(
    timeline: &Mutex<PluginTimeline>,
    context_id: u64,
    tool: &str,
    input_json: &str,
) -> Option<String> {
    if !matches!(tool, HOST_TOOL_SUBSCRIBE | HOST_TOOL_UNSUBSCRIBE) {
        return None;
    }
    let input = serde_json::from_str::<serde_json::Value>(input_json).ok()?;
    if input.get("event")?.as_str()?.trim() != "*" {
        return None;
    }
    let app = input
        .get("plugin")
        .and_then(|plugin| plugin.as_str())
        .unwrap_or("")
        .trim();
    let declared = timeline
        .lock()
        .unwrap()
        .declared_stream_names(context_id, app);
    let streams = if declared.is_empty() {
        "none".to_string()
    } else {
        declared.join(", ")
    };
    log::info!("assistant: refused '*' on {tool} for '{app}'");
    Some(format!(
        "invalid_input: '*' is not a stream name. Call {tool} once per stream with its exact name. Streams declared by '{app}': {streams}"
    ))
}

/// The live `[agents.<name>]` entries for `root`: global config with the
/// workspace config over it.
fn live_agent_entries(root: &Path) -> crate::config::AgentEntries {
    crate::config::PlexiConfig::load_with_workspace(Some(root)).agent_entries()
}

impl AssistantView {
    fn service_settings_watches(
        &mut self,
        now: std::time::Instant,
        mut create_watch: impl FnMut(
            &Path,
            Option<std::ffi::OsString>,
        ) -> Result<crate::host::path_watch::PathWatch, String>,
    ) -> bool {
        let changed = self
            .settings_watches
            .iter()
            .fold(false, |changed, (_, watch)| watch.take_changed() || changed);
        if !changed
            && (self.settings_watches.len() == 3
                || self
                    .settings_watch_retry_at
                    .is_some_and(|retry_at| now < retry_at))
        {
            return false;
        }
        let mut previous = std::mem::take(&mut self.settings_watches);
        for path in self.settings_loader.watch_paths() {
            // Watch the nearest existing ancestor when a settings directory
            // does not exist yet. Its creation wakes us to re-arm closer to
            // the file. Parent-directory watches survive atomic file saves.
            let mut target = path;
            while let Some(parent) = target.parent() {
                if parent.is_dir() {
                    if let Some(index) = previous.iter().position(|(armed, _)| armed == target) {
                        self.settings_watches.push(previous.swap_remove(index));
                        break;
                    }
                    match create_watch(
                        parent,
                        target.file_name().map(std::ffi::OsStr::to_os_string),
                    ) {
                        Ok(watch) => self.settings_watches.push((target.to_path_buf(), watch)),
                        Err(error) => log::warn!("assistant: settings watch: {error}"),
                    }
                    break;
                }
                target = parent;
            }
        }
        // A failed watch must not recreate watchers, warn, and reload on every
        // logic pass. Retain successful watches and retry missing ones later.
        self.settings_watch_retry_at =
            (self.settings_watches.len() < 3).then_some(now + std::time::Duration::from_secs(1));
        // Reload after arming too: a write between load and watch registration
        // must not leave a running turn with stale permissions.
        self.reload_settings();
        true
    }

    /// Open the Assistant for a workspace: resume the persisted active
    /// conversation of `context_id` (the host context this pane lives in),
    /// or create a fresh one. `profile_dir` is the channel config dir —
    /// grants load from `<profile_dir>/grants.toml` and audit events append
    /// to `<profile_dir>/audit.jsonl`.
    #[cfg(test)]
    pub fn new(
        workspace_root: PathBuf,
        broker: Arc<dyn AiBroker>,
        profile_dir: &Path,
        context_id: u64,
    ) -> Self {
        Self::new_with_timeline(
            workspace_root,
            broker,
            profile_dir,
            crate::host::plugin_timeline::global(),
            context_id,
        )
    }

    /// `new` with an explicit timeline — tests inject an isolated instance.
    #[cfg(test)]
    pub fn new_with_timeline(
        workspace_root: PathBuf,
        broker: Arc<dyn AiBroker>,
        profile_dir: &Path,
        timeline: Arc<Mutex<PluginTimeline>>,
        context_id: u64,
    ) -> Self {
        Self::build(workspace_root, broker, profile_dir, timeline, context_id, None)
    }

    pub(crate) fn new_pi(workspace_root: PathBuf, profile_dir: &Path, context_id: u64) -> Self {
        let pi = pi_runtime::PiSession::new(context_id, workspace_root.clone());
        Self::build(
            workspace_root,
            Arc::new(crate::plexi_ai::broker::LiveAiBroker::with_agents(
                None,
                crate::config::AgentEntries::default(),
            )),
            profile_dir,
            crate::host::plugin_timeline::global(),
            context_id,
            Some(pi),
        )
    }

    fn build(
        workspace_root: PathBuf,
        broker: Arc<dyn AiBroker>,
        profile_dir: &Path,
        timeline: Arc<Mutex<PluginTimeline>>,
        context_id: u64,
        pi: Option<pi_runtime::PiSession>,
    ) -> Self {
        let store = AssistantStore::new(&workspace_root, context_id);
        let active = store.active_conversation();
        let mut model = active.as_ref()
            .and_then(|id| {
                let turns = store.load_turns(id);
                let has_chat = turns.iter().any(|turn| {
                    matches!(turn.role, TurnRole::User | TurnRole::Assistant)
                });
                if let Some(pi) = pi.as_ref().filter(|_| has_chat) {
                    match pi.saved_sessions(profile_dir) {
                        Ok(sessions) if sessions.contains_key(id) => {}
                        Ok(_) => {
                            log::info!("assistant_pi: no Pi session for existing transcript {id}");
                            return None;
                        }
                        Err(error) => {
                            log::warn!("assistant_pi: could not restore session {id}: {error}");
                            return None;
                        }
                    }
                }
                log::info!(
                    "assistant: resuming conversation {id} ({} turn(s)) for {}",
                    turns.len(),
                    workspace_root.display()
                );
                let mut model = AssistantModel::resume(id.clone(), turns);
                model.session_name = store.active_session_name();
                Some(model)
            })
            .unwrap_or_else(|| {
                let model = AssistantModel::fresh();
                log::info!(
                    "assistant: created conversation {} for {}",
                    model.conversation_id,
                    workspace_root.display()
                );
                model
            });
        model.pi_mode = pi.is_some();
        model.show_thoughts = store.show_thoughts();
        model.active_agent_id = store
            .active_agent_id()
            .unwrap_or_else(|| "default".to_string());
        model.effort_override = store.effort_override();
        match store.recover_interrupted_turn(&model.conversation_id) {
            Ok(true) => {
                model.turns.push(model::Turn::now(
                    TurnRole::Error,
                    "The previous model/tool turn was interrupted when Plexi stopped.",
                ));
                log::info!(
                    "assistant[{}]: recovered interrupted turn",
                    model.conversation_id
                );
            }
            Ok(false) => {}
            Err(e) => log::error!(
                "assistant[{}]: failed to recover interrupted turn: {e}",
                model.conversation_id
            ),
        }
        let settings_loader = SettingsLoader::new(profile_dir, &workspace_root);
        let agent_registry = AgentRegistry::load(profile_dir, &workspace_root);
        let skill_registry = SkillRegistry::load(profile_dir, &workspace_root);
        if agent_registry.active(&model.active_agent_id).is_none() {
            log::warn!(
                "assistant: persisted agent '{}' is unavailable; using default",
                model.active_agent_id
            );
            model.active_agent_id = "default".to_string();
        }
        let session_overrides = SessionOverrides::default();
        let settings_report = settings_loader.load(&session_overrides);
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        let (flow_tx, flow_rx) = std::sync::mpsc::channel();
        let (side_outcome_tx, side_outcome_rx) = std::sync::mpsc::channel();
        let (side_flow_tx, side_flow_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            pi,
            model,
            store,
            broker,
            workspace_root,
            context_id,
            pane_snapshot: crate::plexi_ai::broker::get_pane_snapshot,
            agent_entries: live_agent_entries,
            profile_dir: profile_dir.to_path_buf(),
            agent_registry,
            skill_registry,
            pending_skill: None,
            pending_commands: Vec::new(),
            settings_loader,
            settings_watches: Vec::new(),
            settings_watch_retry_at: None,
            session_overrides,
            settings: settings_report.settings,
            settings_errors: settings_report.errors,
            // Host only (stint 1291); elsewhere a diskless monitor that grants nothing.
            monitor: crate::broker::gate::PermissionMonitor::for_profile(profile_dir)
                .unwrap_or_else(|error| {
                    log::error!("assistant: diskless permission monitor: {error}");
                    crate::broker::gate::PermissionMonitor::ephemeral()
                }),
            audit: AuditLog::new(profile_dir.join("audit.jsonl")),
            outcome_tx,
            outcome_rx,
            external_replies: HashMap::new(),
            host_pane_id: None,
            voice: Default::default(),
            side_transcripts: HashMap::new(),
            side_outcome_tx,
            side_outcome_rx,
            side_flow_tx,
            side_flow_rx,
            side_in_flight: None,
            side_conversation: None,
            permission_owner: None,
            pending_permission_cancel: None,
            permission_guard: Default::default(),
            permissions_manager_guard: Default::default(),
            outcome_interest: HashSet::new(),
            host_call_from_isolated: false,
            external_outcomes: HashMap::new(),
            side_queue: VecDeque::new(),
            delta_rx: None,
            flow_tx,
            flow_rx,
            pending_reply: None,
            pending_connector_actor: None,
            pending_tool_input: None,
            prepared_host_calls: Arc::new(Mutex::new(HashMap::new())),
            timeline,
            live_subs: Vec::new(),
            pending_subscribe: None,
            queued_event_lines: Vec::new(),
            turn_cancel: CancelToken::finished(),
            side_cancel: CancelToken::finished(),
            commonmark_cache: egui_commonmark::CommonMarkCache::default(),
            markdown_text_cache: MarkdownTextCache::default(),
            compact_pending: false,
            build_exe: std::env::current_exe().unwrap_or_else(|error| {
                log::warn!(
                    "assistant: current_exe unavailable ({error}); host.build.run resolves `plexi` from PATH"
                );
                PathBuf::from("plexi")
            }),
            #[cfg(test)]
            scripted_tools: Arc::new(Mutex::new(VecDeque::new())),
        };
        // Persist the active id immediately so close-then-reopen resumes
        // this conversation even before the first turn.
        app.session_write();
        // A previous pane instance may have leaked its subscriptions into the
        // shared timeline (close drops the pane without unsubscribing) —
        // clear them before re-registering, or every reopen duplicates each
        // delivery. Stale queued deliveries are dropped with them; the model
        // can read current plugin state instead of replaying history.
        app.timeline
            .lock()
            .unwrap()
            .clear_subscriber(ActorType::Agent, ASSISTANT_ACTOR_ID);
        // Persisted event-stream grants survive restarts: resubscribe them.
        if app.pi.is_none() {
            app.resubscribe_granted_streams();
        }
        app
    }

    /// Re-admit stream subscriptions on pane open so remembered decisions
    /// can restore delivery without prompting.
    fn resubscribe_granted_streams(&mut self) {
        let principal =
            crate::broker::principal::Principal::agent(ASSISTANT_ACTOR_ID).expect("named agent");
        let targets = self.monitor.inspect_subscription_targets(
            &principal,
            ActorScope::User,
            &self.workspace_root,
        );
        for target in targets {
            let Some((app, event)) = target.split_once("::") else {
                log::warn!("assistant: malformed event-stream grant target '{target}' — skipping");
                continue;
            };
            if event.trim() == "*" {
                log::info!("assistant: legacy grant '{target}' names no stream; not restored");
                continue;
            }
            self.subscribe_stream(app, event);
        }
        log::info!(
            "assistant: event-stream discovery — {} persisted subscription(s) restored",
            self.live_subs.len()
        );
    }

    /// Add a live timeline subscription for one exact `<plugin>::<event>`,
    /// only while a grant allows it. The delivery permit binds the grant rows
    /// the allow rests on, so revoking one stops delivery (stint 1716).
    fn subscribe_stream(&mut self, app: &str, event: &str) {
        let _ = self.subscribe_stream_allowed(app, event, false);
    }

    /// [`Self::subscribe_stream`]; `allowed_once` when the person just allowed
    /// this one registration on the sheet, which creates and claims the once
    /// grant for it (stint 1716).
    fn subscribe_stream_allowed(&mut self, app: &str, event: &str, allowed_once: bool) -> bool {
        let target = format!("{app}::{event}");
        if self.live_subs.iter().any(|(t, _)| *t == target) {
            log::info!("assistant: already subscribed to '{target}'");
            return true;
        }
        let event_names = vec![event.to_string()];
        let posture = self.active_posture();
        let coverage = match crate::host::event_subscriptions::admit_stream_members(
            &self.monitor,
            Some(&posture),
            Some(&self.workspace_root),
            app,
            &crate::broker::principal::Principal::agent(ASSISTANT_ACTOR_ID).expect("named agent"),
            ActorScope::User,
            Some(self.monitor.session_id()),
            &event_names,
            allowed_once,
        ) {
            Ok(coverage) => coverage,
            Err(decision) => {
                log::info!("assistant: subscription to '{target}' not allowed ({})", decision.as_str());
                return false;
            }
        };
        let permit = crate::broker::permit::mint_unbound(
            "assistant",
            crate::broker::permit::DeliverEvents::target(ActorType::Agent, ASSISTANT_ACTOR_ID, app),
            coverage,
        );
        let subscription_id = crate::host::event_subscriptions::record_subscription(
            &self.timeline,
            app,
            ActorType::Agent,
            ASSISTANT_ACTOR_ID,
            self.context_id,
            event_names,
            PayloadMode::Full,
            TriggerMode::Conversation,
            None,
            GrantDuration::Session,
            permit,
        );
        log::info!("assistant: subscribed to '{target}' ({subscription_id})");
        self.live_subs.push((target, subscription_id));
        true
    }

    /// Remove live subscription(s) for one target. Returns how many.
    fn unsubscribe_stream(&mut self, target: &str) -> usize {
        let mut removed = 0;
        let mut timeline = self.timeline.lock().unwrap();
        self.live_subs.retain(|(t, sub_id)| {
            if t == target {
                timeline.remove_subscription(sub_id);
                removed += 1;
                false
            } else {
                true
            }
        });
        drop(timeline);
        if removed > 0 {
            log::info!("assistant: unsubscribed {removed} subscription(s) for '{target}'");
        }
        removed
    }

    /// Execute the effects a model transition returned.
    fn execute_effects(&mut self, effects: Vec<AssistantEffect>) {
        for effect in effects {
            match effect {
                AssistantEffect::AiQuery {
                    conversation_id,
                    turn_id,
                    prompt,
                    client,
                    kind,
                } => self.start_turn(conversation_id, turn_id, prompt, client, kind),
                AssistantEffect::SessionWrite { .. } => self.session_write(),
                AssistantEffect::ListTools => self.cmd_list_tools(),
                AssistantEffect::ListPlugins => self.cmd_list_apps(),
                AssistantEffect::ListSkills => self.cmd_list_skills(),
                AssistantEffect::ShowContext => self.cmd_show_context(),
                AssistantEffect::ShowHooks => self.cmd_show_hooks(),
                AssistantEffect::InvokeSkill { name, args } => self.cmd_invoke_skill(&name, &args),
                AssistantEffect::OpenPermissionsManager => self.open_permissions_manager(),
                AssistantEffect::RevokeGrant { target_id } => self.cmd_revoke(&target_id),
                AssistantEffect::ShowAudit => self.cmd_show_audit(),
                AssistantEffect::ShowSettings => self.cmd_show_settings(),
                AssistantEffect::OpenModelPicker => self.open_model_picker(),
                AssistantEffect::SetSessionModel(entry) => self.set_session_model(&entry),
                AssistantEffect::ListAgents => self.cmd_list_agents(),
                AssistantEffect::SwitchAgent(id) => self.cmd_switch_agent(&id),
                AssistantEffect::InspectAgent(id) => self.cmd_inspect_agent(&id),
                AssistantEffect::CreateAgent(id) => self.cmd_create_agent(&id),
                AssistantEffect::EditAgent(id) => self.cmd_edit_agent(&id),
                AssistantEffect::ShowEffort => self.cmd_show_effort(),
                AssistantEffect::SetSessionEffort(effort) => self.set_session_effort(effort),
                AssistantEffect::ListConversations => self.cmd_list_conversations(),
                AssistantEffect::ResumeConversation(selector) => {
                    self.cmd_resume_conversation(&selector)
                }
                AssistantEffect::ShowHistory => self.cmd_show_history(),
                AssistantEffect::RewindConversation(selector) => {
                    self.cmd_rewind_conversation(&selector)
                }
                AssistantEffect::PiSessionCommand(command) => self.run_pi_session_command(command),
                AssistantEffect::CompactConversation => {
                    self.compact_pending = true;
                    log::info!(
                        "assistant[{}]: compaction queued; showing progress indicator",
                        self.model.conversation_id
                    );
                }
                AssistantEffect::ExportConversation => self.cmd_export_conversation(),
                AssistantEffect::PersistShowThoughts(show) => {
                    if let Err(e) = self.store.set_show_thoughts(show) {
                        log::error!("assistant: failed to persist show_thoughts={show}: {e}");
                    }
                }
                // The model already reset its streaming state; here we only
                // unblock worker threads parked on a permission reply so they
                // can finish and have their stale outcome dropped.
                AssistantEffect::CancelTurn => {
                    if let Some(pi) = &mut self.pi {
                        pi.process = None;
                        pi.dialogs.clear();
                        pi.tools.clear();
                    }
                    self.pending_skill = None;
                    self.cancel_turn(
                        false,
                        "cancelled: the conversation was cleared mid-turn",
                    );
                    log::info!("assistant: in-flight turn cancelled by conversation switch");
                }
            }
        }
    }

    /// Broker target id for a plugin-exposed tool.
    /// Permanent authority identity: changing it would orphan sealed grants and denials.
    fn connector_target(tool: &str) -> String {
        format!("app.{tool}")
    }

    fn active_agent(&self) -> Option<&AgentDefinition> {
        self.agent_registry
            .active(&self.model.active_agent_id)
            .or_else(|| self.agent_registry.active("default"))
    }

    fn connector_actor(&self) -> (String, ActorScope) {
        self.active_agent()
            .map(|agent| {
                let scope = match agent.source {
                    AgentSource::BuiltIn => ActorScope::BuiltIn,
                    AgentSource::User => ActorScope::User,
                    AgentSource::Workspace => ActorScope::Workspace,
                };
                (agent.id.clone(), scope)
            })
            .unwrap_or_else(|| (ASSISTANT_ACTOR_ID.to_string(), ActorScope::BuiltIn))
    }

    #[cfg(test)]
    pub(crate) fn queue_scripted_tool(&mut self, name: &str, input_json: &str) {
        self.scripted_tools
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back((name.to_string(), input_json.to_string()));
        let queue = Arc::clone(&self.scripted_tools);
        self.broker = Arc::new(ScriptedToolBroker { queue });
        log::info!("assistant: queued scripted tool {name}");
    }

    fn audit_actor(&self) -> String {
        let (id, _) = self.connector_actor();
        if id.starts_with("agent:") {
            id
        } else {
            format!("agent:{id}")
        }
    }

    fn active_posture(&self) -> crate::broker::PermissionPosture {
        let settings = self.settings.permissions.broker_posture();
        let Some(agent) = self.active_agent().map(|agent| &agent.posture) else {
            return settings;
        };
        let default_posture = if settings.default_posture == Decision::Deny
            || agent.default_posture == Decision::Deny
        {
            Decision::Deny
        } else if settings.default_posture == Decision::Ask
            || agent.default_posture == Decision::Ask
        {
            Decision::Ask
        } else {
            Decision::Allow
        };
        let mut allow = settings.allow;
        allow.extend(agent.allow.iter().cloned());
        let mut ask = settings.ask;
        ask.extend(agent.ask.iter().cloned());
        let mut deny = settings.deny;
        deny.extend(agent.deny.iter().cloned());
        crate::broker::PermissionPosture {
            default_posture,
            allow,
            ask,
            deny,
        }
    }

    /// Evaluate one tool for the assistant actor against `target`, the name
    /// the grant store knows it by under `target_type`.
    ///
    /// Plan posture denies before the grant store is consulted at all: a
    /// plan may read, never act. Only a host tool's `read_only` is trusted,
    /// because the host wrote it. A plugin connector's `read_only` is the
    /// plugin's own claim and the host cannot check it against what the tool
    /// does, so every plugin connector is denied in Plan (stint 1349).
    fn decide(&self, tool: &AiTool, target_type: TargetType, target: &str) -> Decision {
        if self.settings.permissions.posture.value == settings::AssistantPermissionPosture::Plan {
            if target_type == TargetType::PluginConnector {
                log::info!(
                    "assistant: plan posture withholds plugin tool '{}' (declared read_only={} is not trusted)",
                    tool.name,
                    tool.read_only
                );
                return Decision::Deny;
            }
            if !tool.read_only {
                return Decision::Deny;
            }
        }
        let (actor_id, _) = self.connector_actor();
        let req = PermissionRequest::new(
            ActorType::Agent,
            &actor_id,
            target_type,
            target,
            Some(&self.workspace_root),
        );
        let posture = self.active_posture();
        self.monitor.inspect(req, Some(&posture)).decision
    }

    /// Evaluate one plugin connector tool for the assistant actor.
    fn tool_decision(&self, tool: &AiTool) -> Decision {
        self.decide(
            tool,
            TargetType::PluginConnector,
            &Self::connector_target(&tool.name),
        )
    }

    /// Evaluate one host tool for the assistant actor.
    fn host_tool_decision(&self, tool: &AiTool) -> Decision {
        self.decide(tool, TargetType::HostTool, &tool.name)
    }

    fn event_stream_decision(&self, app: &str, event: &str) -> Decision {
        let posture = self.active_posture();
        let binding = ExactBinding::event_stream(
            &crate::broker::principal::Principal::agent(ASSISTANT_ACTOR_ID).expect("named agent"),
            ActorScope::User,
            &format!("{app}::{event}"),
            &self.workspace_root,
            None,
        );
        self.monitor
            .inspect(PermissionRequest::exact(&binding), Some(&posture))
            .decision
    }

    /// Test-only seam onto the real connector-tool visibility path
    /// (`gated_dispatcher`, unfiltered by broker grants) — lets a
    /// `HostHarness` test assert what this pane's own context can see
    /// without reaching into private fields. Stint 0724 Phase C regression
    /// coverage (context-scoped connector reachability) uses this from
    /// `testing::harness_tests`.
    #[cfg(test)]
    pub(crate) fn visible_connector_tool_names_for_test(&self) -> Vec<String> {
        self.gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }

    fn grants(&self) -> impl std::ops::Deref<Target = GrantStore> + '_ {
        self.monitor.grant_store()
    }

    /// Build the dispatcher for one turn. Discovery filters are configuration
    /// (declared tools and settings). They do not authorize. `read_only` does
    /// not skip the monitor. Explicit deny grants stay invisible.
    fn gated_dispatcher(&self) -> ToolDispatcher {
        self.gated_dispatcher_on(self.flow_tx.clone(), self.turn_cancel.clone())
    }

    /// Build the dispatcher for one turn. Discovery filters are configuration
    /// (declared tools and settings). They do not authorize. `read_only` does
    /// not skip the monitor. Explicit deny grants stay invisible.
    /// `flow_tx` is the pane channel that receives ask/start/finish events.
    fn gated_dispatcher_on(
        &self,
        flow_tx: Sender<ToolFlowEvent>,
        cancel: CancelToken,
    ) -> ToolDispatcher {
        let (actor_id, actor_scope) = self.connector_actor();
        let mut dispatcher = ToolDispatcher::from_registry(
            crate::plexi_ai::tool_dispatch::DispatchScope::new(
                0,
                crate::broker::principal::Principal::agent(format!("agent:{actor_id}")).expect("namespaced agent id"),
                self.workspace_root.clone(),
                self.context_id,
            ),
            Arc::clone(&self.monitor),
        );
        let mut allowed = HashSet::new();
        let mut denied = 0usize;
        let declared_tools = self
            .active_agent()
            .map(|agent| agent.tools.as_slice())
            .unwrap_or(&[]);
        let settings_tools = &self.settings.tools.enabled.value;
        for tool in dispatcher.all_tools() {
            if (!declared_tools.is_empty() && !declared_tools.contains(&tool.name))
                || (!settings_tools.is_empty() && !settings_tools.contains(&tool.name))
            {
                denied += 1;
                continue;
            }
            if self.tool_decision(&tool) == Decision::Deny {
                log::info!("assistant: tool '{}' withheld from turn (deny)", tool.name);
                denied += 1;
                continue;
            }
            allowed.insert(tool.name);
        }
        log::info!(
            "assistant: connector discovery — {} tool(s) visible, {denied} denied",
            allowed.len(),
        );
        dispatcher.retain_allowed(&allowed);
        let native_tools = Self::host_tools();
        let mut visible_host_tools = Vec::new();
        for tool in native_tools {
            if (!declared_tools.is_empty() && !declared_tools.contains(&tool.name))
                || (!settings_tools.is_empty() && !settings_tools.contains(&tool.name))
            {
                log::info!(
                    "assistant: host tool '{}' withheld by enabled-tool filter",
                    tool.name
                );
                continue;
            }
            if self.host_tool_decision(&tool) == Decision::Deny {
                log::info!("assistant: host tool '{}' withheld (deny)", tool.name);
                continue;
            }
            visible_host_tools.push(tool);
        }
        dispatcher.set_cancel(cancel.clone());
        dispatcher.set_hooks(Arc::new(AssistantToolHooks {
            cancel: cancel.clone(),
            in_flight_inputs: Mutex::new(HashMap::new()),
            flow_tx: flow_tx.clone(),
        }));
        dispatcher.set_presenter(Arc::new(AssistantPresenter {
            cancel: cancel.clone(),
            flow_tx: flow_tx.clone(),
            actor_scope,
        }));
        // Host event tools pass the same host decision as the native host
        // tools, so Plan withholds them (they are not read-only).
        // `host.events.subscribe` is admitted by the permission monitor like
        // every other tool. Approving that sheet records the stream grant and
        // leaves the result here so the worker finishes without a second
        // prompt.
        let flow_tx = flow_tx.clone();
        let prepared = Arc::clone(&self.prepared_host_calls);
        let handler: HostToolHandler = Arc::new(move |name, input_json| {
            if cancel.is_cancelled() {
                return ToolCallResult::err("cancelled: turn ended");
            }
            let ready = {
                let mut prepared = prepared.lock().unwrap_or_else(|error| error.into_inner());
                if prepared.get(input_json).is_some_and(|ready| ready.owner.same_turn(&cancel)) {
                    prepared.remove(input_json)
                } else {
                    None
                }
            };
            if let Some(ready) = ready {
                log::info!("assistant: host tool '{name}' completed from the permission decision");
                return ready.result;
            }
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let sent = flow_tx.send(ToolFlowEvent::HostCall {
                cancel: cancel.clone(),
                tool: name.to_string(),
                input_json: input_json.to_string(),
                reply: reply_tx,
            });
            if sent.is_err() {
                return ToolCallResult::err("host_tool_failed: assistant pane closed");
            }
            cancel.recv(&reply_rx)
                .unwrap_or_else(|| ToolCallResult::err("cancelled: turn ended or pane closed"))
        });
        for tool in Self::host_event_tools() {
            if self.host_tool_decision(&tool) == Decision::Deny {
                log::info!("assistant: host event tool '{}' withheld (deny)", tool.name);
                continue;
            }
            visible_host_tools.push(tool);
        }
        dispatcher.add_host_tools(visible_host_tools, handler);
        let timeline = Arc::clone(&self.timeline);
        let context_id = self.context_id;
        dispatcher.set_host_input_check(Arc::new(move |name, input_json| {
            wildcard_stream_refusal(&timeline, context_id, name, input_json)
        }));
        dispatcher
    }

    /// Declarations for the Assistant's host event tools.
    fn host_event_tools() -> Vec<AiTool> {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "plugin": {"type": "string", "description": "Plugin id, e.g. 'calc'"},
                "event": {
                    "type": "string",
                    "description": "Exact declared event stream name"
                },
            },
            "required": ["plugin", "event"],
        });
        vec![
            AiTool {
                name: HOST_TOOL_SUBSCRIBE.to_string(),
                description: "Subscribe to one exact plugin event stream so its events \
                    appear in this conversation. Call once per stream. May pause for the \
                    user's permission."
                    .to_string(),
                input_schema: schema.clone(),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(120_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_UNSUBSCRIBE.to_string(),
                description: "Stop receiving one exact plugin event stream.".to_string(),
                input_schema: schema,
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
        ]
    }

    fn host_tools() -> Vec<AiTool> {
        let pane_id = serde_json::json!({
            "type": "object", "properties": {"pane_id": {"type": "integer"}},
            "required": ["pane_id"]
        });
        vec![
            AiTool {
                name: HOST_TOOL_INTROSPECT.into(),
                description: "Read this build's live CLI commands, installed plugins and their tools, open panes, and permission decisions. Pass query to narrow the result. Name a Plexi control only when this result includes it.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"query":{"type":"string","description":"Case-insensitive substring. Example: permissions."}}}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: "host.permissions.list".into(),
                description: "List live permission decisions. Same rows as `plexi permissions list`.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{}}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: "host.permissions.revoke".into(),
                description: "Remove an allow or refuse a pending ask. id comes from host.permissions.list.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: "host.permissions.reset".into(),
                description: "Ask to clear a stored denial. An Assistant call files Needs you and does not clear it.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: "host.permissions.allow".into(),
                description: "Ask to allow a denial or a pending ask. An Assistant call files Needs you and does not grant it.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_PANES_LIST.into(),
                description: "List live Plexi panes and their context.".into(),
                input_schema: serde_json::json!({"type":"object"}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_PANES_STATE.into(),
                description: "Read the semantic state of a live pane.".into(),
                input_schema: pane_id.clone(),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_PANES_OPEN.into(),
                description: "Open a plugin or terminal pane by native type id.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"type_id":{"type":"string"},"layout":{"type":"string"},"cwd":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"pane_id":{"type":"integer","description":"Open into this existing empty terminal pane instead of spawning a new one. The pane must be an idle terminal; occupied panes return an error."}},"required":["type_id"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_PANES_FOCUS.into(),
                description: "Focus a live pane by id.".into(),
                input_schema: pane_id.clone(),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_PANES_CLOSE.into(),
                description: "Close a live pane by id.".into(),
                input_schema: pane_id,
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_APPS_OPEN.into(),
                description: "Open an installed Plexi plugin in a pane.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"plugin":{"type":"string"},"layout":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"pane_id":{"type":"integer","description":"Open into this existing empty terminal pane instead of spawning a new one. The pane must be an idle terminal; occupied panes return an error."}},"required":["plugin"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_TERMINALS_OPEN.into(),
                description: "Open a terminal pane, optionally at a cwd.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"layout":{"type":"string"},"cwd":{"type":"string"}}}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_TERMINALS_RUN.into(),
                description: "Run a command in a terminal pane already opened or focused by the Assistant. The terminal remains human-observed; echo=true submits the command with Enter.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"terminal_pane_id":{"type":"integer"},"command":{"type":"string"},"echo":{"type":"boolean","description":"Must be true; the command is visibly submitted to the terminal."}},"required":["terminal_pane_id","command","echo"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_TERMINALS_READ.into(),
                description: "Read the last lines of a terminal pane's screen. \
                    Call this after host.terminals.run to see the command's \
                    output before deciding your next step."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"terminal_pane_id":{"type":"integer"},"lines":{"type":"integer","description":"How many trailing lines to read (default 40)."}},"required":["terminal_pane_id"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_FILES_READ.into(),
                description: "Read a file inside the current context root (or \
                    the global Plexi plugins directory) with line-numbered output \
                    (`   N\\tcontent`). Relative paths resolve from the context \
                    root. \
                    Strip the number prefix before reusing content in \
                    host.files.edit or host.files.write. Page large files \
                    with offset/limit instead of re-reading them whole. Paths \
                    outside the granted roots are rejected."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string","description":"Path relative to the current context root, or an absolute path under a granted root."},"offset":{"type":"integer","description":"1-based first line to read (default 1)."},"limit":{"type":"integer","description":"Max lines to return (default 2000)."}},"required":["path"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_FILES_GREP.into(),
                description: "Search files inside the current context root with \
                    a regular expression. Returns matching lines with file and \
                    line number. Relative paths resolve from the context root; \
                    omit path to search that root. Use this to find symbols \
                    instead of reading whole files."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string","description":"Rust-syntax regular expression matched per line."},"path":{"type":"string","description":"Optional relative or granted absolute file/directory; defaults to the current context root."},"max_matches":{"type":"integer","description":"Cap on returned matches (default 50, max 200)."}},"required":["pattern"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_FILES_LIST.into(),
                description: "List files (with sizes) under the current context \
                    root. Relative paths resolve from the context root; omit \
                    path to list the root."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string","description":"Optional relative or granted absolute directory; defaults to the current context root."}}}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: true,
            },
            AiTool {
                name: HOST_TOOL_FILES_WRITE.into(),
                description: "Create or fully replace a file inside the current \
                    context root (or global Plexi plugins directory). Relative \
                    paths resolve from the context root. Prefer host.files.edit \
                    for small changes. Overwrites return a unified diff."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string","description":"Path relative to the current context root, or an absolute path under a granted root."},"content":{"type":"string"}},"required":["path","content"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_FILES_EDIT.into(),
                description: "Replace one unique occurrence of old_string with \
                    new_string in a file inside the current context root (or \
                    global Plexi plugins directory). Relative paths resolve from \
                    the context root. Fails loudly if old_string is absent or \
                    matches more than once. Returns a unified diff."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string","description":"Path relative to the current context root, or an absolute path under a granted root."},"old_string":{"type":"string"},"new_string":{"type":"string"}},"required":["path","old_string","new_string"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(30_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_BUILD_RUN.into(),
                description: "Run a plugin-authoring command (`plexi plugin init` \
                    or `plexi plugin check`) on the embedded build surface — no \
                    terminal pane, output returned directly as \
                    {exit_code, stdout, stderr}. Pass args after `plexi`, \
                    e.g. [\"plugin\", \"init\", \"my-game\"] or \
                    [\"plugin\", \"check\", \"<plugin-dir>\"]. Never run these in a \
                    user terminal."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"args":{"type":"array","items":{"type":"string"},"description":"Argument vector after `plexi`; must start with [\"plugin\", \"init\"] or [\"plugin\", \"check\"]."},"timeout_ms":{"type":"integer","description":"Wall-clock budget in ms (default 120000, max 300000)."}},"required":["args"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(build_exec::MAX_BUILD_TIMEOUT_MS + 10_000),
                read_only: false,
            },
            AiTool {
                name: HOST_TOOL_NET_FETCH.into(),
                description: "Fetch one http(s) URL and return its status, \
                    headers, and body text. Use this for current information \
                    the model cannot know — a docs page, a release feed, an \
                    API response. This is fetch-a-URL only: there is no web \
                    search, so you need a concrete URL. Reaching the network \
                    asks the user every time; never route around a refusal \
                    through a terminal."
                    .into(),
                input_schema: serde_json::json!({"type":"object","properties":{"url":{"type":"string","description":"Absolute http:// or https:// URL. Other schemes are rejected."},"method":{"type":"string","description":"HTTP method (default GET)."},"headers":{"type":"object","additionalProperties":{"type":"string"},"description":"Optional request headers."},"body":{"type":"string","description":"Optional request body."}},"required":["url"]}),
                output_schema: serde_json::json!({"type":"object"}),
                timeout_ms: Some(60_000),
                // Host policy, not a self-declared bit: reaching the network
                // is never unprompted, regardless of the HTTP method.
                read_only: false,
            },
        ]
    }

    /// Persist the active conversation id and the full transcript.
    fn session_write(&mut self) {
        if let Err(e) = self.store.set_active_conversation(
            &self.model.conversation_id,
            self.model.session_name.as_deref(),
            &self.model.active_agent_id,
            self.model.effort_override,
        ) {
            log::error!("assistant: failed to persist active conversation: {e}");
        }
        if let Err(e) = self
            .store
            .write_turns(&self.model.conversation_id, &self.model.turns)
        {
            log::error!(
                "assistant[{}]: failed to persist transcript: {e}",
                self.model.conversation_id
            );
        }
        if let Err(e) = self
            .store
            .set_turn_in_flight(self.model.streaming.in_flight)
        {
            log::error!(
                "assistant[{}]: failed to persist in-flight state: {e}",
                self.model.conversation_id
            );
        }
    }

    /// Conversation history for the broker: user/assistant turns plus
    /// delivered plugin events (as user-role context lines).
    fn history_messages(&self) -> Vec<AiMessage> {
        // Slash-command output is next-turn context, not permanent context.
        // Keep the transcript row for rendering/audit, but stop injecting it
        // after the assistant has had one chance to respond to it.
        turns_to_messages(&self.model.turns)
    }

    /// Execute one `host.build.run` call on the embedded, non-visible build
    /// surface: validate the allowlisted `plexi plugin` subcommand, then run it
    /// as a hidden subprocess on a background thread. The broker worker
    /// blocks on `reply`; the UI thread only spawns and returns.
    fn handle_build_run(&mut self, input_json: &str, reply: SyncSender<ToolCallResult>) {
        let fail = |reply: &SyncSender<ToolCallResult>, error: String| {
            log::warn!("assistant: host.build.run rejected: {error}");
            let _ = reply.send(ToolCallResult::err(error));
        };
        let parsed: serde_json::Value = match serde_json::from_str(input_json) {
            Ok(value) => value,
            Err(error) => return fail(&reply, format!("invalid_input: {error}")),
        };
        let Some(args) = parsed.get("args").and_then(serde_json::Value::as_array) else {
            return fail(
                &reply,
                "invalid_input: args (array of strings) is required".to_string(),
            );
        };
        let args: Vec<String> = args
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_string)
            .collect();
        if let Err(error) = build_exec::validate_build_args(&args) {
            return fail(&reply, error);
        }
        let timeout_ms = parsed
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(build_exec::DEFAULT_BUILD_TIMEOUT_MS)
            .min(build_exec::MAX_BUILD_TIMEOUT_MS);
        let _ = self.audit.append(&AuditEvent::now(
            &self.audit_actor(),
            "build_command",
            HOST_TOOL_BUILD_RUN,
            "requested",
            &args.join(" "),
        ));
        let exe = self.build_exe.clone();
        let cwd = self.workspace_root.clone();
        log::info!(
            "assistant: host.build.run `plexi {}` (embedded, cwd={}, timeout={timeout_ms}ms)",
            args.join(" "),
            cwd.display()
        );
        let spawned = std::thread::Builder::new()
            .name("assistant-build".to_string())
            .spawn(move || {
                let result = build_exec::run_build_command(
                    &exe,
                    &args,
                    &cwd,
                    std::time::Duration::from_millis(timeout_ms),
                );
                let outcome = match result {
                    Ok(output) => {
                        log::info!(
                            "assistant: host.build.run `plexi {}` finished exit={:?} timed_out={} in {}ms",
                            args.join(" "),
                            output.exit_code,
                            output.timed_out,
                            output.duration_ms
                        );
                        ToolCallResult::ok_value(serde_json::json!({
                            "exit_code": output.exit_code,
                            "stdout": output.stdout,
                            "stderr": output.stderr,
                            "timed_out": output.timed_out,
                            "duration_ms": output.duration_ms,
                        }))
                    }
                    Err(error) => {
                        log::warn!("assistant: host.build.run failed: {error}");
                        ToolCallResult::err(error)
                    }
                };
                if reply.send(outcome).is_err() {
                    log::warn!("assistant: host.build.run worker dropped its reply channel");
                }
            });
        if let Err(error) = spawned {
            log::error!("assistant: failed to spawn build thread: {error}");
        }
    }

    /// Execute one `host.events.*` call on the UI thread. Replies on the
    /// worker's channel — except an ask-gated subscribe, which parks the
    /// reply in `pending_subscribe` until the permission sheet resolves.
    #[cfg(test)]
    fn handle_host_call(
        &mut self,
        tool: &str,
        input_json: &str,
        reply: SyncSender<ToolCallResult>,
    ) {
        self.handle_host_call_for_turn(tool, input_json, reply, self.turn_cancel.clone());
    }

    fn handle_host_call_for_turn(
        &mut self,
        tool: &str,
        input_json: &str,
        reply: SyncSender<ToolCallResult>,
        cancel: CancelToken,
    ) {
        let from_isolated = self.host_call_from_isolated;
        self.host_call_from_isolated = false;
        if cancel.is_cancelled() {
            let _ = reply.send(ToolCallResult::err("cancelled: turn ended"));
            return;
        }
        if tool == HOST_TOOL_BUILD_RUN {
            self.handle_build_run(input_json, reply);
            return;
        }
        if !matches!(tool, HOST_TOOL_SUBSCRIBE | HOST_TOOL_UNSUBSCRIBE) {
            log::info!("assistant: queueing native host tool '{tool}'");
            if tool == HOST_TOOL_TERMINALS_RUN {
                let _ = self.audit.append(&AuditEvent::now(
                    &self.audit_actor(),
                    "terminal_command",
                    HOST_TOOL_TERMINALS_RUN,
                    "requested",
                    &summarize_input(input_json),
                ));
            }
            if tool == HOST_TOOL_NET_FETCH {
                let _ = self.audit.append(&AuditEvent::now(
                    &self.audit_actor(),
                    "network_request",
                    HOST_TOOL_NET_FETCH,
                    "requested",
                    &summarize_input(input_json),
                ));
            }
            if matches!(tool, HOST_TOOL_FILES_WRITE | HOST_TOOL_FILES_EDIT) {
                let _ = self.audit.append(&AuditEvent::now(
                    &self.audit_actor(),
                    "file_mutation",
                    tool,
                    "requested",
                    &summarize_input(input_json),
                ));
            }
            self.pending_commands.push(ViewCommand::AssistantHostTool {
                cancel,
                name: tool.to_string(),
                input_json: input_json.to_string(),
                origin_pane_id: 0,
                origin_context_id: 0,
                reply,
            });
            return;
        }
        if let Some(message) =
            wildcard_stream_refusal(&self.timeline, self.context_id, tool, input_json)
        {
            let _ = reply.send(ToolCallResult::err(message));
            return;
        }
        let err = ToolCallResult::err;
        let ok =
            |msg: String| ToolCallResult::ok_value(serde_json::json!({"ok": true, "detail": msg}));
        let parsed: Result<serde_json::Value, _> = serde_json::from_str(input_json);
        let (app, event) = match &parsed {
            Ok(v) => (
                v.get("plugin")
                    .and_then(|a| a.as_str())
                    .unwrap_or("")
                    .to_string(),
                v.get("event")
                    .and_then(|e| e.as_str())
                    .unwrap_or("")
                    .to_string(),
            ),
            Err(e) => {
                let _ = reply.send(err(format!("invalid_input: {e}")));
                return;
            }
        };
        if app.trim().is_empty() || event.trim().is_empty() {
            let _ = reply.send(err(
                "invalid_input: 'plugin' and 'event' must be non-empty".to_string()
            ));
            return;
        }
        let target = format!("{app}::{event}");
        match tool {
            HOST_TOOL_SUBSCRIBE => {
                if self.live_subs.iter().any(|(t, _)| *t == target) {
                    let _ = reply.send(ok(format!("already subscribed to {target}")));
                    return;
                }
                match self.event_stream_decision(&app, &event) {
                    Decision::Allow => {
                        self.subscribe_stream(&app, &event);
                        let _ = self.audit.append(&AuditEvent::now(
                            &self.audit_actor(),
                            "subscribe",
                            &target,
                            "ok",
                            "granted",
                        ));
                        let _ = reply.send(ok(format!("subscribed to {target}")));
                    }
                    Decision::Deny => {
                        log::info!("assistant: subscribe to '{target}' denied by grant");
                        let _ = self.audit.append(&AuditEvent::now(
                            &self.audit_actor(),
                            "subscribe",
                            &target,
                            "deny",
                            "grant",
                        ));
                        let _ = reply.send(err(format!(
                            "permission_denied: subscription to {target} is denied"
                        )));
                    }
                    Decision::Ask => {
                        log::info!("assistant: permission sheet shown for stream '{target}'");
                        if from_isolated {
                            self.open_external_permission_sheet(
                                HOST_TOOL_SUBSCRIBE,
                                &target,
                                "",
                                "",
                                "",
                            );
                        } else {
                            self.permission_owner = None;
                            self.model
                                .permission_requested(HOST_TOOL_SUBSCRIBE, &target);
                        }
                        self.pending_subscribe = Some(PendingSubscribe {
                            app,
                            event,
                            target,
                            reply,
                        });
                        self.pending_permission_cancel = Some(cancel.clone());
                        self.release_external_waiters_for_pending_permission();
                    }
                }
            }
            HOST_TOOL_UNSUBSCRIBE => {
                let removed = self.unsubscribe_stream(&target);
                let _ = self.audit.append(&AuditEvent::now(
                    &self.audit_actor(),
                    "unsubscribe",
                    &target,
                    if removed > 0 { "ok" } else { "noop" },
                    &format!("{removed} subscription(s) removed"),
                ));
                if removed > 0 {
                    let _ = reply.send(ok(format!("unsubscribed from {target}")));
                } else {
                    let _ = reply.send(err(format!("not_subscribed: no subscription to {target}")));
                }
            }
            other => {
                let _ = reply.send(err(format!("host_tool_unknown: {other:?}")));
            }
        }
    }

    /// Run one desktop model turn on a worker thread.
    fn start_turn(
        &mut self,
        conversation_id: String,
        turn_id: String,
        prompt: String,
        client: Option<String>,
        kind: Option<String>,
    ) {
        if self.pi.is_some() {
            self.start_pi_turn(&turn_id, prompt);
            return;
        }
        self.dispatch_model_turn(
            conversation_id,
            turn_id,
            prompt,
            None,
            false,
            LedgerTags { client, kind },
        );
    }

    /// Run one model turn. `isolated` keeps the transcript and the permission
    /// sheet's owner off the desktop conversation. The same permission monitor
    /// admits tools either way.
    fn dispatch_model_turn(
        &mut self,
        conversation_id: String,
        turn_id: String,
        prompt: String,
        messages: Option<Vec<AiMessage>>,
        isolated: bool,
        tags: LedgerTags,
    ) {
        let LedgerTags { client, kind } = tags;
        if isolated {
            self.side_in_flight = Some(turn_id.clone());
            self.side_conversation = Some(conversation_id.clone());
        } else {
            self.model.active_turn_id = Some(turn_id.clone());
        }
        let (delta_tx, delta_rx) = std::sync::mpsc::channel();
        if isolated {
            drop(delta_rx);
        } else {
            self.delta_rx = Some(delta_rx);
        }
        // Fresh cancel token per turn — a clone goes to the worker/broker, the
        // original stays here so ESC and event-preempt can trip this turn only.
        self.cancel_turn(isolated, "turn replaced");
        let cancel = CancelToken::for_turn(turn_id.clone());
        if isolated {
            self.side_cancel = cancel.clone();
        } else {
            self.turn_cancel = cancel.clone();
        }
        let dispatcher = if isolated {
            self.gated_dispatcher_on(self.side_flow_tx.clone(), cancel.clone())
        } else {
            self.gated_dispatcher()
        };
        let Some(agent) = self.active_agent().cloned() else {
            cancel.mark_finished();
            log::error!("assistant: no active or default agent available for dispatch");
            let error = "Assistant agent registry has no default agent.".to_string();
            if isolated {
                self.fail_isolated_before_dispatch(&turn_id, &conversation_id, error);
            } else {
                let effects = self.model.finish_turn(&conversation_id, Err(error));
                self.execute_effects(effects);
            }
            return;
        };
        let effort = self.model.effort_override.or(agent.effort);
        let selected_skill = if isolated {
            self.skill_registry
                .matching_enabled(&prompt, &agent.skills)
                .cloned()
        } else {
            self.pending_skill.take()
        }
        .or_else(|| {
            self.skill_registry
                .matching_enabled(&prompt, &agent.skills)
                .or_else(|| {
                    self.skill_registry
                        .plugin_build_fallback(&prompt, &agent.skills)
                })
                .cloned()
        });
        let agent_entry = self.session_agent_entry(&agent);
        let is_plugin_build_turn = selected_skill
            .as_ref()
            .is_some_and(|skill| skill.name == skills::APP_BUILD_SKILL_NAME);
        // The registry's built-in `default` is the workspace's launchable Pi
        // agent; the Assistant keeps its own persona for that slot.
        let mut system = if agent.source == AgentSource::BuiltIn && agent.id == "default" {
            ASSISTANT_AGENT_PROMPT.to_string()
        } else {
            agent.prompt
        };
        push_grounding(&mut system);
        system.push_str("\n\nCompaction status: ");
        system.push_str(&self.model.compaction_status());
        if let Some(skill) = selected_skill {
            log::info!(
                "assistant[{conversation_id}]: loading {} skill '{}' from {}",
                skill.source.label(),
                skill.name,
                skill.path.display()
            );
            system.push_str("\n\nFollow this loaded skill for the current turn:\n");
            system.push_str(&skill.instructions);
            if is_plugin_build_turn {
                // Placement is knowable host-side; telling the model up front
                // saves the guaranteed-failed `plugin init` probe (stint 0465).
                let placement =
                    match crate::app::registry::resolve_workspace_root(&self.workspace_root) {
                        Some(root) => format!(
                            "\n\nPlugin placement: this session has a Plexi workspace at {} — \
                         `plugin init <name>` with no flag creates a hot-reloading workspace plugin.",
                            root.display()
                        ),
                        None => "\n\nPlugin placement: no Plexi workspace exists in this session's \
                             directory — pass --global to `plugin init` on the first call."
                            .to_string(),
                    };
                log::info!(
                    "assistant[{conversation_id}]: plugin-build placement — {}",
                    placement.trim_start()
                );
                system.push_str(&placement);
                system.push_str(
                    "\n\nSDK API reference (generated, authoritative — read this instead of \
                     exploring the SDK source via terminal):\n",
                );
                system.push_str(skills::plugin_build_sdk_reference());
            }
        }
        // App-build turns iterate across multiple files and need more tool
        // rounds than a typical chat turn; raise the cap so the assistant
        // pauses gracefully later instead of being cut short mid-build.
        const APP_BUILD_MAX_TOOL_ITERATIONS: usize = 60;
        let client = nonempty_tag(client).or_else(|| agent.client.clone());
        let kind = match kind
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(text) => match crate::plexi_ai::ledger::RunKind::parse(text) {
                Ok(kind) => Some(kind),
                Err(error) => {
                    log::warn!("assistant[{conversation_id}]: {error}; recording kind as output");
                    Some(crate::plexi_ai::ledger::RunKind::Output)
                }
            },
            None => agent.kind,
        };
        let request = AiBrokerRequest {
            plugin_id: "assistant".to_string(),
            caller: crate::plexi_ai::spend::Caller::HostTurn,
            agent: agent_entry,
            reasoning_effort: effort,
            system,
            messages: messages.unwrap_or_else(|| self.history_messages()),
            tools: Vec::new(),
            workspace_root: Some(self.workspace_root.clone()),
            open_panes: (self.pane_snapshot)(),
            tool_dispatcher: Some(Arc::new(dispatcher)),
            cancel,
            max_tool_iterations: is_plugin_build_turn.then_some(APP_BUILD_MAX_TOOL_ITERATIONS),
            client,
            kind,
        };
        log::info!(
            "assistant[{conversation_id}]: dispatching agent={} entry={} effort={} messages={} tools={} client={:?} kind={}",
            agent.id,
            request
                .agent
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_AGENT_ENTRY),
            request
                .reasoning_effort
                .map(ReasoningEffort::label)
                .unwrap_or("auto"),
            request.messages.len(),
            request
                .tool_dispatcher
                .as_ref()
                .map(|dispatcher| dispatcher.all_tools().len())
                .unwrap_or(0),
            request.client.as_deref(),
            request
                .kind
                .map(crate::plexi_ai::ledger::RunKind::as_str)
                .unwrap_or("output")
        );
        let broker = Arc::clone(&self.broker);
        let outcome_conversation = conversation_id.clone();
        let outcome_turn = turn_id.clone();
        let outcome_tx = if isolated {
            self.side_outcome_tx.clone()
        } else {
            self.outcome_tx.clone()
        };
        let spawn = std::thread::Builder::new()
            .name("assistant-turn".to_string())
            .spawn(move || {
                let completion = request.cancel.clone();
                let resp = broker.dispatch(request, &mut |delta| {
                    let owned = match delta {
                        TurnDelta::Text(chunk) => StreamDelta::Answer(chunk.to_string()),
                        TurnDelta::Reasoning(chunk) => StreamDelta::Reasoning(chunk.to_string()),
                        TurnDelta::ToolCallProgress { name, arg_chars } => {
                            StreamDelta::ToolProgress {
                                name: name.map(str::to_string),
                                arg_chars,
                            }
                        }
                    };
                    let _ = delta_tx.send(owned);
                });
                completion.mark_finished();
                let _ = outcome_tx.send(TurnOutcome {
                    conversation_id: outcome_conversation,
                    turn_id: outcome_turn,
                    text: resp.content,
                    error: resp.error,
                });
            });
        if let Err(e) = spawn {
            if isolated {
                self.side_cancel.mark_finished();
            } else {
                self.turn_cancel.mark_finished();
            }
            log::error!("assistant: failed to spawn turn thread: {e}");
            let error = format!("failed to spawn turn thread: {e}");
            if isolated {
                self.fail_isolated_before_dispatch(&turn_id, &conversation_id, error);
            } else {
                let effects = self
                    .model
                    .finish_turn(&self.model.conversation_id.clone(), Err(error));
                self.execute_effects(effects);
            }
        }
    }

    /// Per-frame pump: tool-flow events, live stream deltas, finished turns,
    /// and queued plugin-event deliveries.
    fn pump_turn_io(&mut self) {
        if self.pi.is_some() {
            self.pump_pi();
            return;
        }
        self.pump_isolated_turns();
        self.pump_deliveries();
        // Stream deltas and tool-flow events arrive on separate channels
        // with no cross-channel ordering, but the worker sends a tool call's
        // preceding text deltas strictly before its `Started` event — so
        // draining deltas before each flow event keeps the transcript
        // chronological: text streamed before a tool call is applied (and
        // flushed by `tool_call_started`) before the tool row commits
        // (stint 0455).
        while let Ok(event) = self.flow_rx.try_recv() {
            self.drain_stream_deltas();
            self.handle_flow_event(event);
        }
        self.drain_stream_deltas();
        while let Ok(outcome) = self.outcome_rx.try_recv() {
            // A worker sends Finished before its outcome, but the outcome
            // can arrive just after the first flow drain. Preserve those
            // completions before finish_turn clears the running tool state.
            while let Ok(event) = self.flow_rx.try_recv() {
                self.drain_stream_deltas();
                self.handle_flow_event(event);
            }
            self.delta_rx = None;
            self.pending_reply = None;
            self.pending_connector_actor = None;
            let result = match (outcome.text, outcome.error) {
                (Some(text), _) => Ok(text),
                (None, Some(error)) => Err(error),
                (None, None) => Err("broker returned neither content nor error".to_string()),
            };
            self.deliver_external_turn(&outcome.turn_id, Some(&outcome.conversation_id), &result);
            let effects = self.model.finish_turn(&outcome.conversation_id, result);
            self.execute_effects(effects);
        }
        // Events and user messages that arrived mid-turn trigger one
        // follow-up turn that folds them in (they are already in the
        // transcript history).
        if !self.model.streaming.in_flight
            && self.pending_subscribe.is_none()
            && (!self.queued_event_lines.is_empty() || self.model.queued_user_turns > 0)
        {
            let lines = std::mem::take(&mut self.queued_event_lines);
            let users = std::mem::take(&mut self.model.queued_user_turns);
            log::info!(
                "assistant: dispatching follow-up turn ({} queued event line(s), {} queued user message(s))",
                lines.len(),
                users
            );
            self.start_event_turn(lines.len() + users);
        }
    }

    /// Apply every pending stream delta to the model.
    fn drain_stream_deltas(&mut self) {
        if let Some(rx) = &self.delta_rx {
            let deltas: Vec<StreamDelta> = rx.try_iter().collect();
            for delta in deltas {
                match delta {
                    StreamDelta::Answer(chunk) => self.model.apply_answer_delta(&chunk),
                    StreamDelta::Reasoning(chunk) => self.model.apply_reasoning_delta(&chunk),
                    StreamDelta::ToolProgress { name, arg_chars } => {
                        self.model.apply_tool_progress(name, arg_chars);
                    }
                }
            }
        }
    }

    /// Handle one tool-flow event from the broker worker thread.
    fn handle_flow_event(&mut self, event: ToolFlowEvent) {
        if event.reject_cancelled() {
            return;
        }
        match event {
            ToolFlowEvent::Started {
                tool,
                input_summary,
                ..
            } => {
                log::info!("assistant: tool '{tool}' running");
                self.model.tool_call_started(&tool, &input_summary);
            }
            ToolFlowEvent::Finished {
                tool,
                mut error,
                completed_before_cancel,
                detail,
                input_summary,
                output_preview,
                cancel,
            } => {
                if !cancel.same_turn(&self.turn_cancel)
                    || (cancel.is_cancelled() && !self.model.streaming.in_flight)
                {
                    return;
                }
                let completed_then_cancelled = cancel.is_cancelled() && completed_before_cancel;
                if cancel.is_cancelled() && !completed_before_cancel {
                    error = Some("cancelled: turn ended".to_string());
                }
                log::info!(
                    "assistant: tool '{tool}' finished ({})",
                    if error.is_none() { "ok" } else { "error" }
                );
                let audit_target = if tool.starts_with("host.") {
                    tool.clone()
                } else {
                    Self::connector_target(&tool)
                };
                let _ = self.audit.append(&AuditEvent::now(
                    &self.audit_actor(),
                    "tool_call",
                    &audit_target,
                    if error.is_none() { "ok" } else { "error" },
                    error.as_deref().unwrap_or(""),
                ));
                let effects = self.model.tool_call_finished(model::FinishedToolCall {
                    completed_before_turn_cancel: completed_then_cancelled,
                    tool,
                    error,
                    detail,
                    input_summary,
                    output_preview,
                });
                self.execute_effects(effects);
            }
            ToolFlowEvent::Ask {
                tool,
                input_json,
                actor_id,
                actor_scope,
                pending_request_id,
                resource_id,
                reply,
                cancel,
            } => {
                log::info!(
                    "assistant: permission sheet shown for '{tool}' pending={pending_request_id} actor={actor_id} resource={resource_id}"
                );
                self.permission_owner = None;
                self.pending_permission_cancel = Some(cancel);
                self.model.permission_requested_scoped(
                    &tool,
                    &summarize_input(&input_json),
                    &actor_id,
                    &resource_id,
                    &pending_request_id,
                );
                self.pending_reply = Some(reply);
                self.pending_connector_actor = Some((actor_id, actor_scope));
                self.pending_tool_input = Some(input_json);
                if let Some(turn_id) = self.model.active_turn_id.clone() {
                    self.release_external_waiters_for_turn(&turn_id);
                }
            }
            ToolFlowEvent::HostCall {
                tool,
                input_json,
                reply,
                cancel,
            } => self.handle_host_call_for_turn(&tool, &input_json, reply, cancel),
        }
    }

    /// Drain queued event deliveries: append visible event rows, then
    /// auto-start a turn for non-self-caused deliveries (queue them when a
    /// turn is already in flight).
    fn pump_deliveries(&mut self) {
        if self.live_subs.is_empty() {
            return;
        }
        if self.timeline.lock().unwrap().pending_delivery_count() == 0 {
            return;
        }
        let deliveries = self
            .timeline
            .lock()
            .unwrap()
            .take_deliveries_for(ActorType::Agent, ASSISTANT_ACTOR_ID);
        if deliveries.is_empty() {
            return;
        }
        // Same self-caused rule as `AgentHost::handle_deliveries`: never
        // trigger on events the assistant emitted as the actor or caused via
        // one of its tool calls — only record them.
        let self_id = format!("agent:{ASSISTANT_ACTOR_ID}");
        let mut trigger_lines = Vec::new();
        for d in deliveries {
            let self_caused =
                d.actor_id == self_id || d.caused_by.as_deref() == Some(self_id.as_str());
            let line = format!(
                "⚡ {}: {} — {}{}",
                d.plugin_id,
                d.event,
                d.summary.as_deref().unwrap_or("(no summary)"),
                d.payload
                    .as_ref()
                    .map(|p| format!(" payload={p}"))
                    .unwrap_or_default(),
            );
            if !d.ready_to_emit() {
                continue;
            }
            log::info!(
                "assistant: delivery {} of '{}' from '{}'{}",
                d.delivery_id,
                d.event,
                d.plugin_id,
                if self_caused {
                    " is self-caused — recorded, no turn"
                } else {
                    ""
                }
            );
            self.model
                .turns
                .push(model::Turn::now(TurnRole::Event, line.clone()));
            if !self_caused {
                trigger_lines.push(line);
            }
        }
        self.session_write();
        if trigger_lines.is_empty() {
            return;
        }
        if self.model.streaming.in_flight {
            // Preempt: the world changed under the in-flight turn (e.g. the
            // game board moved). Queue the new lines and trip the cancel token
            // so the current turn ends fast and the pump folds these into an
            // immediate follow-up that reacts to the latest state — instead of
            // finishing a now-stale comment (the 6-26s queue-behind lag).
            log::info!(
                "assistant: {} event line(s) queued, preempting in-flight turn",
                trigger_lines.len()
            );
            self.queued_event_lines.extend(trigger_lines);
            self.cancel_turn(false, "event preemption");
        } else {
            self.start_event_turn(trigger_lines.len());
        }
    }

    /// Auto-dispatch a turn in response to delivered events. The event rows
    /// are already in the transcript, so the turn's history ends with them.
    fn start_event_turn(&mut self, line_count: usize) {
        log::info!("assistant: auto-starting turn for {line_count} delivered event(s)");
        let _ = self.audit.append(&AuditEvent::now(
            &self.audit_actor(),
            "auto_turn",
            "plugin_events",
            "ok",
            &format!("{line_count} event line(s)"),
        ));
        self.model.streaming = model::StreamingState {
            in_flight: true,
            ..Default::default()
        };
        // Anchor this turn's rows after the queued messages/events that
        // triggered it, same as a `submit()`-dispatched turn.
        self.model.turn_anchor = Some(self.model.turns.len());
        let conversation_id = self.model.conversation_id.clone();
        let turn_id = self.claim_followup_turn_id();
        self.model.active_turn_id = Some(turn_id.clone());
        let (client, kind) = self.model.take_queued_run_tags();
        self.start_turn(conversation_id, turn_id, String::new(), client, kind);
    }

    /// User pressed ESC during an in-flight turn. Stop generating, and if the
    /// composer holds a draft, queue it so the pump folds it into an immediate
    /// follow-up turn (stop-and-send). With an empty composer this is a plain
    /// stop. Default typing-while-streaming still queues silently (see
    /// `AssistantModel::submit`); ESC is the explicit interrupt.
    fn interrupt_in_flight_turn(&mut self) {
        if !self.model.streaming.in_flight {
            return;
        }
        // A pending draft becomes a queued user turn first, so the folded
        // follow-up dispatched after cancel includes it.
        if !self.model.composer.trim().is_empty() {
            let effects = self.model.submit();
            self.execute_effects(effects);
        }
        // Unblock a worker parked on a permission sheet so it observes the
        // cancel at the next tool-loop boundary instead of hanging.
        self.cancel_turn(false, "cancelled: interrupted by user (ESC)");
        log::info!(
            "assistant: ESC interrupt — cancelling in-flight turn ({} queued user message(s), {} queued event line(s))",
            self.model.queued_user_turns,
            self.queued_event_lines.len()
        );
    }

    /// Unblock any worker thread parked on a permission sheet or pending
    /// subscribe so it observes the cancel token at the next tool-loop
    /// boundary instead of hanging. Shared by conversation-switch cancel and
    /// ESC interrupt. `reason` is surfaced to the blocked subscribe caller.
    fn unblock_pending_workers(&mut self, reason: &str) {
        self.model.pending_permission = None;
        self.permission_owner = None;
        self.pending_permission_cancel = None;
        if let Some(tx) = self.pending_reply.take() {
            let _ = tx.send(PermissionReply::Deny);
        }
        self.pending_connector_actor = None;
        self.pending_tool_input = None;
        if let Some(pending) = self.pending_subscribe.take() {
            let _ = pending.reply.send(ToolCallResult::err(reason));
        }
    }

    /// Turn ownership is independent of the transcript's streaming flag.
    fn cancel_turn(&mut self, isolated: bool, reason: &str) {
        let cancel = if isolated {
            &self.side_cancel
        } else {
            &self.turn_cancel
        };
        cancel.cancel_with_reason(reason);
        self.prepared_host_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, ready| !ready.owner.same_turn(cancel));
        let owns_sheet = self
            .pending_permission_cancel
            .as_ref()
            .is_some_and(|owner| owner.same_turn(cancel));
        if owns_sheet {
            self.unblock_pending_workers(reason);
        }
    }

    /// Apply the user's permission-sheet decision: record the grant per its
    /// duration, audit it, and unblock the worker thread.
    #[cfg(test)]
    pub(crate) fn resolve_permission(&mut self, choice: PermissionChoice) {
        let target = self.permission_sheet_target();
        let evidence =
            crate::broker::consent::DecisionEvidence::for_test(&target, &format!("{:?}", approval_of(choice)));
        self.resolve_permission_decided(choice, Some(evidence));
    }

    /// The record a sheet decision applies to.
    fn permission_sheet_target(&self) -> String {
        self.model
            .pending_permission
            .as_ref()
            .map(|pending| {
                if pending.pending_request_id.is_empty() {
                    pending.tool.clone()
                } else {
                    pending.pending_request_id.clone()
                }
            })
            .unwrap_or_default()
    }

    /// Test hook: the sheet has been on screen past the arm delay.
    #[cfg(test)]
    pub(crate) fn arm_permission_sheet_for_test(&mut self) {
        self.permission_guard
            .backdate(crate::broker::consent::ARM_DELAY * 2);
    }

    /// A click on the sheet this frame: its guard's evidence for this ask
    /// and this choice, or nothing happens (stint 1285). A refusal needs none.
    fn permission_click(&mut self, choice: PermissionChoice, synthetic: bool) {
        let target = self.permission_sheet_target();
        let refuses = choice == PermissionChoice::Deny;
        let approval = format!("{:?}", approval_of(choice));
        let witnessed = self.permission_guard.witness(crate::broker::consent::ConsentDecision {
            displayed: crate::broker::consent::consent_request_key(&target),
            target: &target,
            choice: &approval,
            refuses,
            now: std::time::Instant::now(),
            synthetic,
        });
        match witnessed {
            Ok(evidence) => self.resolve_permission_decided(choice, Some(evidence)),
            Err(error) => log::info!("assistant: sheet decision on {target} ignored: {error}"),
        }
    }

    pub(crate) fn resolve_permission_decided(
        &mut self,
        choice: PermissionChoice,
        mut evidence: Option<crate::broker::consent::DecisionEvidence>,
    ) {
        // No evidence, no allow: fail closed to a one-time deny.
        let choice = if evidence.is_none() && choice != PermissionChoice::Deny {
            log::info!("assistant: {choice:?} without desktop evidence denied");
            PermissionChoice::Deny
        } else {
            choice
        };
        if self.pending_permission_cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            self.unblock_pending_workers("cancelled: permission owner ended");
            return;
        }
        if self.pending_subscribe.is_some() {
            self.resolve_subscribe_permission(choice, evidence.as_ref());
            return;
        }
        let Some(pending) = self.model.pending_permission.clone() else {
            return;
        };
        let is_host_tool = pending.tool.starts_with("host.");
        let target = if is_host_tool {
            pending.tool.clone()
        } else {
            Self::connector_target(&pending.tool)
        };
        if matches!(
            choice,
            PermissionChoice::AllowAlways | PermissionChoice::DenyAlways
        ) {
            let approval = match choice {
                PermissionChoice::AllowAlways => crate::broker::gate::ApprovalChoice::Always,
                PermissionChoice::DenyAlways => crate::broker::gate::ApprovalChoice::DenyAlways,
                _ => unreachable!("durable choices matched above"),
            };
            let decided = match evidence.as_ref() {
                Some(evidence) => self.monitor.decide_pending(
                    evidence,
                    &pending.pending_request_id,
                    approval,
                ),
                None => Err("a durable choice needs the person's decision".to_string()),
            };
            if let Err(error) = decided {
                self.fail_unpersisted_permission(&pending, error);
                return;
            }
        }
        let (decision_str, reply) = match choice {
            PermissionChoice::Deny => ("deny", PermissionReply::Deny),
            PermissionChoice::DenyAlways => (
                "deny_always",
                PermissionReply::Allow {
                    choice: PermissionChoice::DenyAlways,
                    evidence: None,
                },
            ),
            PermissionChoice::AllowOnce => (
                "allow_once",
                PermissionReply::Allow {
                    choice: PermissionChoice::AllowOnce,
                    evidence: evidence.take(),
                },
            ),
            PermissionChoice::AllowSession => (
                "allow_session",
                PermissionReply::Allow {
                    choice: PermissionChoice::AllowSession,
                    evidence: evidence.take(),
                },
            ),
            PermissionChoice::AllowAlways => (
                "allow_always",
                PermissionReply::Allow {
                    choice: PermissionChoice::AllowAlways,
                    evidence: None,
                },
            ),
        };
        log::info!(
            "assistant: permission sheet decision for '{}' = {decision_str}",
            pending.tool
        );
        let tool_input = self.pending_tool_input.clone();
        if !matches!(
            choice,
            PermissionChoice::Deny | PermissionChoice::DenyAlways
        ) && pending.tool == HOST_TOOL_SUBSCRIBE
        {
            match tool_input.as_deref() {
                Some(input) => {
                    let outcome = self.subscribe_approval_result(input, choice, evidence.as_ref());
                    if let Some(message) = outcome.error.clone() {
                        self.prepared_host_calls
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .remove(input);
                        self.fail_unpersisted_permission(&pending, message);
                        return;
                    }
                    self.prepared_host_calls
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .insert(input.to_string(), PreparedHostCall {
                            owner: self.pending_permission_cancel.clone()
                                .unwrap_or_else(|| self.turn_cancel.clone()),
                            result: outcome,
                        });
                }
                None => log::warn!(
                    "assistant: subscribe approval for '{}' had no tool input",
                    pending.tool
                ),
            }
        }
        if self
            .audit
            .append(&AuditEvent::now(
                &self.audit_actor(),
                "permission_decision",
                &target,
                decision_str,
                &pending.input_summary,
            ))
            .is_err()
            && !matches!(
                choice,
                PermissionChoice::Deny | PermissionChoice::DenyAlways
            )
        {
            log::error!(
                "assistant: audit write failed before '{}' — the call is denied",
                pending.tool
            );
            if let Some(tx) = self.pending_reply.take() {
                let _ = tx.send(PermissionReply::Deny);
            }
            self.pending_connector_actor = None;
            self.pending_tool_input = None;
            self.commit_permission_sheet(PermissionChoice::Deny, &pending.tool);
            return;
        }
        self.pending_tool_input = None;
        match self.pending_reply.take() {
            Some(tx) => {
                let _ = tx.send(reply);
            }
            None => log::warn!(
                "assistant: permission decision for '{}' had no waiting worker",
                pending.tool
            ),
        }
        self.pending_connector_actor = None;
        self.commit_permission_sheet(choice, &pending.tool);
    }

    /// The dispatcher already admitted `host.events.subscribe`. Record the
    /// stream grant for that same choice and leave the tool result where the
    /// worker's host-tool handler will pick it up.
    fn subscribe_approval_result(
        &mut self,
        input_json: &str,
        choice: PermissionChoice,
        evidence: Option<&crate::broker::consent::DecisionEvidence>,
    ) -> ToolCallResult {
        let sheet = self.permission_sheet_target();
        let approval = format!("{:?}", approval_of(choice));
        let evidence = evidence.and_then(|e| e.admit(&sheet, &approval).ok());
        let value = match serde_json::from_str::<serde_json::Value>(input_json) {
            Ok(value) => value,
            Err(error) => {
                let message = format!("invalid_input: {error}");
                log::info!("assistant: subscribe approval rejected: {message}");
                return ToolCallResult::err(message);
            }
        };
        let app = value
            .get("plugin")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let event = value
            .get("event")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if app.is_empty() || event.is_empty() {
            let message = "invalid_input: 'plugin' and 'event' must be non-empty".to_string();
            log::info!("assistant: subscribe approval rejected: {message}");
            return ToolCallResult::err(message);
        }
        let target = format!("{app}::{event}");
        let (duration, source, decision_str) = match choice {
            PermissionChoice::AllowOnce => {
                (GrantDuration::Once, GrantSource::Session, "allow_once")
            }
            PermissionChoice::AllowSession => (
                GrantDuration::Session,
                GrantSource::Session,
                "allow_session",
            ),
            PermissionChoice::AllowAlways => {
                (GrantDuration::Always, GrantSource::User, "allow_always")
            }
            PermissionChoice::Deny | PermissionChoice::DenyAlways => {
                if choice == PermissionChoice::DenyAlways {
                    if let Err(error) = self.monitor.write_assistant_grant(
                        &self.workspace_root,
                        AssistantGrantWrite {
                            actor_id: ASSISTANT_ACTOR_ID,
                            actor_scope: ActorScope::BuiltIn,
                            target_type: TargetType::PluginEventStream,
                            target: &target,
                            duration: GrantDuration::Always,
                            source: GrantSource::User,
                            decision: Decision::Deny,
                            evidence,
                        },
                        AssistantGrantSave::Required,
                    ) {
                        return ToolCallResult::err(error.message);
                    }
                }
                let message = format!(
                    "permission_denied: the user denied the subscription to {target}. {}",
                    crate::cli::introspect::permission_undo_text()
                );
                log::info!("assistant: subscribe approval rejected: {message}");
                return ToolCallResult::err(message);
            }
        };
        let save = if choice == PermissionChoice::AllowAlways {
            AssistantGrantSave::Required
        } else {
            AssistantGrantSave::Live
        };
        if let Err(error) = self.monitor.write_assistant_grant(
            &self.workspace_root,
            AssistantGrantWrite {
                    actor_id: ASSISTANT_ACTOR_ID,
                    actor_scope: ActorScope::BuiltIn,
                    target_type: TargetType::PluginEventStream,
                    target: &target,
                    duration,
                    source,
                    decision: Decision::Allow,
                    evidence,
            },
            save,
        ) {
            return ToolCallResult::err(error.message);
        }
        self.subscribe_stream(&app, &event);
        let _ = self.audit.append(&AuditEvent::now(
            &self.audit_actor(),
            "subscribe",
            &target,
            "ok",
            decision_str,
        ));
        log::info!(
            "assistant: subscribe '{target}' authorized by the permission gate ({decision_str})"
        );
        ToolCallResult::ok_value(serde_json::json!({
            "ok": true,
            "detail": format!("subscribed to {target}"),
        }))
    }

    /// Apply the user's permission-sheet decision for an ask-gated
    /// `host.events.subscribe`: record the grant per its duration, create
    /// the live subscription, audit it, and unblock the worker thread.
    fn resolve_subscribe_permission(
        &mut self,
        choice: PermissionChoice,
        evidence: Option<&crate::broker::consent::DecisionEvidence>,
    ) {
        let sheet = self.permission_sheet_target();
        let approval = format!("{:?}", approval_of(choice));
        let evidence = evidence.and_then(|e| e.admit(&sheet, &approval).ok());
        let Some(pending) = self.pending_subscribe.take() else {
            return;
        };
        let PendingSubscribe {
            app,
            event,
            target,
            reply,
        } = pending;
        if matches!(
            choice,
            PermissionChoice::AllowAlways | PermissionChoice::DenyAlways
        ) {
            let decision = if choice == PermissionChoice::AllowAlways {
                Decision::Allow
            } else {
                Decision::Deny
            };
            if let Err(error) = self.monitor.write_assistant_grant(
                &self.workspace_root,
                AssistantGrantWrite {
                    actor_id: ASSISTANT_ACTOR_ID,
                    actor_scope: ActorScope::BuiltIn,
                    target_type: TargetType::PluginEventStream,
                    target: &target,
                    duration: GrantDuration::Always,
                    source: GrantSource::User,
                    decision,
                    evidence,
                },
                AssistantGrantSave::Required,
            ) {
                self.fail_subscribe_save(reply, error.message);
                return;
            }
        }
        let decision_str = match choice {
            PermissionChoice::Deny => "deny",
            PermissionChoice::DenyAlways => "deny_always",
            PermissionChoice::AllowOnce => "allow_once",
            PermissionChoice::AllowSession => {
                self.monitor
                    .write_assistant_grant(
                        &self.workspace_root,
                        AssistantGrantWrite {
                            actor_id: ASSISTANT_ACTOR_ID,
                            actor_scope: ActorScope::BuiltIn,
                            target_type: TargetType::PluginEventStream,
                            target: &target,
                            duration: GrantDuration::Session,
                            source: GrantSource::Session,
                            decision: Decision::Allow,
                            evidence: None,
                        },
                        AssistantGrantSave::Live,
                    )
                    .expect("live grant does not write to disk");
                "allow_session"
            }
            PermissionChoice::AllowAlways => "allow_always",
        };
        log::info!("assistant: permission sheet decision for stream '{target}' = {decision_str}");
        let _ = self.audit.append(&AuditEvent::now(
            &self.audit_actor(),
            "permission_decision",
            &target,
            decision_str,
            "event stream subscription",
        ));
        let result = if matches!(
            choice,
            PermissionChoice::Deny | PermissionChoice::DenyAlways
        ) {
            ToolCallResult::err(format!(
                "permission_denied: the user denied the subscription to {target}. {}",
                crate::cli::introspect::permission_undo_text()
            ))
        } else if !self.subscribe_stream_allowed(
            &app,
            &event,
            choice == PermissionChoice::AllowOnce,
        ) {
            ToolCallResult::err(format!(
                "permission_denied: the subscription to {target} is not allowed."
            ))
        } else {
            let _ = self.audit.append(&AuditEvent::now(
                &self.audit_actor(),
                "subscribe",
                &target,
                "ok",
                decision_str,
            ));
            ToolCallResult::ok_value(
                serde_json::json!({"ok": true, "detail": format!("subscribed to {target}")}),
            )
        };
        let _ = reply.send(result);
        self.commit_permission_sheet(choice, HOST_TOOL_SUBSCRIBE);
    }

    #[cfg(test)]
    fn record_connector_grant(
        &mut self,
        target_type: TargetType,
        target: &str,
        duration: GrantDuration,
        source: GrantSource,
    ) {
        let (actor_id, actor_scope) = self
            .pending_connector_actor
            .clone()
            .unwrap_or_else(|| self.connector_actor());
        self.monitor
            .write_assistant_grant(
                &self.workspace_root,
                AssistantGrantWrite {
                    actor_id: &actor_id,
                    actor_scope,
                    target_type,
                    target,
                    duration,
                    source,
                    decision: Decision::Allow,
                    evidence: None,
                },
                AssistantGrantSave::Live,
            )
            .unwrap();
    }

    /// The sheet closed because the grant never reached disk. The pending ask
    /// stays in the monitor so a later click can retry. The transcript shows
    /// the error, and the worker is not told the user denied the call.
    fn fail_unpersisted_permission(&mut self, pending: &model::PendingPermission, error: String) {
        log::error!("assistant: {error}");
        self.model.pending_permission = None;
        let effects = self.model.push_error(error.clone());
        self.execute_effects(effects);
        self.pending_connector_actor = None;
        self.pending_tool_input = None;
        match self.pending_reply.take() {
            Some(tx) => {
                let _ = tx.send(PermissionReply::NotSaved { message: error });
            }
            None => log::warn!(
                "assistant: unsaved permission for '{}' had no waiting worker",
                pending.tool
            ),
        }
    }

    fn fail_subscribe_save(&mut self, reply: SyncSender<ToolCallResult>, error: String) {
        log::error!("assistant: {error}");
        let _ = reply.send(ToolCallResult::err(error.clone()));
        let effects = self.model.push_error(error);
        self.execute_effects(effects);
        self.model.pending_permission = None;
    }

    /// Compare the combined settings/agent posture, ignoring list ordering,
    /// duplicate rules and the config layer that supplied each value.
    fn update_posture(&mut self, reason: &str, update: impl FnOnce(&mut Self)) {
        fn canonical(
            mut posture: crate::broker::PermissionPosture,
        ) -> crate::broker::PermissionPosture {
            for rules in [&mut posture.allow, &mut posture.ask, &mut posture.deny] {
                rules.sort();
                rules.dedup();
            }
            posture
        }
        let previous = canonical(self.active_posture());
        // Plan and Review share the broker default, but Plan also restricts
        // tool discovery. Compare the effective mode without its provenance.
        let previous_mode = self.settings.permissions.posture.value;
        update(self);
        if previous != canonical(self.active_posture())
            || previous_mode != self.settings.permissions.posture.value
        {
            self.cancel_turn(false, reason);
            self.cancel_turn(true, reason);
        }
    }

    fn reload_settings(&mut self) {
        self.update_posture("effective permissions changed: settings reload", |this| {
            let report = this.settings_loader.load(&this.session_overrides);
            this.settings = report.settings;
            this.settings_errors = report.errors;
        });
    }

    fn reload_agents(&mut self) {
        self.update_posture("effective permissions changed: agent reload", |this| {
            this.agent_registry = AgentRegistry::load(&this.profile_dir, &this.workspace_root);
            if this
                .agent_registry
                .active(&this.model.active_agent_id)
                .is_none()
            {
                this.model.active_agent_id = "default".to_string();
            }
        });
    }

    fn cmd_list_agents(&mut self) {
        self.reload_agents();
        let lines = self
            .agent_registry
            .agents()
            .map(|agent| {
                let marker = if agent.id == self.model.active_agent_id {
                    " (active)"
                } else {
                    ""
                };
                let shadowed = self.agent_registry.shadowed(&agent.id);
                let shadow_note = if shadowed.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; {} shadowed: {}",
                        shadowed.len(),
                        shadowed
                            .iter()
                            .map(|entry| entry.source.label())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                format!(
                    "- `{}`: {} [{}]{}{}",
                    agent.id,
                    agent.display_name,
                    agent.source.label(),
                    marker,
                    shadow_note
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let effects = self
            .model
            .push_command_output(format!("**Assistant agents**\n\n{lines}"));
        self.execute_effects(effects);
    }

    fn cmd_switch_agent(&mut self, id: &str) {
        self.reload_agents();
        let Some(agent) = self.agent_registry.active(id) else {
            let effects = self
                .model
                .push_error(format!("Unknown agent `{id}`. Run /agent to list agents."));
            self.execute_effects(effects);
            return;
        };
        let agent_id = agent.id.clone();
        log::info!(
            "assistant: switched active agent to '{}' ({})",
            agent.id,
            agent.source.label()
        );
        let effects = self.model.push_command_output(format!(
            "Active agent: `{}` ({}).",
            agent.id, agent.display_name
        ));
        self.update_posture("effective permissions changed: agent switch", |this| {
            this.model.active_agent_id = agent_id;
            this.model.effort_override = None;
        });
        self.execute_effects(effects);
    }

    fn cmd_inspect_agent(&mut self, id: &str) {
        self.reload_agents();
        let Some(agent) = self.agent_registry.active(id) else {
            let effects = self.model.push_error(format!("Unknown agent `{id}`."));
            self.execute_effects(effects);
            return;
        };
        let shadowed = self
            .agent_registry
            .shadowed(id)
            .iter()
            .map(|entry| entry.source.label())
            .collect::<Vec<_>>()
            .join(", ");
        let shadow_details = self
            .agent_registry
            .shadowed(id)
            .iter()
            .map(|entry| {
                format!(
                    "- {} [{}], entry={}, description={}, path={}, tools={}, skills={}, hooks={}",
                    entry.display_name,
                    entry.source.label(),
                    entry.agent.as_deref().unwrap_or(crate::config::DEFAULT_AGENT_ENTRY),
                    if entry.description.is_empty() {
                        "none"
                    } else {
                        &entry.description
                    },
                    entry
                        .path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "compiled".to_string()),
                    format_setting_ids(&entry.tools),
                    format_setting_ids(&entry.skills),
                    format_setting_ids(&entry.hooks)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "**Agent `{}`**\n\n- Name: {}\n- Source: {}\n- Description: {}\n- Agent entry: {}\n- Effort: {}\n- Tools: {}\n- Skills: {}\n- Hooks: {}\n- Shadowed sources: {}",
            agent.id,
            agent.display_name,
            agent.source.label(),
            if agent.description.is_empty() { "none" } else { &agent.description },
            agent.agent.as_deref().unwrap_or(crate::config::DEFAULT_AGENT_ENTRY),
            agent.effort.map(ReasoningEffort::label).unwrap_or("auto"),
            format_setting_ids(&agent.tools),
            format_setting_ids(&agent.skills),
            format_setting_ids(&agent.hooks),
            if shadowed.is_empty() { "none" } else { &shadowed }
        );
        let text = if shadow_details.is_empty() {
            text
        } else {
            format!("{text}\n\n**Shadowed definitions**\n\n{shadow_details}")
        };
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    fn valid_agent_id(id: &str) -> bool {
        !id.is_empty()
            && id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
    }

    fn cmd_create_agent(&mut self, id: &str) {
        self.reload_agents();
        if !Self::valid_agent_id(id) {
            let effects = self.model.push_error(
                "Agent ids use lowercase letters, digits, hyphens, and underscores only."
                    .to_string(),
            );
            self.execute_effects(effects);
            return;
        }
        if self.agent_registry.active(id).is_some() {
            let effects = self
                .model
                .push_error(format!("Agent `{id}` already exists."));
            self.execute_effects(effects);
            return;
        }
        let parent = crate::agent::workspace_agents_dir(&self.workspace_root);
        let dir = parent.join(id);
        let mut created_dir = false;
        let result = (|| {
            std::fs::create_dir_all(&parent)?;
            std::fs::create_dir(&dir)?;
            created_dir = true;
            std::fs::write(
                dir.join("AGENT.md"),
                format!("You are {id}, a Plexi Assistant agent.\n"),
            )?;
            std::fs::write(
                dir.join("settings.toml"),
                format!(
                    "[agent]\nid = \"{id}\"\ndisplay_name = \"{id}\"\n\n[permissions]\ndefault_posture = \"ask\"\n"
                ),
            )
        })();
        if let Err(error) = result {
            if created_dir {
                if let Err(cleanup_error) = std::fs::remove_dir_all(&dir) {
                    log::error!(
                        "assistant: failed to clean partial agent '{}' at {}: {cleanup_error}",
                        id,
                        dir.display()
                    );
                }
            }
            log::error!(
                "assistant: failed to create agent '{}' at {}: {error}",
                id,
                dir.display()
            );
            let effects = self
                .model
                .push_error(format!("Failed to create agent `{id}`: {error}"));
            self.execute_effects(effects);
            return;
        }
        self.reload_agents();
        log::info!(
            "assistant: created workspace agent '{}' at {}",
            id,
            dir.display()
        );
        let effects = self
            .model
            .push_command_output(format!("Created agent `{id}` at `{}`.", dir.display()));
        self.execute_effects(effects);
    }

    fn cmd_edit_agent(&mut self, id: &str) {
        self.reload_agents();
        let Some(agent) = self.agent_registry.active(id) else {
            let effects = self.model.push_error(format!("Unknown agent `{id}`."));
            self.execute_effects(effects);
            return;
        };
        if agent.source == AgentSource::BuiltIn {
            let effects = self.model.push_error(
                "Built-in agents cannot be edited. Create a user agent instead.".to_string(),
            );
            self.execute_effects(effects);
            return;
        }
        let path = agent
            .path
            .clone()
            .unwrap_or_else(|| crate::agent::workspace_agents_dir(&self.workspace_root).join(id));
        log::info!("assistant: edit agent '{}' at {}", id, path.display());
        let effects = self
            .model
            .push_command_output(format!("Edit agent `{id}` at `{}`.", path.display()));
        self.execute_effects(effects);
    }

    fn cmd_show_effort(&mut self) {
        let agent_effort = self.active_agent().and_then(|agent| agent.effort);
        let effective = self.model.effort_override.or(agent_effort);
        let source = if self.model.effort_override.is_some() {
            "session"
        } else if agent_effort.is_some() {
            "agent"
        } else {
            "provider default"
        };
        let effects = self.model.push_command_output(format!(
            "Reasoning effort: `{}` ({source}).",
            effective.map(ReasoningEffort::label).unwrap_or("auto")
        ));
        self.execute_effects(effects);
    }

    fn set_session_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.model.effort_override = effort;
        log::info!(
            "assistant: session reasoning effort set to {}",
            effort.map(ReasoningEffort::label).unwrap_or("auto")
        );
        let effects = self.model.push_command_output(format!(
            "Reasoning effort set to `{}` for this session.",
            effort.map(ReasoningEffort::label).unwrap_or("auto")
        ));
        self.execute_effects(effects);
    }

    fn cmd_list_conversations(&mut self) {
        match self.resumable_conversations() {
            Ok(items) => {
                log::info!("assistant: /resume listed {} conversation(s)", items.len());
                let body = if items.is_empty() {
                    "No saved conversations in this workspace.".to_string()
                } else {
                    let rows = items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            format!(
                                "{}. {} `{}`: {} turn(s){}",
                                index + 1,
                                item.title,
                                item.id,
                                item.turn_count,
                                if item.active { " (active)" } else { "" }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    format!("**Workspace conversations**\n\n{rows}\n\nUse `/resume <index-or-id>`.")
                };
                let effects = self.model.push_local_note(body);
                self.execute_effects(effects);
            }
            Err(e) => {
                log::error!("assistant: /resume failed to list conversations: {e}");
                let effects = self
                    .model
                    .push_error(format!("Could not list conversations: {e}"));
                self.execute_effects(effects);
            }
        }
    }

    fn resolve_conversation(&self, selector: &str) -> Result<String, String> {
        let items = self.resumable_conversations()?;
        if let Ok(index) = selector.parse::<usize>() {
            return items
                .get(index.saturating_sub(1))
                .map(|item| item.id.clone())
                .ok_or_else(|| format!("No conversation at index {index}."));
        }
        let matches = items
            .iter()
            .filter(|item| item.id == selector || item.id.starts_with(selector))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [item] => Ok(item.id.clone()),
            [] => Err(format!("No conversation matches `{selector}`.")),
            _ => Err(format!("Conversation selector `{selector}` is ambiguous.")),
        }
    }

    fn resumable_conversations(&self) -> Result<Vec<store::ConversationSummary>, String> {
        let mut items = self.store.list_conversations()?;
        if let Some(pi) = &self.pi {
            let sessions = pi.saved_sessions(&self.profile_dir)?;
            items.retain(|item| sessions.contains_key(&item.id));
        }
        Ok(items)
    }

    fn cmd_resume_conversation(&mut self, selector: &str) {
        let id = match self.resolve_conversation(selector) {
            Ok(id) => id,
            Err(e) => {
                let effects = self.model.push_error(e);
                self.execute_effects(effects);
                return;
            }
        };
        let turns = self.store.load_turns(&id);
        let session_name = match self.store.load_history(&id) {
            Ok(history) => history.name,
            Err(e) => {
                log::error!("assistant[{id}]: /resume failed to read metadata: {e}");
                let effects = self
                    .model
                    .push_error(format!("Could not resume conversation metadata: {e}"));
                self.execute_effects(effects);
                return;
            }
        };
        let turn_count = turns.len();
        self.pending_skill = None;
        let cancel = self.model.switch_conversation(id.clone(), turns);
        self.model.session_name = session_name;
        self.execute_effects(cancel);
        log::info!("assistant[{id}]: resumed conversation ({turn_count} turn(s))");
        let effects = self.model.push_local_note(format!(
            "Resumed `{id}` with {turn_count} turn(s). Agent, effort, and thought settings were preserved."
        ));
        self.execute_effects(effects);
    }

    fn cmd_show_history(&mut self) {
        let id = self.model.conversation_id.clone();
        match self.store.load_history(&id) {
            Ok(history) => {
                let mut rows = self
                    .model
                    .turns
                    .iter()
                    .enumerate()
                    .map(|(index, turn)| {
                        let preview: String =
                            turn.text.replace('\n', " ").chars().take(80).collect();
                        format!(
                            "- turn:{} | {:?} | {} | {}",
                            index + 1,
                            turn.role,
                            turn.created_at,
                            preview
                        )
                    })
                    .collect::<Vec<_>>();
                rows.extend(history.checkpoints.iter().map(|checkpoint| {
                    format!(
                        "- checkpoint:{} | {} | {} turn(s) | {}",
                        checkpoint.id,
                        checkpoint.label,
                        checkpoint.turn_count,
                        checkpoint.created_at
                    )
                }));
                rows.extend(history.compactions.iter().map(|boundary| {
                    format!(
                        "- compaction | {} older turn(s) | raw checkpoint:{} | {}",
                        boundary.compacted_turns, boundary.checkpoint_id, boundary.created_at
                    )
                }));
                rows.extend(
                    history
                        .interruptions
                        .iter()
                        .map(|at| format!("- interrupted | {at}")),
                );
                log::info!(
                    "assistant[{id}]: /history turns={} checkpoints={} compactions={} interruptions={}",
                    self.model.turns.len(),
                    history.checkpoints.len(),
                    history.compactions.len(),
                    history.interruptions.len()
                );
                let effects = self.model.push_command_output(format!(
                    "**Conversation history**\n\n{}",
                    if rows.is_empty() {
                        "No history yet.".to_string()
                    } else {
                        rows.join("\n")
                    }
                ));
                self.execute_effects(effects);
            }
            Err(e) => {
                log::error!("assistant[{id}]: /history failed: {e}");
                let effects = self
                    .model
                    .push_error(format!("Could not read history: {e}"));
                self.execute_effects(effects);
            }
        }
    }

    fn cmd_rewind_conversation(&mut self, selector: &str) {
        let target = if let Some(raw) = selector.strip_prefix("turn:") {
            match raw.parse::<usize>() {
                Ok(count) if count <= self.model.turns.len() => {
                    Ok(self.model.turns[..count].to_vec())
                }
                _ => Err(format!("Invalid turn selector `{selector}`.")),
            }
        } else if let Some(checkpoint) = selector.strip_prefix("checkpoint:") {
            self.store
                .load_checkpoint(&self.model.conversation_id, checkpoint)
        } else {
            Err("Use `/rewind turn:N` or `/rewind checkpoint:ID`.".to_string())
        };
        let target = match target {
            Ok(target) => target,
            Err(e) => {
                let effects = self.model.push_error(e);
                self.execute_effects(effects);
                return;
            }
        };
        let id = self.model.conversation_id.clone();
        let checkpoint = match self
            .store
            .write_checkpoint(&id, "rewind-safety", &self.model.turns)
        {
            Ok(checkpoint) => checkpoint,
            Err(e) => {
                log::error!("assistant[{id}]: /rewind safety checkpoint failed: {e}");
                let effects = self.model.push_error(format!(
                    "Rewind stopped: could not write safety checkpoint: {e}"
                ));
                self.execute_effects(effects);
                return;
            }
        };
        self.pending_skill = None;
        let cancel = self.model.switch_conversation(id.clone(), target);
        self.execute_effects(cancel);
        log::info!(
            "assistant[{id}]: rewound conversation context safety_checkpoint={}",
            checkpoint.id
        );
        let effects = self.model.push_local_note(format!(
            "Conversation context rewound to `{selector}`. Safety checkpoint: `{}`. Files and plugins were untouched.",
            checkpoint.id
        ));
        self.execute_effects(effects);
    }

    fn cmd_compact_conversation(&mut self) {
        const RETAIN_RECENT: usize = 6;
        const SUMMARY_BUDGET_CHARS: usize = 4_096;
        if self.model.turns.len() <= RETAIN_RECENT {
            self.model.clear_compaction();
            let effects = self
                .model
                .push_local_note("Nothing to compact yet; fewer than seven turns are active.");
            self.execute_effects(effects);
            return;
        }
        let id = self.model.conversation_id.clone();
        let compacted = self.model.turns.len() - RETAIN_RECENT;
        let checkpoint =
            match self
                .store
                .write_checkpoint(&id, "pre-compaction-raw-history", &self.model.turns)
            {
                Ok(checkpoint) => checkpoint,
                Err(e) => {
                    self.model.clear_compaction();
                    log::error!("assistant[{id}]: /compact checkpoint failed: {e}");
                    let effects = self.model.push_error(format!(
                        "Compaction stopped: could not preserve raw history: {e}"
                    ));
                    self.execute_effects(effects);
                    return;
                }
            };
        let summary =
            deterministic_context_summary(&self.model.turns[..compacted], SUMMARY_BUDGET_CHARS);
        let recent = self.model.turns[compacted..].to_vec();
        let mut compacted_turns = vec![model::Turn::now(
            TurnRole::Assistant,
            format!(
                "Compacted context ({compacted} turn(s)); raw history checkpoint `{}`:\n{excerpts}",
                checkpoint.id,
                excerpts = summary
            ),
        )];
        compacted_turns.extend(recent);
        if let Err(e) = self.store.record_compaction(&id, &checkpoint.id, compacted) {
            self.model.clear_compaction();
            log::error!("assistant[{id}]: failed to record compaction boundary: {e}");
            let effects = self.model.push_error(format!(
                "Raw checkpoint written, but compaction stopped because boundary metadata failed: {e}"
            ));
            self.execute_effects(effects);
            return;
        }
        self.pending_skill = None;
        self.model
            .complete_compaction(compacted, checkpoint.id.clone());
        let cancel = self.model.switch_conversation(id.clone(), compacted_turns);
        self.execute_effects(cancel);
        log::info!(
            "assistant[{id}]: compacted {compacted} turn(s) checkpoint={}",
            checkpoint.id
        );
        let effects = self.model.push_local_note(format!(
            "Compacted {compacted} turns into checkpoint `{}`.",
            checkpoint.id
        ));
        self.execute_effects(effects);
    }

    /// Complete a queued `/compact` after the visible status frame. Active
    /// panes call this from [`App::ui`]; inactive panes use `background_tick`.
    fn run_pending_compaction(&mut self) -> bool {
        if !self.compact_pending {
            return false;
        }
        self.compact_pending = false;
        self.cmd_compact_conversation();
        true
    }

    fn cmd_export_conversation(&mut self) {
        let audit_path = self.profile_dir.join("audit.jsonl");
        let audit = match std::fs::read_to_string(&audit_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                log::error!("assistant: /export read {}: {e}", audit_path.display());
                let effects = self.model.push_error(format!(
                    "Export failed reading {}: {e}",
                    audit_path.display()
                ));
                self.execute_effects(effects);
                return;
            }
        };
        let id = self.model.conversation_id.clone();
        match self
            .store
            .export_conversation(&id, &self.model.turns, &audit)
        {
            Ok(path) => {
                log::info!(
                    "assistant[{id}]: exported transcript and audit to {}",
                    path.display()
                );
                let effects = self.model.push_local_note(format!(
                    "Exported transcript and tool/audit log to `{}`.",
                    path.display()
                ));
                self.execute_effects(effects);
            }
            Err(e) => {
                log::error!("assistant[{id}]: /export failed: {e}");
                let effects = self.model.push_error(format!("Export failed: {e}"));
                self.execute_effects(effects);
            }
        }
    }

    /// The Pi entries configured for this workspace.
    fn current_agent_entries(&self) -> crate::config::AgentEntries {
        (self.agent_entries)(&self.workspace_root)
    }

    /// `/model <entry>`: run this session on a configured Pi entry. A running
    /// Pi switches now; otherwise the next start uses it.
    fn set_session_model(&mut self, entry: &str) {
        let entries = self.current_agent_entries();
        let target = match entries.pi(Some(entry)) {
            Ok(target) => target,
            Err(error) => {
                log::info!(
                    "assistant[{}]: /model {entry} refused: {error}",
                    self.model.conversation_id
                );
                let names = entries.pi_names();
                let choices = if names.is_empty() {
                    "none are configured".to_string()
                } else {
                    names.join(", ")
                };
                let effects = self
                    .model
                    .push_error(format!("{error}. Pi entries: {choices}."));
                self.execute_effects(effects);
                return;
            }
        };
        let in_flight = self.model.streaming.in_flight;
        if let Some(pi) = self.pi.as_mut() {
            match &pi.process {
                Some(process) if process.switches_in_place(&target) => {
                    if let Err(error) = process.set_model(&target) {
                        let effects = self.model.push_error(error);
                        self.execute_effects(effects);
                        return;
                    }
                }
                Some(_) if in_flight => {
                    let effects = self.model.push_error(format!(
                        "Wait for the current turn to finish before switching to `{entry}`."
                    ));
                    self.execute_effects(effects);
                    return;
                }
                // The next turn starts Pi on the new route; the session resumes by id.
                Some(_) => pi.process = None,
                None => {}
            }
        }
        self.session_overrides.agent = Some(entry.to_string());
        self.reload_settings();
        log::info!(
            "assistant[{}]: session agent entry changed to {entry} ({}/{})",
            self.model.conversation_id,
            target.provider,
            target.model
        );
        let effects = self.model.push_local_note(format!(
            "Model set to `{entry}` ({}/{}, thinking {}) for this session.",
            target.provider, target.model, target.thinking
        ));
        self.execute_effects(effects);
    }

    /// The entry the next turn runs on: a session or settings choice wins,
    /// then the agent's own `agent` entry, then `default` (`None`).
    /// `reload_settings` must have run so `self.settings` is current.
    fn session_agent_entry(&self, agent: &crate::agent::AgentDefinition) -> Option<String> {
        self.settings
            .model
            .agent
            .value
            .clone()
            .or_else(|| agent.agent.clone())
    }

    /// The resolved entry name of the next turn.
    fn resolved_agent_entry(&self) -> String {
        let agent = self.active_agent();
        self.settings
            .model
            .agent
            .value
            .clone()
            .or_else(|| agent.and_then(|agent| agent.agent.clone()))
            .unwrap_or_else(|| crate::config::DEFAULT_AGENT_ENTRY.to_string())
    }

    /// The Pi target the Assistant's Pi process runs on.
    pub(crate) fn session_pi_target(&self) -> Result<crate::config::PiTarget, String> {
        let entry = self.resolved_agent_entry();
        self.current_agent_entries().pi(Some(&entry))
    }

    /// `/model` (no args): open the interactive model/agent picker.
    fn open_model_picker(&mut self) {
        self.reload_settings();
        self.reload_agents();
        let current_entry = self.resolved_agent_entry();
        let entries = self.current_agent_entries().pi_names();
        let agents = self
            .agent_registry
            .agents()
            .map(|agent| AgentChoice {
                id: agent.id.clone(),
                display_name: agent.display_name.clone(),
            })
            .collect();
        self.model.open_model_picker(current_entry, entries, agents);
    }

    fn cmd_show_settings(&mut self) {
        self.reload_settings();
        let entry = &self.settings.model.agent;
        let mut text = format!(
            "**Assistant settings**\n\n- Agent entry: `{}` ({})\n\
             - Permission posture: `{}` ({})\n\
             - Enabled tools: {} ({})\n\
             - Memory: {} ({})\n\
             - Enabled hooks: {} ({})\n",
            entry
                .value
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_AGENT_ENTRY),
            entry.source.description(),
            self.settings.permissions.posture.value.as_str(),
            self.settings.permissions.posture.source.description(),
            format_setting_ids(&self.settings.tools.enabled.value),
            self.settings.tools.enabled.source.description(),
            if self.settings.memory.enabled.value {
                "enabled"
            } else {
                "disabled"
            },
            self.settings.memory.enabled.source.description(),
            format_setting_ids(&self.settings.hooks.enabled.value),
            self.settings.hooks.enabled.source.description()
        );
        if self.settings.permissions.rules.is_empty() {
            text.push_str("- Permission rules: none\n");
        } else {
            text.push_str("- Permission rules:\n");
            for rule in &self.settings.permissions.rules {
                text.push_str(&format!(
                    "  - `{}`: {} ({})\n",
                    rule.rule,
                    rule.decision.as_str(),
                    rule.source.description()
                ));
            }
        }
        if !self.settings_errors.is_empty() {
            text.push_str("\n**Load errors**\n\n");
            for error in &self.settings_errors {
                text.push_str(&format!("- {error}\n"));
            }
        }
        log::info!(
            "assistant: /settings showing {} permission rule(s), {} load error(s)",
            self.settings.permissions.rules.len(),
            self.settings_errors.len()
        );
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    /// `/tools`: discovered plugin connector tools with their broker decisions.
    fn cmd_list_tools(&mut self) {
        let dispatcher = ToolDispatcher::from_registry(
            crate::plexi_ai::tool_dispatch::DispatchScope::new(
                0,
                crate::broker::principal::Principal::agent(format!("agent:{ASSISTANT_ACTOR_ID}")).expect("namespaced agent id"),
                self.workspace_root.clone(),
                self.context_id,
            ),
            Arc::clone(&self.monitor),
        );
        let mut tools = dispatcher.all_tools();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        // Filtered to this assistant's own context (stint 0724 Phase D): a
        // stream declared only in another context can never be subscribed to
        // from here anyway (no cross-context grant exists), so listing it
        // would be misleading busywork for the user.
        let streams: Vec<(String, String)> = self
            .timeline
            .lock()
            .unwrap()
            .all_declared_streams()
            .into_iter()
            .filter_map(|(context_id, app, event)| {
                (context_id == self.context_id).then_some((app, event))
            })
            .collect();
        log::info!(
            "assistant: /tools — {} connector tool(s), {} declared event stream(s) discovered",
            tools.len(),
            streams.len()
        );
        let mut text = if tools.is_empty() {
            "No plugin connector tools are exposed in this workspace.\n".to_string()
        } else {
            let mut out = String::from("Plugin connector tools:\n");
            for tool in tools {
                out.push_str(&format!(
                    "{} — {}\n",
                    Self::connector_target(&tool.name),
                    self.tool_decision(&tool).as_str()
                ));
            }
            out
        };
        text.push_str("\nNative host tools:\n");
        for tool in Self::host_tools() {
            text.push_str(&format!(
                "{} — {}\n",
                tool.name,
                self.host_tool_decision(&tool).as_str()
            ));
        }
        if streams.is_empty() {
            text.push_str("\nNo plugin event streams declared in this workspace.");
        } else {
            text.push_str("\nPlugin event streams (host.events.subscribe / unsubscribe):\n");
            for (app, event) in streams {
                let target = format!("{app}::{event}");
                let decision = self.event_stream_decision(&app, &event);
                let subscribed = self.live_subs.iter().any(|(t, _)| *t == target);
                text.push_str(&format!(
                    "{target} — {}{}\n",
                    decision.as_str(),
                    if subscribed { ", subscribed" } else { "" }
                ));
            }
        }
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    fn cmd_list_skills(&mut self) {
        let enabled = self
            .active_agent()
            .map(|agent| agent.skills.as_slice())
            .unwrap_or(&[]);
        let visible = self
            .skill_registry
            .all()
            .iter()
            .filter(|skill| enabled.is_empty() || enabled.contains(&skill.name))
            .collect::<Vec<_>>();
        log::info!("assistant: /skills — {} installed skill(s)", visible.len());
        let text = if visible.is_empty() {
            "No skills are installed for this channel or workspace.".to_string()
        } else {
            let mut text = String::from("Installed skills:\n");
            for skill in visible {
                text.push_str(&format!(
                    "- `/{}` — {} _({}: {})_\n",
                    skill.name,
                    skill.description,
                    skill.source.label(),
                    skill.path.display()
                ));
            }
            text
        };
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    fn cmd_invoke_skill(&mut self, name: &str, args: &str) {
        let enabled = self
            .active_agent()
            .map(|agent| agent.skills.as_slice())
            .unwrap_or(&[]);
        if !enabled.is_empty() && !enabled.iter().any(|skill| skill == name) {
            let effects = self.model.push_error(format!(
                "Skill `/{name}` is not enabled for agent `{}`.",
                self.model.active_agent_id
            ));
            self.execute_effects(effects);
            return;
        }
        let Some(skill) = self.skill_registry.get(name).cloned() else {
            let effects = self.model.push_error(format!(
                "Unknown command or installed skill `/{name}`. Type /help or /skills."
            ));
            self.execute_effects(effects);
            return;
        };
        log::info!(
            "assistant: manually invoking {} skill '{}'",
            skill.source.label(),
            name
        );
        self.pending_skill = Some(skill);
        let prompt = if args.is_empty() {
            format!("Run the /{name} skill.")
        } else {
            args.to_string()
        };
        let effects = self.model.submit_prompt(prompt);
        self.execute_effects(effects);
    }

    fn cmd_show_context(&mut self) {
        let chars: usize = self
            .model
            .turns
            .iter()
            .map(|turn| turn.text.chars().count())
            .sum();
        let tool_names = self
            .gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        let agent = self.active_agent();
        let enabled_skill_count = agent
            .map(|agent| {
                self.skill_registry
                    .all()
                    .iter()
                    .filter(|skill| agent.skills.is_empty() || agent.skills.contains(&skill.name))
                    .count()
            })
            .unwrap_or(0);
        let panes = (self.pane_snapshot)();
        let pane_context = if panes.is_empty() {
            "none reported yet".to_string()
        } else {
            panes
                .iter()
                .map(|pane| format!("{} (pane {})", pane.type_id, pane.pane_id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let text = format!(
            "Assistant context:\n- Estimated transcript tokens: ~{} ({} turns)\n- Loaded instructions: agent `{}` plus {} installed skill(s) available on demand\n- Active workspace context: `{}`\n- Open pane/view context: {}\n- Enabled tools: {}",
            chars.div_ceil(4),
            self.model.turns.len(),
            agent.map(|agent| agent.id.as_str()).unwrap_or("default"),
            enabled_skill_count,
            self.workspace_root.display(),
            pane_context,
            if tool_names.is_empty() { "none".to_string() } else { tool_names.join(", ") },
        );
        log::info!(
            "assistant: /context — turns={} estimated_tokens={}",
            self.model.turns.len(),
            chars.div_ceil(4)
        );
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    fn cmd_show_hooks(&mut self) {
        let mut hooks = self.settings.hooks.enabled.value.clone();
        if let Some(agent) = self.active_agent() {
            hooks.extend(agent.hooks.iter().cloned());
        }
        hooks.sort();
        hooks.dedup();
        let source = &self.settings.hooks.enabled.source;
        let text = if hooks.is_empty() {
            "No Assistant lifecycle hooks are enabled.".to_string()
        } else {
            format!(
                "Assistant lifecycle hooks (settings source: `{:?}` at `{}`):\n{}",
                source.scope,
                source
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "defaults".to_string()),
                hooks
                    .into_iter()
                    .map(|hook| format!("- `{hook}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        log::info!("assistant: /hooks");
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    /// `/plugins`: running plugins and the connectors they expose, with broker decisions.
    fn cmd_list_apps(&mut self) {
        let plugins = ToolDispatcher::apps_for_context(self.context_id);
        log::info!(
            "assistant: /plugins — {} plugin(s) with connector tools in workspace",
            plugins.len()
        );
        let text = if plugins.is_empty() {
            "No plugins are exposing connector tools in this workspace.\n\
             Start a plugin that calls emit_tools() to see its connectors here."
                .to_string()
        } else {
            let mut out = String::new();
            for (plugin_id, mut tools) in plugins {
                tools.sort_by(|a, b| a.name.cmp(&b.name));
                let ro_count = tools.iter().filter(|t| t.read_only).count();
                let rw_count = tools.len() - ro_count;
                out.push_str(&format!(
                    "{plugin_id} — {} tool(s) ({ro_count} read-only, {rw_count} mutating)\n",
                    tools.len()
                ));
                for tool in &tools {
                    let decision = self.tool_decision(tool);
                    let kind = if tool.read_only { "read" } else { "mutate" };
                    out.push_str(&format!(
                        "  {} [{}] — {}\n",
                        Self::connector_target(&tool.name),
                        kind,
                        decision.as_str()
                    ));
                }
            }
            out
        };
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    /// Persisted grants attributable to the assistant actor (connector tools,
    /// host tools, and shared event streams), as editable overlay rows.
    fn assistant_grant_rows(&self) -> Vec<GrantRow> {
        let connector_actor_id = self.connector_actor().0;
        self.grants()
            .records()
            .iter()
            .filter(|r| {
                r.actor.kind() == ActorType::Agent
                    && ((r.target_type == TargetType::PluginConnector
                        && r.actor.id() == connector_actor_id)
                        || (r.target_type == TargetType::HostTool
                            && r.actor.id() == connector_actor_id)
                        || (r.target_type == TargetType::PluginEventStream
                            && r.actor.id() == ASSISTANT_ACTOR_ID))
            })
            .map(|r| GrantRow {
                target_id: r.target_id.clone(),
                decision: r.decision,
            })
            .collect()
    }

    /// `/permissions` and `/revoke` (no args): open the permissions manager.
    fn open_permissions_manager(&mut self) {
        let grants = self.assistant_grant_rows();
        self.model.open_permissions_manager(grants);
    }

    /// Apply the permissions manager's edited rows (Enter). Only rows whose
    /// decision changed touch the grant store: Ask reverts a target to the
    /// posture default (delete), Allow/Deny re-record the existing grant's
    /// metadata with the new decision. Every write is audited.
    fn apply_permission_grants(
        &mut self,
        rows: Vec<GrantRow>,
        evidence: Option<&crate::broker::consent::DecisionEvidence>,
    ) {
        let evidence = evidence.and_then(|e| e.admit("permissions-manager", "apply").ok());
        let current: std::collections::HashMap<String, Decision> = self
            .assistant_grant_rows()
            .into_iter()
            .map(|r| (r.target_id, r.decision))
            .collect();
        let mut changed = 0usize;
        let mut unsaved: Vec<String> = Vec::new();
        for row in rows {
            if current.get(&row.target_id) == Some(&row.decision) {
                continue;
            }
            let actor_id =
                if row.target_id.starts_with("app.") || row.target_id.starts_with("host.") {
                    self.connector_actor().0
                } else {
                    ASSISTANT_ACTOR_ID.to_string()
                };
            match row.decision {
                Decision::Ask => {
                    let revoke = self.revoke_grants_and_subscriptions(&actor_id, &row.target_id);
                    self.audit_revoke(&row.target_id, &revoke, " via permissions manager");
                    if let Some(error) = revoke.error {
                        unsaved.push(error);
                        continue;
                    }
                }
                Decision::Allow | Decision::Deny => {
                    // Rows are built only from existing persisted grants, so
                    // each has a record whose metadata we mirror with the new
                    // decision.
                    let meta = self
                        .grants()
                        .records()
                        .iter()
                        .find(|r| {
                            r.actor.kind() == ActorType::Agent
                                && r.actor.id() == actor_id
                                && r.target_id == row.target_id
                        })
                        .map(|r| (r.target_type, r.actor_scope, r.duration, r.source));
                    let Some((target_type, actor_scope, duration, source)) = meta else {
                        log::warn!(
                            "assistant: permissions manager skipped '{}' — no existing grant to re-record",
                            row.target_id
                        );
                        continue;
                    };
                    let saved = self.monitor.write_assistant_grant(
                        &self.workspace_root,
                        AssistantGrantWrite {
                            actor_id: &actor_id,
                            actor_scope,
                            target_type,
                            target: &row.target_id,
                            duration,
                            source,
                            decision: row.decision,
                            evidence,
                        },
                        AssistantGrantSave::Required,
                    );
                    let _ = self.audit.append(&AuditEvent::now(
                        &self.audit_actor(),
                        "permission_set",
                        &row.target_id,
                        match &saved {
                            Err(error) if !error.live => "not_applied",
                            _ => row.decision.as_str(),
                        },
                        match &saved {
                            Ok(()) => "via permissions manager",
                            Err(error) => &error.message,
                        },
                    ));
                    if let Err(error) = saved {
                        unsaved.push(error.message);
                        continue;
                    }
                }
            }
            changed += 1;
            log::info!(
                "assistant: permission '{}' set to {} via picker",
                row.target_id,
                row.decision.as_str()
            );
        }
        if changed > 0 || unsaved.is_empty() {
            let text = if changed == 0 {
                "No permission changes.".to_string()
            } else {
                format!("Updated {changed} permission(s).")
            };
            let effects = self.model.push_command_output(text);
            self.execute_effects(effects);
        }
        for error in unsaved {
            let effects = self.model.push_error(error);
            self.execute_effects(effects);
        }
    }

    /// Confirm the open overlay (Enter): dispatch the selection through the
    /// same handlers the text commands use, then close.
    fn confirm_overlay(&mut self, evidence: Option<crate::broker::consent::DecisionEvidence>) {
        match std::mem::take(&mut self.model.overlay) {
            AssistantOverlay::ModelPicker {
                selected,
                entries,
                agents,
                ..
            } => {
                if let Some(entry) = entries.get(selected) {
                    self.set_session_model(entry);
                } else if let Some(choice) = agents.get(selected - entries.len()) {
                    let id = choice.id.clone();
                    self.cmd_switch_agent(&id);
                }
            }
            AssistantOverlay::PermissionsManager { grants, .. } => {
                self.apply_permission_grants(grants, evidence.as_ref());
            }
            AssistantOverlay::None => {}
        }
    }

    /// `/revoke <target_id>`: remove persisted grants for one target. Event
    /// stream targets also lose their live timeline subscription.
    fn cmd_revoke(&mut self, target_id: &str) {
        let actor_id = if target_id.starts_with("app.") || target_id.starts_with("host.") {
            self.connector_actor().0
        } else {
            ASSISTANT_ACTOR_ID.to_string()
        };
        let revoke = self.revoke_grants_and_subscriptions(&actor_id, target_id);
        self.audit_revoke(target_id, &revoke, "");
        let effects = match revoke.error {
            Some(error) => self.model.push_error(error),
            None if revoke.removed == 0 && revoke.unsubscribed == 0 => {
                self.model.push_command_output(format!(
                    "No grants found for '{target_id}'. See /permissions for target ids."
                ))
            }
            None => self.model.push_command_output(format!(
                "Revoked {} grant(s) for '{target_id}'.{}",
                revoke.removed,
                if revoke.unsubscribed > 0 {
                    format!(" Removed {} live subscription(s).", revoke.unsubscribed)
                } else {
                    String::new()
                }
            )),
        };
        self.execute_effects(effects);
    }

    /// One event for what went and one for what still stands.
    fn audit_revoke(&self, target_id: &str, revoke: &AssistantRevoke, via: &str) {
        let record = |decision: &str, summary: String| {
            let _ = self.audit.append(&AuditEvent::now(
                &self.audit_actor(),
                "revoke",
                target_id,
                decision,
                &summary,
            ));
        };
        let went = revoke.removed > 0 || revoke.unsubscribed > 0;
        if went || (!via.is_empty() && revoke.error.is_none()) {
            record(
                if revoke.owed && revoke.removed > 0 {
                    "revoked_not_saved"
                } else {
                    "revoked"
                },
                format!(
                    "{} grant(s), {} subscription(s) removed{via}",
                    revoke.removed, revoke.unsubscribed
                ),
            );
        }
        if revoke.kept > 0 {
            record(
                "not_revoked",
                format!("{} stored grant(s) still stand{via}", revoke.kept),
            );
        }
    }

    fn revoke_grants_and_subscriptions(
        &mut self,
        actor_id: &str,
        target_id: &str,
    ) -> AssistantRevoke {
        Arc::clone(&self.monitor)
            .revoke_assistant_grants(actor_id, target_id, || self.unsubscribe_stream(target_id))
    }

    /// `/audit`: recent audit events as an info row.
    fn cmd_show_audit(&mut self) {
        const AUDIT_TAIL: usize = 10;
        let events = self.audit.tail(AUDIT_TAIL);
        log::info!("assistant: /audit — showing {} event(s)", events.len());
        let text = if events.is_empty() {
            "No audit events yet.".to_string()
        } else {
            let mut out = format!("Last {} audit event(s):\n", events.len());
            for ev in events {
                out.push_str(&format!(
                    "{} {} {} = {}{}\n",
                    ev.ts,
                    ev.kind,
                    ev.target,
                    ev.decision,
                    if ev.summary.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", ev.summary)
                    }
                ));
            }
            out
        };
        let effects = self.model.push_command_output(text);
        self.execute_effects(effects);
    }

    /// Clear the sheet. A external denial is recorded on that conversation,
    /// not on the desktop transcript.
    fn commit_permission_sheet(&mut self, choice: PermissionChoice, tool: &str) {
        self.pending_permission_cancel = None;
        let owner = self.permission_owner.take();
        let effects = self.model.permission_resolved(choice);
        self.execute_effects(effects);
        if let Some(owner) = owner.filter(|_| choice == PermissionChoice::Deny) {
            self.append_isolated_deny(&owner, tool);
        }
    }

    /// Show the desktop permission sheet for a CLI turn. The same
    /// gate fields the desktop sheet uses stay on the request; `source` only
    /// marks whose transcript a denial belongs to.
    fn open_external_permission_sheet(
        &mut self,
        tool: &str,
        input_summary: &str,
        actor_id: &str,
        resource_id: &str,
        pending_request_id: &str,
    ) {
        let turn_id = self.side_in_flight.clone().unwrap_or_default();
        let conversation_id = self.side_conversation.clone().unwrap_or_default();
        log::info!(
            "assistant: permission sheet for external turn '{tool}' turn_id={turn_id} conversation_id={conversation_id} pending={pending_request_id}"
        );
        self.model.permission_requested_scoped(
            tool,
            input_summary,
            actor_id,
            resource_id,
            pending_request_id,
        );
        if let Some(pending) = self.model.pending_permission.as_mut() {
            pending.source = Some(EXTERNAL_TURN_SOURCE.to_string());
        }
        if !turn_id.is_empty() {
            self.permission_owner = Some(IsolatedPermissionOwner {
                turn_id,
                conversation_id,
            });
        }
    }

    fn append_isolated_deny(&mut self, owner: &IsolatedPermissionOwner, tool: &str) {
        let text = format!("{tool} — denied by user");
        log::info!(
            "assistant: external deny row conversation_id={} turn_id={} tool={tool}",
            owner.conversation_id,
            owner.turn_id
        );
        if !self.side_transcripts.contains_key(&owner.conversation_id) {
            let loaded = self.store.load_turns(&owner.conversation_id);
            self.side_transcripts
                .insert(owner.conversation_id.clone(), loaded);
        }
        let turns = self
            .side_transcripts
            .get_mut(&owner.conversation_id)
            .expect("external conversation inserted");
        turns.push(model::Turn::tool(text, model::ToolStatus::Failed));
        let snapshot = turns.clone();
        if let Err(error) = self.store.write_turns(&owner.conversation_id, &snapshot) {
            log::error!(
                "assistant: failed to persist external deny row conversation_id={}: {error}",
                owner.conversation_id
            );
        }
    }

    fn fail_isolated_before_dispatch(
        &mut self,
        turn_id: &str,
        conversation_id: &str,
        error: String,
    ) {
        self.side_in_flight = None;
        self.side_conversation = None;
        self.deliver_external_turn(turn_id, Some(conversation_id), &Err(error));
        self.start_next_isolated();
    }

    fn pending_sheet_turn_id(&self) -> Option<String> {
        self.permission_owner
            .as_ref()
            .map(|owner| owner.turn_id.clone())
            .or_else(|| self.model.active_turn_id.clone())
    }

    fn note_permission_wait(&mut self, turn_id: &str) {
        if turn_id.is_empty() {
            return;
        }
        self.outcome_interest.insert(turn_id.to_string());
    }

    fn remember_external_outcome(
        &mut self,
        turn_id: &str,
        conversation_id: Option<&str>,
        result: &Result<String, String>,
    ) {
        if !self.outcome_interest.remove(turn_id) {
            return;
        }
        let mut body = match result {
            Ok(text) => serde_json::json!({
                "turn_id": turn_id,
                "state": "succeeded",
                "reply": text,
            }),
            Err(error) => serde_json::json!({
                "turn_id": turn_id,
                "state": "failed",
                "error": error,
            }),
        };
        if let Some(conversation_id) = conversation_id {
            body["conversation_id"] = serde_json::Value::String(conversation_id.to_string());
        }
        log::info!(
            "assistant: recorded external permission outcome turn_id={turn_id} state={}",
            body["state"].as_str().unwrap_or("")
        );
        self.external_outcomes.insert(turn_id.to_string(), body);
    }

    fn reply_external_status(&mut self, request_id: &str, response_file: &str, turn_id: &str) {
        let body = if let Some(outcome) = self.external_outcomes.get(turn_id) {
            let mut body = outcome.clone();
            body["request_id"] = serde_json::Value::String(request_id.to_string());
            log::info!(
                "assistant: external status poll turn_id={turn_id} state={}",
                body["state"].as_str().unwrap_or("")
            );
            body
        } else if self.outcome_interest.contains(turn_id)
            || self
                .permission_owner
                .as_ref()
                .is_some_and(|owner| owner.turn_id == turn_id)
            || self.model.active_turn_id.as_deref() == Some(turn_id)
            || self.side_in_flight.as_deref() == Some(turn_id)
        {
            log::info!("assistant: external status poll still waiting turn_id={turn_id}");
            waiting_for_permission_json(request_id, Some(turn_id), turn_id)
        } else {
            log::info!("assistant: external status poll unknown turn_id={turn_id}");
            serde_json::json!({
                "request_id": request_id,
                "turn_id": turn_id,
                "state": "failed",
                "error": format!("no pending request {turn_id}"),
            })
        };
        crate::rpc::write_json_response(response_file, body);
    }

    fn deliver_external_turn(
        &mut self,
        turn_id: &str,
        conversation_id: Option<&str>,
        result: &Result<String, String>,
    ) {
        let mut waiters = self.external_replies.remove(turn_id).unwrap_or_default();
        // An acknowledgement keeps the waiter. Only this removal can queue
        // playback, never a delta, permission answer or status poll.
        let voice = waiters
            .iter_mut()
            .filter(|waiter| Some(waiter.conversation_id.as_str()) == conversation_id)
            .find_map(|waiter| waiter.voice.take());
        if let (Some(ticket), Ok(text)) = (voice, result) {
            let current = self.model.active_turn_id.as_deref() == Some(turn_id)
                && Some(self.model.conversation_id.as_str()) == conversation_id
                && (self.pi.is_some() || !self.turn_cancel.is_cancelled());
            if current {
                if let Err(reason) = ticket.assistant(text) {
                    log::info!("voice_speak: final reply skipped reason={reason}");
                }
            }
        }
        let conversation_id = conversation_id
            .map(str::to_string)
            .or_else(|| waiters.first().map(|waiter| waiter.conversation_id.clone()));
        self.remember_external_outcome(turn_id, conversation_id.as_deref(), result);
        for waiter in waiters.into_iter().filter(|waiter| !waiter.acked) {
            let body = match result {
                Ok(text) => serde_json::json!({
                    "request_id": waiter.request_id,
                    "turn_id": turn_id,
                    "conversation_id": waiter.conversation_id,
                    "state": "succeeded",
                    "reply": text,
                }),
                Err(error) => serde_json::json!({
                    "request_id": waiter.request_id,
                    "turn_id": turn_id,
                    "conversation_id": waiter.conversation_id,
                    "state": "failed",
                    "error": error,
                }),
            };
            let state = if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            };
            log::info!(
                "assistant: external turn reply request_id={} turn_id={turn_id} state={state}",
                waiter.request_id
            );
            crate::rpc::write_json_response(&waiter.response_file, body);
        }
    }

    fn release_external_waiters_for_pending_permission(&mut self) {
        let Some(turn_id) = self.pending_sheet_turn_id() else {
            return;
        };
        self.release_external_waiters_for_turn(&turn_id);
    }

    fn release_external_waiters_for_turn(&mut self, turn_id: &str) {
        self.note_permission_wait(turn_id);
        // A reply stream takes one reply. The ack is that reply; the waiter
        // stays registered, marked acked, so the turn's conversation id
        // survives for the outcome that `--status-for` reads.
        let Some(waiters) = self.external_replies.get_mut(turn_id) else {
            return;
        };
        for waiter in waiters.iter_mut().filter(|waiter| !waiter.acked) {
            waiter.acked = true;
            let request_id = &waiter.request_id;
            let mut ack = waiting_for_permission_json(request_id, Some(turn_id), turn_id);
            if waiter.voice.is_some() {
                ack["pane_id"] = self.host_pane_id.into();
            }
            log::info!(
                "assistant: external turn waiting for desktop approval request_id={request_id} turn_id={turn_id} pending_request_id={turn_id}"
            );
            crate::rpc::write_json_response(&waiter.response_file, ack);
        }
    }

    fn claim_followup_turn_id(&mut self) -> String {
        let queued: Vec<String> = self.model.queued_turn_ids.drain(..).collect();
        let chosen = queued
            .iter()
            .find(|id| self.external_replies.contains_key(*id))
            .cloned()
            .or_else(|| queued.first().cloned())
            .unwrap_or_else(model::new_turn_id);
        let mut folded = Vec::new();
        for id in queued {
            if id == chosen {
                continue;
            }
            if let Some(waiters) = self.external_replies.remove(&id) {
                folded.extend(waiters);
            }
        }
        if !folded.is_empty() {
            log::info!("assistant: folded queued external turns into follow-up turn_id={chosen}");
            self.external_replies
                .entry(chosen.clone())
                .or_default()
                .extend(folded);
        }
        chosen
    }

    fn submit_desktop_turn(
        &mut self,
        text: String,
        request_id: String,
        response_file: String,
        client: Option<String>,
        kind: Option<String>,
        voice: bool,
    ) -> Result<(), String> {
        if self.pi_session_command_pending() {
            return Err("Wait for the Pi session command to finish before sending.".into());
        }
        let effects = self.model.submit_prompt_tagged(text, client, kind);
        let Some(turn_id) = self.model.last_submitted_turn_id.clone() else {
            return Err("assistant did not assign a turn id".to_string());
        };
        let conversation_id = self.model.conversation_id.clone();
        self.external_replies
            .entry(turn_id.clone())
            .or_default()
            .push(ExternalWait {
                voice: voice.then(|| self.voice.ticket()),
                request_id: request_id.clone(),
                response_file,
                conversation_id: conversation_id.clone(),
                acked: false,
            });
        log::info!(
            "assistant: external turn joined desktop conversation_id={conversation_id} request_id={request_id} turn_id={turn_id}"
        );
        self.execute_effects(effects);
        Ok(())
    }

    fn enqueue_isolated_turn(
        &mut self,
        conversation_id: String,
        text: String,
        request_id: String,
        response_file: String,
        client: Option<String>,
        kind: Option<String>,
    ) {
        if self.side_in_flight.is_some() {
            log::info!(
                "assistant: isolated turn queued conversation_id={conversation_id} request_id={request_id}"
            );
            self.side_queue.push_back(QueuedIsolated {
                conversation_id,
                text,
                request_id,
                response_file,
                client,
                kind,
            });
            return;
        }
        self.start_isolated_turn(
            conversation_id,
            text,
            request_id,
            response_file,
            client,
            kind,
        );
    }

    fn start_isolated_turn(
        &mut self,
        conversation_id: String,
        text: String,
        request_id: String,
        response_file: String,
        client: Option<String>,
        kind: Option<String>,
    ) {
        if !self.side_transcripts.contains_key(&conversation_id) {
            let loaded = self.store.load_turns(&conversation_id);
            self.side_transcripts
                .insert(conversation_id.clone(), loaded);
        }
        let snapshot = {
            let turns = self
                .side_transcripts
                .get_mut(&conversation_id)
                .expect("transcript inserted");
            turns.push(model::Turn::now(TurnRole::User, text.clone()));
            turns.clone()
        };
        if let Err(error) = self.store.write_turns(&conversation_id, &snapshot) {
            log::error!(
                "assistant: failed to persist isolated conversation {conversation_id}: {error}"
            );
        }
        let messages = turns_to_messages(&snapshot);
        let turn_id = model::new_turn_id();
        self.external_replies
            .entry(turn_id.clone())
            .or_default()
            .push(ExternalWait {
                voice: None,
                request_id: request_id.clone(),
                response_file,
                conversation_id: conversation_id.clone(),
                acked: false,
            });
        log::info!(
            "assistant: isolated turn accepted request_id={request_id} turn_id={turn_id} conversation_id={conversation_id} messages={}",
            messages.len()
        );
        self.dispatch_model_turn(
            conversation_id,
            turn_id,
            text,
            Some(messages),
            true,
            LedgerTags { client, kind },
        );
    }

    fn isolated_reply_pending(&self) -> bool {
        self.side_in_flight.is_some() || !self.side_queue.is_empty()
    }

    fn pump_isolated_turns(&mut self) {
        while let Ok(event) = self.side_flow_rx.try_recv() {
            self.handle_isolated_flow_event(event);
        }
        while let Ok(outcome) = self.side_outcome_rx.try_recv() {
            self.finish_isolated_turn(outcome);
        }
    }

    fn handle_isolated_flow_event(&mut self, event: ToolFlowEvent) {
        if event.reject_cancelled() {
            return;
        }
        match event {
            ToolFlowEvent::Started { tool, .. } => {
                log::info!("assistant: isolated turn tool '{tool}' running");
            }
            ToolFlowEvent::Finished { tool, error, .. } => {
                log::info!(
                    "assistant: isolated turn tool '{tool}' finished ({})",
                    if error.is_none() { "ok" } else { "error" }
                );
            }
            ToolFlowEvent::HostCall {
                tool,
                input_json,
                reply,
                cancel,
            } => {
                self.host_call_from_isolated = true;
                self.handle_host_call_for_turn(&tool, &input_json, reply, cancel);
            }
            ToolFlowEvent::Ask {
                tool,
                input_json,
                actor_id,
                actor_scope,
                pending_request_id,
                resource_id,
                reply,
                cancel,
            } => {
                let turn_id = self.side_in_flight.clone().unwrap_or_default();
                if self.model.pending_permission.is_none()
                    && self.pending_reply.is_none()
                    && self.pending_subscribe.is_none()
                {
                    self.open_external_permission_sheet(
                        &tool,
                        &summarize_input(&input_json),
                        &actor_id,
                        &resource_id,
                        &pending_request_id,
                    );
                    self.pending_reply = Some(reply);
                    self.pending_permission_cancel = Some(cancel);
                    self.pending_connector_actor = Some((actor_id, actor_scope));
                    self.pending_tool_input = Some(input_json);
                } else {
                    log::info!(
                        "assistant: isolated turn left the existing desktop permission sheet in place"
                    );
                    let _ = reply.send(PermissionReply::Deny);
                }
                if !turn_id.is_empty() {
                    self.release_external_waiters_for_turn(&turn_id);
                }
            }
        }
    }

    fn finish_isolated_turn(&mut self, outcome: TurnOutcome) {
        if self.permission_owner.as_ref().is_some_and(|owner| owner.turn_id == outcome.turn_id) {
            self.unblock_pending_workers("isolated turn finished");
        }
        self.side_in_flight = None;
        self.side_conversation = None;
        let result = match (outcome.text, outcome.error) {
            (Some(text), _) => Ok(text),
            (None, Some(error)) => Err(error),
            (None, None) => Err("broker returned neither content nor error".to_string()),
        };
        self.deliver_external_turn(&outcome.turn_id, Some(&outcome.conversation_id), &result);
        let mut turns = self
            .side_transcripts
            .remove(&outcome.conversation_id)
            .unwrap_or_default();
        match &result {
            Ok(text) if !text.trim().is_empty() => {
                turns.push(model::Turn::now(TurnRole::Assistant, text.clone()));
            }
            Err(error) => turns.push(model::Turn::now(TurnRole::Error, error.clone())),
            Ok(_) => {}
        }
        if let Err(error) = self.store.write_turns(&outcome.conversation_id, &turns) {
            log::error!(
                "assistant: failed to persist isolated reply conversation_id={}: {error}",
                outcome.conversation_id
            );
        }
        self.side_transcripts
            .insert(outcome.conversation_id.clone(), turns);
        log::info!(
            "assistant: isolated turn finished conversation_id={} turn_id={}",
            outcome.conversation_id,
            outcome.turn_id
        );
        self.start_next_isolated();
    }

    fn start_next_isolated(&mut self) {
        if let Some(next) = self.side_queue.pop_front() {
            self.start_isolated_turn(
                next.conversation_id,
                next.text,
                next.request_id,
                next.response_file,
                next.client,
                next.kind,
            );
        }
    }
}

fn nonempty_tag(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

impl Drop for AssistantView {
    fn drop(&mut self) {
        self.cancel_turn(false, "assistant pane dropped");
        self.cancel_turn(true, "assistant pane dropped");
    }
}

impl View for AssistantView {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "assistant"
    }

    fn approval_request_id(&self) -> Option<String> {
        self.model
            .pending_permission
            .as_ref()
            .map(|pending| pending.pending_request_id.clone())
            .filter(|id| !id.is_empty())
    }

    fn submit_external_turn(
        &mut self,
        text: String,
        request_id: String,
        response_file: String,
        opts: crate::app::view_trait::ExternalTurnOpts,
    ) -> Result<(), String> {
        let crate::app::view_trait::ExternalTurnOpts {
            conversation_id,
            join_desktop,
            voice,
            status_for,
            client,
            kind,
        } = opts;
        // Queued desktop prompts are folded into a single follow-up. Refuse
        // to mark a mixed turn (or another turn's pending ask) as spoken.
        if voice
            && (self.model.streaming.in_flight
                || self.model.queued_user_turns > 0
                || self.model.pending_permission.is_some()
                || self.pending_subscribe.is_some())
        {
            return Err("assistant_busy".into());
        }
        if let Some(turn_id) = status_for.as_deref() {
            self.reply_external_status(&request_id, &response_file, turn_id);
            return Ok(());
        }
        if text.trim().is_empty() {
            return Err("text must not be empty".to_string());
        }
        if let Some(kind) = kind.as_deref() {
            crate::plexi_ai::ledger::RunKind::parse(kind)?;
        }
        if join_desktop && conversation_id.is_some() {
            return Err("pass either a conversation id or --desktop, not both".to_string());
        }
        if self.model.pending_permission.is_some() || self.pending_subscribe.is_some() {
            let pending_request_id = self
                .pending_sheet_turn_id()
                .unwrap_or_else(|| request_id.clone());
            self.note_permission_wait(&pending_request_id);
            log::info!(
                "assistant: external turn waiting for desktop approval request_id={request_id} pending_request_id={pending_request_id}"
            );
            crate::rpc::write_json_response(
                &response_file,
                waiting_for_permission_json(&request_id, None, &pending_request_id),
            );
            return Ok(());
        }
        if join_desktop {
            return self.submit_desktop_turn(text, request_id, response_file, client, kind, voice);
        }
        if self.pi.is_some() {
            return Err("Isolated Assistant sends are unavailable with Pi. Use --desktop to join the open conversation.".into());
        }
        let conversation_id = match conversation_id {
            Some(id) if safe_conversation_id(&id) => id,
            Some(_) => {
                return Err(
                    "conversation id must be 1-128 characters of ASCII letters, digits, '-' or '_'"
                        .to_string(),
                );
            }
            None => model::new_conversation_id(),
        };
        self.enqueue_isolated_turn(
            conversation_id,
            text,
            request_id,
            response_file,
            client,
            kind,
        );
        Ok(())
    }

    fn display_name(&self) -> String {
        "Assistant".to_string()
    }

    fn semantic_state(&self) -> Option<serde_json::Value> {
        let turns = self
            .model
            .turns
            .iter()
            .map(|turn| {
                serde_json::json!({
                    "role": format!("{:?}", turn.role),
                    "text": turn.text,
                })
            })
            .collect::<Vec<_>>();
        Some(serde_json::json!({
            "title": self.display_name(),
            "turns": turns,
        }))
    }

    fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    fn bind_host_identity(&mut self, pane_id: u64, context_id: u64) {
        self.host_pane_id = Some(pane_id);
        if let Some(pi) = &mut self.pi {
            pi.pane = Some(pane_id);
            pi.scope.context_id = context_id;
        }
    }

    fn show_assistant_tool_mode(&mut self, mode: Option<crate::config::AssistantToolMode>) {
        let Some(pi) = &mut self.pi else { return };
        // Until the host applies this pane's choice it still shows the old one.
        if pi.requested_mode.is_some_and(|requested| Some(requested) != mode) {
            return;
        }
        pi.requested_mode = None;
        pi.context_mode = Some(mode);
    }

    fn show_context_root(&mut self, root: Option<&Path>) {
        if let (Some(pi), Some(root)) = (&mut self.pi, root) {
            if pi.scope.workspace_root != root {
                pi.scope.workspace_root = root.to_path_buf();
                // A choice made for the old folder does not carry over.
                pi.requested_mode = None;
                pi.context_mode = None;
            }
        }
    }

    fn child_call_binding(&self) -> Option<crate::app::view_trait::ChildCallBinding<'_>> {
        let (pid, start, authority) = self.pi.as_ref()?.process.as_ref()?.binding();
        Some(crate::app::view_trait::ChildCallBinding { pid, start, authority })
    }

    fn stop_bound_child(&mut self) {
        if let Some(pi) = &mut self.pi {
            pi.process = None;
            pi.dialogs.clear();
            self.sync_pi_needs_you();
        }
    }

    fn background_tick(&mut self) {
        self.pump_turn_io();
        self.run_pending_compaction();
    }

    fn service_external(&mut self, wake: &Arc<dyn crate::app::ui_mailbox::UiWake>) -> bool {
        if let Some(pi) = &mut self.pi {
            if pi.wake.is_none() {
                pi.wake = Some(wake.clone());
            }
            return self.pump_pi();
        }
        self.service_settings_watches(std::time::Instant::now(), |parent, name| {
            crate::host::path_watch::PathWatch::new(
                parent,
                name,
                Arc::clone(wake),
                "assistant_settings",
            )
        })
    }

    fn needs_background_tick(&self) -> bool {
        self.model.streaming.in_flight
            || self.pi_session_command_pending()
            || self.isolated_reply_pending()
            || self.compact_pending
            || !self.pending_commands.is_empty()
    }

    fn handle_key(&mut self, input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        if self.pi.as_ref().is_some_and(pi_runtime::PiSession::trust_offer_due) {
            if input.key_pressed(egui::Key::Escape) {
                self.choose_tool_mode(crate::config::AssistantToolMode::Ask);
                return KeyDisposition::Consumed;
            }
            return KeyDisposition::Passthrough;
        }
        if let Some(pi) = &self.pi {
            if !pi.dialogs.is_empty() {
                if input.key_pressed(egui::Key::Escape) {
                    // Esc leaves an approval pending (stint 2038's keys); it cancels a question.
                    if !pi.dialogs.front().is_some_and(pi_ui::Dialog::is_approval) {
                        self.answer_pi_dialog(pi_events::DialogAnswer::Cancel);
                    }
                    return KeyDisposition::Consumed;
                }
                return KeyDisposition::Passthrough;
            }
            if input.key_pressed(egui::Key::Escape) && self.model.streaming.in_flight {
                self.abort_pi();
                return KeyDisposition::Consumed;
            }
        }
        // The model/agent picker and permissions manager own Escape while
        // open: this runs before `poll_actions`, which binds plain Escape to
        // `CloseView` when the assistant's plugin surface is focused
        // (`src/host/keys.rs` `ViewActive` context). Without claiming it here
        // first, Escape falls through and destroys the pane instead of just
        // closing the overlay — the same precedent `dispatch_plugin_key_events`
        // already documents for file-browser search-mode Escape. Returning
        // `Passthrough` for every other key (including ArrowUp) leaves them
        // in the frame's input buffer for `render.rs`'s `handle_overlay_keys`
        // to consume during the render pass — `Consumed` here would make
        // `dispatch_plugin_key_events` strip ArrowUp out of the buffer too
        // (it claims Escape *and* ArrowUp together on any `Consumed`
        // disposition), starving the overlay's own up-navigation.
        if self.model.overlay_active() {
            if input.key_pressed(egui::Key::Escape) {
                self.model.cancel_overlay();
                return KeyDisposition::Consumed;
            }
            return KeyDisposition::Passthrough;
        }
        // The permission sheet also owns Escape while open — same rationale
        // as the overlay case above: resolve it as a deny here so `Escape`
        // never falls through to `CloseView`, and leave Tab/arrows/Enter in
        // the buffer for `render.rs`'s `handle_permission_keys` to consume.
        if self.model.pending_permission.is_some() {
            if input.key_pressed(egui::Key::Escape) {
                self.resolve_permission_decided(PermissionChoice::Deny, None);
                return KeyDisposition::Consumed;
            }
            return KeyDisposition::Passthrough;
        }
        if input.key_pressed(egui::Key::Escape) && self.model.streaming.in_flight {
            self.interrupt_in_flight_turn();
            return KeyDisposition::Consumed;
        }
        if !input.modifiers().any()
            && input.key_pressed(egui::Key::ArrowUp)
            && self.model.recall_previous_user_message()
        {
            return KeyDisposition::Consumed;
        }
        KeyDisposition::Passthrough
    }

    fn rename_seed(&self) -> Option<String> {
        self.model.session_name.clone()
    }

    fn on_pane_renamed(&mut self, name: &str) {
        log::info!(
            "assistant[{}]: pane renamed to '{name}'",
            self.model.conversation_id
        );
        self.model.set_session_name(name);
        self.session_write();
    }

    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
    ) {
        self.pump_turn_io();
        let now = std::time::Instant::now();
        if self.model.pending_permission.is_some() {
            let key = crate::broker::consent::consent_request_key(&self.permission_sheet_target());
            self.permission_guard.present(key, ui.ctx().cumulative_pass_nr(), now);
            if !self.permission_guard.input(now, false).armed {
                ui.ctx().request_repaint_after(self.permission_guard.remaining(now));
            }
        }
        if matches!(self.model.overlay, AssistantOverlay::PermissionsManager { .. }) {
            self.permissions_manager_guard.present(
                crate::broker::consent::consent_request_key("permissions-manager"),
                ui.ctx().cumulative_pass_nr(),
                now,
            );
        }
        // Active panes do not receive `background_tick`; defer until after
        // this frame draws the status row, then compact before the next frame.
        let compact_visible_this_frame = self.compact_pending;
        let event = AssistantRenderer::draw(
            ui,
            &mut self.model,
            &mut self.commonmark_cache,
            &mut self.markdown_text_cache,
            ctx.colors,
            ctx.pane_id,
            self.pi.as_ref().map(pi_runtime::PiSession::tool_mode),
        );
        if self.draw_context_consent(ui, ctx) {
            return;
        }
        if self.pi.is_some() && self.draw_trust_offer(ui, ctx) {
            return;
        }
        if self.pi.as_ref().is_some_and(|pi| !pi.dialogs.is_empty()) {
            self.draw_pi_prompt(ui, ctx);
            return;
        }
        match event {
            Some(ComposerEvent::Submit) => {
                if !self.pi_session_command_pending() {
                    let effects = self.model.submit();
                    self.execute_effects(effects);
                }
            }
            Some(ComposerEvent::Permission(choice)) => {
                self.permission_click(choice, ctx.synthetic_input)
            }
            // An injected click cannot relax the tool prompts.
            Some(ComposerEvent::ToolMode(mode)) if ctx.synthetic_input => {
                log::warn!("assistant_pi: refused a synthetic tool mode change to {mode:?}");
            }
            Some(ComposerEvent::ToolMode(mode)) => self.choose_tool_mode(mode),
            Some(ComposerEvent::ReviewPermissions) => {
                log::info!("assistant: review permissions opens the permissions pane");
                self.pending_commands.push(ViewCommand::SpawnView {
                    type_id: "permissions".to_string(),
                    layout: Some("split_v".to_string()),
                    args: Vec::new(),
                    emitter: None,
                });
            }
            Some(ComposerEvent::OverlayConfirm) => {
                let evidence = matches!(
                    self.model.overlay,
                    AssistantOverlay::PermissionsManager { .. }
                )
                .then(|| {
                    self.permissions_manager_guard.witness(crate::broker::consent::ConsentDecision {
                        displayed: crate::broker::consent::consent_request_key(
                            "permissions-manager",
                        ),
                        target: "permissions-manager",
                        choice: "apply",
                        refuses: false,
                        now,
                        synthetic: ctx.synthetic_input,
                    })
                })
                .and_then(|witnessed| {
                    witnessed
                        .inspect_err(|error| {
                            log::info!("assistant: permissions manager apply: {error}")
                        })
                        .ok()
                });
                self.confirm_overlay(evidence);
            }
            None => {}
        }
        if compact_visible_this_frame && self.run_pending_compaction() {
            ui.ctx().request_repaint();
        }
        if self.model.streaming.in_flight || self.isolated_reply_pending() || self.compact_pending {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::gate::TestGrantSeed;
    use crate::plexi_ai::broker::AiBrokerResponse;

    #[test]
    fn turn_prompt_grounds_on_this_turns_tool_results() {
        let mut system = String::from("agent");
        push_grounding(&mut system);
        assert!(system.contains("host.introspect"), "{system}");
        assert!(system.contains("this turn"), "{system}");
        assert!(system.contains("not sure"), "{system}");
        assert!(!system.contains("host.help"), "{system}");
        assert!(!system.contains("gear"), "{system}");
        assert!(!system.contains("Cmd+Shift+P"), "{system}");
        assert!(
            !system.contains("plexi permissions list"),
            "the prompt must not pre-seed commands: {system}"
        );
    }

    /// A `ScopeOrigin` for a tool provider pane in `context_id` — stint 0724
    /// Phase C. Every field but `context_id`/`pane_id` is a deterministic
    /// placeholder never inspected by `evaluate_reach`. `test_app` always
    /// constructs its `AssistantView` with `context_id = 1` (see `test_app`
    /// below), so registering a provider with `context_id = 1` is what makes
    /// it reachable from the assistant under test.
    fn test_scope_origin(context_id: u64, pane_id: u64) -> crate::host::scope::ScopeOrigin {
        crate::host::scope::ScopeOrigin {
            context_id,
            context_root: PathBuf::from(format!("/test-ctx-root-{context_id}")),
            window_id: context_id,
            pane_id,
            plugin_id: None,
        }
    }

    /// Scripted test broker.
    struct MockBroker {
        /// Canned reply text. If None, simulates an error turn.
        reply: Option<String>,
    }

    #[derive(Default)]
    struct CapturingBroker {
        seen: Mutex<Vec<AiBrokerRequest>>,
    }

    impl AiBroker for CapturingBroker {
        fn dispatch(
            &self,
            request: AiBrokerRequest,
            _on_delta: &mut dyn FnMut(TurnDelta<'_>),
        ) -> AiBrokerResponse {
            self.seen.lock().unwrap().push(request);
            AiBrokerResponse::ok("ok".to_string(), 0, 0)
        }
    }

    impl MockBroker {
        fn ok(reply: impl Into<String>) -> Arc<Self> {
            Arc::new(Self {
                reply: Some(reply.into()),
            })
        }
        fn error() -> Arc<Self> {
            Arc::new(Self { reply: None })
        }
    }

    impl AiBroker for MockBroker {
        fn dispatch(
            &self,
            _request: AiBrokerRequest,
            on_delta: &mut dyn FnMut(TurnDelta<'_>),
        ) -> AiBrokerResponse {
            match &self.reply {
                Some(text) => {
                    on_delta(TurnDelta::Reasoning("pondering"));
                    for chunk in text.split_inclusive(' ') {
                        on_delta(TurnDelta::Text(chunk));
                    }
                    AiBrokerResponse::ok(text.clone(), 1, 1)
                }
                None => AiBrokerResponse {
                    content: None,
                    error: Some("mock_error: simulated broker failure".to_string()),
                    tokens_in: 0,
                    tokens_out: 0,
                },
            }
        }
    }

    /// Assistant whose grants + audit live in the (temp) workspace dir.
    fn test_app(ws: &Path) -> AssistantView {
        let mut app = AssistantView::new(ws.to_path_buf(), MockBroker::ok("echo: ok"), ws, 1);
        app.agent_entries = test_agent_entries;
        app
    }

    /// Pi entries `deep`, `default` and `quick`, plus a `claude` command entry.
    fn test_agent_entries(_root: &Path) -> crate::config::AgentEntries {
        let pi = |name: &str, model: &str| {
            format!("[agents.{name}]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"{model}\"\nthinking = \"low\"\n")
        };
        crate::config::AgentEntries::from_toml(&format!(
            "{}{}{}[agents.claude]\ncommand = \"claude\"\n",
            pi("default", "test/default"),
            pi("deep", "test/deep"),
            pi("quick", "test/quick"),
        ))
    }

    include!("turn_lifecycle_tests.rs");

    /// Like `test_app` but with an explicit `context_id`. The global tool
    /// registry (`plexi_ai::tool_dispatch`) is a process-wide singleton, so
    /// any test that registers a connector-tool provider must give its
    /// assistant a `context_id` distinct from every other such test —
    /// `cargo test`'s parallel runner means two tests both anchored at
    /// `test_app`'s fixed `context_id = 1` would make each other's
    /// same-named tools ("gated.tool", "csv.read_range", ...) mutually
    /// visible, tripping the same-name-conflict withholding
    /// (`snapshot_for_caller`) and hanging the test waiting for a permission
    /// sheet that never appears because the tool got withheld. Pass a value
    /// unique to the test (its own pane id is a convenient, already-unique
    /// choice).
    fn test_plugin_with_context(ws: &Path, context_id: u64) -> AssistantView {
        AssistantView::new(ws.to_path_buf(), MockBroker::ok("echo: ok"), ws, context_id)
    }

    fn wait_for_turn(app: &mut AssistantView) {
        let start = std::time::Instant::now();
        while app.model.streaming.in_flight {
            app.pump_turn_io();
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "turn never completed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Regression for the 0422 gate-fix follow-up: a tester's real build
    /// prompt scored 2/6 = 0.33 word-overlap against the plugin-build skill's
    /// own description, so the general `matching_enabled` matcher silently
    /// missed it — the skill never loaded, so neither the SDK reference nor
    /// the raised tool-call cap ever activated (log showed a plain 30-cap
    /// stop and terminal exploration of `plexi_sdk`). The plugin-build fallback
    /// (`SkillRegistry::plugin_build_fallback`) must catch this end-to-end.
    #[test]
    fn plugin_build_prompt_missed_by_general_matcher_still_gets_sdk_context_and_raised_cap() {
        let ws = tempfile::tempdir().unwrap();
        let broker = Arc::new(CapturingBroker::default());
        let mut app = AssistantView::new(ws.path().to_path_buf(), broker.clone(), ws.path(), 1);

        app.model.composer =
            "Build me a tiny counter plugin with plus and minus buttons".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        wait_for_turn(&mut app);

        let seen = broker.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "turn must have dispatched exactly once");
        assert!(
            seen[0]
                .system
                .contains("Generated by tools/gen_sdk_docs.py"),
            "SDK reference must be injected for this build prompt"
        );
        assert_eq!(
            seen[0].max_tool_iterations,
            Some(60),
            "plugin-build turns must get the raised tool-call cap, not the 30-call default"
        );
    }

    /// Stint 0380: `/context` and friends land in the next turn's history as
    /// labelled command output, while user-only rows (`/help`, `/thoughts`,
    /// `/export`) never reach the model.
    #[test]
    fn shared_slash_command_output_reaches_the_model_and_local_output_does_not() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());

        app.model.composer = "/context".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        app.model.composer = "/help".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        assert!(
            app.model
                .turns
                .iter()
                .any(|t| t.role == TurnRole::Command && t.text.contains("Assistant context:")),
            "/context output must be a shared command row: {:?}",
            app.model.turns
        );
        assert!(
            app.model
                .turns
                .iter()
                .any(|t| t.role == TurnRole::Local && t.text.contains("Built-in commands")),
            "/help output must be a user-only row: {:?}",
            app.model.turns
        );

        let history = app.history_messages();
        let shared = history
            .iter()
            .find(|m| m.content.contains("Assistant context:"))
            .expect("shared command output must reach the model");
        assert_eq!(
            shared.role, "user",
            "command output is context handed to the model, not something it said"
        );
        assert!(
            shared.content.starts_with("Output of a slash command"),
            "command output must be labelled as such: {}",
            shared.content
        );
        assert!(
            !history
                .iter()
                .any(|m| m.content.contains("Built-in commands")),
            "user-only command output must never reach the model: {history:?}"
        );

        app.model.turns.push(model::Turn::now(
            TurnRole::Assistant,
            "I can see the context output.",
        ));
        let after_reply = app.history_messages();
        assert_eq!(
            after_reply
                .iter()
                .filter(|m| m.content.contains("Assistant context:"))
                .count(),
            0,
            "command output is next-turn context and must not grow every later request"
        );

        app.model
            .push_command_output("Assistant context: refreshed");
        let refreshed = app.history_messages();
        assert_eq!(
            refreshed
                .iter()
                .filter(|m| m.content.contains("Assistant context:"))
                .count(),
            1,
            "a new command row must be injected exactly once, not duplicated"
        );
    }

    #[test]
    fn full_turn_streams_deltas_and_persists() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        let conversation_id = app.model.conversation_id.clone();

        app.model.composer = "hello".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        wait_for_turn(&mut app);

        assert_eq!(app.model.turns.len(), 2);
        assert_eq!(app.model.turns[1].role, TurnRole::Assistant);
        assert_eq!(app.model.turns[1].text, "echo: ok");

        // Close-and-reopen resumes the same conversation from disk.
        drop(app);
        let reopened = test_app(ws.path());
        assert_eq!(reopened.model.conversation_id, conversation_id);
        assert_eq!(reopened.model.turns.len(), 2);
        assert_eq!(reopened.model.turns[1].text, "echo: ok");
    }

    #[test]
    fn scoped_and_session_entries_route_the_active_agent() {
        let ws = tempfile::tempdir().unwrap();
        let assistant_settings_dir = ws
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("agents");
        std::fs::create_dir_all(&assistant_settings_dir).unwrap();
        let agent_dir = ws.path().join("agents").join("writer");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("AGENT.md"), "Writer system prompt").unwrap();
        std::fs::write(
            agent_dir.join("settings.toml"),
            r#"
[agent]
id = "writer"
display_name = "Writer"
agent = "quick"
effort = "medium"
[permissions]
default_posture = "ask"
[tools]
enabled = ["allowed.tool"]
"#,
        )
        .unwrap();
        let broker = Arc::new(CapturingBroker::default());
        let mut app = AssistantView::new(ws.path().to_path_buf(), broker.clone(), ws.path(), 9199);
        app.agent_entries = test_agent_entries;
        register_echo_provider(9199, &["allowed.tool", "denied.tool"], 9199);

        let turn = |app: &mut AssistantView, text: &str| {
            app.model.composer = text.to_string();
            let effects = app.model.submit();
            app.execute_effects(effects);
        };
        turn(&mut app, "/agent writer");
        turn(&mut app, "hello");
        wait_for_turn(&mut app);
        std::fs::write(
            assistant_settings_dir.join("settings.toml"),
            "[model]\nagent = \"deep\"\n",
        )
        .unwrap();
        app.reload_settings();
        turn(&mut app, "hello again");
        wait_for_turn(&mut app);
        turn(&mut app, "/model default");
        turn(&mut app, "and again");
        wait_for_turn(&mut app);

        let seen = broker.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(
            seen[0].system,
            format!(
                "Writer system prompt\n\n{GROUNDING_RULE}\n\nCompaction status: No compaction is running."
            )
        );
        assert_eq!(
            seen[0].agent.as_deref(),
            Some("quick"),
            "the agent's own entry"
        );
        assert_eq!(
            seen[1].agent.as_deref(),
            Some("deep"),
            "a settings scope wins"
        );
        assert_eq!(
            seen[2].agent.as_deref(),
            Some("default"),
            "the session wins"
        );
        assert_eq!(seen[1].reasoning_effort, Some(ReasoningEffort::Medium));
        let tool_names = seen[1]
            .tool_dispatcher
            .as_ref()
            .unwrap()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        assert!(tool_names.contains(&"allowed.tool".to_string()));
        assert!(!tool_names.contains(&"denied.tool".to_string()));
        tool_dispatch::unregister(9199);
    }

    #[test]
    fn create_and_edit_agent_are_file_backed_and_builtin_is_read_only() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        app.cmd_create_agent("writer");
        let dir = ws.path().join(".plexi/agents").join("writer");
        assert!(dir.join("AGENT.md").is_file());
        assert!(dir.join("settings.toml").is_file());
        app.cmd_edit_agent("writer");
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains(&dir.display().to_string()));
        app.cmd_edit_agent("default");
        assert_eq!(app.model.turns.last().unwrap().role, TurnRole::Error);
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("cannot be edited"));
    }

    #[test]
    fn create_agent_refuses_to_overwrite_partial_definition() {
        let ws = tempfile::tempdir().unwrap();
        let dir = ws.path().join(".plexi/agents").join("writer");
        std::fs::create_dir_all(&dir).unwrap();
        let prompt_path = dir.join("AGENT.md");
        std::fs::write(&prompt_path, "Keep this prompt.\n").unwrap();
        let mut app = test_app(ws.path());

        app.cmd_create_agent("writer");

        assert_eq!(
            std::fs::read_to_string(prompt_path).unwrap(),
            "Keep this prompt.\n"
        );
        assert!(!dir.join("settings.toml").exists());
        assert_eq!(app.model.turns.last().unwrap().role, TurnRole::Error);
    }

    #[test]
    fn named_agent_connector_permissions_use_agent_identity_and_scope() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        app.cmd_create_agent("writer");
        app.cmd_switch_agent("writer");
        app.record_connector_grant(
            TargetType::PluginConnector,
            "app.docs.write",
            GrantDuration::Session,
            GrantSource::Session,
        );

        {
            let store = app.grants();
            let record = store.records().last().unwrap();
            assert_eq!(record.actor.id(), "writer");
            assert_eq!(record.actor_scope, ActorScope::Workspace);
        }
        let tool = AiTool {
            name: "docs.write".to_string(),
            description: "write docs".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: None,
            read_only: false,
        };
        // A name-only session row is not an authorization. The actor and
        // scope are recorded; the call still has to match an exact binding.
        assert_eq!(app.tool_decision(&tool), Decision::Ask);
    }

    #[test]
    fn agent_commands_expose_shadowed_definition_summaries() {
        let ws = tempfile::tempdir().unwrap();
        let write_agent = |dir: PathBuf, name: &str, description: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("AGENT.md"), format!("{name} prompt")).unwrap();
            std::fs::write(
                dir.join("settings.toml"),
                format!(
                    "[agent]\nid = \"writer\"\ndisplay_name = \"{name}\"\ndescription = \"{description}\"\n\n[permissions]\ndefault_posture = \"ask\"\n"
                ),
            )
            .unwrap();
        };
        write_agent(ws.path().join("agents/writer"), "User Writer", "user copy");
        write_agent(
            ws.path()
                .join(crate::config::workspace_channel_dir())
                .join("agents/writer"),
            "Workspace Writer",
            "workspace copy",
        );
        let mut app = test_app(ws.path());

        app.cmd_list_agents();
        let list = &app.model.turns.last().unwrap().text;
        assert!(list.contains("1 shadowed: user"), "{list}");
        app.cmd_inspect_agent("writer");
        let inspect = &app.model.turns.last().unwrap().text;
        assert!(inspect.contains("Workspace Writer"), "{inspect}");
        assert!(inspect.contains("User Writer [user]"), "{inspect}");
        assert!(inspect.contains("description=user copy"), "{inspect}");
    }

    /// Only the built-in `default` slot is the Assistant's own persona.
    #[test]
    fn a_builtin_agent_other_than_default_answers_in_its_own_persona() {
        let ws = tempfile::tempdir().unwrap();
        let broker = Arc::new(CapturingBroker::default());
        let mut app = AssistantView::new(ws.path().to_path_buf(), broker.clone(), ws.path(), 9198);
        for prompt in ["hello", "/agent plugin-builder", "hello again"] {
            app.model.composer = prompt.to_string();
            let effects = app.model.submit();
            app.execute_effects(effects);
            wait_for_turn(&mut app);
        }

        let seen = broker.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].system.starts_with(ASSISTANT_AGENT_PROMPT));
        assert!(seen[1]
            .system
            .starts_with(crate::agent::PLUGIN_BUILDER_AGENT_PERSONA));
    }

    #[test]
    fn connector_tools_are_visible_without_a_grant_whatever_their_label() {
        let ws = tempfile::tempdir().unwrap();
        let app = test_plugin_with_context(ws.path(), 9200);
        let (tx, _rx) = std::sync::mpsc::channel();
        let ro_tool = plexi_protocol::AiTool {
            name: "csv.read_range".to_string(),
            description: "read cells".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(2_000),
            read_only: true,
        };
        let rw_tool = plexi_protocol::AiTool {
            name: "csv.write_cell".to_string(),
            description: "write a cell".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: Some(2_000),
            read_only: false,
        };
        tool_dispatch::register(
            9200,
            tool_dispatch::ViewInstanceKey::detached(),
            "csv".to_string(),
            vec![ro_tool, rw_tool],
            PluginEventSender::Channel(tx),
            test_scope_origin(9200, 9200),
        );
        // No grants seeded: both stay visible and ask-gated. The plugin's
        // read_only label is not an authorization (stint 1349).
        let dispatcher = app.gated_dispatcher();
        let mut visible: Vec<String> = dispatcher.all_tools().into_iter().map(|t| t.name).collect();
        visible.sort();
        assert!(
            visible.contains(&"csv.read_range".to_string()),
            "read_only-labelled tool must be visible (ask-gated) without a grant: {visible:?}"
        );
        assert!(
            visible.contains(&"csv.write_cell".to_string()),
            "mutating tool must be visible (ask-gated by default): {visible:?}"
        );
        tool_dispatch::unregister(9200);
    }

    #[test]
    fn deny_grant_withholds_read_only_tool() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9205);
        let (tx, _rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            9205,
            tool_dispatch::ViewInstanceKey::detached(),
            "csv".to_string(),
            vec![plexi_protocol::AiTool {
                name: "csv.read_range".to_string(),
                description: "read cells".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: None,
                read_only: true,
            }],
            PluginEventSender::Channel(tx),
            test_scope_origin(9205, 9205),
        );
        // Explicit deny must still win even though the tool is read-only.
        seed_grant(&mut app, "app.csv.read_range", Decision::Deny);

        let dispatcher = app.gated_dispatcher();
        let visible: Vec<String> = dispatcher.all_tools().into_iter().map(|t| t.name).collect();
        assert!(
            !visible.contains(&"csv.read_range".to_string()),
            "explicit deny must withhold a read-only tool: {visible:?}"
        );
        tool_dispatch::unregister(9205);
    }

    #[test]
    fn resolved_settings_deny_is_enforced_by_the_permission_broker() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            settings_path,
            "[permissions]\ndeny = [\"app.csv.read_range\"]\n",
        )
        .unwrap();
        let app = test_plugin_with_context(ws.path(), 9206);
        let (tx, _rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            9206,
            tool_dispatch::ViewInstanceKey::detached(),
            "csv".to_string(),
            vec![plexi_protocol::AiTool {
                name: "csv.read_range".to_string(),
                description: "read cells".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: None,
                read_only: true,
            }],
            PluginEventSender::Channel(tx),
            test_scope_origin(9206, 9206),
        );

        let visible: Vec<String> = app
            .gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect();

        assert!(!visible.contains(&"csv.read_range".to_string()));
        tool_dispatch::unregister(9206);
    }

    #[test]
    fn plan_posture_hides_plugin_connectors_despite_allow_grant_but_keeps_host_reads() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(settings_path, "[permissions]\ndefault_posture = \"plan\"\n").unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9207);
        let (tx, _rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            9207,
            tool_dispatch::ViewInstanceKey::detached(),
            "csv".to_string(),
            vec![
                plexi_protocol::AiTool {
                    name: "csv.read_range".to_string(),
                    description: "read cells".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    timeout_ms: None,
                    read_only: true,
                },
                plexi_protocol::AiTool {
                    name: "csv.write_cell".to_string(),
                    description: "write a cell".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    timeout_ms: None,
                    read_only: false,
                },
            ],
            PluginEventSender::Channel(tx),
            test_scope_origin(9207, 9207),
        );
        seed_grant(&mut app, "app.csv.write_cell", Decision::Allow);
        seed_grant(&mut app, "app.csv.read_range", Decision::Allow);

        let visible: HashSet<String> = app
            .gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect();

        // A plugin's read_only label is its own claim (stint 1349): Plan
        // withholds both plugin tools. Host-authored read tools stay.
        assert!(!visible.contains("csv.read_range"));
        assert!(!visible.contains("csv.write_cell"));
        assert!(visible.contains(HOST_TOOL_PANES_LIST));
        assert!(!visible.contains(HOST_TOOL_PANES_CLOSE));
        assert!(!visible.contains(HOST_TOOL_APPS_OPEN));
        tool_dispatch::unregister(9207);
    }

    #[test]
    fn enabled_tool_filter_applies_to_native_host_tools() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(settings_path, "[tools]\nenabled = [\"host.panes.list\"]\n").unwrap();
        let app = test_app(ws.path());

        let visible = app
            .gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<HashSet<_>>();

        assert!(visible.contains(HOST_TOOL_PANES_LIST));
        assert!(!visible.contains(HOST_TOOL_PANES_CLOSE));
        assert!(!visible.contains(HOST_TOOL_APPS_OPEN));
    }

    #[test]
    fn apps_command_lists_running_plugin_connectors() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9201);
        let (tx, _rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            9201,
            tool_dispatch::ViewInstanceKey::detached(),
            "csv".to_string(),
            vec![
                plexi_protocol::AiTool {
                    name: "csv.read_range".to_string(),
                    description: "read cells".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    timeout_ms: None,
                    read_only: true,
                },
                plexi_protocol::AiTool {
                    name: "csv.write_cell".to_string(),
                    description: "write a cell".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    timeout_ms: None,
                    read_only: false,
                },
            ],
            PluginEventSender::Channel(tx),
            test_scope_origin(9201, 9201),
        );
        app.model.composer = "/plugins".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        let last = app.model.turns.last().expect("a turn must be added");
        assert!(
            last.text.contains("csv"),
            "/plugins output must name the 'csv' plugin: {}",
            last.text
        );
        assert!(
            last.text.contains("csv.read_range"),
            "/plugins output must list csv.read_range: {}",
            last.text
        );
        assert!(
            last.text.contains("read"),
            "/plugins output must label read-only tools: {}",
            last.text
        );
        tool_dispatch::unregister(9201);
    }

    #[test]
    fn clear_keeps_prior_transcript_resumable_on_disk() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        let first_id = app.model.conversation_id.clone();

        app.model.composer = "first question".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        wait_for_turn(&mut app);

        app.model.composer = "/clear".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let second_id = app.model.conversation_id.clone();
        assert_ne!(second_id, first_id);

        // The prior conversation is still fully on disk.
        let prior = app.store.load_turns(&first_id);
        assert_eq!(prior.len(), 2);
        // The new conversation is the persisted active one.
        assert_eq!(
            app.store.active_conversation().as_deref(),
            Some(second_id.as_str())
        );
    }

    #[test]
    fn resume_history_rewind_compact_and_export_are_observable() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        let first_id = app.model.conversation_id.clone();
        for index in 0..4 {
            let question = if index == 0 {
                format!("beginning-intent {} ending-intent", "q".repeat(2_000))
            } else {
                format!("question {index}")
            };
            app.model
                .turns
                .push(model::Turn::now(TurnRole::User, question));
            app.model.turns.push(model::Turn::now(
                TurnRole::Assistant,
                format!("answer {index}"),
            ));
        }
        app.session_write();

        app.model.composer = "/new second".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let second_id = app.model.conversation_id.clone();

        app.model.composer = "/resume".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(app.model.turns.last().unwrap().text.contains(&first_id));
        assert!(app.model.turns.last().unwrap().text.contains(&second_id));

        app.model.composer = format!("/resume {first_id}");
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert_eq!(app.model.conversation_id, first_id);
        assert!(app.model.turns.last().unwrap().text.contains("Resumed"));

        let pre_compaction = app.model.turns.clone();
        let pre_compaction_chars = pre_compaction
            .iter()
            .map(|turn| turn.text.chars().count())
            .sum::<usize>();
        app.model.composer = "/compact".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        View::background_tick(&mut app);
        assert!(app.model.turns[0].text.contains("Compacted context"));
        assert!(app.model.turns[0].text.contains("beginning-intent"));
        assert!(app.model.turns[0].text.contains("ending-intent"));
        assert!(app.model.turns[0].text.contains("chars omitted"));
        let history = app.store.load_history(&first_id).unwrap();
        assert_eq!(history.compactions.len(), 1);
        let raw = app
            .store
            .load_checkpoint(&first_id, &history.compactions[0].checkpoint_id)
            .unwrap();
        assert_eq!(raw, pre_compaction, "raw checkpoint is exact");
        let compacted_chars = app
            .model
            .turns
            .iter()
            .map(|turn| turn.text.chars().count())
            .sum::<usize>();
        assert!(
            compacted_chars < pre_compaction_chars / 2,
            "active context must be materially smaller"
        );

        app.model.composer = "/rewind turn:2".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert_eq!(app.model.turns.len(), 3, "two turns plus rewind notice");
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("Files and plugins were untouched"));

        app.model.composer = "/history".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let history_row = app.model.turns.last().unwrap();
        assert!(history_row.text.contains("checkpoint:"));
        assert!(history_row.text.contains("compaction"));

        app.model.composer = "/export".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let export_row = app.model.turns.last().unwrap();
        assert!(export_row.text.contains("/exports/"));
    }

    #[test]
    fn restart_marks_persisted_in_flight_turn_interrupted() {
        let ws = tempfile::tempdir().unwrap();
        let id = {
            let mut app = test_app(ws.path());
            app.model.streaming.in_flight = true;
            app.session_write();
            app.model.conversation_id.clone()
        };

        let reopened = test_app(ws.path());
        assert_eq!(reopened.model.conversation_id, id);
        assert!(reopened
            .model
            .turns
            .iter()
            .any(|turn| turn.text.contains("was interrupted")));
        assert_eq!(
            reopened
                .store
                .load_history(&id)
                .unwrap()
                .interruptions
                .len(),
            1
        );
    }

    /// The Tool row role renders through the same Turn shape (Phase 2 seam).
    #[test]
    fn store_api_uses_model_turn_type() {
        let turn = crate::assistant::model::Turn::now(TurnRole::Tool, "tool output");
        assert_eq!(turn.role, TurnRole::Tool);
    }

    // ── Phase 2: connector gating + permission round trips ────────────────────

    use super::model::ToolStatus;
    use crate::plexi_ai::tool_dispatch::{self, PluginEventSender, ToolCallResult};

    /// Register tools in the global registry with a responder thread that
    /// answers every `ToolCall` event with `{"ok": true}`. `context_id` must
    /// match the assistant under test's own context (`test_app` always uses
    /// `1`) for the provider to be reachable.
    fn register_echo_provider(pane_id: u64, tool_names: &[&str], context_id: u64) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tools = tool_names
            .iter()
            .map(|n| plexi_protocol::AiTool {
                name: n.to_string(),
                description: format!("test tool {n}"),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(2_000),
                read_only: false,
            })
            .collect();
        tool_dispatch::register(
            pane_id,
            tool_dispatch::ViewInstanceKey::detached(),
            "test-app".to_string(),
            tools,
            PluginEventSender::Channel(tx),
            test_scope_origin(context_id, pane_id),
        );
        std::thread::spawn(move || {
            while let Ok(item) = rx.recv() {
                let json = item;
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&json) else {
                    continue;
                };
                if value.get("type").and_then(|t| t.as_str()) != Some("tool_call") {
                    continue;
                }
                if let Some(call_id) = value.get("call_id").and_then(|c| c.as_str()) {
                    tool_dispatch::resolve_pending(call_id, ToolCallResult::ok("{\"ok\": true}"));
                }
            }
        });
    }

    /// Persist a grant for the active connector agent directly into the store.
    fn seed_grant(app: &mut AssistantView, target: &str, decision: Decision) {
        let (actor_id, actor_scope) = app.connector_actor();
        let workspace_root = app
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| app.workspace_root.clone());
        app.monitor.seed_grants_for_test(
            [GrantRecord {
                actor: crate::broker::principal::Principal::agent(actor_id).unwrap().into(),
                actor_scope,
                workspace_root: Some(workspace_root),
                target_type: TargetType::PluginConnector,
                target_id: target.to_string(),
                resource_scope: ResourceScope::Workspace,
                resource_id: None,
                decision,
                duration: GrantDuration::Always,
                source: GrantSource::User,
                created_at: 0,
                expires_at: None,
                ..GrantRecord::unbound()
            }],
            TestGrantSeed::Live,
        );
    }

    fn pump_until(app: &mut AssistantView, what: &str, cond: impl Fn(&AssistantView) -> bool) {
        let start = std::time::Instant::now();
        while !cond(app) {
            app.pump_turn_io();
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "timeout waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Dispatch `tool` on a worker thread (the gate blocks there, never on
    /// the test thread). Returns the result receiver.
    fn dispatch_on_worker(dispatcher: Arc<ToolDispatcher>, tool: &str) -> Receiver<ToolCallResult> {
        dispatch_on_worker_with_input(dispatcher, tool, "{\"x\": 1}")
    }

    fn dispatch_on_worker_with_input(
        dispatcher: Arc<ToolDispatcher>,
        tool: &str,
        input_json: &str,
    ) -> Receiver<ToolCallResult> {
        let (tx, rx) = std::sync::mpsc::channel();
        let tool = tool.to_string();
        let input_json = input_json.to_string();
        let call_id = format!("call-{}", uuid::Uuid::new_v4());
        std::thread::spawn(move || {
            let result = dispatcher.dispatch_call(call_id, &tool, input_json);
            let _ = tx.send(result);
        });
        rx
    }

    #[test]
    fn connector_filtering_denied_invisible_ask_and_allow_visible() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9100);
        register_echo_provider(9100, &["t_allow", "t_ask", "t_deny"], 9100);
        seed_grant(&mut app, "app.t_allow", Decision::Allow);
        seed_grant(&mut app, "app.t_deny", Decision::Deny);
        // t_ask has no grant → default Ask.

        let dispatcher = app.gated_dispatcher();
        let mut visible: Vec<String> = dispatcher.all_tools().into_iter().map(|t| t.name).collect();
        visible.sort();
        let connectors = visible
            .iter()
            .filter(|name| name.starts_with("t_"))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            connectors,
            vec!["t_allow", "t_ask"],
            "denied connector must be invisible"
        );
        assert!(visible.iter().any(|name| name == HOST_TOOL_PANES_LIST));
        assert!(visible.iter().any(|name| name == HOST_TOOL_SUBSCRIBE));

        // Denied tool is also uninvocable.
        let result = dispatcher.dispatch_call("c-deny".to_string(), "t_deny", "{}".to_string());
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("tool_not_found"),
            "denied tool must be uninvocable: {:?}",
            result.error
        );

        tool_dispatch::unregister(9100);
    }

    fn register_echo_provider_ro(pane_id: u64, name: &str, context_id: u64, read_only: bool) {
        let (tx, rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            pane_id,
            tool_dispatch::ViewInstanceKey::detached(),
            "test-app".to_string(),
            vec![plexi_protocol::AiTool {
                name: name.to_string(),
                description: "probe".to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(2_000),
                read_only,
            }],
            PluginEventSender::Channel(tx),
            test_scope_origin(context_id, pane_id),
        );
        std::thread::spawn(move || {
            while let Ok(json) = rx.recv() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&json) else {
                    continue;
                };
                if let Some(call_id) = value.get("call_id").and_then(|c| c.as_str()) {
                    tool_dispatch::resolve_pending(call_id, ToolCallResult::ok("{\"ok\": true}"));
                }
            }
        });
    }

    /// Record a real allow-always grant for `tool` the way a user does: the
    /// call asks, the sheet is answered Allow always, and the call runs.
    fn grant_through_sheet(app: &mut AssistantView, tool: &str) {
        let rx = dispatch_on_worker(Arc::new(app.gated_dispatcher()), tool);
        pump_until(app, "permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        app.resolve_permission(PermissionChoice::AllowAlways);
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("granted call completes");
        assert!(result.error.is_none(), "granted call failed: {result:?}");
    }

    /// What admission does with one plugin tool: `"ask"` when the permission
    /// sheet opens, `"ran"` when it executed, `"not_found"` when withheld.
    /// `granted` seeds an allow grant for the tool first.
    fn plugin_tool_admission(
        context_id: u64,
        plan: bool,
        read_only: bool,
        granted: bool,
    ) -> (bool, &'static str) {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), context_id);
        register_echo_provider_ro(context_id, "label.tool", context_id, read_only);
        if granted {
            grant_through_sheet(&mut app, "label.tool");
        }
        if plan {
            app.settings.permissions.posture.value = settings::AssistantPermissionPosture::Plan;
        }
        let dispatcher = Arc::new(app.gated_dispatcher());
        let visible = dispatcher
            .all_tools()
            .iter()
            .any(|t| t.name == "label.tool");
        let rx = dispatch_on_worker(dispatcher, "label.tool");
        let start = std::time::Instant::now();
        let outcome = loop {
            app.pump_turn_io();
            if app.model.pending_permission.is_some() {
                break "ask";
            }
            if let Ok(result) = rx.try_recv() {
                let Some(error) = result.error else {
                    break "ran";
                };
                assert!(
                    error.contains("tool_not_found"),
                    "unexpected result: {error}"
                );
                break "not_found";
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "neither a prompt nor a result"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        tool_dispatch::unregister(context_id);
        (visible, outcome)
    }

    /// Plan posture may read, never act. A plugin's own `read_only` label is
    /// not evidence of that, so it must not get a plugin tool past Plan.
    #[test]
    fn plan_posture_withholds_plugin_tools_whatever_their_read_only_label() {
        assert_eq!(
            plugin_tool_admission(9311, true, true, false),
            (false, "not_found")
        );
        assert_eq!(
            plugin_tool_admission(9310, true, false, false),
            (false, "not_found")
        );
    }

    /// An allow grant does not get a falsely read_only-labelled plugin tool
    /// past Plan either; outside Plan the same grant runs it.
    #[test]
    fn plan_posture_withholds_a_granted_read_only_labelled_plugin_tool() {
        assert_eq!(
            plugin_tool_admission(9312, true, true, true),
            (false, "not_found")
        );
        assert_eq!(
            plugin_tool_admission(9302, false, true, true),
            (true, "ran")
        );
    }

    /// Pins today's behaviour: outside Plan the label changes nothing, and a
    /// plugin tool with no grant asks either way.
    #[test]
    fn normal_posture_asks_for_a_plugin_tool_whatever_its_read_only_label() {
        assert_eq!(
            plugin_tool_admission(9301, false, true, false),
            (true, "ask")
        );
        assert_eq!(
            plugin_tool_admission(9300, false, false, false),
            (true, "ask")
        );
    }

    /// Host tools keep their host-authored flag in Plan: every read-only host
    /// tool stays visible and every mutating one, event tools included, is
    /// withheld.
    #[test]
    fn plan_posture_offers_exactly_the_read_only_host_tools() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9320);
        app.settings.permissions.posture.value = settings::AssistantPermissionPosture::Plan;
        let visible: HashSet<String> = app
            .gated_dispatcher()
            .all_tools()
            .into_iter()
            .map(|t| t.name)
            .collect();
        let host: Vec<AiTool> = AssistantView::host_tools()
            .into_iter()
            .chain(AssistantView::host_event_tools())
            .collect();
        assert!(host.iter().any(|t| t.read_only) && host.iter().any(|t| !t.read_only));
        for tool in host {
            assert_eq!(
                visible.contains(&tool.name),
                tool.read_only,
                "{} (read_only={}) in Plan: {visible:?}",
                tool.name,
                tool.read_only
            );
        }
    }

    #[test]
    fn ask_allow_once_runs_tool_without_persisting_a_grant() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9101);
        register_echo_provider(9101, &["gated.tool"], 9101);

        let dispatcher = Arc::new(app.gated_dispatcher());
        let result_rx = dispatch_on_worker(dispatcher, "gated.tool");

        pump_until(&mut app, "permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        assert_eq!(
            app.model.pending_permission.as_ref().unwrap().tool,
            "gated.tool"
        );
        app.resolve_permission(PermissionChoice::AllowOnce);

        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("tool call must complete");
        assert!(
            result.error.is_none(),
            "allowed call must succeed: {:?}",
            result.error
        );

        // The completed tool row lands in the transcript.
        pump_until(&mut app, "tool row", |a| {
            a.model
                .turns
                .iter()
                .any(|t| t.status == Some(ToolStatus::Succeeded))
        });
        // Allow-once is an in-memory consumed grant. It is not written to disk.
        assert!(
            app.grants()
                .records()
                .iter()
                .any(|record| { record.duration == GrantDuration::Once && record.consumed }),
            "allow-once records a consumed grant"
        );
        assert!(
            !ws.path().join("grants.toml").is_file(),
            "allow-once must not persist a grant file"
        );
        // Audit: one permission decision + one tool call.
        let events = app.audit.tail(10);
        assert_eq!(
            events.len(),
            2,
            "audit must record decision + call: {events:?}"
        );
        assert_eq!(events[0].kind, "permission_decision");
        assert_eq!(events[0].decision, "allow_once");
        assert_eq!(events[1].kind, "tool_call");
        assert_eq!(events[1].decision, "ok");

        tool_dispatch::unregister(9101);
    }

    #[test]
    fn ask_allow_always_persists_grant_and_next_call_skips_sheet() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9102);
        register_echo_provider(9102, &["gated.tool"], 9102);

        let dispatcher = Arc::new(app.gated_dispatcher());
        let result_rx = dispatch_on_worker(dispatcher, "gated.tool");
        pump_until(&mut app, "permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        app.resolve_permission(PermissionChoice::AllowAlways);
        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("tool call must complete");
        assert!(result.error.is_none());

        // Grant persisted in the store and on disk.
        {
            let store = app.grants();
            let record = store
                .records()
                .iter()
                .find(|r| r.target_id == "gated.tool" || r.target_id == "app.gated.tool")
                .expect("allow-always must persist a grant");
            assert_eq!(record.decision, Decision::Allow);
            assert_eq!(record.duration, GrantDuration::Always);
        }
        assert!(
            ws.path().join("grants.toml").is_file(),
            "grant must be saved to disk"
        );

        // Next turn's dispatcher: the tool now evaluates Allow — no sheet.
        let dispatcher2 = Arc::new(app.gated_dispatcher());
        let result_rx2 = dispatch_on_worker(dispatcher2, "gated.tool");
        let result2 = result_rx2
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("granted call must complete without a sheet");
        assert!(result2.error.is_none());
        app.pump_turn_io();
        assert!(
            app.model.pending_permission.is_none(),
            "granted tool must not show a sheet"
        );

        tool_dispatch::unregister(9102);
    }

    #[test]
    fn failed_allow_always_is_an_error_and_does_not_audit_allow_always() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9190);
        register_echo_provider(9190, &["gated.tool"], 9190);
        {
            let _hold = crate::broker::host_key::ExclusiveHostKey::acquire();
            app.monitor.seed_grants_for_test([], TestGrantSeed::Seal);
        }
        let grants_before = std::fs::read(ws.path().join("grants.toml")).unwrap();

        let dispatcher = Arc::new(app.gated_dispatcher());
        let result_rx = dispatch_on_worker(dispatcher, "gated.tool");
        pump_until(&mut app, "permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        let _unreadable =
            crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        app.resolve_permission(PermissionChoice::AllowAlways);

        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("unsaved allow must still return");
        let error = result.error.as_deref().unwrap_or("");
        assert!(
            error.contains("grant was not saved") && error.contains("not denied"),
            "{error}"
        );
        assert_ne!(result.error_code.as_deref(), Some("permission_denied"));
        let audit = std::fs::read_to_string(ws.path().join("audit.jsonl")).unwrap_or_default();
        assert!(
            !audit.contains("allow_always"),
            "a grant that was not saved must not be audited as allow_always: {audit}"
        );
        assert!(
            app.model.turns.iter().any(|turn| {
                turn.role == TurnRole::Error && turn.text.contains("grant was not saved")
            }),
            "the user must see the save error: {:?}",
            app.model.turns
        );
        assert_eq!(
            std::fs::read(ws.path().join("grants.toml")).unwrap(),
            grants_before
        );
        assert!(
            !app.monitor.host_records().pending().is_empty(),
            "the ask stays open so the user can retry"
        );

        tool_dispatch::unregister(9190);
    }

    #[test]
    fn ask_denied_by_user_returns_tool_error_not_a_crash() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9103);
        register_echo_provider(9103, &["gated.tool"], 9103);

        let dispatcher = Arc::new(app.gated_dispatcher());
        let result_rx = dispatch_on_worker(dispatcher, "gated.tool");
        pump_until(&mut app, "permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        app.resolve_permission(PermissionChoice::Deny);

        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("denied call must still return");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("permission_denied"),
            "denial must be a tool error for the model: {:?}",
            result.error
        );
        // The denial lands as a failed tool row and an audit line.
        let row = app.model.turns.last().expect("denied row must exist");
        assert_eq!(row.status, Some(ToolStatus::Failed));
        assert!(row.text.contains("denied by user"));
        let events = app.audit.tail(10);
        assert_eq!(events[0].kind, "permission_decision");
        assert_eq!(events[0].decision, "deny");
        assert!(app.grants().records().is_empty(), "deny persists nothing");

        tool_dispatch::unregister(9103);
    }

    #[test]
    fn slash_views_answer_with_info_rows() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_plugin_with_context(ws.path(), 9104);
        register_echo_provider(9104, &["view.tool"], 9104);
        seed_grant(&mut app, "app.view.tool", Decision::Allow);

        app.model.composer = "/tools".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let tools_row = &app.model.turns.last().unwrap().text;
        assert!(
            tools_row.contains("app.view.tool — ask"),
            "a name-only grant is not an authorization: {tools_row}"
        );

        // `/permissions` now opens the interactive manager, populated from the
        // grant store, instead of dumping text.
        app.model.composer = "/permissions".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let AssistantOverlay::PermissionsManager { grants, .. } = &app.model.overlay else {
            panic!("expected the permissions manager overlay to be open");
        };
        assert!(
            grants.iter().any(|g| g.target_id == "app.view.tool"),
            "seeded grant is listed: {grants:?}"
        );
        app.model.cancel_overlay();

        // `/revoke <target_id>` keeps its fast-path text behavior.
        app.model.composer = "/revoke app.view.tool".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("Revoked 1 grant(s)"));
        assert!(app.grants().records().is_empty());

        app.model.composer = "/audit".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let audit_row = &app.model.turns.last().unwrap().text;
        assert!(
            audit_row.contains("revoke"),
            "revoke must be audited: {audit_row}"
        );

        tool_dispatch::unregister(9104);
    }

    #[test]
    fn permissions_manager_set_to_block_persists_and_audits() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        seed_grant(&mut app, "app.view.tool", Decision::Allow);

        app.model.composer = "/permissions".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        // Cycle the row Allow -> Ask -> Deny, then apply.
        app.model.overlay_cycle_decision();
        app.model.overlay_cycle_decision();
        app.confirm_overlay(Some(crate::broker::consent::DecisionEvidence::for_test("permissions-manager", "apply")));

        assert!(!app.model.overlay_active());
        let store = app.grants();
        let record = store
            .records()
            .iter()
            .find(|r| r.target_id == "app.view.tool")
            .expect("grant still persisted after set-to-block");
        assert_eq!(record.decision, Decision::Deny);

        let audited = app.audit.tail(5).into_iter().any(|e| {
            e.kind == "permission_set" && e.target == "app.view.tool" && e.decision == "deny"
        });
        assert!(audited, "block change must be audited");
    }

    #[test]
    fn permissions_manager_set_to_ask_revokes_and_audits() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        seed_grant(&mut app, "app.view.tool", Decision::Allow);

        // `/revoke` (no args) opens the same manager as `/permissions`.
        app.model.composer = "/revoke".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(matches!(
            app.model.overlay,
            AssistantOverlay::PermissionsManager { .. }
        ));

        // Allow -> Ask reverts to the posture default: the record is deleted.
        app.model.overlay_cycle_decision();
        app.confirm_overlay(Some(crate::broker::consent::DecisionEvidence::for_test("permissions-manager", "apply")));

        assert!(
            app.grants().records().is_empty(),
            "set-to-ask removes the persisted grant"
        );
        let audited = app
            .audit
            .tail(5)
            .into_iter()
            .any(|e| e.kind == "revoke" && e.target == "app.view.tool");
        assert!(audited, "revert-to-ask must be audited");
    }

    fn last_error(app: &AssistantView) -> String {
        let turn = app.model.turns.last().expect("a transcript row");
        assert_eq!(turn.role, TurnRole::Error, "{:?}", turn.text);
        turn.text.clone()
    }

    /// Stint 1716: `/revoke` takes effect even when it cannot be saved, and
    /// the person is told instead of shown a success.
    #[test]
    fn an_unsaved_revoke_is_live_and_shown_as_an_error() {
        let _hold = crate::broker::host_key::ExclusiveHostKey::acquire();
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        seed_grant(&mut app, "app.view.tool", Decision::Allow);
        app.monitor.seed_grants_for_test([], TestGrantSeed::Seal);
        let _unreadable =
            crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();

        app.model.composer = "/revoke app.view.tool".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        let error = last_error(&app);
        assert!(
            error.contains("Revoked now") && error.contains("may come back after a restart"),
            "{error}"
        );
        assert!(app.grants().records().is_empty(), "the revoke is live");
        let event = app.audit.tail(1).remove(0);
        assert_eq!(
            (event.kind.as_str(), event.decision.as_str()),
            ("revoke", "revoked_not_saved")
        );
    }

    /// Stint 1716: a denial whose clearing cannot be saved stands, and the
    /// audit does not claim it was revoked.
    #[test]
    fn an_unsaved_revoke_of_a_denial_is_audited_as_not_revoked() {
        let _hold = crate::broker::host_key::ExclusiveHostKey::acquire();
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        seed_grant(&mut app, "app.view.tool", Decision::Deny);
        app.monitor.seed_grants_for_test([], TestGrantSeed::Seal);
        let _unreadable =
            crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();

        app.model.composer = "/revoke app.view.tool".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        assert!(last_error(&app).contains("still stands"));
        assert_eq!(app.grants().records().len(), 1);
        let revokes: Vec<String> = app
            .audit
            .tail(5)
            .into_iter()
            .filter(|event| event.kind == "revoke")
            .map(|event| event.decision)
            .collect();
        assert_eq!(revokes, ["not_revoked"]);
    }

    /// Stint 1716: a block the permissions manager cannot save holds and is
    /// reported; an allow it cannot save never takes effect.
    #[test]
    fn unsaved_permissions_manager_edits_are_shown_as_errors() {
        let _hold = crate::broker::host_key::ExclusiveHostKey::acquire();
        for (seeded, cycles, text, audited) in [
            (Decision::Allow, 2, "Denied now", "deny"),
            (Decision::Deny, 1, "grant was not saved", "not_applied"),
        ] {
            let ws = tempfile::tempdir().unwrap();
            let mut app = test_app(ws.path());
            seed_grant(&mut app, "app.view.tool", seeded);
            app.monitor.seed_grants_for_test([], TestGrantSeed::Seal);
            app.model.composer = "/permissions".to_string();
            let effects = app.model.submit();
            app.execute_effects(effects);
            for _ in 0..cycles {
                app.model.overlay_cycle_decision();
            }
            {
                let _unreadable =
                    crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
                app.confirm_overlay(Some(crate::broker::consent::DecisionEvidence::for_test(
                    "permissions-manager",
                    "apply",
                )));
            }
            let error = last_error(&app);
            assert!(error.contains(text), "{error}");
            let live: Vec<_> = app
                .grants()
                .records()
                .iter()
                .map(|row| row.decision)
                .collect();
            assert_eq!(live, [Decision::Deny], "from {seeded:?}");
            assert_eq!(app.audit.tail(1).remove(0).decision, audited);
        }
    }

    #[test]
    fn permissions_manager_cancel_leaves_grants_untouched() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        seed_grant(&mut app, "app.view.tool", Decision::Allow);

        app.model.composer = "/permissions".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        app.model.overlay_cycle_decision(); // edit in-flight, then cancel
        app.model.cancel_overlay();

        assert!(!app.model.overlay_active());
        let store = app.grants();
        let record = store
            .records()
            .iter()
            .find(|r| r.target_id == "app.view.tool")
            .expect("grant untouched after cancel");
        assert_eq!(record.decision, Decision::Allow);
    }

    // ── Phase D3: event subscriptions + delivery bridge ───────────────────────

    use crate::host::plugin_timeline::EmittedEvent;
    use plexi_protocol::{EventStreamDecl, PluginEventActor};

    /// Matches the `context_id` `test_plugin_with_timeline` constructs its
    /// `AssistantView` with, so the assistant's subscriptions (viewer
    /// context) line up with these fixtures' declared/emitted streams
    /// (owner context) by default.
    const TEST_CTX: u64 = 1;

    fn chess_timeline() -> Arc<Mutex<PluginTimeline>> {
        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        timeline
            .lock()
            .unwrap()
            .declare_streams(
                TEST_CTX,
                "chess",
                vec![EventStreamDecl {
                    name: "move.played".to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    description: None,
                }],
            )
            .unwrap();
        timeline
    }

    fn test_plugin_with_timeline(ws: &Path, timeline: Arc<Mutex<PluginTimeline>>) -> AssistantView {
        AssistantView::new_with_timeline(
            ws.to_path_buf(),
            MockBroker::ok("echo: ok"),
            ws,
            timeline,
            1,
        )
    }

    fn emit_move(
        timeline: &Arc<Mutex<PluginTimeline>>,
        actor: PluginEventActor,
        actor_id: Option<&str>,
        caused_by: Option<&str>,
    ) -> usize {
        timeline
            .lock()
            .unwrap()
            .record_event(
                TEST_CTX,
                "chess",
                1,
                EmittedEvent {
                    event: "move.played".to_string(),
                    actor,
                    actor_id: actor_id.map(str::to_string),
                    caused_by: caused_by.map(str::to_string),
                    summary: "White played e4".to_string(),
                    resource_id: "game-1".to_string(),
                    resource_scope: Some("game".to_string()),
                    revision_after: "rev-2".to_string(),
                    payload: Some(serde_json::json!({"san": "e4"})),
                    state_ref: None,
                    revision_before: None,
                    rollback_token: None,
                    changed_resources: vec![],
                    suggested_trigger: None,
                },
            )
            .expect("event must record")
            .deliveries_queued
    }

    fn event_rows(app: &AssistantView) -> usize {
        app.model
            .turns
            .iter()
            .filter(|t| t.role == TurnRole::Event)
            .count()
    }

    #[test]
    fn persisted_stream_grant_resubscribes_and_user_event_auto_triggers_turn() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        // Persist an event-stream grant, as allow-always would.
        {
            let first = test_plugin_with_timeline(ws.path(), timeline.clone());
            assert!(first.live_subs.is_empty(), "no grant yet = no subscription");
            record_stream_allow(&first, "chess::move.played");
        }
        assert!(ws.path().join("grants.toml").is_file());

        // Restart: a fresh AssistantView over the same store resubscribes.
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        assert_eq!(app.live_subs.len(), 1, "persisted grant must resubscribe");
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);

        // A user-actor event lands as a visible row and auto-starts a turn.
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 1);
        // Observe dispatch before pumping outcomes: the mock broker can finish
        // within one pump_turn_io call, legitimately clearing in_flight.
        app.pump_deliveries();
        assert_eq!(event_rows(&app), 1);
        let row = app
            .model
            .turns
            .iter()
            .find(|t| t.role == TurnRole::Event)
            .unwrap();
        assert!(row.text.contains("chess: move.played"), "{}", row.text);
        assert!(row.text.contains("White played e4"), "{}", row.text);
        assert!(
            app.model.streaming.in_flight,
            "user event must auto-start a turn"
        );
        wait_for_turn(&mut app);
        assert_eq!(app.model.turns.last().unwrap().role, TurnRole::Assistant);
        assert_eq!(app.model.turns.last().unwrap().text, "echo: ok");

        // The event row is persisted: reopen and find it.
        drop(app);
        let reopened = test_plugin_with_timeline(ws.path(), timeline);
        assert_eq!(event_rows(&reopened), 1, "event row must persist");
    }

    #[test]
    fn reopen_never_duplicates_subscriptions_or_deliveries() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();

        // First instance subscribes live and records the grant, then the
        // pane closes without unsubscribing (the leak this guards against).
        {
            let mut first = test_plugin_with_timeline(ws.path(), timeline.clone());
            record_stream_allow(&first, "chess::move.played");
            first.subscribe_stream("chess", "move.played");
            // Re-recording the same Always row replaces it; the live
            // subscription still delivers (stint 1716).
            record_stream_allow(&first, "chess::move.played");
        }
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
        // An event lands while no pane is open: queued against the leaked sub.
        emit_move(&timeline, PluginEventActor::User, None, None);
        assert_eq!(timeline.lock().unwrap().pending_delivery_count(), 1);

        // Reopen: leaked subscription + stale delivery are cleared, exactly
        // one live subscription remains.
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);
        assert_eq!(app.live_subs.len(), 1);
        assert_eq!(
            timeline.lock().unwrap().pending_delivery_count(),
            0,
            "stale deliveries from the leaked subscription must be dropped"
        );

        // A fresh event is delivered exactly once.
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 1);
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 1, "one event row, not duplicates");
    }

    /// A granted assistant subscribe records a timeline `SubscriptionRecord`
    /// stamped with the assistant's identity — the same shape the CLI/MCP
    /// transports produce, now that all three share `record_subscription`.
    #[test]
    fn subscribe_stream_records_assistant_subscription_shape() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        app.subscribe_stream("chess", "move.played");

        let guard = timeline.lock().unwrap();
        let subs = guard.subscriptions();
        assert_eq!(subs.len(), 1);
        let record = &subs[0];
        assert_eq!(record.subscriber_type, ActorType::Agent);
        assert_eq!(record.subscriber_id, ASSISTANT_ACTOR_ID);
        assert_eq!(record.plugin_id, "chess");
        assert_eq!(record.event_names, vec!["move.played".to_string()]);
        assert_eq!(
            record.subscriber_context_id, TEST_CTX,
            "the assistant's subscription must carry its own host-established context"
        );
    }

    #[test]
    fn wildcard_is_refused_before_any_sheet_attention_item_grant_or_subscription() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        for tool in [HOST_TOOL_SUBSCRIBE, HOST_TOOL_UNSUBSCRIBE] {
            for event in ["*", " * ", "\t*\n"] {
                let input = serde_json::json!({"plugin": "chess", "event": event}).to_string();
                let rx =
                    dispatch_on_worker_with_input(Arc::new(app.gated_dispatcher()), tool, &input);
                let result = rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("'*' must be refused without waiting on a prompt");
                let error = result.error.expect("'*' must be an error");
                assert!(error.contains("exact name"), "{error}");
                assert!(error.contains("move.played"), "{error}");
                app.pump_turn_io();
                assert!(app.model.pending_permission.is_none(), "no sheet");
                assert!(app.monitor.host_records().pending().is_empty(), "no attention item");
                assert!(app.grants().records().is_empty(), "no grant");
                assert!(app.live_subs.is_empty(), "no live subscription");
                assert!(timeline.lock().unwrap().subscriptions().is_empty());
            }
        }
    }

    #[test]
    fn host_call_handler_refuses_wildcard_even_with_a_legacy_grant() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::*");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        app.handle_host_call(
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": " * "}"#,
            tx,
        );
        let result = rx.try_recv().expect("refusal replies synchronously");
        assert!(result.error.unwrap_or_default().contains("exact name"));
        assert!(app.live_subs.is_empty());
        assert!(app.model.pending_permission.is_none());
    }

    /// Rows live only on the broker's clock tell the monitor query apart from
    /// a direct store read.
    #[test]
    fn assistant_discovery_asks_the_monitor() {
        let ws = tempfile::tempdir().unwrap();
        let app = test_app(ws.path());
        let (connector_actor, connector_scope) = app.connector_actor();
        let workspace = crate::platform::path::canonical_or_self(&app.workspace_root);
        let deny = |target_type, target: &str| GrantRecord {
            actor: crate::broker::principal::Principal::agent(connector_actor.clone())
                .unwrap()
                .into(),
            actor_scope: connector_scope,
            workspace_root: Some(workspace.clone()),
            target_type,
            target_id: target.to_string(),
            decision: Decision::Deny,
            duration: GrantDuration::Always,
            source: GrantSource::User,
            expires_at: Some(1_000),
            ..GrantRecord::unbound()
        };
        let mut stream = GrantRecord::event_stream_allow(
            &crate::broker::principal::Principal::agent(ASSISTANT_ACTOR_ID).unwrap(),
            ActorScope::User,
            "chess::move.played",
            &workspace,
            GrantDuration::Always,
            GrantSource::User,
            None,
        );
        stream.expires_at = Some(1_000);
        app.monitor.seed_grants_for_test(
            [
                deny(TargetType::PluginConnector, "app.probe.connector"),
                deny(TargetType::HostTool, "probe.host"),
                stream,
            ],
            TestGrantSeed::Live,
        );
        app.monitor.set_now_for_test(500);
        let tool = |name: &str| AiTool {
            name: name.to_string(),
            description: "probe".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: None,
            read_only: false,
        };
        assert_eq!(app.tool_decision(&tool("probe.connector")), Decision::Deny);
        assert_eq!(app.host_tool_decision(&tool("probe.host")), Decision::Deny);
        assert_eq!(
            app.event_stream_decision("chess", "move.played"),
            Decision::Allow
        );
    }

    fn record_stream_allow(app: &AssistantView, target: &str) {
        let workspace = app.workspace_root.clone();
        app.monitor.seed_grants_for_test(
            [GrantRecord::event_stream_allow(
                &crate::broker::principal::Principal::agent(ASSISTANT_ACTOR_ID).unwrap(),
                ActorScope::User,
                target,
                &workspace,
                GrantDuration::Always,
                GrantSource::User,
                None,
            )],
            TestGrantSeed::Seal,
        );
    }

    /// Stint 1716: the Assistant's subscription rests on the grant that
    /// allowed it. Revoking it through the profile monitor withholds the
    /// delivery already queued for the Assistant.
    #[test]
    fn revoking_the_assistant_stream_grant_withholds_its_queued_delivery() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        app.subscribe_stream("chess", "move.played");
        let grant = app
            .grants()
            .records()
            .iter()
            .find(|record| record.actor.id() == ASSISTANT_ACTOR_ID)
            .map(|record| record.grant_id.clone())
            .unwrap();
        let drain = || {
            timeline
                .lock()
                .unwrap()
                .take_deliveries_for(ActorType::Agent, ASSISTANT_ACTOR_ID)
                .len()
        };
        emit_move(&timeline, PluginEventActor::User, None, None);
        assert_eq!(drain(), 1, "positive control");
        emit_move(&timeline, PluginEventActor::User, None, None);
        assert!(app.monitor.revoke_grant_id(&grant).unwrap());
        assert_eq!(drain(), 0, "the queued delivery is withheld");
    }

    #[test]
    fn legacy_wildcard_grant_is_never_restored() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        {
            let first = test_plugin_with_timeline(ws.path(), timeline.clone());
            record_stream_allow(&first, "chess::*");
            record_stream_allow(&first, "chess:: * ");
            record_stream_allow(&first, "chess::move.played");
        }
        let reopened = test_plugin_with_timeline(ws.path(), timeline);
        let live: Vec<&str> = reopened.live_subs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(live, ["chess::move.played"]);
    }

    /// `*` is no longer expanded anywhere: a member's grant does not decide
    /// it, and a literal `*` subscription matches no declared stream.
    #[test]
    fn star_is_not_expanded_to_declared_streams() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        assert_eq!(app.event_stream_decision("chess", "*"), Decision::Ask);
        app.subscribe_stream("chess", "*");
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 0);
    }

    #[test]
    fn event_tools_tell_the_model_to_use_exact_streams() {
        for tool in AssistantView::host_event_tools() {
            let text = format!("{} {}", tool.description, tool.input_schema);
            assert!(text.contains("exact"), "{text}");
            assert!(!text.contains('*'), "{text}");
        }
        assert!(!ASSISTANT_AGENT_PROMPT.contains("event name or *"));
        assert!(ASSISTANT_AGENT_PROMPT.contains("<exact event name>"));
    }

    #[test]
    fn self_caused_deliveries_record_rows_without_turns() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        app.subscribe_stream("chess", "move.played");

        // The assistant as the event actor: row, no turn.
        emit_move(
            &timeline,
            PluginEventActor::Agent,
            Some("agent:assistant"),
            None,
        );
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 1);
        assert!(
            !app.model.streaming.in_flight,
            "own action must not trigger"
        );

        // App-emitted event caused by the assistant's tool call: row, no turn.
        emit_move(
            &timeline,
            PluginEventActor::Plugin,
            None,
            Some("agent:assistant"),
        );
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 2);
        assert!(
            !app.model.streaming.in_flight,
            "caused-by-self must not trigger"
        );
        assert!(app.queued_event_lines.is_empty());
    }

    #[test]
    fn event_during_in_flight_turn_is_queued_into_next_turn() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        app.subscribe_stream("chess", "move.played");

        // Simulate an in-flight turn; the event must queue, not dispatch.
        app.model.streaming.in_flight = true;
        emit_move(&timeline, PluginEventActor::User, None, None);
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 1, "row appended even while in flight");
        assert_eq!(app.queued_event_lines.len(), 1);
        assert!(
            app.turn_cancel.is_cancelled(),
            "a mid-turn event must preempt the in-flight turn, not just queue behind it"
        );

        // The turn ends: the queued event triggers the follow-up turn.
        app.model.streaming = model::StreamingState::default();
        app.pump_turn_io();
        assert!(
            app.model.streaming.in_flight,
            "queued event must start the next turn"
        );
        assert!(app.queued_event_lines.is_empty());
        // The event line is folded into the dispatched history.
        let history = app.history_messages();
        assert!(
            history
                .iter()
                .any(|m| m.role == "user" && m.content.contains("Plugin event delivered")),
            "event line must be in the turn history"
        );
        wait_for_turn(&mut app);
        assert_eq!(app.model.turns.last().unwrap().text, "echo: ok");
    }

    /// ESC mid-turn with a pending draft: the in-flight turn is cancelled and
    /// the draft is folded into an immediate follow-up turn. The cancelled
    /// turn commits no empty bubble.
    #[test]
    fn esc_interrupt_folds_queued_draft_into_followup() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Turn 1 blocks until the cancel token trips (simulating a long
        /// stream the user ESCs); the folded follow-up replies immediately.
        struct InterruptibleBroker {
            dispatched: AtomicUsize,
        }
        impl AiBroker for InterruptibleBroker {
            fn dispatch(
                &self,
                request: AiBrokerRequest,
                on_delta: &mut dyn FnMut(TurnDelta<'_>),
            ) -> AiBrokerResponse {
                let n = self.dispatched.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let start = std::time::Instant::now();
                    while !request.cancel.is_cancelled() {
                        if start.elapsed() > std::time::Duration::from_secs(5) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    // Cancelled before any text streamed: empty partial.
                    return AiBrokerResponse::ok(String::new(), 0, 0);
                }
                on_delta(TurnDelta::Text("folded reply"));
                AiBrokerResponse::ok("folded reply".to_string(), 1, 1)
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let mut app = AssistantView::new(
            ws.path().to_path_buf(),
            Arc::new(InterruptibleBroker {
                dispatched: AtomicUsize::new(0),
            }),
            ws.path(),
            1,
        );

        // Turn 1 starts and parks in the broker.
        app.model.composer = "start".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(app.model.streaming.in_flight, "turn 1 must be in flight");

        // User types a follow-up and hits ESC.
        app.model.composer = "actually do X".to_string();
        app.interrupt_in_flight_turn();
        assert!(
            app.turn_cancel.is_cancelled(),
            "ESC must trip the cancel token"
        );
        assert_eq!(
            app.model.queued_user_turns, 1,
            "the draft must be queued for the fold"
        );

        // Drive to idle: turn 1 unblocks (cancelled), the fold dispatches turn 2.
        let start = std::time::Instant::now();
        loop {
            app.pump_turn_io();
            let idle = !app.model.streaming.in_flight
                && app.queued_event_lines.is_empty()
                && app.model.queued_user_turns == 0;
            if idle {
                break;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(8),
                "assistant never reached idle after interrupt"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // The folded follow-up replied; the draft is in the transcript.
        assert_eq!(app.model.turns.last().unwrap().text, "folded reply");
        assert!(
            app.model
                .turns
                .iter()
                .any(|t| t.role == TurnRole::User && t.text == "actually do X"),
            "the interrupted-and-folded draft must be in the transcript"
        );
        // The cancelled turn left no empty assistant bubble.
        let empty_assistant = app
            .model
            .turns
            .iter()
            .filter(|t| t.role == TurnRole::Assistant && t.text.is_empty())
            .count();
        assert_eq!(
            empty_assistant, 0,
            "a cancelled turn must not commit an empty assistant bubble"
        );
    }

    /// Stint 1716: Allow Once on the stream sheet creates and claims the once
    /// grant for this one registration, so events are delivered.
    #[test]
    fn subscribe_sheet_allow_once_delivers_events() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        // The stream's own sheet: the host call parks until the person decides.
        let (reply, result_rx) = std::sync::mpsc::sync_channel(1);
        app.handle_host_call(
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
            reply,
        );
        assert!(app.pending_subscribe.is_some(), "the stream sheet is up");
        app.resolve_permission(PermissionChoice::AllowOnce);
        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("subscribe must complete");
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(app.live_subs.len(), 1);
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 1);
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 1);
    }

    #[test]
    fn subscribe_host_tool_ask_allow_always_persists_grant_and_revoke_unsubscribes() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());

        // Host event tools are visible in the turn snapshot.
        let dispatcher = Arc::new(app.gated_dispatcher());
        let names: HashSet<String> = dispatcher.all_tools().into_iter().map(|t| t.name).collect();
        assert!(names.contains(HOST_TOOL_SUBSCRIBE));
        assert!(names.contains(HOST_TOOL_UNSUBSCRIBE));

        // Ungranted subscribe asks via the permission sheet.
        let result_rx = dispatch_on_worker_with_input(
            dispatcher,
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
        );
        pump_until(&mut app, "subscribe permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        let pending = app.model.pending_permission.as_ref().unwrap();
        assert_eq!(pending.tool, HOST_TOOL_SUBSCRIBE);
        assert_eq!(pending.input_summary, "chess::move.played");

        app.resolve_permission(PermissionChoice::AllowAlways);
        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("subscribe must complete");
        assert!(result.error.is_none(), "{:?}", result.error);

        // Grant persisted on disk; live subscription created.
        {
            let store = app.grants();
            let record = store
                .records()
                .iter()
                .find(|r| r.target_id == "chess::move.played")
                .expect("allow-always must persist the stream grant");
            assert_eq!(record.target_type, TargetType::PluginEventStream);
            assert_eq!(record.duration, GrantDuration::Always);
        }
        assert!(ws.path().join("grants.toml").is_file());
        assert_eq!(app.live_subs.len(), 1);
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);

        // Deliveries now flow and trigger turns.
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 1);
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 1);
        wait_for_turn(&mut app);

        // /revoke removes the grant AND the live subscription.
        app.model.composer = "/revoke chess::move.played".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(
            app.model
                .turns
                .last()
                .unwrap()
                .text
                .contains("live subscription"),
            "{}",
            app.model.turns.last().unwrap().text
        );
        assert!(app
            .grants()
            .records()
            .iter()
            .all(|r| r.target_type != TargetType::PluginEventStream));
        assert!(app.live_subs.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());

        // No further deliveries reach the assistant.
        assert_eq!(emit_move(&timeline, PluginEventActor::User, None, None), 0);
        app.pump_turn_io();
        assert_eq!(event_rows(&app), 1, "revoked stream must deliver nothing");
    }

    #[test]
    fn subscribe_denied_by_user_returns_tool_error_without_subscription() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());

        let dispatcher = Arc::new(app.gated_dispatcher());
        let result_rx = dispatch_on_worker_with_input(
            dispatcher,
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
        );
        pump_until(&mut app, "subscribe permission sheet", |a| {
            a.model.pending_permission.is_some()
        });
        app.resolve_permission(PermissionChoice::Deny);
        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("denied subscribe must still return");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("permission_denied"),
            "{:?}",
            result.error
        );
        assert!(app.live_subs.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
        assert!(app.grants().records().is_empty(), "deny persists nothing");
    }

    #[test]
    fn resolved_settings_deny_blocks_event_subscription() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            settings_path,
            "[permissions]\ndeny = [\"chess::move.played\"]\n",
        )
        .unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);

        app.handle_host_call(
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
            tx,
        );

        let result = rx.try_recv().expect("settings deny replies synchronously");
        assert!(result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("permission_denied"));
        assert!(app.live_subs.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    #[test]
    fn plan_posture_allow_list_does_not_subscribe_without_a_grant() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            settings_path,
            "[permissions]\ndefault_posture = \"plan\"\nallow = [\"chess::move.played\"]\n",
        )
        .unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);

        app.handle_host_call(
            HOST_TOOL_SUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
            tx,
        );

        assert!(
            rx.try_recv().is_err(),
            "a posture allow-list does not subscribe by itself"
        );
        assert!(app.model.pending_permission.is_some());
        assert!(app.live_subs.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    #[test]
    fn tools_view_reports_resolved_event_stream_decision() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            settings_path,
            "[permissions]\ndeny = [\"chess::move.played\"]\n",
        )
        .unwrap();
        let mut app = test_plugin_with_timeline(ws.path(), chess_timeline());

        app.model.composer = "/tools".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("chess::move.played — deny"));
    }

    #[test]
    fn host_unsubscribe_removes_live_subscription() {
        let ws = tempfile::tempdir().unwrap();
        let timeline = chess_timeline();
        let mut app = test_plugin_with_timeline(ws.path(), timeline.clone());
        record_stream_allow(&app, "chess::move.played");
        app.subscribe_stream("chess", "move.played");

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        app.handle_host_call(
            HOST_TOOL_UNSUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
            tx,
        );
        let result = rx.try_recv().expect("unsubscribe replies synchronously");
        assert!(result.error.is_none(), "{:?}", result.error);
        assert!(app.live_subs.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());

        // Unsubscribing again is a named error, not a crash.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        app.handle_host_call(
            HOST_TOOL_UNSUBSCRIBE,
            r#"{"plugin": "chess", "event": "move.played"}"#,
            tx,
        );
        let result = rx.try_recv().unwrap();
        assert!(result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("not_subscribed"));
    }

    #[test]
    fn rename_persists_session_name() {
        let ws = tempfile::tempdir().unwrap();
        let mut app =
            AssistantView::new(ws.path().to_path_buf(), MockBroker::ok("ok"), ws.path(), 1);
        assert_eq!(app.model.session_name, None);
        app.on_pane_renamed("My Session");
        assert_eq!(app.model.session_name.as_deref(), Some("My Session"));
        // Reopen: name persists.
        drop(app);
        let reopened =
            AssistantView::new(ws.path().to_path_buf(), MockBroker::ok("ok"), ws.path(), 1);
        assert_eq!(reopened.model.session_name.as_deref(), Some("My Session"));
    }

    #[test]
    fn selected_agent_and_effort_persist_when_conversation_reopens() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        app.cmd_create_agent("writer");
        app.cmd_switch_agent("writer");
        app.set_session_effort(Some(ReasoningEffort::High));

        drop(app);
        let reopened = test_app(ws.path());

        assert_eq!(reopened.model.active_agent_id, "writer");
        assert_eq!(reopened.model.effort_override, Some(ReasoningEffort::High));
    }

    #[test]
    fn error_turn_appends_error_row() {
        let ws = tempfile::tempdir().unwrap();
        let mut app =
            AssistantView::new(ws.path().to_path_buf(), MockBroker::error(), ws.path(), 1);
        app.model.composer = "trigger error".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        wait_for_turn(&mut app);
        assert_eq!(app.model.turns.last().unwrap().role, TurnRole::Error);
    }

    #[test]
    fn model_command_changes_session_scope_without_writing_settings_files() {
        let ws = tempfile::tempdir().unwrap();
        let user_path = ws.path().join("agents/settings.toml");
        let workspace_agents = ws
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("agents");
        let workspace_path = workspace_agents.join("settings.toml");
        let local_path = workspace_agents.join("settings.local.toml");
        let mut app = test_app(ws.path());

        app.model.composer = "/model deep".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        assert_eq!(app.session_overrides.agent.as_deref(), Some("deep"));
        assert_eq!(app.settings.model.agent.value.as_deref(), Some("deep"));
        assert_eq!(
            app.settings.model.agent.source.scope,
            settings::SettingsScope::Session
        );
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("this session"));
        assert!(!user_path.is_file());
        assert!(!workspace_path.is_file());
        assert!(!local_path.is_file());
    }

    #[test]
    fn settings_load_errors_do_not_persist_as_conversation_turns() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "unknown = true\n").unwrap();

        let app = test_app(ws.path());
        assert_eq!(app.settings_errors.len(), 1);
        assert!(app.model.turns.is_empty());
        drop(app);

        std::fs::write(&settings_path, "[model]\nagent = \"quick\"\n").unwrap();
        let reopened = test_app(ws.path());
        assert!(reopened.settings_errors.is_empty());
        assert!(reopened.model.turns.is_empty());
    }

    #[test]
    fn model_without_args_opens_picker_on_resolved_entry() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "[model]\nagent = \"quick\"\n").unwrap();
        let mut app = test_app(ws.path());

        app.model.composer = "/model".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        // The picker opens with the cursor on the resolved entry (quick,
        // index 2 of the Pi entries) and the current agent listed. Command
        // entries are not offered. No text row is pushed.
        assert!(
            app.model.turns.is_empty(),
            "picker opens instead of a text row"
        );
        let AssistantOverlay::ModelPicker {
            selected,
            current_entry,
            entries,
            agents,
            ..
        } = &app.model.overlay
        else {
            panic!("expected the model picker overlay to be open");
        };
        assert_eq!(current_entry, "quick");
        assert_eq!(*selected, 2);
        assert_eq!(entries, &["deep", "default", "quick"]);
        assert!(
            agents.iter().any(|a| a.id == "default"),
            "the default agent is listed"
        );
    }

    #[test]
    fn model_picker_confirm_sets_the_selected_entry() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());

        app.model.composer = "/model".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        // No choice resolves to `default` (index 1); one step down lands on
        // `quick` (index 2). Confirm follows the same path as `/model quick`.
        assert_eq!(app.model.overlay_selected(), 1);
        app.model.overlay_move_down();
        assert_eq!(app.model.overlay_selected(), 2);
        app.confirm_overlay(Some(crate::broker::consent::DecisionEvidence::for_test("permissions-manager", "apply")));

        assert!(!app.model.overlay_active(), "overlay closes on confirm");
        assert_eq!(app.session_overrides.agent.as_deref(), Some("quick"));
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains("Model set to `quick` (openrouter/test/quick"));
    }

    #[test]
    fn model_command_refuses_unknown_and_command_entries_naming_the_pi_entries() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        for (name, reason) in [
            ("turbo", "no [agents.turbo] entry"),
            ("claude", "[agents.claude] is a command entry"),
        ] {
            app.model.composer = format!("/model {name}");
            let effects = app.model.submit();
            app.execute_effects(effects);
            let last = app.model.turns.last().unwrap();
            assert_eq!(last.role, TurnRole::Error, "{name}");
            assert!(last.text.contains(reason), "{name}: {}", last.text);
            assert!(
                last.text.contains("Pi entries: deep, default, quick."),
                "{}",
                last.text
            );
            assert_eq!(app.session_overrides.agent, None, "{name}: nothing changed");
        }
    }

    #[test]
    fn settings_and_config_commands_show_the_same_resolved_view() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());

        app.model.composer = "/settings".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let settings_output = app.model.turns.last().unwrap().text.clone();

        app.model.composer = "/config".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let config_output = &app.model.turns.last().unwrap().text;

        assert_eq!(config_output, &settings_output);
    }

    #[test]
    fn settings_command_shows_tools_memory_and_hooks_with_sources() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            "[tools]\nenabled = [\"host.panes.read\"]\n\
             [memory]\nenabled = true\n\
             [hooks]\nenabled = [\"turn.finished\"]\n",
        )
        .unwrap();
        let mut app = test_app(ws.path());

        app.model.composer = "/settings".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);

        let output = &app.model.turns.last().unwrap().text;
        assert!(output.contains("Enabled tools: `host.panes.read` (user"));
        assert!(output.contains("Memory: enabled (user"));
        assert!(output.contains("Enabled hooks: `turn.finished` (user"));
    }

    #[test]
    fn invalid_settings_toml_is_visible_without_preventing_startup() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "[model\ntier = nope").unwrap();

        let mut app = test_app(ws.path());
        assert_eq!(app.settings_errors.len(), 1);

        app.model.composer = "/settings".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains(settings_path.to_string_lossy().as_ref()));
    }

    #[test]
    fn reopening_with_the_same_settings_error_keeps_one_active_error() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "[model\ntier = nope").unwrap();

        drop(test_app(ws.path()));
        let reopened = test_app(ws.path());
        assert_eq!(reopened.settings_errors.len(), 1);
        assert!(reopened.model.turns.is_empty());
    }

    #[test]
    fn settings_read_error_is_visible_without_preventing_startup() {
        let ws = tempfile::tempdir().unwrap();
        let settings_path = ws.path().join("agents/settings.toml");
        std::fs::create_dir_all(&settings_path).unwrap();

        let mut app = test_app(ws.path());
        assert_eq!(app.settings_errors.len(), 1);

        app.model.composer = "/settings".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        assert!(app
            .model
            .turns
            .last()
            .unwrap()
            .text
            .contains(settings_path.to_string_lossy().as_ref()));
    }

    #[test]
    fn context_command_reports_open_pane_context() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        app.pane_snapshot = || {
            Arc::new(vec![crate::plexi_ai::broker::PaneContext {
                type_id: "text-editor".to_string(),
                pane_id: 42,
            }])
        };
        // What a parallel host-frame test does through `app::sync`: the
        // injected snapshot must win over the process-global one (stint 1736).
        crate::plexi_ai::broker::update_pane_snapshot(Vec::new());
        app.model.composer = "/context".to_string();
        let effects = app.model.submit();
        app.execute_effects(effects);
        let output = &app.model.turns.last().unwrap().text;
        assert!(output.contains("Active workspace context"));
        assert!(output.contains("text-editor (pane 42)"));
    }

    #[test]
    fn background_tick_queues_native_host_calls_for_offscreen_assistant() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        let (reply, _reply_rx) = std::sync::mpsc::sync_channel(1);
        app.model.streaming.in_flight = true;
        app.flow_tx
            .send(ToolFlowEvent::HostCall {
                cancel: app.turn_cancel.clone(),
                tool: HOST_TOOL_PANES_LIST.to_string(),
                input_json: "{}".to_string(),
                reply,
            })
            .unwrap();

        assert!(View::needs_background_tick(&app));
        View::background_tick(&mut app);
        let commands = View::take_pending_commands(&mut app);
        assert!(matches!(
            commands.as_slice(),
            [ViewCommand::AssistantHostTool { name, .. }] if name == HOST_TOOL_PANES_LIST
        ));
    }

    #[test]
    fn active_ui_frame_drains_compaction_and_preserves_observable_checkpoint_state() {
        let ws = tempfile::tempdir().unwrap();
        let mut app = test_app(ws.path());
        for index in 0..7 {
            app.model
                .turns
                .push(model::Turn::now(TurnRole::User, format!("turn {index}")));
        }
        app.model.begin_compaction();
        app.compact_pending = true;

        let egui_ctx = egui::Context::default();
        let colors = crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
        let _ = egui_ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                let render_ctx = ViewRenderContext {
                    colors: &colors,
                    pane_id: 1,
                    synthetic_input: false,
                };
                View::ui(&mut app, ui, &render_ctx);
            });
        });

        let model::CompactionState::Completed {
            compacted_turns,
            checkpoint_id,
        } = &app.model.compaction
        else {
            panic!("compaction state must remain observable after completion");
        };
        assert_eq!(*compacted_turns, 1);
        assert!(checkpoint_id.starts_with("checkpoint-"));
        assert_eq!(
            app.model.turns.last().unwrap().text,
            format!("Compacted 1 turns into checkpoint `{checkpoint_id}`.")
        );
    }

    #[test]
    fn unknown_slash_command_invokes_matching_installed_skill_with_args() {
        let ws = tempfile::tempdir().unwrap();
        let skill_path = ws.path().join(".plexi/skills/release/SKILL.md");
        std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
        std::fs::write(
            &skill_path,
            "---\nname: release\ndescription: prepare a release\n---\nCHECK THE RELEASE CONTRACT",
        )
        .unwrap();
        let broker = Arc::new(CapturingBroker::default());
        let mut app = AssistantView::new(ws.path().to_path_buf(), broker.clone(), ws.path(), 1);
        app.model.composer = "/release /Users/ian/project".to_string();
        let effects = app.model.submit();
        assert!(matches!(
            &effects[0],
            AssistantEffect::InvokeSkill { name, args }
                if name == "release" && args == "/Users/ian/project"
        ));
        app.execute_effects(effects);
        wait_for_turn(&mut app);
        let seen = broker.seen.lock().unwrap();
        assert!(seen[0].system.contains("CHECK THE RELEASE CONTRACT"));
        assert!(seen[0]
            .messages
            .iter()
            .any(|message| message.content == "/Users/ian/project"));
    }
}
