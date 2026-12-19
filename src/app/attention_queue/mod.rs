//! Attention Queue & Decision Overlay (`SPEC.md` R35, R37, R38, R39, R41).
//!
//! Replaces the legacy notification modal, toasts, and pop-over approval banners
//! with:
//! 1. One ordered list of bars: `Ask` (amber `◆`, oldest first), `Failed` (red `✕`),
//!    `Result` (`●`), `Done` (`✓`). Bars never answer inline.
//! 2. Lock rule: when the focused pane has an unresolved ask, that ask is pinned
//!    at item 0 with a lock mark (`locked = true`) under any arrivals until
//!    answered or focus leaves the pane.
//! 3. Compact top-right mailbox icon/count in existing chrome.
//! 4. Decision Overlay: opens only on explicit user action (`Enter` on an ask bar,
//!    `Enter` on an asking atlas node, or `Cmd+Alt+B`). Never opens automatically
//!    on arrival. Shows `"What would you do here?"`, monospace command text, and
//!    2–4 options (starred recommendation when present). Sends at most one verdict.

use super::claude_question;
use crate::app::input_router::PlexiInput;
use crate::app::view_trait::KeyDisposition;
use crate::app::PlexiApp;
use crate::broker::consent::DecisionFailure;
use crate::broker::gate::{ApprovalChoice, NeedsYouKind, PermissionMonitor};
use crate::ui::button::{ButtonKind, ButtonSize, KitButton};
use crate::ui::card_block::{layout_card, paint_card, wrap_text, CardForm, CardSpec, CardState};
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::style;
use egui::{
    Align2, CornerRadius, FontFamily, FontId, Key, Order, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod building;
mod decisions;
mod input;
mod navigation;
mod render;
#[cfg(test)]
mod tests;

const SECRET_FOLDER_QUESTION: &str = "Let this folder use saved secrets?";
pub const OVERLAY_QUESTION: &str = "What would you do here?";
pub const NO_ASKS_HINT: &str = "No open asks in queue";
const MISSING_QUEUE_ROW_HINT: &str = "Selected item is no longer in the queue";
const OTHER_ANSWER_FIELD: &str = "decision_overlay_other";

/// Unresolved Needs-you records from the loaded profile monitor, oldest first.
pub(crate) fn open_needs_you_items() -> Vec<crate::broker::gate::NeedsYouRecord> {
    let mut items = PermissionMonitor::loaded(&crate::config::config_dir())
        .map(|monitor| monitor.host_records().open())
        .unwrap_or_default();
    items.sort_by_key(|item| item.created_at);
    items
}

/// File a question or blocked run that pane `pane_id` raised about itself,
/// bound to that pane's incarnation so no later pane reusing its number can
/// read it back (stint 1285).
pub(crate) fn file_pane_needs_you(
    monitor: &PermissionMonitor,
    owner: crate::broker::principal::PanePrincipal,
    pane_id: u64,
    kind: NeedsYouKind,
    summary: String,
    session_id: Option<String>,
    explicit_ask: bool,
) -> Result<String, String> {
    let filed = monitor.file_needs_you_with_details(
        crate::broker::gate::NeedsYouFile {
            kind,
            actor: crate::broker::principal::RecordOwner::Pane(owner),
            resource: format!("pane:{pane_id}"),
            summary,
            expires_at: None,
            run_tag: session_id
                .clone()
                .or_else(|| Some(format!("pane:{pane_id}"))),
        },
        Some(crate::broker::gate::NeedsYouDetails {
            pane_id: Some(pane_id),
            session_id,
            explicit_ask,
            ..Default::default()
        }),
    );
    match &filed {
        Ok(id) => log::info!("needs_you: pane {pane_id} filed {} as {id}", kind.as_str()),
        Err(error) => log::info!("needs_you: could not file for pane {pane_id}: {error}"),
    }
    filed
}

pub(crate) fn retire_requester_approvals(app: &PlexiApp, panes: &[u64], context: Option<u64>) {
    if let Some(monitor) = PermissionMonitor::loaded(&crate::config::config_dir()) {
        let owners: Vec<_> = panes
            .iter()
            .filter_map(|id| app.pane_principal(*id))
            .collect();
        monitor.retire_requester_approvals(&owners, panes, context);
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum QueueCategory {
    Ask = 0,
    Failed = 1,
    Result = 2,
    Done = 3,
    /// Host lifecycle / integrity notices. Always sorted below every ask and
    /// cleared once seen; never counted as asks.
    Notice = 4,
}

impl QueueCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Needs you",
            Self::Failed => "Failed",
            Self::Result => "Result waiting",
            Self::Done => "Done",
            Self::Notice => "Notice",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueueOption {
    pub key: String,
    pub label: String,
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum QueueSource {
    RawWasmReview {
        request_id: u64,
    },
    CapabilityReview {
        request_id: u64,
    },
    EventConsent {
        request_id: u64,
    },
    BrokerPending {
        request_id: String,
    },
    NeedsYou {
        request_id: String,
        is_question: bool,
        /// A question with nothing to pick, which `x` dismisses.
        dismissible: bool,
    },
    AgentState {
        pane_id: u64,
    },
    ChildResult {
        pane_id: u64,
    },
    Notification {
        notify_id: String,
        option_indices: Vec<usize>,
    },
    Synthetic {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueBar {
    pub id: String,
    pub category: QueueCategory,
    pub pane_id: u64,
    pub pane_name: String,
    pub context_id: u64,
    pub context_path: String,
    pub summary: String,
    pub command_text: String,
    pub options: Vec<QueueOption>,
    pub created_at_ms: u64,
    pub locked: bool,
    pub source: QueueSource,
    /// A broker approval's typed scopes and offered lifetimes (stint 2038).
    pub ask: Option<crate::broker::ask::Ask>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttentionDestination {
    DecisionOverlay(String),
    LiveParent(plexi_host_model::model::PaneId),
    SourcePane(plexi_host_model::model::PaneId),
    ResultArtifact(PathBuf),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DecisionOverlayState {
    pub ask_id: String,
    pub pane_id: u64,
    pub pane_name: String,
    pub context_id: u64,
    pub context_path: String,
    pub question: String,
    pub command_text: String,
    pub options: Vec<QueueOption>,
    pub selected_idx: usize,
    pub opened_at: Instant,
    pub hint: Option<(String, Instant)>,
    pub stale_notice: Option<(String, Instant)>,
    pub source: QueueSource,
    /// The scopes an approval would allow, as data: never parsed back out of
    /// `command_text` (stint 2038).
    pub ask: Option<crate::broker::ask::Ask>,
    grouped: Option<GroupedQuestionDraft>,
}

#[derive(Debug, Clone)]
struct GroupedQuestionDraft {
    questions: Vec<crate::broker::gate::NeedsYouQuestion>,
    drafts: Vec<QuestionDraft>,
    current: usize,
}

#[derive(Default, Debug, Clone)]
struct QuestionDraft {
    selected: std::collections::BTreeSet<usize>,
    other: Option<String>,
}

impl QuestionDraft {
    fn answer(&self, question: &crate::broker::gate::NeedsYouQuestion) -> Option<String> {
        if self
            .other
            .as_ref()
            .is_some_and(|other| other.trim().is_empty())
        {
            return None;
        }
        let answers: Vec<_> = self
            .selected
            .iter()
            .map(|&index| question.options[index].label.as_str())
            .chain(self.other.as_deref())
            .collect();
        (!answers.is_empty()).then(|| answers.join(", "))
    }
}

impl GroupedQuestionDraft {
    fn current(&self) -> (&crate::broker::gate::NeedsYouQuestion, &QuestionDraft) {
        (&self.questions[self.current], &self.drafts[self.current])
    }
}

impl DecisionOverlayState {
    pub fn from_bar(bar: &QueueBar) -> Self {
        let options = bar.options.clone();
        let selected_idx = options.iter().position(|o| o.recommended).unwrap_or(0);
        Self {
            ask_id: bar.id.clone(),
            pane_id: bar.pane_id,
            pane_name: bar.pane_name.clone(),
            context_id: bar.context_id,
            context_path: bar.context_path.clone(),
            question: OVERLAY_QUESTION.to_string(),
            command_text: if bar.command_text.is_empty() {
                bar.summary.clone()
            } else {
                bar.command_text.clone()
            },
            options,
            selected_idx,
            opened_at: Instant::now(),
            hint: None,
            stale_notice: None,
            source: bar.source.clone(),
            ask: bar.ask.clone(),
            grouped: None,
        }
    }

    fn show_grouped_question(&mut self) {
        let Some(group) = &self.grouped else { return };
        let (question, draft) = group.current();
        self.question = crate::host::guest_text::shown(&question.question);
        self.options = question
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| QueueOption {
                key: format!("choice_{}", index + 1),
                label: crate::host::guest_text::shown(&option.label),
                recommended: false,
            })
            .collect();
        self.selected_idx = draft.selected.first().copied().unwrap_or(0);
        if draft.other.is_some() {
            self.selected_idx = self.options.len();
        }
        self.options.push(QueueOption {
            key: "other".into(),
            label: "Other".into(),
            recommended: false,
        });
        if question.multi_select || draft.other.is_some() {
            self.options.push(QueueOption {
                key: "submit".into(),
                label: (if group.current + 1 == group.questions.len() {
                    "Submit answers"
                } else {
                    "Next question"
                })
                .into(),
                recommended: false,
            });
        }
    }
}

pub fn acknowledge_options() -> Vec<QueueOption> {
    vec![QueueOption {
        key: "acknowledge".to_string(),
        label: "Acknowledge".to_string(),
        recommended: true,
    }]
}

pub fn default_ask_options() -> Vec<QueueOption> {
    vec![
        QueueOption {
            key: "allow_once".to_string(),
            label: "Allow once".to_string(),
            recommended: true,
        },
        QueueOption {
            key: "allow_always".to_string(),
            label: "Always allow in this workspace".to_string(),
            recommended: false,
        },
        QueueOption {
            key: "deny".to_string(),
            label: "Deny".to_string(),
            recommended: false,
        },
    ]
}

/// An outside process's dashboard read is one use: no remembered choice.
pub(crate) fn outside_dashboard_ask_options() -> Vec<QueueOption> {
    default_ask_options()
        .into_iter()
        .filter(|o| matches!(o.key.as_str(), "allow_once" | "deny"))
        .collect()
}

fn pane_send_ask_options() -> Vec<QueueOption> {
    let mut options = default_ask_options();
    options[1].label = format!(
        "Allow this workspace caller any text to any pane for {} days",
        crate::broker::gate::ALWAYS_TTL_SECS / (24 * 60 * 60)
    );
    options
}

/// Choices for loading plugin code (stint 1398): allowed until the copy or
/// folder changes hands, or denied. There is no once.
fn plugin_admission_ask_options() -> Vec<QueueOption> {
    vec![
        QueueOption {
            key: "allow_always".to_string(),
            label: "Allow".to_string(),
            recommended: false,
        },
        QueueOption {
            key: "deny".to_string(),
            label: "Deny".to_string(),
            recommended: false,
        },
    ]
}

/// Choices for a folder's use of saved secrets (stint 1878). Deny leads, so a
/// reflexive Enter hands nothing over.
fn secret_folder_ask_options() -> Vec<QueueOption> {
    let mut options = plugin_admission_ask_options();
    options.reverse();
    options
}

/// Choices for a typed CLI operation. The remembered choice is bound to the
/// operation, workspace, package and program, and says how long it lasts.
fn cli_operation_ask_options() -> Vec<QueueOption> {
    let mut options = default_ask_options();
    options[0].label = "Allow once".to_string();
    options[1].label = format!(
        "Remember this operation in this workspace for {} days",
        crate::broker::gate::ALWAYS_TTL_SECS / (24 * 60 * 60)
    );
    options
}

#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct AttentionQueueState {
    /// True when the queue bar list (`Cmd+I`) is expanded.
    pub open: bool,
    /// Keep the selected ID even when its row disappears. Only an explicit
    /// selection, a dismiss or a fresh opening can move selection to a
    /// different row.
    pub selected_bar_id: Option<String>,
    /// The next list paint scrolls the selected row into view. Set only when
    /// the host moves the selection, so wheel scrolling is never snapped back.
    scroll_to_selected: bool,
    /// Transient feedback for an action on a queue row.
    list_hint: Option<(String, Instant)>,
    /// Computed ordered list of bars (index 0 is locked when focused pane has an unresolved ask).
    pub items: Vec<QueueBar>,
    /// Synthetic / test / direct items injected into the queue.
    pub synthetic_items: Vec<QueueBar>,
    /// Currently focus-locked `(pane_id, ask_id)` pair for R38.
    pub locked_ask: Option<(u64, String)>,
    /// Dismissed non-ask bar IDs (`x` key).
    pub dismissed_ids: HashSet<String>,
    /// Answered ask IDs so each ask is decided at most once.
    pub answered_ask_ids: HashSet<String>,
    /// A desktop notification choice awaiting the next logic pass.
    pub pending_notification_decision: Option<(String, usize)>,
    /// Open Decision Overlay state (`None` unless explicitly opened).
    pub decision_overlay: Option<DecisionOverlayState>,
    /// Armed for the ask the overlay shows; issues its decision's evidence.
    pub decision_guard: crate::broker::consent::ConsentGuard,
    /// Keep focus, painting and input on the same instant across slow frames.
    #[cfg(test)]
    pub(crate) decision_time_for_test: Option<Instant>,
    /// Last decision failure `(ask_id, reason)`: the overlay shows it and
    /// keeps the ask open and actionable.
    pub decision_error: Option<(String, DecisionFailure)>,
    /// Decision keys stay host-owned after the overlay closes until their
    /// key-up, so OS auto-repeat never reaches the pane beneath.
    held_decision_keys: HashSet<egui::Key>,
    /// Transient status hint in the path bar (e.g. `Cmd+Alt+B` with no asks, or `Esc` hint).
    pub transient_hint: Option<(String, Instant)>,
    /// Monotonic counter for ordering arrivals when timestamps tie.
    pub next_seq: u64,
    /// Notice ids shown to the person (overlay or list opened). Once they are
    /// no longer on screen, they are acknowledged and cleared.
    pub seen_notice_ids: HashSet<String>,
    /// Row ids a live parent agent receives instead of the person (stint 2205).
    routed_to_parent: HashSet<String>,
}

/// Digit keys `1`-`9` map to choice indexes `0..9`.
fn choice_index_for_key(key: Key) -> Option<usize> {
    [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ]
    .iter()
    .position(|k| *k == key)
}

impl AttentionQueueState {
    fn decision_time(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.decision_time_for_test {
            return now;
        }
        Instant::now()
    }

    pub fn ask_count(&self) -> usize {
        self.items
            .iter()
            .filter(|b| b.category == QueueCategory::Ask)
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.items
            .iter()
            .filter(|b| b.category == QueueCategory::Failed)
            .count()
    }

    pub fn total_count(&self) -> usize {
        self.items.len()
    }

    /// Unresolved asks filed in exactly `ctx_id`. The one count every surface
    /// (cards, atlas nodes, queue list) shows for a context.
    pub fn ask_count_for_context(&self, ctx_id: u64) -> usize {
        self.items
            .iter()
            .filter(|b| b.category == QueueCategory::Ask && b.context_id == ctx_id)
            .count()
    }

    pub fn ask_count_for_context_subtree(
        &self,
        root_ctx_id: u64,
        router: &crate::workspace::router::WorkspaceRouter,
    ) -> usize {
        self.items
            .iter()
            .filter(|b| {
                b.category == QueueCategory::Ask
                    && context_is_in_subtree(b.context_id, root_ctx_id, router)
            })
            .count()
    }

    pub fn first_ask_for_context(&self, ctx_id: u64) -> Option<&QueueBar> {
        self.items
            .iter()
            .find(|b| b.category == QueueCategory::Ask && b.context_id == ctx_id)
    }

    /// The click approval `pane_id` is parked on, from the rows the bell
    /// counts (stint 2032).
    pub fn approval_wait_for_pane(&self, pane_id: u64) -> Option<&QueueBar> {
        self.items.iter().find(|b| {
            b.category == QueueCategory::Ask
                && b.pane_id == pane_id
                && matches!(
                    b.source,
                    QueueSource::BrokerPending { .. } | QueueSource::EventConsent { .. }
                )
        })
    }

    pub fn first_ask_for_pane(&self, pane_id: u64) -> Option<&QueueBar> {
        self.items
            .iter()
            .find(|b| b.category == QueueCategory::Ask && b.pane_id == pane_id)
    }
}

pub fn context_is_in_subtree(
    ctx_id: u64,
    ancestor_id: u64,
    router: &crate::workspace::router::WorkspaceRouter,
) -> bool {
    if ctx_id == ancestor_id {
        return true;
    }
    let mut cur = Some(ctx_id);
    let mut guard = 0;
    while let Some(id) = cur {
        if id == ancestor_id {
            return true;
        }
        guard += 1;
        if guard > 64 {
            break;
        }
        cur = router
            .as_slice()
            .iter()
            .find(|c| c.context_id == id)
            .and_then(|c| c.parent_id);
    }
    false
}

/// Format the count summary in the Attention Queue header so the same number
/// is never printed twice (`asks == total` collapses to `◆N items`, `asks == 0`
/// omits `◆0`, and `0 < asks < total` shows `◆asks · total items`).
pub(crate) fn format_attention_queue_header_count(asks: usize, total: usize) -> String {
    let noun = if total == 1 { "item" } else { "items" };
    if total == 0 {
        "0 items".to_string()
    } else if asks == 0 {
        format!("{total} {noun}")
    } else if asks >= total {
        let ask_noun = if asks == 1 { "item" } else { "items" };
        format!("◆{asks} {ask_noun}")
    } else {
        format!("◆{asks} · {total} {noun}")
    }
}

/// Visual state for the compact top-right attention mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionMailboxVisualState {
    /// No open items; queue is calm.
    Empty,
    /// One or more open asks require user decisions.
    AsksPresent,
    /// No open asks, but one or more failures require attention.
    Failed,
    /// No asks or failures, but one or more results or notices are ready.
    ResultOrNotice,
}

/// Format the compact mailbox icon and count label for the top-right chrome.
///
/// Returns `(icon, count_text, visual_state)`.
/// - When `total == 0`: `("📭", "0", Empty)`
/// - When `asks > 0`: `("📬", count, AsksPresent)` where count is `{asks}` (when asks == total)
///   or `{asks} · {total}` (when additional non-ask items are present).
/// - When `asks == 0 && failed > 0`: `("📬", "{total}", Failed)`
/// - When `asks == 0 && total > 0`: `("📬", "{total}", ResultOrNotice)`
pub(crate) fn format_attention_mailbox(
    asks: usize,
    failed: usize,
    total: usize,
) -> (&'static str, String, AttentionMailboxVisualState) {
    if total == 0 {
        (
            "\u{1F4ED}",
            "0".to_string(),
            AttentionMailboxVisualState::Empty,
        )
    } else if asks > 0 {
        let count_str = if asks >= total {
            crate::ui::text::compact_count(asks)
        } else {
            format!(
                "{} \u{00B7} {}",
                crate::ui::text::compact_count(asks),
                crate::ui::text::compact_count(total)
            )
        };
        (
            "\u{1F4EC}",
            count_str,
            AttentionMailboxVisualState::AsksPresent,
        )
    } else if failed > 0 {
        (
            "\u{1F4EC}",
            crate::ui::text::compact_count(total),
            AttentionMailboxVisualState::Failed,
        )
    } else {
        (
            "\u{1F4EC}",
            crate::ui::text::compact_count(total),
            AttentionMailboxVisualState::ResultOrNotice,
        )
    }
}
