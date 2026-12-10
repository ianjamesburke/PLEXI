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

use crate::app::approval_keyboard::choice_index_for_key;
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
    /// Transient status hint in the path bar (e.g. `Cmd+Alt+B` with no asks, or `Esc` hint).
    pub transient_hint: Option<(String, Instant)>,
    /// Monotonic counter for ordering arrivals when timestamps tie.
    pub next_seq: u64,
    /// Notice ids shown to the person (overlay or list opened). Once they are
    /// no longer on screen, they are acknowledged and cleared.
    pub seen_notice_ids: HashSet<String>,
}

impl AttentionQueueState {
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
                && matches!(b.source, QueueSource::BrokerPending { .. })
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

impl PlexiApp {
    /// Single entry for every host-owned decision intent (digit, Enter, click).
    /// Injected input (pane send/key/click/drag, host key) shares a frame flag
    /// that is never set for desktop events; such a frame can never decide.
    fn request_decision_overlay_option(&mut self, option_idx: usize) {
        let Some(overlay) = self.attention_queue.decision_overlay.as_ref() else {
            return;
        };
        if self.synthetic_input_frame {
            log::info!(
                "decision_overlay: rejected synthetic decision ask_id={}",
                overlay.ask_id
            );
            return;
        }
        if matches!(overlay.source, QueueSource::Notification { .. }) {
            if self.attention_queue.pending_notification_decision.is_none() {
                self.attention_queue.pending_notification_decision =
                    Some((overlay.ask_id.clone(), option_idx));
                self.ctx.request_repaint();
            }
        } else {
            self.pick_decision_overlay_option(option_idx);
        }
    }

    pub(crate) fn service_pending_notification_decision(&mut self) -> bool {
        let Some((ask_id, option_idx)) = self.attention_queue.pending_notification_decision.take()
        else {
            return false;
        };
        if self
            .attention_queue
            .decision_overlay
            .as_ref()
            .is_some_and(|overlay| overlay.ask_id == ask_id)
        {
            self.pick_decision_overlay_option(option_idx);
        } else {
            log::info!(
                "attention_queue: queued notification decision no longer active id={ask_id}"
            );
        }
        true
    }
    /// Returns the currently focused pane ID at the active context/window,
    /// including `conjoined_parent_focus` when focused on a conjoined parent column.
    pub fn active_focused_pane_id(&self) -> Option<u64> {
        if let Some(parent_id) = self
            .conjoined_parent()
            .filter(|id| self.conjoined_parent_focus == Some(*id))
        {
            return Some(parent_id);
        }
        let win = self.windows.get(self.active_window)?;
        let tile = win.focused_pane?;
        let pane_tile = match win.tree.tiles.get(tile) {
            Some(egui_tiles::Tile::Pane(_)) => Some(tile),
            Some(egui_tiles::Tile::Container(_)) => win.find_first_pane_in(tile),
            None => None,
        }?;
        match win.tree.tiles.get(pane_tile) {
            Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
            _ => None,
        }
    }

    /// Inject a synthetic or test bar into the attention queue and recompute order.
    /// Never opens the decision overlay automatically (R39).
    #[allow(dead_code)]
    pub fn enqueue_attention_bar(&mut self, mut bar: QueueBar) {
        if self.attention_queue.answered_ask_ids.contains(&bar.id)
            || self.attention_queue.dismissed_ids.contains(&bar.id)
        {
            return;
        }
        // Coalesce identical unresolved asks from the same pane.
        if bar.category == QueueCategory::Ask {
            if let Some(existing) = self.attention_queue.synthetic_items.iter_mut().find(|b| {
                b.id == bar.id
                    || (b.category == QueueCategory::Ask
                        && b.pane_id == bar.pane_id
                        && !bar.command_text.is_empty()
                        && b.command_text == bar.command_text
                        && b.summary == bar.summary)
            }) {
                existing.summary = bar.summary;
                return;
            }
        } else if self
            .attention_queue
            .synthetic_items
            .iter()
            .any(|b| b.id == bar.id)
        {
            return;
        }
        if bar.options.is_empty() {
            if bar.category == QueueCategory::Ask {
                bar.options = default_ask_options();
            } else if bar.category == QueueCategory::Notice {
                bar.options = acknowledge_options();
            }
        }
        bar.locked = false;
        self.attention_queue.synthetic_items.push(bar);
        self.sync_attention_queue();
    }

    /// Convenience helper for tests/callers to inject an Ask for a pane.
    #[allow(dead_code)]
    pub fn enqueue_ask(
        &mut self,
        id: impl Into<String>,
        pane_id: u64,
        command_text: impl Into<String>,
        created_at_ms: u64,
        options: Vec<QueueOption>,
    ) {
        let id = id.into();
        let command_text = command_text.into();
        let (context_id, pane_name, context_path) = self.describe_pane_for_queue(pane_id);
        self.enqueue_attention_bar(QueueBar {
            ask: None,
            id: id.clone(),
            category: QueueCategory::Ask,
            pane_id,
            pane_name,
            context_id,
            context_path,
            summary: command_text.clone(),
            command_text,
            options,
            created_at_ms,
            locked: false,
            source: QueueSource::Synthetic { id },
        });
    }

    /// Convenience helper for tests/callers to inject any queue category bar.
    #[allow(dead_code)]
    pub fn enqueue_queue_item(
        &mut self,
        id: impl Into<String>,
        category: QueueCategory,
        pane_id: u64,
        summary: impl Into<String>,
        created_at_ms: u64,
    ) {
        let id = id.into();
        let summary = summary.into();
        let (context_id, pane_name, context_path) = self.describe_pane_for_queue(pane_id);
        self.enqueue_attention_bar(QueueBar {
            ask: None,
            id: id.clone(),
            category,
            pane_id,
            pane_name,
            context_id,
            context_path,
            summary: summary.clone(),
            command_text: summary,
            options: if category == QueueCategory::Ask {
                default_ask_options()
            } else if category == QueueCategory::Notice {
                acknowledge_options()
            } else {
                Vec::new()
            },
            created_at_ms,
            locked: false,
            source: QueueSource::Synthetic { id },
        });
    }

    /// A desktop history row stays visible when its source terminal has gone.
    /// Only the same lifetime can supply a live destination or a pane title.
    pub(super) fn record_source_pane(
        &self,
        owner: &crate::broker::principal::RecordOwner,
        hint: Option<u64>,
    ) -> Option<u64> {
        use crate::broker::principal::RecordOwner;
        match owner {
            RecordOwner::Pane(pane) => self
                .pane_principal(pane.number())
                .filter(|current| current == pane)
                .map(|current| current.number()),
            RecordOwner::Legacy(_) => None,
            RecordOwner::Actor { .. } | RecordOwner::Host(_) => hint,
        }
    }

    /// Resolve `(context_id, pane_id, pane_name, context_path)` for a queue item
    /// from its optional pane and context bindings, without drifting with the
    /// currently focused window when either binding is known.
    pub(crate) fn resolve_queue_item_origin(
        &self,
        explicit_pane_id: Option<u64>,
        explicit_context_id: Option<u64>,
    ) -> (u64, u64, String, String) {
        let valid_ctx = explicit_context_id
            .filter(|&cid| cid != 0 && self.router.as_slice().iter().any(|c| c.context_id == cid));
        let valid_pane = explicit_pane_id.filter(|&pid| pid != 0);

        if let Some(pid) = valid_pane {
            if let Some((win_idx, _)) = self.find_pane_in_any_window(pid) {
                let win = &self.windows[win_idx];
                let ctx_id = win.context_id;
                let pane_name = win
                    .panes
                    .get(&pid)
                    .and_then(|p| {
                        p.as_terminal()
                            .and_then(|t| t.name.as_deref())
                            .or_else(|| p.as_view().map(|a| a.name.as_str()))
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("pane-{pid}"));
                let ctx_path = self.context_breadcrumb_string(ctx_id);
                return (ctx_id, pid, pane_name, ctx_path);
            }
            let ctx_id = valid_ctx.unwrap_or(0);
            let ctx_path = self.context_breadcrumb_string(ctx_id);
            return (ctx_id, pid, format!("pane-{pid}"), ctx_path);
        }

        let ctx_id = valid_ctx.unwrap_or(0);
        (
            ctx_id,
            0,
            "Unknown source".to_string(),
            self.context_breadcrumb_string(ctx_id),
        )
    }

    pub(crate) fn describe_pane_for_queue(&self, pane_id: u64) -> (u64, String, String) {
        let (ctx_id, _, pane_name, ctx_path) = self.resolve_queue_item_origin(Some(pane_id), None);
        (ctx_id, pane_name, ctx_path)
    }

    pub fn context_breadcrumb_string(&self, context_id: u64) -> String {
        let mut chain = Vec::new();
        let mut cur = Some(context_id);
        let mut guard = 0;
        while let Some(cid) = cur {
            guard += 1;
            if guard > 32 {
                break;
            }
            if let Some(ctx) = self.router.as_slice().iter().find(|c| c.context_id == cid) {
                chain.push(ctx.name.displayed().to_string());
                cur = ctx.parent_id;
            } else {
                break;
            }
        }
        chain.reverse();
        if chain.is_empty() {
            "workspace".to_string()
        } else {
            chain.join(" › ")
        }
    }

    /// Recomputes `self.attention_queue.items` from all live sources, applying:
    /// 1. Category ordering: `Ask` -> `Failed` -> `Result` -> `Done`, oldest first within each.
    /// 2. Focus-lock rule (R38): focused pane's unresolved ask stays at index 0 with `locked = true`.
    /// 3. Stale overlay check: if the open Decision Overlay's ask or pane disappeared, closes/marks it.
    pub fn sync_attention_queue(&mut self) {
        let live_context_ids: HashSet<u64> = self
            .router
            .as_slice()
            .iter()
            .map(|c| c.context_id)
            .collect();

        // Prune synthetic items whose context was dissolved.
        self.attention_queue
            .synthetic_items
            .retain(|b| b.context_id == 0 || live_context_ids.contains(&b.context_id));

        let mut bars: Vec<QueueBar> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        // 1. Synthetic / explicitly queued items.
        for item in &self.attention_queue.synthetic_items {
            if self.attention_queue.answered_ask_ids.contains(&item.id)
                || self.attention_queue.dismissed_ids.contains(&item.id)
            {
                continue;
            }
            let mut b = item.clone();
            if b.context_id == 0 || !live_context_ids.contains(&b.context_id) {
                let (ctx_id, pane_id, pane_name, _) =
                    self.resolve_queue_item_origin((b.pane_id != 0).then_some(b.pane_id), None);
                b.context_id = ctx_id;
                b.pane_id = pane_id;
                if b.pane_name.is_empty() {
                    b.pane_name = pane_name;
                }
            }
            b.context_path = self.context_breadcrumb_string(b.context_id);
            b.locked = false;
            seen_ids.insert(b.id.clone());
            bars.push(b);
        }

        // 2. PermissionMonitor pending requests & open_needs_you items.
        // Display only. Outside the host there are no broker items to show.
        let monitor =
            PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap_or_else(|error| {
                log::error!("attention: no permission monitor in this process: {error}");
                PermissionMonitor::ephemeral()
            });
        for (p_idx, pending) in monitor.host_records().pending().into_iter().enumerate() {
            let req_id = pending.pending_request_id.clone();
            if self.attention_queue.answered_ask_ids.contains(&req_id) || seen_ids.contains(&req_id)
            {
                continue;
            }
            let explicit_ctx = pending
                .context_id
                .filter(|&id| id != 0 && live_context_ids.contains(&id));
            let hint = pending
                .resource_id
                .as_deref()
                .and_then(|s| s.strip_prefix("pane:"))
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| {
                    pending.instance_id.filter(|&pid| {
                        pid != 0
                            && self.find_pane_in_any_window(pid).is_some_and(|(wi, _)| {
                                explicit_ctx.is_none_or(|cid| self.windows[wi].context_id == cid)
                            })
                    })
                });
            let explicit_pane = self.record_source_pane(&pending.owner, hint);
            let (context_id, pane_id, pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let created_ms = 500_000 + p_idx as u64;
            // No pane asked: the folder did.
            let pane_name = if pending.tool == crate::broker::secret_folder::USE_FOLDER_TOOL {
                "Saved secrets".to_string()
            } else {
                pane_name
            };
            let is_cli_operation = pending
                .tool
                .starts_with(crate::broker::gate::CLI_OPERATION_TOOL_PREFIX);
            let is_plugin_admission = matches!(
                pending.tool.as_str(),
                crate::host::plugin_admission::LOAD_INSTALLED_TOOL
                    | crate::host::plugin_admission::TRUST_FOLDER_TOOL
            );
            let is_secret_folder =
                pending.tool == crate::broker::secret_folder::USE_FOLDER_TOOL;
            let is_secret = crate::broker::command_secret_tool(&pending.tool)
                && (pending.actor_id == crate::broker::principal::EXTERNAL_ID
                    || pending.tool == "secret.exec");
            let is_outside_dashboard_read = pending.tool
                == <crate::broker::permit::ReadDashboard as crate::broker::permit::Operation>::NAME
                && pending.actor_id == crate::broker::principal::EXTERNAL_ID;
            // Who asks and where, host-derived, then the scopes. The person's
            // own asks (a folder's secrets) need no header.
            let actor_type = match &pending.owner {
                crate::broker::principal::RecordOwner::Actor { actor_type, .. } => Some(*actor_type),
                _ => None,
            };
            let plugin = actor_type == Some(crate::broker::ActorType::Plugin);
            let header = (actor_type != Some(crate::broker::ActorType::User)).then(|| format!(
                "{}{} in {}",
                self.approval_actor_label(&pending.owner),
                if plugin { " (plugin name is self-declared)" } else { "" },
                crate::host::guest_text::escape_untrusted(
                    &pending.workspace_root.display().to_string(),
                    false
                ),
            ));
            let cmd_text = header
                .into_iter()
                .chain(pending.ask.lines())
            .collect::<Vec<_>>()
            .join("\n");
            seen_ids.insert(req_id.clone());
            bars.push(QueueBar {
                id: req_id.clone(),
                category: QueueCategory::Ask,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: if monitor
                    .host_records()
                    .run(&req_id)
                    .is_some_and(|record| record.run_outcome.as_deref() == Some("retry_required"))
                {
                    format!(
                        "{} stopped waiting. Approve, then retry {}.",
                        self.approval_actor_label(&pending.owner),
                        pending.tool.replace("__", " / ")
                    )
                } else if is_secret {
                    format!(
                        "{} wants: {}",
                        pending.ask.caller().map_or_else(
                            || self.approval_actor_label(&pending.owner),
                            |caller| crate::host::guest_text::escape_untrusted(caller, false)
                        ),
                        pending.ask.summary()
                    )
                } else if is_cli_operation {
                    format!(
                        "{} wants to run a program on this computer",
                        self.approval_actor_label(&pending.owner)
                    )
                } else if pending.tool == crate::host::plugin_admission::TRUST_FOLDER_TOOL {
                    "A plugin folder wants to load in Plexi".to_string()
                } else if is_secret_folder {
                    "A folder wants to use saved secrets".to_string()
                } else if is_plugin_admission {
                    format!(
                        "Plugin {} is not bundled with Plexi and wants to load",
                        crate::host::guest_text::shown(&pending.actor_id)
                    )
                } else {
                    format!(
                        "{} wants to use {}",
                        self.approval_actor_label(&pending.owner),
                        pending.tool.replace("__", " / ")
                    )
                },
                command_text: cmd_text,
                options: {
                    let options = if is_outside_dashboard_read {
                        outside_dashboard_ask_options()
                    } else if pending.tool == "pane.send" {
                        pane_send_ask_options()
                    } else if is_cli_operation {
                        cli_operation_ask_options()
                    } else if is_secret_folder {
                        secret_folder_ask_options()
                    } else if is_plugin_admission {
                        plugin_admission_ask_options()
                    } else {
                        default_ask_options()
                    };
                    options
                        .into_iter()
                        .filter_map(|mut option| {
                            if option.key == "allow_always" {
                                if is_secret {
                                    return None;
                                }
                                if !ApprovalChoice::Always.allowed_for(&pending.owner) {
                                    pending.owner.pane()?;
                                    option.key = "allow_session".to_string();
                                    option.label = if pending.tool == "pane.send" {
                                        "Allow any text to any pane until this pane closes"
                                    } else {
                                        "Allow until this pane closes"
                                    }
                                    .to_string();
                                }
                            }
                            Some(option)
                        })
                        .collect()
                },
                created_at_ms: created_ms,
                locked: false,
                source: QueueSource::BrokerPending { request_id: req_id },
                ask: Some(pending.ask),
            });
        }

        let open_items = monitor.host_records().open();
        for item in &open_items {
            if item.kind == NeedsYouKind::BlockedRun
                && item.summary == super::claude_question::TOOL
                && open_items.iter().any(|question| {
                    question.is_claude_question()
                        && question.actor == item.actor
                        && question
                            .details
                            .as_ref()
                            .and_then(|d| d.session_id.as_ref())
                            == item.details.as_ref().and_then(|d| d.session_id.as_ref())
                })
            {
                continue;
            }
            if self.attention_queue.answered_ask_ids.contains(&item.id)
                || self.attention_queue.dismissed_ids.contains(&item.id)
                || seen_ids.contains(&item.id)
            {
                continue;
            }
            let explicit_pane = item
                .details
                .as_ref()
                .and_then(|d| d.pane_id)
                .filter(|&id| id != 0)
                .or_else(|| item.actor.pane().map(|owner| owner.number()))
                .or_else(|| {
                    item.resource
                        .strip_prefix("pane:")
                        .and_then(|s| s.parse::<u64>().ok())
                })
                .or_else(|| {
                    item.run_tag
                        .as_deref()
                        .and_then(|s| s.strip_prefix("pane:"))
                        .and_then(|s| s.parse::<u64>().ok())
                });
            let explicit_pane = self.record_source_pane(&item.actor, explicit_pane);
            let explicit_ctx = item
                .details
                .as_ref()
                .and_then(|d| d.context_id)
                .filter(|&id| id != 0);
            let (context_id, mut pane_id, pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let category = if item.kind == NeedsYouKind::AgentDone {
                QueueCategory::Done
            } else if item.kind == NeedsYouKind::Integrity {
                // One notice per (kind, resource), however many restarts filed it.
                let key = format!("notice:{}", item.resource);
                if !seen_ids.insert(key) {
                    continue;
                }
                QueueCategory::Notice
            } else {
                QueueCategory::Ask
            };
            let choices = item
                .details
                .as_ref()
                .map(|d| match d.claude_questions.first() {
                    Some(question) => question
                        .options
                        .iter()
                        .map(|opt| crate::host::guest_text::shown(&opt.label))
                        .collect(),
                    None => d.choices.clone(),
                })
                .unwrap_or_default();
            let recommend = item.details.as_ref().and_then(|d| d.recommend.clone());
            let is_question =
                matches!(item.kind, NeedsYouKind::Question | NeedsYouKind::BlockedRun);
            let options = if is_question && !choices.is_empty() {
                choices
                    .into_iter()
                    .enumerate()
                    .map(|(idx, c)| {
                        let recommended = match recommend.as_deref() {
                            Some(r) => c == r,
                            None => c.contains("(Recommended)") || c.contains('★') || idx == 0,
                        };
                        QueueOption {
                            key: format!("choice_{}", idx + 1),
                            label: c,
                            recommended,
                        }
                    })
                    .collect()
            } else if matches!(
                item.kind,
                NeedsYouKind::ApprovalClick
                    | NeedsYouKind::PermissionChange
                    | NeedsYouKind::PolicyChange
                    | NeedsYouKind::PermissionRequest
                    | NeedsYouKind::Keychain
            ) {
                vec![
                    QueueOption {
                        key: "approve".into(),
                        label: "Approve".into(),
                        recommended: false,
                    },
                    QueueOption {
                        key: "deny".into(),
                        label: "Deny".into(),
                        recommended: false,
                    },
                ]
            } else if category == QueueCategory::Notice {
                acknowledge_options()
            } else {
                Vec::new()
            };
            if options.is_empty() && explicit_pane.is_none() {
                pane_id = 0;
            }
            seen_ids.insert(item.id.clone());
            bars.push(QueueBar {
                ask: None,
                id: item.id.clone(),
                category,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: item.summary.clone(),
                command_text: if item.resource.is_empty() {
                    item.summary.clone()
                } else {
                    format!("{} — {}", item.resource, item.summary)
                },
                options,
                created_at_ms: (item.created_at.max(0) as u64).saturating_mul(1000),
                locked: false,
                source: QueueSource::NeedsYou {
                    request_id: item.id.clone(),
                    is_question: is_question
                        && item.details.as_ref().is_some_and(|d| {
                            !d.choices.is_empty() || !d.claude_questions.is_empty()
                        }),
                    dismissible: item.is_typed_question(),
                },
            });
        }

        // 3. Former notifications (`self.pending_notifications`) -> fed into Attention Queue (R41).
        for (n_idx, notif) in self.pending_notifications.iter().enumerate() {
            if self.notification_is_snoozed(notif) {
                continue;
            }
            let bar_id = format!("notify-{}", notif.notify_id);
            if self.attention_queue.answered_ask_ids.contains(&bar_id)
                || self.attention_queue.dismissed_ids.contains(&bar_id)
                || seen_ids.contains(&bar_id)
            {
                continue;
            }
            let src_pane = notif.agent_source_pane();
            if src_pane != 0
                && notif.body == super::claude_question::TOOL
                && open_items.iter().any(|item| {
                    item.is_claude_question()
                        && item
                            .actor
                            .pane()
                            .is_some_and(|owner| owner.number() == src_pane)
                })
            {
                continue;
            }
            let explicit_pane = (src_pane != 0).then_some(src_pane);
            let explicit_ctx = (notif.source_context_id != 0).then_some(notif.source_context_id);
            let (context_id, mut pane_id, mut pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let is_ask = notif.required
                || !notif.options.is_empty()
                || notif.input_prompt.is_some()
                || !matches!(notif.kind, plexi_protocol::NotifyKind::Message);
            let plugin_receiver = !notif.tombstoned
                && self
                    .windows
                    .iter()
                    .find_map(|win| win.panes.get(&notif.sender_pane_id))
                    .and_then(|pane| pane.as_view())
                    .is_some_and(|app| app.runtime.supports_notify_action());
            let response_receiver = notif.response_file.is_some();
            let uncertain = notif.delivery_unknown;
            let option_indices: Vec<usize> = notif
                .options
                .iter()
                .enumerate()
                .filter_map(|(idx, option)| {
                    let host_receiver = option
                        .host_action
                        .as_deref()
                        .and_then(|action| action.strip_prefix("pane_focus:"))
                        .and_then(|id| id.parse::<u64>().ok())
                        .is_some_and(|id| self.find_pane_in_any_window(id).is_some());
                    (!uncertain && (plugin_receiver || response_receiver || host_receiver))
                        .then_some(idx)
                })
                .collect();
            let options = if !option_indices.is_empty() {
                option_indices
                    .iter()
                    .enumerate()
                    .map(|(idx, source_idx)| {
                        let c = &notif.options[*source_idx];
                        QueueOption {
                            key: if c.value.is_empty() {
                                c.label.clone()
                            } else {
                                c.value.clone()
                            },
                            label: c.label.clone(),
                            recommended: idx == 0,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // A row is an ask only while the person has a route to answer it:
            // a live choice, or a pane to open. Anything else can be dismissed.
            let live_pane =
                explicit_pane.is_some_and(|id| self.find_pane_in_any_window(id).is_some());
            if is_ask && options.is_empty() && !live_pane {
                pane_id = 0;
            }
            let (category, options) = if notif.host_integrity {
                pane_name = notif.host_source_label().to_string();
                (QueueCategory::Notice, acknowledge_options())
            } else if is_ask && (!options.is_empty() || live_pane) {
                (QueueCategory::Ask, options)
            } else {
                (QueueCategory::Result, options)
            };
            let summary = if notif.body.is_empty() {
                notif.title.clone()
            } else {
                format!("{}: {}", notif.title, notif.body)
            };
            let summary = if uncertain {
                format!("Outcome unknown — {summary}")
            } else {
                summary
            };
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options,
                created_at_ms: 800_000 + n_idx as u64,
                locked: false,
                source: QueueSource::Notification {
                    notify_id: notif.notify_id.clone(),
                    option_indices,
                },
            });
        }

        // 4. Child result events -> QueueCategory::Result / Failed.
        for (&res_pane_id, ev) in &self.child_result_events {
            let bar_id = format!("child-result-{res_pane_id}");
            if self.attention_queue.dismissed_ids.contains(&bar_id) || seen_ids.contains(&bar_id) {
                continue;
            }
            let (context_id, pane_name, context_path) = self.describe_pane_for_queue(res_pane_id);
            let category = if ev.status.eq_ignore_ascii_case("failed")
                || ev.status.eq_ignore_ascii_case("error")
            {
                QueueCategory::Failed
            } else {
                QueueCategory::Result
            };
            let summary = ev
                .summary
                .clone()
                .unwrap_or_else(|| format!("{} ({})", ev.child_agent, ev.status));
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category,
                pane_id: res_pane_id,
                pane_name: if ev.child_agent.is_empty() {
                    pane_name
                } else {
                    ev.child_agent.clone()
                },
                context_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options: Vec::new(),
                created_at_ms: ev.finished_at_epoch_secs.saturating_mul(1000),
                locked: false,
                source: QueueSource::ChildResult {
                    pane_id: res_pane_id,
                },
            });
        }

        // 5. Live pane agent states not already represented above.
        let mut agent_entries: Vec<(u64, u64, String, plexi_protocol::PaneAgentState)> =
            Vec::new();
        for win in &self.windows {
            for (&pid, pane) in win.panes.iter() {
                if let Some(ag) = pane.agent().cloned() {
                    let pname = pane
                        .as_terminal()
                        .and_then(|t| t.name.as_deref())
                        .or_else(|| pane.as_view().map(|a| a.name.as_str()))
                        .map(str::to_string)
                        .unwrap_or_else(|| ag.agent.clone());
                    agent_entries.push((win.context_id, pid, pname, ag));
                }
            }
        }
        for (ctx_id, pid, pname, ag) in agent_entries {
            if !self.attention_queue.dismissed_ids.is_empty()
                && !matches!(
                    ag.state,
                    plexi_protocol::AgentState::Failed
                        | plexi_protocol::AgentState::Blocked
                        | plexi_protocol::AgentState::ExitedUnreported
                )
            {
                self.attention_queue
                    .dismissed_ids
                    .remove(&format!("agent-failed-{pid}"));
            }
            let (cat, prefix) = match ag.state {
                plexi_protocol::AgentState::NeedsYou => {
                    if bars
                        .iter()
                        .any(|b| b.category == QueueCategory::Ask && b.pane_id == pid)
                    {
                        continue;
                    }
                    (QueueCategory::Ask, "agent-ask")
                }
                plexi_protocol::AgentState::Failed
                | plexi_protocol::AgentState::Blocked
                | plexi_protocol::AgentState::ExitedUnreported => {
                    if bars.iter().any(|b| {
                        b.pane_id == pid
                            && (b.category == QueueCategory::Failed
                                || (ag.state == plexi_protocol::AgentState::Blocked
                                    && b.category == QueueCategory::Ask))
                    }) {
                        continue;
                    }
                    (QueueCategory::Failed, "agent-failed")
                }
                plexi_protocol::AgentState::Completed => {
                    if bars.iter().any(|b| b.pane_id == pid) {
                        continue;
                    }
                    (QueueCategory::Done, "agent-done")
                }
                _ => continue,
            };
            let bar_id = format!("{prefix}-{pid}");
            if self.attention_queue.answered_ask_ids.contains(&bar_id)
                || self.attention_queue.dismissed_ids.contains(&bar_id)
                || seen_ids.contains(&bar_id)
            {
                continue;
            }
            let context_path = self.context_breadcrumb_string(ctx_id);
            let summary = ag
                .detail
                .clone()
                .unwrap_or_else(|| format!("{} {}", ag.agent, cat.label()));
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category: cat,
                pane_id: pid,
                pane_name: pname,
                context_id: ctx_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options: Vec::new(),
                created_at_ms: 2_000_000 + pid,
                locked: false,
                source: QueueSource::AgentState { pane_id: pid },
            });
        }

        // Sort by (category, created_at_ms) — oldest first within each category (R37).
        bars.sort_by(|a, b| {
            a.category
                .cmp(&b.category)
                .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
        });

        // Apply the Focus-Lock Rule (R38):
        // When the focused pane has an unresolved ask, that ask is item 0 with a lock mark
        // and stays item 0 under any arrivals until answered or focus leaves the pane.
        let focused_pane = self.active_focused_pane_id();
        if let Some((locked_pane, ref locked_id)) = self.attention_queue.locked_ask {
            let still_valid = Some(locked_pane) == focused_pane
                && bars.iter().any(|b| {
                    b.category == QueueCategory::Ask
                        && b.pane_id == locked_pane
                        && &b.id == locked_id
                });
            if !still_valid {
                self.attention_queue.locked_ask = None;
            }
        }
        if self.attention_queue.locked_ask.is_none() {
            if let Some(fp) = focused_pane {
                if let Some(first_for_fp) = bars
                    .iter()
                    .find(|b| b.category == QueueCategory::Ask && b.pane_id == fp)
                {
                    self.attention_queue.locked_ask = Some((fp, first_for_fp.id.clone()));
                }
            }
        }
        if let Some((locked_pane, ref locked_id)) = self.attention_queue.locked_ask {
            if let Some(pos) = bars.iter().position(|b| {
                b.category == QueueCategory::Ask && b.pane_id == locked_pane && &b.id == locked_id
            }) {
                let mut locked_bar = bars.remove(pos);
                locked_bar.locked = true;
                bars.insert(0, locked_bar);
            }
        }

        self.attention_queue.items = bars;

        self.clear_seen_notices();

        // Check if an open Decision Overlay's target pane died or ask resolved externally.
        if let Some(ref overlay) = self.attention_queue.decision_overlay {
            let is_notice = self
                .attention_queue
                .items
                .iter()
                .any(|b| b.id == overlay.ask_id && b.category == QueueCategory::Notice);
            let independent_notification_route =
                matches!(overlay.source, QueueSource::Notification { .. })
                    && self
                        .attention_queue
                        .items
                        .iter()
                        .any(|bar| bar.id == overlay.ask_id && !bar.options.is_empty());
            let unbound_host_decision = overlay.pane_id == 0
                && matches!(
                    overlay.source,
                    QueueSource::BrokerPending { .. } | QueueSource::NeedsYou { .. }
                )
                && self
                    .attention_queue
                    .items
                    .iter()
                    .any(|bar| bar.id == overlay.ask_id && !bar.options.is_empty());
            let uncertain_notification = match &overlay.source {
                QueueSource::Notification { notify_id, .. } => self
                    .pending_notifications
                    .iter()
                    .any(|n| &n.notify_id == notify_id && n.delivery_unknown),
                _ => false,
            };
            let pane_alive = is_notice
                || independent_notification_route
                || unbound_host_decision
                || uncertain_notification
                || self.find_pane_in_any_window(overlay.pane_id).is_some();
            let grouped_withdrawn = overlay.grouped.is_some()
                && !self
                    .attention_queue
                    .items
                    .iter()
                    .any(|bar| bar.id == overlay.ask_id);
            if grouped_withdrawn {
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
            } else if !pane_alive {
                log::info!(
                    "decision_overlay: closing because target pane {} died",
                    overlay.pane_id
                );
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
                self.attention_queue.transient_hint =
                    Some(("No longer needed (pane closed)".to_string(), Instant::now()));
            }
        }
    }

    /// Acknowledge every open integrity record sharing the notice's resource,
    /// so a restart loop cannot leave duplicates behind.
    fn acknowledge_notice(&mut self, notice_id: &str) {
        let notification = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == notice_id)
            .and_then(|b| match &b.source {
                QueueSource::Notification { notify_id, .. } => Some(notify_id.clone()),
                _ => None,
            });
        if let Some(notify_id) = notification {
            self.remove_notification(&notify_id);
            self.attention_queue
                .dismissed_ids
                .insert(notice_id.to_string());
            self.attention_queue.seen_notice_ids.remove(notice_id);
            log::info!("attention_queue: acknowledged notice {notice_id}");
            return;
        }
        let resource = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == notice_id)
            .and_then(|b| match &b.source {
                QueueSource::NeedsYou { request_id, .. } => Some(request_id.clone()),
                _ => None,
            })
            .and_then(|rid| {
                PermissionMonitor::for_profile(&crate::config::config_dir())
                    .ok()?
                    .host_records()
                    .open()
                    .into_iter()
                    .find(|r| r.id == rid)
                    .map(|r| r.resource)
            });
        let mut ids = vec![notice_id.to_string()];
        if let Some(resource) = resource {
            if let Ok(monitor) = PermissionMonitor::for_profile(&crate::config::config_dir()) {
                ids.extend(
                    monitor
                        .host_records()
                        .open()
                        .into_iter()
                        .filter(|r| r.kind == NeedsYouKind::Integrity && r.resource == resource)
                        .map(|r| r.id),
                );
            }
        }
        ids.sort();
        ids.dedup();
        for id in ids {
            if let Err(error) = self.refuse_from_desktop(&id, "notice acknowledge") {
                log::warn!("attention_queue: acknowledge {id} not persisted: {error}");
            }
            self.attention_queue.dismissed_ids.insert(id);
        }
        self.attention_queue.seen_notice_ids.remove(notice_id);
        log::info!("attention_queue: acknowledged notice {notice_id}");
    }

    fn remove_notification(&mut self, notify_id: &str) {
        self.pending_notifications
            .retain(|n| n.notify_id != notify_id);
        self.save_notifications();
    }

    /// Notices that were shown and are no longer on screen are acknowledged.
    fn clear_seen_notices(&mut self) {
        if self.attention_queue.open {
            self.mark_notices_seen();
        }
        if self.attention_queue.seen_notice_ids.is_empty() {
            return;
        }
        let on_screen = self
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|o| o.ask_id.clone());
        let list_open = self.attention_queue.open;
        let stale: Vec<String> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| {
                b.category == QueueCategory::Notice
                    && self.attention_queue.seen_notice_ids.contains(&b.id)
                    && !list_open
                    && on_screen.as_deref() != Some(b.id.as_str())
            })
            .map(|b| b.id.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for id in &stale {
            self.acknowledge_notice(id);
        }
        self.attention_queue
            .items
            .retain(|b| !stale.contains(&b.id));
    }

    fn mark_notices_seen(&mut self) {
        let ids: Vec<String> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| b.category == QueueCategory::Notice)
            .map(|b| b.id.clone())
            .collect();
        self.attention_queue.seen_notice_ids.extend(ids);
    }

    /// Keep the queue's focus-stack opening in step with its visibility, at
    /// every write of `open` or `decision_overlay`: the queue opens on top of
    /// whatever owned input, and leaves the stack when neither shows.
    pub(crate) fn sync_attention_queue_layer(&mut self) {
        let shown = self.attention_queue.open || self.attention_queue.decision_overlay.is_some();
        let kind = crate::app::FocusKind::AttentionQueue;
        if shown && !self.focus_stack.contains(&kind) {
            self.focus_stack.open(kind, None);
            log::info!("focus: AttentionQueue opened on top");
        } else if !shown && self.focus_stack.dismiss(kind).is_some() {
            log::info!("focus: AttentionQueue left the stack");
        }
    }

    /// Toggle the pulled-up attention queue bar list (`Cmd+I`).
    pub fn toggle_attention_queue_list(&mut self) {
        if !self.attention_queue.open {
            self.open_attention_queue_list();
            return;
        }
        self.sync_attention_queue();
        // Covered by another surface: the toggle hands input back to the
        // queue rather than closing it.
        if self.focus_stack.top() != Some(crate::app::FocusKind::AttentionQueue) {
            self.focus_stack
                .promote(crate::app::FocusKind::AttentionQueue);
            log::info!("attention_queue: list brought back to the top");
            return;
        }
        self.attention_queue.open = false;
        self.sync_attention_queue_layer();
        self.sync_attention_queue();
        log::info!("attention_queue: closed list");
    }

    pub(crate) fn open_attention_queue_list(&mut self) {
        self.sync_attention_queue();
        self.attention_queue.open = true;
        self.attention_queue.selected_bar_id =
            self.attention_queue.items.first().map(|bar| bar.id.clone());
        self.attention_queue.scroll_to_selected = true;
        self.attention_queue.list_hint = None;
        self.sync_attention_queue_layer();
        self.mark_notices_seen();
        log::info!(
            "attention_queue: opened list (items={}, asks={})",
            self.attention_queue.total_count(),
            self.attention_queue.ask_count()
        );
    }

    /// Open a decision in place. Optionless asks open their source pane directly.
    pub fn open_decision_overlay_for_ask(&mut self, ask_id: &str) -> bool {
        self.sync_attention_queue();
        let Some(bar) = self
            .attention_queue
            .items
            .iter()
            .find(|b| {
                b.id == ask_id && matches!(b.category, QueueCategory::Ask | QueueCategory::Notice)
            })
            .cloned()
        else {
            return false;
        };
        if bar.category == QueueCategory::Ask && bar.options.is_empty() {
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            self.activate_attention_bar(&bar);
            return true;
        }
        if bar.category == QueueCategory::Notice {
            self.attention_queue.seen_notice_ids.insert(bar.id.clone());
        }
        // The person opening the overlay on real input is the evidence that
        // nothing appeared by surprise (stint 1954); one the host raises, or
        // any open on an injected frame, keeps the arm delay.
        let request = crate::broker::consent::consent_request_key(&bar.id);
        let now = std::time::Instant::now();
        if self.synthetic_input_frame {
            self.attention_queue.decision_guard.focus(request, now);
        } else {
            self.attention_queue.decision_guard.focus_armed(request, now);
        }
        let mut overlay = DecisionOverlayState::from_bar(&bar);
        if let QueueSource::BrokerPending { request_id } = &bar.source {
            if PermissionMonitor::loaded(&crate::config::config_dir())
                .and_then(|monitor| monitor.host_records().pending_id(request_id))
                .is_some_and(|ask| ask.tool == crate::broker::secret_folder::USE_FOLDER_TOOL)
            {
                overlay.question = SECRET_FOLDER_QUESTION.to_string();
            }
        }
        if let QueueSource::NeedsYou {
            request_id,
            is_question: true,
            ..
        } = &bar.source
        {
            let group = PermissionMonitor::loaded(&crate::config::config_dir())
                .and_then(|monitor| monitor.host_records().question(request_id))
                .and_then(|row| row.details)
                .map(|details| details.claude_questions)
                .filter(|questions| !questions.is_empty());
            if let Some(questions) = group {
                overlay.grouped = Some(GroupedQuestionDraft {
                    drafts: vec![QuestionDraft::default(); questions.len()],
                    questions,
                    current: 0,
                });
                overlay.show_grouped_question();
            }
        }
        self.attention_queue.decision_overlay = Some(overlay);
        self.attention_queue.open = false;
        // A decision opens on top of whatever owned input.
        self.focus_stack
            .open(crate::app::FocusKind::AttentionQueue, Some(bar.id.clone()));
        self.sync_attention_queue();
        log::info!(
            "decision_overlay: opened without jumping ask_id={} pane_id={}",
            bar.id,
            bar.pane_id
        );
        true
    }

    pub(crate) fn find_parent_pane_id(&self, pane_id: u64) -> Option<u64> {
        use crate::broker::pane_authority::Spawner;
        if let Some(t) = self
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane_id))
            .and_then(|p| p.as_terminal())
        {
            if Spawner::parse(t.spawned_by.as_deref()).ends_parent_walk() {
                return None;
            }
            if let Some(pid) = t.parent_pane_id {
                return Some(pid);
            }
        }

        if let Some(record) = self
            .fleet_history
            .borrow()
            .iter()
            .rev()
            .find(|r| r.pane_id == pane_id)
        {
            if Spawner::parse(record.spawned_by.as_deref()).ends_parent_walk() {
                return None;
            }
            if let Some(pid) = record.parent_pane_id {
                return Some(pid);
            }
        }

        if let Some(&pid) = self.child_parent_panes.get(&pane_id) {
            return Some(pid);
        }

        None
    }

    pub(crate) fn find_agent_result_artifact_path(&self, pane_id: u64) -> Option<PathBuf> {
        // 1. Check workspace directories from live windows
        for w in &self.windows {
            let md = w
                .path
                .join(".plexi")
                .join("results")
                .join(pane_id.to_string())
                .join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        // 2. Check fleet history closed runs
        if let Some(r) = self
            .fleet_history
            .borrow()
            .iter()
            .rev()
            .find(|r| r.pane_id == pane_id)
        {
            let md = r
                .cwd
                .join(".plexi")
                .join("results")
                .join(pane_id.to_string())
                .join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        // 3. Check profile results directory
        let profile_md = crate::config::config_dir()
            .join("results")
            .join(pane_id.to_string())
            .join("RESULT.md");
        if profile_md.is_file() {
            return Some(profile_md);
        }

        // 4. Check NeedsYou records with preview_refs
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .ok()?;
        for rec in monitor.host_records().open() {
            let rec_pid =
                self.record_source_pane(&rec.actor, rec.details.as_ref().and_then(|d| d.pane_id));
            if rec_pid == Some(pane_id) {
                if let Some(p_str) = rec.details.as_ref().and_then(|d| d.preview_refs.first()) {
                    let p = PathBuf::from(p_str);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                if !rec.resource.starts_with("pane:") && !rec.resource.is_empty() {
                    let p = PathBuf::from(&rec.resource);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }

        // 5. Try resolving through read_persisted_agent_result_in
        if let Ok((json_p, _, _)) = crate::cli::agent::read_persisted_agent_result_in(
            Some(&pane_id.to_string()),
            None,
            &crate::config::config_dir(),
        ) {
            let md = json_p.parent().unwrap_or(Path::new("")).join("RESULT.md");
            if md.is_file() {
                return Some(md);
            }
        }

        None
    }

    /// Profile-scoped fallback used when no persisted result artifact remains.
    ///
    /// This only identifies the fallback; it must stay side-effect-free because
    /// destination resolution is also used for preview and keyboard routing.
    fn fallback_result_artifact_path(&self, pane_id: u64) -> PathBuf {
        crate::config::config_dir()
            .join("results")
            .join(pane_id.to_string())
            .join("RESULT.md")
    }

    /// Materialize the fallback only when the person activates it for viewing.
    fn ensure_fallback_result_artifact(&self, pane_id: u64, path: &Path) -> std::io::Result<()> {
        if path.is_file() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let summary_str = self
            .child_result_events
            .get(&pane_id)
            .and_then(|ev| ev.summary.clone())
            .unwrap_or_else(|| format!("Result for pane {pane_id}"));
        let content = format!("# Agent Result\n\nPane: {pane_id}\n\n{summary_str}\n");
        std::fs::write(path, content)
    }

    /// Resolve the navigation destination for an attention queue item.
    ///
    /// For asks and notices, returns `DecisionOverlay`.
    /// For results:
    /// - If a live parent agent exists, returns `LiveParent(parent_id)` even if child is closed.
    /// - Otherwise (absent parent, non-agent parent, or human-started), falls back to:
    ///   - `SourcePane(pane_id)` if the source pane is still live.
    ///   - `ResultArtifact(path)` if the source pane is closed.
    pub fn resolve_attention_destination(&self, bar: &QueueBar) -> AttentionDestination {
        if bar.category == QueueCategory::Ask && bar.options.is_empty() {
            return AttentionDestination::SourcePane(bar.pane_id);
        }
        if matches!(bar.category, QueueCategory::Ask | QueueCategory::Notice) {
            return AttentionDestination::DecisionOverlay(bar.id.clone());
        }
        if bar.pane_id == 0 {
            return AttentionDestination::SourcePane(0);
        }

        if let Some(parent_id) = self.find_parent_pane_id(bar.pane_id) {
            if let Some(parent_pane) = self.windows.iter().find_map(|w| w.panes.get(&parent_id)) {
                if parent_pane.is_agent_pane() {
                    return AttentionDestination::LiveParent(parent_id);
                }
            }
        }

        if self.find_pane_in_any_window(bar.pane_id).is_some() {
            return AttentionDestination::SourcePane(bar.pane_id);
        }

        AttentionDestination::ResultArtifact(
            self.find_agent_result_artifact_path(bar.pane_id)
                .unwrap_or_else(|| self.fallback_result_artifact_path(bar.pane_id)),
        )
    }

    /// Explicit activation of an attention item from the queue or Tree Atlas.
    ///
    /// For asks with options and notices, opens the Decision Overlay in place.
    /// For optionless asks, jumps to the source pane.
    /// For results, navigates to the resolved destination (live parent, source pane,
    /// or result artifact) while leaving the child result reachable in the queue.
    pub fn activate_attention_bar(&mut self, bar: &QueueBar) -> AttentionDestination {
        let dest = self.resolve_attention_destination(bar);
        log::info!(
            "attention_queue: activating bar id={} category={:?} dest={:?}",
            bar.id,
            bar.category,
            dest
        );

        match &dest {
            AttentionDestination::DecisionOverlay(ask_id) => {
                self.open_decision_overlay_for_ask(ask_id);
            }
            AttentionDestination::LiveParent(parent_id) => {
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                self.jump_to_pane_at_columns(*parent_id);
                log::info!(
                    "attention_queue: navigated result bar_id={} to live parent pane_id={}",
                    bar.id,
                    parent_id
                );
            }
            AttentionDestination::SourcePane(source_id) => {
                if self.find_pane_in_any_window(*source_id).is_none() {
                    self.attention_queue.transient_hint = Some((
                        "Source pane is no longer available".to_string(),
                        Instant::now(),
                    ));
                    log::info!(
                        "attention_queue: source pane unavailable bar_id={} pane_id={}",
                        bar.id,
                        source_id
                    );
                    return dest;
                }
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                let navigated = self.jump_to_pane_at_columns(*source_id);
                if navigated
                    && bar.category == QueueCategory::Failed
                    && self.dismiss_queue_bar(&bar.id)
                {
                    log::info!(
                        "attention_queue: dismissed failed bar on activation id={}",
                        bar.id
                    );
                }
                log::info!(
                    "attention_queue: source pane navigation bar_id={} pane_id={} succeeded={}",
                    bar.id,
                    source_id,
                    navigated
                );
            }
            AttentionDestination::ResultArtifact(path) => {
                self.attention_queue.open = false;
                self.sync_attention_queue_layer();
                if bar.context_id != 0 && self.router.active().context_id != bar.context_id {
                    self.switch_to_context_restoring_last_pane(bar.context_id);
                }
                if let Err(error) = self.ensure_fallback_result_artifact(bar.pane_id, path) {
                    log::warn!(
                        "attention_queue: failed to materialize fallback result artifact {} for bar_id={}: {error}",
                        path.display(),
                        bar.id
                    );
                    return dest;
                }
                let path_str = path.to_string_lossy().into_owned();
                if let Err(e) = self.launch_view_by_id_with_layout(
                    "text-editor",
                    Some("split_h".into()),
                    &[path_str],
                    None,
                ) {
                    log::warn!(
                        "attention_queue: failed to open result viewer for {}: {e}",
                        path.display()
                    );
                } else {
                    log::info!(
                        "attention_queue: opened result artifact {} for bar_id={}",
                        path.display(),
                        bar.id
                    );
                }
            }
        }

        dest
    }

    /// `Cmd+Alt+B`:
    /// - If inside the Decision Overlay: defer current ask and advance to the next ask.
    /// - Else if the focused pane has an open ask: open the Decision Overlay on it.
    /// - Else open the oldest ask.
    /// - If no asks exist: show a 1.5s hint.
    pub fn summon_decision_overlay(&mut self) {
        self.sync_attention_queue();
        let asks: Vec<QueueBar> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| b.category == QueueCategory::Ask)
            .cloned()
            .collect();
        if asks.is_empty() {
            self.attention_queue.transient_hint = Some((NO_ASKS_HINT.to_string(), Instant::now()));
            log::info!("decision_overlay: Cmd+Alt+B with no open asks");
            return;
        }

        if let Some(ref current) = self.attention_queue.decision_overlay {
            let cur_id = current.ask_id.clone();
            let next_ask = asks
                .iter()
                .position(|a| a.id == cur_id)
                .map(|idx| &asks[(idx + 1) % asks.len()])
                .unwrap_or(&asks[0]);
            let next_id = next_ask.id.clone();
            let _ = self.open_decision_overlay_for_ask(&next_id);
            return;
        }

        if let Some(fp) = self.active_focused_pane_id() {
            if let Some(focused_ask) = asks.iter().find(|a| a.pane_id == fp) {
                let id = focused_ask.id.clone();
                let _ = self.open_decision_overlay_for_ask(&id);
                return;
            }
        }

        let oldest_id = asks[0].id.clone();
        let _ = self.open_decision_overlay_for_ask(&oldest_id);
    }

    /// Test hook: the overlay has been on screen past the arm delay.
    #[cfg(test)]
    pub(crate) fn arm_decision_overlay_for_test(&mut self) {
        self.attention_queue
            .decision_guard
            .backdate(crate::broker::consent::ARM_DELAY * 2);
    }

    /// Test hook: the refusal or failure the overlay is showing.
    #[cfg(test)]
    pub(crate) fn decision_overlay_error_for_test(&self) -> Option<String> {
        self.approval_keyboard
            .last_error
            .as_ref()
            .map(|(_, error)| error.to_string())
    }

    /// Evidence from the overlay's guard for one decision on the ask it shows.
    fn witness_overlay_decision(
        &self,
        ask_id: &str,
        target: &str,
        choice: &str,
        refuses: bool,
    ) -> Result<crate::broker::consent::DecisionEvidence, crate::broker::consent::ConsentRefusal>
    {
        self.attention_queue
            .decision_guard
            .witness(crate::broker::consent::ConsentDecision {
                displayed: crate::broker::consent::consent_request_key(ask_id),
                target,
                choice,
                refuses,
                now: std::time::Instant::now(),
                synthetic: self.synthetic_input_frame,
            })
    }

    fn pick_grouped_question_option(&mut self, option_idx: usize) -> bool {
        let Some(overlay) = self.attention_queue.decision_overlay.as_mut() else {
            return false;
        };
        let Some(group) = &mut overlay.grouped else {
            return false;
        };
        let Some(option) = overlay.options.get(option_idx) else {
            return false;
        };
        let question = &group.questions[group.current];
        let draft = &mut group.drafts[group.current];
        match option.key.as_str() {
            "other" => {
                if question.multi_select && draft.other.is_some() {
                    draft.other = None;
                } else {
                    draft.other.get_or_insert_with(String::new);
                    if !question.multi_select {
                        draft.selected.clear();
                    }
                }
                overlay.show_grouped_question();
                return false;
            }
            "submit" => {}
            _ if option_idx < question.options.len() => {
                if question.multi_select {
                    if !draft.selected.insert(option_idx) {
                        draft.selected.remove(&option_idx);
                    }
                    overlay.selected_idx = option_idx;
                    return false;
                }
                draft.other = None;
                draft.selected.clear();
                draft.selected.insert(option_idx);
            }
            _ => return false,
        }
        if draft.answer(question).is_none() {
            overlay.hint = Some(("Choose an answer before continuing.".into(), Instant::now()));
            return false;
        }
        if group.current + 1 < group.questions.len() {
            group.current += 1;
            overlay.hint = None;
            overlay.show_grouped_question();
            return false;
        }
        let Some(answers) = group
            .questions
            .iter()
            .zip(&group.drafts)
            .map(|(q, draft)| draft.answer(q).map(|answer| (&q.question, answer)))
            .collect::<Option<std::collections::BTreeMap<_, _>>>()
        else {
            return false;
        };
        let answer = serde_json::json!(answers).to_string();
        let id = overlay.ask_id.clone();
        let result = self
            .witness_overlay_decision(&id, &id, &answer, false)
            .map_err(DecisionFailure::from)
            .and_then(|evidence| {
                self.answer_from_desktop(evidence, &id, &answer, "decision overlay")
                    .map_err(DecisionFailure::from)
            });
        match result {
            Ok(()) => {
                self.approval_keyboard.last_error = None;
                self.attention_queue.answered_ask_ids.insert(id);
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
                self.sync_attention_queue();
                true
            }
            Err(error) => {
                self.approval_keyboard.last_error = Some((id, error));
                false
            }
        }
    }

    /// Pick option `option_idx` in the open Decision Overlay.
    /// Sends at most one verdict, closes the overlay, and keeps focus on the pane.
    pub fn pick_decision_overlay_option(&mut self, option_idx: usize) -> bool {
        if self
            .attention_queue
            .decision_overlay
            .as_ref()
            .is_some_and(|overlay| overlay.grouped.is_some())
        {
            if self.synthetic_input_frame {
                return false;
            }
            return self.pick_grouped_question_option(option_idx);
        }
        let Some(overlay) = self.attention_queue.decision_overlay.clone() else {
            return false;
        };
        let Some(option) = overlay.options.get(option_idx).cloned() else {
            return false;
        };
        if !self
            .attention_queue
            .answered_ask_ids
            .insert(overlay.ask_id.clone())
        {
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            return false;
        }

        // Remove from synthetic items if present.
        self.attention_queue
            .synthetic_items
            .retain(|b| b.id != overlay.ask_id);

        // Dispatch through the underlying host approval / notification channel.
        match &overlay.source {
            QueueSource::BrokerPending { request_id } => {
                let monitor = match PermissionMonitor::for_profile(&crate::config::config_dir()) {
                    Ok(monitor) => monitor,
                    Err(error) => {
                        log::error!("decision_overlay: {error}");
                        self.approval_keyboard.last_error =
                            Some((request_id.clone(), error.to_string().into()));
                        return false;
                    }
                };
                let choice = match option.key.as_str() {
                    "allow_always" => ApprovalChoice::Always,
                    "allow_session" => ApprovalChoice::Session,
                    "deny" => ApprovalChoice::Deny,
                    _ => ApprovalChoice::Once,
                };
                let decided = self
                    .witness_overlay_decision(
                        &overlay.ask_id,
                        request_id,
                        &format!("{choice:?}"),
                        choice == ApprovalChoice::Deny,
                    )
                    .map_err(DecisionFailure::from)
                    .and_then(|evidence| {
                        monitor
                            .decide_pending(&evidence, request_id, choice)
                            .map_err(DecisionFailure::from)
                    });
                match decided {
                    Ok(()) => self.approval_keyboard.last_error = None,
                    Err(error) => {
                        // #2886: a failed decision must be visible and retryable.
                        // Keep the overlay open and show the error inside it.
                        log::warn!(
                            "decision_overlay: decide {request_id} option={} failed: {error}",
                            option.key
                        );
                        self.approval_keyboard.last_error = Some((request_id.clone(), error));
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        return false;
                    }
                }
            }
            QueueSource::NeedsYou {
                request_id,
                is_question,
                ..
            } => {
                if option.key == "acknowledge" {
                    self.acknowledge_notice(request_id);
                } else {
                    let result = if *is_question {
                        self.witness_overlay_decision(
                            &overlay.ask_id,
                            request_id,
                            &option.label,
                            false,
                        )
                        .map_err(DecisionFailure::from)
                        .and_then(|evidence| {
                            self.answer_from_desktop(
                                evidence,
                                request_id,
                                &option.label,
                                "decision overlay",
                            )
                            .map_err(DecisionFailure::from)
                        })
                    } else if option.key != "deny"
                        && !option.label.eq_ignore_ascii_case("deny")
                        && !option.label.eq_ignore_ascii_case("dismiss")
                    {
                        self.witness_overlay_decision(&overlay.ask_id, request_id, "approve", false)
                            .map_err(DecisionFailure::from)
                            .and_then(|evidence| {
                                self.approve_from_desktop(evidence, request_id, "decision overlay")
                                    .map_err(DecisionFailure::from)
                            })
                    } else {
                        self.refuse_from_desktop(request_id, "decision overlay")
                            .map_err(DecisionFailure::from)
                    };
                    match result {
                        Ok(()) => self.approval_keyboard.last_error = None,
                        Err(error) => {
                            log::info!(
                                "decision_overlay: needs_you decision failed id={request_id}; retaining overlay for review: {error}"
                            );
                            self.approval_keyboard.last_error = Some((request_id.clone(), error));
                            self.attention_queue
                                .answered_ask_ids
                                .remove(&overlay.ask_id);
                            return false;
                        }
                    }
                }
            }
            // The host's own notice has no producer to answer: its one option
            // is the queue's Acknowledge, which no `option_indices` entry backs.
            QueueSource::Notification { option_indices, .. }
                if option_indices.is_empty() && option.key == "acknowledge" =>
            {
                self.acknowledge_notice(&overlay.ask_id);
            }
            QueueSource::Notification {
                notify_id,
                option_indices,
            } => {
                if self
                    .pending_notifications
                    .iter()
                    .any(|n| &n.notify_id == notify_id && n.delivery_unknown)
                {
                    self.attention_queue
                        .answered_ask_ids
                        .remove(&overlay.ask_id);
                    self.approval_keyboard.last_error = Some((overlay.ask_id.clone(), "The action may already have happened. Check the recipient before taking further action.".into()));
                    return false;
                }
                if let Some(pos) = self
                    .pending_notifications
                    .iter()
                    .position(|n| &n.notify_id == notify_id)
                {
                    self.pending_notifications[pos].delivery_unknown = true;
                    if let Err(error) = self.try_save_notifications() {
                        self.pending_notifications[pos].delivery_unknown = false;
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        self.approval_keyboard.last_error = Some((
                            overlay.ask_id.clone(),
                            format!("Could not record this decision; no action was sent: {error}")
                                .into(),
                        ));
                        log::warn!("decision_overlay: notification attempt not recorded id={notify_id}: {error}", notify_id = crate::host::guest_text::shown(notify_id));
                        return false;
                    }
                    let n = self.pending_notifications.remove(pos);
                    let host_action = n
                        .options
                        .get(
                            option_indices
                                .get(option_idx)
                                .copied()
                                .unwrap_or(usize::MAX),
                        )
                        .and_then(|o| o.host_action.clone());
                    let delivered = self.deliver_notify_action(
                        n.sender_pane_id,
                        n.notify_id.clone(),
                        option.label.clone(),
                        Some(option.key.clone()),
                        n.response_file.clone(),
                        host_action,
                    );
                    if delivered != crate::app::notifications::NotifyDelivery::Delivered {
                        self.pending_notifications.insert(pos, n);
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        let message = match delivered {
                            crate::app::notifications::NotifyDelivery::Unavailable => {
                                self.pending_notifications[pos].delivery_unknown = false;
                                if let Err(error) = self.try_save_notifications() {
                                    self.pending_notifications[pos].delivery_unknown = true;
                                    log::warn!("decision_overlay: could not persist unavailable outcome id={notify_id}: {error}", notify_id = crate::host::guest_text::shown(notify_id));
                                    "The outcome could not be saved. Check the recipient before taking further action."
                                } else {
                                    "The recipient is no longer available."
                                }
                            },
                            crate::app::notifications::NotifyDelivery::OutcomeUnknown => {
                                "The action may already have happened. Check the recipient before taking further action."
                            },
                            crate::app::notifications::NotifyDelivery::Delivered => "The response was delivered.",
                        };
                        self.approval_keyboard.last_error =
                            Some((overlay.ask_id.clone(), message.into()));
                        log::warn!("decision_overlay: notification response failed id={notify_id}; outcome={delivered:?}", notify_id = crate::host::guest_text::shown(notify_id));
                        return false;
                    }
                    self.save_notifications();
                } else {
                    self.attention_queue
                        .answered_ask_ids
                        .remove(&overlay.ask_id);
                    self.approval_keyboard.last_error = Some((
                        overlay.ask_id.clone(),
                        "This request is no longer available.".into(),
                    ));
                    log::info!(
                        "decision_overlay: notification no longer available id={notify_id}",
                        notify_id = crate::host::guest_text::shown(notify_id)
                    );
                    return false;
                }
            }
            QueueSource::AgentState { pane_id } => {
                log::warn!(
                    "decision_overlay: agent state has no response endpoint pane_id={pane_id}"
                );
                self.attention_queue
                    .answered_ask_ids
                    .remove(&overlay.ask_id);
                return false;
            }
            QueueSource::ChildResult { .. } | QueueSource::Synthetic { .. } => {
                if option.key == "acknowledge" {
                    self.acknowledge_notice(&overlay.ask_id);
                }
            }
        }

        // The broker already logs the Needs You outcome without the answer.
        if !matches!(overlay.source, QueueSource::NeedsYou { .. }) {
            log::info!(
                "decision_overlay: host decision recorded ask_id={} pane_id={} option={}:{}",
                overlay.ask_id,
                overlay.pane_id,
                option_idx,
                option.key
            );
        }
        self.record_agent_interaction(overlay.pane_id, "answer");
        self.attention_queue.decision_overlay = None;
        self.sync_attention_queue_layer();
        self.sync_attention_queue();
        true
    }

    /// Handle keyboard input when the Decision Overlay is open.
    /// Consumes all bare keys and `Esc` / `Cmd+Esc` / `Cmd+Alt+B`.
    pub(crate) fn handle_decision_overlay_input(
        &mut self,
        input: &mut PlexiInput,
    ) -> KeyDisposition {
        if self.attention_queue.decision_overlay.is_none() {
            return KeyDisposition::Passthrough;
        }
        if self.synthetic_input_frame {
            input.clear();
            log::info!("decision_overlay: rejected synthetic keyboard input");
            return KeyDisposition::Consumed;
        }

        // Plain Esc (and Cmd+Esc / Ctrl+Esc alias) closes the overlay leaving the ask queued.
        if input.consume_key(egui::Modifiers::NONE, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::Escape)
            || input.consume_key(egui::Modifiers::CTRL, Key::Escape)
        {
            log::info!("decision_overlay: closed via Esc (ask remains queued)");
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            self.sync_attention_queue();
            input.clear();
            return KeyDisposition::Consumed;
        }

        // Cmd+Alt+B inside the overlay defers and cycles to the next ask.
        let cmd_alt = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        let ctrl_alt = egui::Modifiers::CTRL | egui::Modifiers::ALT;
        if input.consume_key(cmd_alt, Key::B) || input.consume_key(ctrl_alt, Key::B) {
            self.summon_decision_overlay();
            input.clear();
            return KeyDisposition::Consumed;
        }

        if let Some(overlay) = self.attention_queue.decision_overlay.as_ref() {
            let editing_other = overlay
                .grouped
                .as_ref()
                .is_some_and(|group| group.current().1.other.is_some())
                && self
                    .ctx
                    .memory(|memory| memory.has_focus(egui::Id::new(OTHER_ANSWER_FIELD)));
            if editing_other {
                if input.consume_key(egui::Modifiers::NONE, Key::Enter) {
                    let option_idx = overlay.options.len() - 1;
                    self.hold_decision_key_until_release(Key::Enter);
                    self.request_decision_overlay_option(option_idx);
                    input.clear();
                }
                return KeyDisposition::Consumed;
            }
        }

        // Check non-repeating key presses for j/k, Enter, 1-9.
        let mut move_delta: i32 = 0;
        let mut pick_enter = false;
        let mut pick_digit: Option<usize> = None;

        for ev in input.events() {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = ev
            {
                if modifiers.command || modifiers.ctrl || modifiers.alt {
                    continue;
                }
                match key {
                    Key::J | Key::ArrowDown => {
                        move_delta = 1;
                    }
                    Key::K | Key::ArrowUp => {
                        move_delta = -1;
                    }
                    Key::Enter if !*repeat => {
                        self.hold_decision_key_until_release(*key);
                        pick_enter = true;
                    }
                    _ if !*repeat => {
                        if let Some(idx) = choice_index_for_key(*key) {
                            self.hold_decision_key_until_release(*key);
                            pick_digit = Some(idx);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(digit_idx) = pick_digit {
            let len = self
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|o| o.options.len())
                .unwrap_or(0);
            if digit_idx < len {
                self.request_decision_overlay_option(digit_idx);
            }
            input.clear();
            return KeyDisposition::Consumed;
        }

        if pick_enter {
            let idx = self
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|o| o.selected_idx)
                .unwrap_or(0);
            self.request_decision_overlay_option(idx);
            input.clear();
            return KeyDisposition::Consumed;
        }

        if move_delta != 0 {
            let bumped = if let Some(ref mut ov) = self.attention_queue.decision_overlay {
                let len = ov.options.len();
                if len == 0 {
                    false
                } else if move_delta > 0 {
                    if ov.selected_idx + 1 < len {
                        ov.selected_idx += 1;
                        false
                    } else {
                        true
                    }
                } else if ov.selected_idx > 0 {
                    ov.selected_idx -= 1;
                    false
                } else {
                    true
                }
            } else {
                false
            };
            if bumped {
                self.record_edge_bump(if move_delta > 0 {
                    crate::host::keys::Direction::Down
                } else {
                    crate::host::keys::Direction::Up
                });
            }
        }

        // Swallow all remaining bare keys and paste events while overlay is open.
        input.clear();
        KeyDisposition::Consumed
    }

    /// Handle keyboard input when the Attention Queue list (`Cmd+I`) is open.
    /// Bars never answer inline (`a`/`d` do nothing); `j`/`k` move selection,
    /// `Enter` opens the selected item,
    /// `x` dismisses non-ask bars and questions with nothing to pick.
    pub(crate) fn handle_attention_queue_list_input(
        &mut self,
        input: &mut PlexiInput,
    ) -> KeyDisposition {
        if !self.attention_queue.open {
            return KeyDisposition::Passthrough;
        }
        if input.consume_key(egui::Modifiers::NONE, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::Escape)
            || input.consume_key(egui::Modifiers::CTRL, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::I)
            || input.consume_key(egui::Modifiers::CTRL, Key::I)
        {
            self.sync_attention_queue();
            self.attention_queue.open = false;
            self.sync_attention_queue_layer();
            self.sync_attention_queue();
            log::info!("attention_queue: closed list");
            input.clear();
            return KeyDisposition::Consumed;
        }

        let mut move_delta: i32 = 0;
        let mut press_enter = false;
        let mut press_x = false;

        for ev in input.events() {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = ev
            {
                if modifiers.command || modifiers.ctrl || modifiers.alt {
                    continue;
                }
                match key {
                    Key::J | Key::ArrowDown => move_delta = 1,
                    Key::K | Key::ArrowUp => move_delta = -1,
                    Key::Enter if !*repeat => press_enter = true,
                    Key::X if !*repeat => press_x = true,
                    _ => {}
                }
            }
        }

        if press_enter || press_x {
            if let Some(id) = self.attention_queue.selected_bar_id.clone() {
                if let Some(bar) = self.resolve_queue_bar(&id) {
                    if press_enter {
                        self.activate_attention_bar(&bar);
                    } else {
                        self.dismiss_queue_selection(&bar);
                    }
                }
            } else if press_enter {
                self.sync_attention_queue();
                if self.attention_queue.items.is_empty() {
                    self.attention_queue.open = false;
                    self.sync_attention_queue_layer();
                }
            }
        } else if move_delta != 0 {
            self.sync_attention_queue();
            let queue = &mut self.attention_queue;
            let selected_id = queue.selected_bar_id.as_deref();
            let position = queue
                .items
                .iter()
                .position(|bar| Some(bar.id.as_str()) == selected_id);
            let next = match position {
                None => queue.items.first(),
                Some(pos) if move_delta > 0 => queue.items.get(pos + 1),
                Some(pos) => pos.checked_sub(1).and_then(|prev| queue.items.get(prev)),
            };
            if let Some(bar) = next {
                queue.selected_bar_id = Some(bar.id.clone());
                queue.scroll_to_selected = true;
                queue.list_hint = None;
            } else {
                let direction = if move_delta > 0 {
                    crate::host::keys::Direction::Down
                } else {
                    crate::host::keys::Direction::Up
                };
                self.record_edge_bump(direction);
            }
        }

        // Unbound bare keys (including `a`, `d`, `1-9`) are swallowed and never answer or leak.
        input.clear();
        KeyDisposition::Consumed
    }

    /// Resolve an action against the current list, even if its last paint showed
    /// a different order or included a row that has since disappeared.
    fn resolve_queue_bar(&mut self, bar_id: &str) -> Option<QueueBar> {
        self.sync_attention_queue();
        let bar = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == bar_id)
            .cloned();
        self.attention_queue.list_hint = if bar.is_none() {
            log::info!("attention_queue: row action refused because id={bar_id} is gone");
            Some((MISSING_QUEUE_ROW_HINT.to_string(), Instant::now()))
        } else {
            None
        };
        bar
    }

    fn dismiss_queue_selection(&mut self, bar: &QueueBar) {
        if let QueueSource::NeedsYou {
            request_id,
            dismissible: true,
            ..
        } = &bar.source
        {
            let index = self.queue_row_index(&bar.id);
            if let Err(error) = self.dismiss_typed_question(request_id) {
                log::info!("attention: dismiss {request_id} not applied: {error}");
                self.attention_queue.list_hint = Some((error, Instant::now()));
                self.sync_attention_queue();
            } else {
                self.sync_attention_queue();
                self.select_row_after_dismiss(&bar.id, index);
            }
        } else if bar.category == QueueCategory::Ask {
            // `x` never dismisses an ask the person can decide (R37).
            self.record_edge_bump(crate::host::keys::Direction::Right);
        } else {
            self.dismiss_resolved_queue_bar(bar);
        }
    }

    /// Dismiss a non-ask bar by ID (`Failed`, `Result`, `Done`). Never dismisses an `Ask`.
    pub fn dismiss_queue_bar(&mut self, bar_id: &str) -> bool {
        self.resolve_queue_bar(bar_id)
            .is_some_and(|bar| self.dismiss_resolved_queue_bar(&bar))
    }

    fn dismiss_resolved_queue_bar(&mut self, bar: &QueueBar) -> bool {
        if bar.category == QueueCategory::Ask {
            return false;
        }
        let index = self.queue_row_index(&bar.id);
        self.attention_queue.dismissed_ids.insert(bar.id.clone());
        self.attention_queue
            .synthetic_items
            .retain(|b| b.id != bar.id);
        match &bar.source {
            QueueSource::Notification { notify_id, .. } => self.remove_notification(notify_id),
            QueueSource::NeedsYou { request_id, .. } => {
                match PermissionMonitor::for_profile(&crate::config::config_dir()) {
                    Ok(monitor) => {
                        if let Err(error) = monitor.dismiss_needs_you_at_desktop(request_id) {
                            log::info!("attention: dismiss {request_id} failed: {error:?}");
                        }
                    }
                    Err(error) => log::error!("attention: dismiss left item open: {error}"),
                }
            }
            // The outcome stays recorded for waits; `dismissed_ids` hides the item.
            QueueSource::ChildResult { .. }
            | QueueSource::AgentState { .. }
            | QueueSource::BrokerPending { .. }
            | QueueSource::Synthetic { .. } => {}
        }
        self.sync_attention_queue();
        self.select_row_after_dismiss(&bar.id, index);
        true
    }

    fn queue_row_index(&self, bar_id: &str) -> Option<usize> {
        self.attention_queue
            .items
            .iter()
            .position(|bar| bar.id == bar_id)
    }

    /// Both dismiss paths end here, after the queue has re-synced: select the
    /// row now at the dismissed row's `index`, else the one before it. An open
    /// list with nothing left closes.
    fn select_row_after_dismiss(&mut self, dismissed_id: &str, index: Option<usize>) {
        let items = &self.attention_queue.items;
        let next = index
            .and_then(|index| items.get(index).or_else(|| items.last()))
            .map(|bar| bar.id.clone());
        log::info!("attention_queue: dismissed id={dismissed_id} selected={next:?}");
        self.attention_queue.selected_bar_id = next;
        self.attention_queue.scroll_to_selected = true;
        if self.attention_queue.open && self.attention_queue.items.is_empty() {
            self.attention_queue.open = false;
            self.sync_attention_queue_layer();
            log::info!("attention_queue: closed emptied list");
        }
    }

    /// Draw the pulled-up Attention Queue list (`Cmd+I`) and/or the Decision Overlay.
    pub(crate) fn draw_attention_queue_and_decision_overlay(&mut self, ctx: &egui::Context) {
        self.sync_attention_queue();
        // Only the top surface draws and takes hits: a queue covered by the
        // palette or an approval waits beneath it (stint 1391).
        if self.focus_stack.top() != Some(crate::app::FocusKind::AttentionQueue) {
            return;
        }
        if !ctx.will_discard() {
            self.focus_stack.note_drawn(
                crate::app::FocusKind::AttentionQueue,
                ctx.cumulative_pass_nr(),
            );
        }
        if self.attention_queue.open {
            self.draw_attention_queue_list_panel(ctx);
        }
        if self.attention_queue.decision_overlay.is_some() {
            self.draw_decision_overlay_modal(ctx);
        }
    }

    fn draw_attention_queue_list_panel(&mut self, ctx: &egui::Context) {
        if self.attention_queue.selected_bar_id.is_none() {
            self.attention_queue.selected_bar_id =
                self.attention_queue.items.first().map(|bar| bar.id.clone());
        }
        let colors = self.colors;
        let screen = ctx.content_rect();

        let mut scrim_clicked = false;

        // Scrim behind the pulled-up queue list, positioned below the toolbar
        // so the top chrome and mailbox button remain interactively accessible.
        let scrim_rect = Rect::from_min_max(
            Pos2::new(
                screen.min.x,
                screen.min.y + crate::platform::titlebar::toolbar_height(ctx),
            ),
            screen.max,
        );
        egui::Area::new(egui::Id::new("attention_queue_scrim"))
            .order(Order::Foreground)
            .fixed_pos(scrim_rect.min)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.painter()
                    .rect_filled(scrim_rect, CornerRadius::ZERO, colors.scrim_queue);
                if ui.allocate_rect(scrim_rect, egui::Sense::click()).clicked() {
                    scrim_clicked = true;
                }
            });

        let panel_w = style::QUEUE_PANEL_W.min(screen.width() - 32.0).max(280.0);
        let pos = Pos2::new(
            screen.max.x - panel_w - style::SPACE_MD,
            screen.min.y
                + (style::PATH_BAR_H + style::SPACE_SM)
                    .max(crate::platform::titlebar::toolbar_height(ctx) + style::SPACE_SM),
        );

        let mut clicked_id = None;
        let mut dismiss_id: Option<String> = None;

        egui::Area::new(egui::Id::new("attention_queue_panel"))
            .order(Order::Tooltip)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(colors.terminal_bg)
                    .stroke(Stroke::new(1.5_f32, colors.border))
                    .corner_radius(style::RADIUS_MOTORWAYS)
                    .shadow(style::motorways_shadow(colors.shadow_flat))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 24.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Attention Queue")
                                    .font(crate::ui::theme::font_medium(style::TEXT_BODY))
                                    .color(colors.text_primary),
                            );
                            let asks = self.attention_queue.ask_count();
                            let total = self.attention_queue.total_count();
                            ui.label(
                                RichText::new(format_attention_queue_header_count(asks, total))
                                    .size(style::TEXT_CAPTION)
                                    .color(if asks > 0 {
                                        colors.zoom_needs
                                    } else {
                                        colors.text_dim
                                    }),
                            );
                            HintBar::new(&[
                                HintGroup::alternatives(&[&["j"], &["k"]], "move"),
                                HintGroup::new(&["Enter"], "open"),
                                HintGroup::new(&["x"], "dismiss"),
                                HintGroup::new(&["Esc"], "close"),
                            ])
                            .inline_status_bar()
                            .show(ui, &colors);
                        });
                        ui.add_space(style::SPACE_SM);

                        if let Some((hint, at)) = &self.attention_queue.list_hint {
                            let remaining =
                                Duration::from_millis(1600).saturating_sub(at.elapsed());
                            if !remaining.is_zero() {
                                ui.label(
                                    RichText::new(hint)
                                        .size(style::TEXT_HINT)
                                        .color(colors.zoom_needs),
                                );
                                ui.add_space(style::SPACE_XS);
                                ctx.request_repaint_after(remaining);
                            }
                        }

                        if self.attention_queue.items.is_empty() {
                            ui.label(
                                RichText::new("Queue is calm — no pending asks or results.")
                                    .size(style::TEXT_CAPTION)
                                    .color(colors.text_dim),
                            );
                            return;
                        }

                        let scroll_to_selected =
                            std::mem::take(&mut self.attention_queue.scroll_to_selected);
                        // Everything below the rows: frame margin, then a gap to the edge.
                        let max_h =
                            (screen.max.y - ui.cursor().top() - 12.0 - style::SPACE_MD).max(0.0);
                        let row_width = crate::ui::list::scroll_content_width(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("attention_queue_scroll")
                            .max_height(max_h)
                            .min_scrolled_height(max_h)
                            .auto_shrink([false, true])
                            .animated(false)
                            .show(ui, |ui| {
                                ui.set_width(row_width);
                                for bar in &self.attention_queue.items {
                                    let is_selected = self.attention_queue.selected_bar_id.as_ref()
                                        == Some(&bar.id);
                                    let state = match bar.category {
                                        QueueCategory::Ask => CardState::NeedsYou,
                                        QueueCategory::Failed => CardState::Failed,
                                        QueueCategory::Result | QueueCategory::Done => {
                                            CardState::Done
                                        }
                                        QueueCategory::Notice => CardState::Idle,
                                    };
                                    let is_ask = bar.category == QueueCategory::Ask;
                                    let subtitle = if bar.locked {
                                        format!("LOCKED · {}", bar.context_path)
                                    } else {
                                        bar.context_path.clone()
                                    };
                                    let spec = CardSpec {
                                        state,
                                        title: &bar.pane_name,
                                        subtitle: &subtitle,
                                        detail: &bar.summary,
                                        badge: Some(if is_ask {
                                            (
                                                format!(
                                                    "{} ▸ {}{}",
                                                    crate::ui::shortcuts::key_text(&["Enter"]),
                                                    if bar.options.is_empty() {
                                                        if self
                                                            .find_pane_in_any_window(bar.pane_id)
                                                            .is_some()
                                                        {
                                                            "Open pane"
                                                        } else {
                                                            "Pane unavailable"
                                                        }
                                                    } else {
                                                        "Decide"
                                                    },
                                                    if matches!(
                                                        bar.source,
                                                        QueueSource::NeedsYou {
                                                            dismissible: true,
                                                            ..
                                                        }
                                                    ) {
                                                        format!(
                                                            " · {} ▸ Dismiss",
                                                            crate::ui::shortcuts::key_text(&["x"])
                                                        )
                                                    } else {
                                                        String::new()
                                                    }
                                                ),
                                                colors.zoom_needs,
                                            )
                                        } else {
                                            ("✕".to_string(), colors.text_dim)
                                        }),
                                    };
                                    let row_w = ui.available_width();
                                    let layout = layout_card(ctx, CardForm::Bar, &spec, row_w);
                                    let (_, row_rect) =
                                        ui.allocate_space(Vec2::new(row_w, layout.height));
                                    if is_selected && scroll_to_selected {
                                        ui.scroll_to_rect(row_rect, None);
                                    }
                                    let clicked = |rect, action| {
                                        let hit = ui.interact(
                                            rect,
                                            egui::Id::new((action, &bar.id)),
                                            Sense::click(),
                                        );
                                        hit.clicked()
                                    };
                                    if clicked(row_rect, "queue_bar_activate") {
                                        clicked_id = Some(bar.id.clone());
                                    }
                                    let badge_rect = paint_card(
                                        &ui.painter_at(row_rect),
                                        row_rect,
                                        &layout,
                                        &spec,
                                        &colors,
                                        colors.tile_bg,
                                        is_selected,
                                    );
                                    if !is_ask
                                        && clicked(
                                            badge_rect.expand2(Vec2::new(4.0, 6.0)),
                                            "queue_bar_dismiss",
                                        )
                                    {
                                        dismiss_id = Some(bar.id.clone());
                                    }
                                    ui.add_space(style::SPACE_XS);
                                }
                            });
                    });
            });

        if scrim_clicked {
            self.toggle_attention_queue_list();
            return;
        }

        if let Some(id) = dismiss_id {
            self.dismiss_queue_bar(&id);
        } else if let Some(id) = clicked_id {
            if let Some(bar) = self.resolve_queue_bar(&id) {
                self.attention_queue.selected_bar_id = Some(id);
                self.activate_attention_bar(&bar);
            }
        }
    }

    fn draw_decision_overlay_modal(&mut self, ctx: &egui::Context) {
        let Some(overlay) = self.attention_queue.decision_overlay.clone() else {
            return;
        };
        let colors = self.colors;
        let screen = ctx.Viewport_rect_fallback();

        // Dark see-through layer over the dimmed pane (`rgba(12, 14, 20, 0.80)`).
        egui::Area::new(egui::Id::new("decision_overlay_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (_, painter) = ui.allocate_painter(screen.size(), Sense::click());
                painter.rect_filled(screen, CornerRadius::ZERO, colors.scrim_decision);
            });

        let modal_w = style::DECISION_MODAL_W
            .min(screen.width() - 32.0)
            .max(300.0);
        let mut picked_option: Option<usize> = None;
        let mut go_back = false;
        let mut other = overlay
            .grouped
            .as_ref()
            .and_then(|group| group.current().1.other.clone());

        let v_margin = 18_i8;
        let max_h = (screen.height() - 2.0 * (style::SPACE_MD + f32::from(v_margin))).max(160.0);

        egui::Area::new(egui::Id::new("decision_overlay_card"))
            .order(Order::Tooltip)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fade_in(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(colors.terminal_bg)
                    .stroke(Stroke::new(2.0_f32, colors.zoom_needs))
                    .corner_radius(style::RADIUS_MOTORWAYS)
                    .shadow(style::motorways_shadow(colors.shadow_flat))
                    .inner_margin(egui::Margin::symmetric(20, v_margin))
                    .show(ui, |ui| {
                        ui.set_width(modal_w);
                        let scroll_out = egui::ScrollArea::vertical()
                            .id_salt("decision_overlay_scroll")
                            .max_height(max_h)
                            .min_scrolled_height(max_h)
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(modal_w);

                                if let Some((err_id, err_msg)) = &self.approval_keyboard.last_error
                                {
                                    if err_id == &overlay.ask_id {
                                        let (line, color) = if err_msg.is_wait() {
                                            (err_msg.to_string(), colors.text_primary)
                                        } else {
                                            (format!("Decision failed: {err_msg}"), colors.danger)
                                        };
                                        ui.label(
                                            RichText::new(line).color(color).size(style::TEXT_HINT),
                                        );
                                    }
                                }

                                // Header: ◆ Needs you · pane_name · context_path
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("◆ NEEDS YOU")
                                            .font(crate::ui::theme::font_medium(
                                                style::TEXT_CAPTION,
                                            ))
                                            .color(colors.zoom_needs),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "· {} ({})",
                                            overlay.pane_name, overlay.context_path
                                        ))
                                        .size(style::TEXT_CAPTION)
                                        .color(colors.text_dim),
                                    );
                                });
                                ui.add_space(style::SPACE_SM);

                                // Question: wrapped in full, the overlay grows to fit.
                                let question_font =
                                    crate::ui::theme::font_medium(style::TEXT_TITLE);
                                wrapped_label(
                                    ui,
                                    &overlay.question,
                                    question_font,
                                    colors.text_primary,
                                    modal_w,
                                );
                                ui.add_space(style::SPACE_SM);

                                if let Some(group) = &overlay.grouped {
                                    let (question, _) = group.current();
                                    ui.label(crate::host::guest_text::shown(&question.header));
                                    if question.multi_select {
                                        ui.label("Select all that apply.");
                                    }
                                    if group.current > 0
                                        && ui.add(
                                            KitButton::new("Previous question", &colors)
                                                .kind(ButtonKind::Ghost)
                                                .size(ButtonSize::Sm)
                                                .focusable(false),
                                        ).clicked()
                                    {
                                        go_back = true;
                                    }
                                } else {
                                    // Command text in monospace block
                                    egui::Frame::NONE
                                        .fill(colors.code_bg)
                                        .stroke(Stroke::new(1.0_f32, colors.border))
                                        .corner_radius(style::RADIUS_BAR)
                                        .inner_margin(egui::Margin::symmetric(12, 10))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            let code_w = ui.available_width();
                                            wrapped_label(
                                                ui,
                                                &overlay.command_text,
                                                FontId::new(
                                                    style::TEXT_CAPTION,
                                                    FontFamily::Monospace,
                                                ),
                                                colors.text_primary,
                                                code_w,
                                            );
                                        });
                                }
                                ui.add_space(style::SPACE_MD);

                                // Options and grouped-question controls. Until the
                                // arm delay passes, rows are dimmed and take no click.
                                let now = Instant::now();
                                let armed = self.attention_queue.decision_guard.input(now, false).armed;
                                if !armed {
                                    ctx.request_repaint_after(
                                        self.attention_queue.decision_guard.remaining(now)
                                            + Duration::from_millis(50),
                                    );
                                }
                                for (idx, opt) in overlay.options.iter().enumerate() {
                                    let is_sel = idx == overlay.selected_idx;
                                    let fill = if is_sel {
                                        colors.focus_fill
                                    } else {
                                        colors.tile_bg
                                    };
                                    let stroke = if is_sel {
                                        Stroke::new(1.5_f32, colors.accent)
                                    } else {
                                        // Same width as the selected stroke so selection never resizes the row.
                                        Stroke::new(1.5_f32, colors.border)
                                    };
                                    let resp = egui::Frame::NONE
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(style::RADIUS_BAR)
                                        .inner_margin(egui::Margin::symmetric(12, 9))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            if !armed {
                                                ui.set_opacity(0.45);
                                            }
                                            if let Some(group) = &overlay.grouped {
                                                let (question, draft) = group.current();
                                                if let Some(choice) = question.options.get(idx) {
                                                    let mut display = opt.clone();
                                                    if draft.selected.contains(&idx) {
                                                        display.label = format!("✓ {}", opt.label);
                                                    }
                                                    paint_option_row(
                                                        ui,
                                                        idx + 1,
                                                        &display,
                                                        &colors,
                                                    );
                                                    let description =
                                                        crate::host::guest_text::shown(
                                                            &choice.description,
                                                        );
                                                    if !description.is_empty() {
                                                        ui.label(
                                                            RichText::new(description)
                                                                .color(colors.text_dim),
                                                        );
                                                    }
                                                } else {
                                                    paint_option_row(ui, idx + 1, opt, &colors);
                                                }
                                            } else {
                                                paint_option_row(ui, idx + 1, opt, &colors);
                                            }
                                        })
                                        .response
                                        .interact(Sense::click());

                                    if overlay.grouped.is_some() {
                                        resp.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                true,
                                                &opt.label,
                                            )
                                        });
                                    }
                                    let rect = resp.rect;
                                    self.approval_buttons.push(crate::app::ApprovalButton {
                                        label: opt.label.clone(),
                                        bounds: [rect.min.x, rect.min.y, rect.max.x, rect.max.y],
                                        pending_request_id: overlay.ask_id.clone(),
                                    });
                                    if armed && resp.clicked_by(egui::PointerButton::Primary) {
                                        picked_option = Some(idx);
                                    }
                                    if opt.key == "other" {
                                        if let Some(value) = &mut other {
                                            crate::ui::text_field::TextField::singleline(
                                                egui::Id::new(OTHER_ANSWER_FIELD),
                                                "Your answer",
                                            )
                                            .surface(crate::ui::focus::SurfaceKey::Overlay(
                                                crate::app::input_owner::OverlaySurface::DecisionOverlay,
                                            ))
                                            .show(ui, value, &colors);
                                        }
                                    }
                                    ui.add_space(style::SPACE_XS);
                                }

                                ui.add_space(style::SPACE_SM);
                                if let Some((ref hint_text, at)) = overlay.hint {
                                    if at.elapsed() < Duration::from_secs(3) {
                                        ui.label(
                                            RichText::new(hint_text)
                                                .size(style::TEXT_HINT)
                                                .color(colors.zoom_needs),
                                        );
                                    }
                                }
                                HintBar::new(&[
                                    HintGroup::new(&["1\u{2013}9"], "pick"),
                                    HintGroup::alternatives(&[&["j"], &["k"]], "move"),
                                    HintGroup::new(&["Enter"], "confirm"),
                                    HintGroup::new(&["Esc"], "close"),
                                ])
                                .show(ui, &colors);
                            });
                        if scroll_out.content_size.y <= scroll_out.inner_rect.height() + 0.5 {
                            ui.ctx().data_mut(|d| {
                                d.remove::<egui::scroll_area::State>(scroll_out.id);
                            });
                        }
                        let card_inner_size = ui.min_rect().size();
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(
                                egui::Id::new("decision_overlay_scroll_metrics"),
                                (
                                    scroll_out.content_size,
                                    scroll_out.inner_rect.size(),
                                    card_inner_size,
                                    scroll_out.id,
                                ),
                            );
                        });
                    });
            });

        if let Some(current) = self.attention_queue.decision_overlay.as_mut() {
            if let Some(group) = &mut current.grouped {
                group.drafts[group.current].other = other;
                if go_back && !self.synthetic_input_frame {
                    group.current -= 1;
                    current.hint = None;
                    current.show_grouped_question();
                }
            }
        }
        if let Some(idx) = picked_option {
            self.request_decision_overlay_option(idx);
        }
    }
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

/// One decision-overlay option row body: index, label, and (when recommended)
/// an inline right-aligned tag. Every row is exactly one body-text line tall;
/// the label ellipsizes to the width the tag leaves, so the tag never grows
/// the row.
fn paint_option_row(
    ui: &mut egui::Ui,
    number: usize,
    opt: &QueueOption,
    colors: &crate::ui::theme::Colors,
) {
    let body_font = crate::ui::theme::font_medium(style::TEXT_BODY);
    let num_font = FontId::new(style::TEXT_CAPTION, FontFamily::Monospace);
    let tag_font = FontId::proportional(style::TEXT_HINT);
    let row_h = ui.fonts_mut(|f| f.row_height(&body_font));
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::hover());
    let painter = ui.painter_at(rect);

    let num = ui.fonts_mut(|f| f.layout_no_wrap(number.to_string(), num_font, colors.accent));
    painter.galley(
        egui::pos2(rect.min.x, rect.center().y - num.size().y / 2.0),
        num.clone(),
        colors.accent,
    );
    let mut right = rect.max.x;
    if opt.recommended {
        let tag = ui.fonts_mut(|f| {
            f.layout_no_wrap("★ Recommended".to_string(), tag_font, colors.zoom_needs)
        });
        right -= tag.size().x;
        painter.galley(
            egui::pos2(right, rect.center().y - tag.size().y / 2.0),
            tag,
            colors.zoom_needs,
        );
        right -= style::SPACE_SM;
    }
    let label_left = rect.min.x + num.size().x + style::SPACE_XS;
    let label = crate::ui::text::elided_galley(
        ui,
        &opt.label,
        body_font,
        (right - label_left).max(0.0),
        crate::ui::text::Side::Trailing,
    );
    painter.galley(
        egui::pos2(label_left, rect.center().y - label.size().y / 2.0),
        label,
        colors.text_primary,
    );
}

/// Label wrapped to `max_w` by [`wrap_text`] with no line cap: every line of
/// the text is shown and the container grows to fit.
fn wrapped_label(ui: &mut egui::Ui, text: &str, font: FontId, color: egui::Color32, max_w: f32) {
    let lines = wrap_text(ui.ctx(), text, font.clone(), max_w, None);
    ui.add(
        egui::Label::new(RichText::new(lines.join("\n")).font(font).color(color))
            .wrap_mode(egui::TextWrapMode::Extend),
    );
}

trait ViewportRectFallback {
    #[allow(non_snake_case)]
    fn Viewport_rect_fallback(&self) -> Rect;
}

impl ViewportRectFallback for egui::Context {
    fn Viewport_rect_fallback(&self) -> Rect {
        self.input(|i| i.Viewport_rect())
    }
}

trait InputViewportRect {
    #[allow(non_snake_case)]
    fn Viewport_rect(&self) -> Rect;
}

impl InputViewportRect for egui::InputState {
    fn Viewport_rect(&self) -> Rect {
        self.content_rect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1743: a pane lifetime is offered once or deny, never a
    /// standing allow, whatever it asks for; a named agent keeps Always.
    #[test]
    fn a_pane_owner_is_offered_a_pane_lifetime_allow() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let root = crate::platform::path::canonical_or_self(&h.workspace_root());
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let pane_owner =
            crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
        let agent = crate::broker::principal::Principal::agent("agent:options-fixture").unwrap();
        let mut asks = Vec::new();
        for (principal, tool, target) in [
            (
                &pane_owner,
                "agents.review",
                crate::broker::TargetType::HostTool,
            ),
            (
                &pane_owner,
                "pane.send",
                crate::broker::TargetType::HostTool,
            ),
            (&agent, "agents.review", crate::broker::TargetType::HostTool),
        ] {
            let call = format!("options-{tool}-{}", principal.actor_id());
            let crate::broker::gate::Admission::Required { pending_request_id } =
                monitor.admit(crate::broker::gate::AdmitRequest {
                    call_id: &call,
                    tool,
                    input_json: &serde_json::json!({"marker": call}).to_string(),
                    principal,
                    actor_scope: crate::broker::ActorScope::Workspace,
                    trust_origin: "host",
                    workspace_root: &root,
                    context_id: 0,
                    package_id: "agents",
                    instance_id: 0,
                    target_type: target,
                })
            else {
                panic!("{tool} must ask");
            };
            asks.push(pending_request_id);
        }
        h.app.sync_attention_queue();
        let options = |id: &str| {
            &h.app
                .attention_queue
                .items
                .iter()
                .find(|bar| bar.id == id)
                .unwrap_or_else(|| panic!("no card for {id}"))
                .options
        };
        let keys = |id: &str| -> Vec<&str> { options(id).iter().map(|o| o.key.as_str()).collect() };
        assert_eq!(keys(&asks[0]), ["allow_once", "allow_session", "deny"]);
        assert_eq!(keys(&asks[1]), ["allow_once", "allow_session", "deny"]);
        assert_eq!(keys(&asks[2]), ["allow_once", "allow_always", "deny"]);
        let pane_send_label = &options(&asks[1])[1].label;
        assert!(
            pane_send_label.contains("any text to any pane"),
            "{pane_send_label}"
        );
        assert!(
            pane_send_label.contains("until this pane closes"),
            "{pane_send_label}"
        );
    }

    #[test]
    fn pane_send_always_option_names_caller_breadth_and_expiry() {
        let options = pane_send_ask_options();
        assert_eq!(options[1].key, "allow_always");
        assert_eq!(
            options[1].label,
            "Allow this workspace caller any text to any pane for 30 days"
        );
    }
    use crate::broker::gate::{NeedsYouFile, NeedsYouKind, PermissionMonitor};
    use crate::testing::HostHarness;

    #[test]
    fn closing_requester_pane_cancels_needs_you_approval() {
        use crate::broker::gate::{Admission, AdmitRequest, ContinuationState, NeedsYouResolution};
        use crate::broker::{ActorScope, TargetType};

        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let context = h.app.router.active().context_id;
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let principal =
            crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
        let workspace = h.workspace_root();
        let id = match monitor.admit(AdmitRequest {
            call_id: "close-requester-test",
            tool: "pane.send",
            input_json: r#"{"pane_id":42,"operation_id":"close-requester-op"}"#,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: context,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Capability,
        }) {
            Admission::Required { pending_request_id } => pending_request_id,
            _ => panic!("expected approval"),
        };
        h.app.sync_attention_queue();
        let before = h.app.attention_queue.ask_count();
        assert!(before > 0);
        let grants = monitor.grant_store().records().len();
        h.app.close_pane_by_id(pane);
        h.app.sync_attention_queue();
        assert_eq!(
            monitor.host_records().question(&id).unwrap().resolution,
            Some(NeedsYouResolution::Retired)
        );
        assert_eq!(h.app.attention_queue.ask_count(), before - 1);
        assert!(!monitor
            .host_records()
            .questions(true)
            .iter()
            .any(|row| row.id == id));
        let list_path = crate::testing::reply::expect("needs-you-list");
        h.app
            .observe_needs_you(&crate::broker::caller::RequestOrigin::HostSystem, "list", None, None, &list_path);
        let list: serde_json::Value =
            crate::testing::reply::json(&list_path);
        assert!(!list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == id));
        let receipt = monitor
            .resolve_needs_you_from(&id, true, crate::broker::gate::ResolveSurface::Desktop)
            .unwrap();
        assert!(receipt.already);
        assert_eq!(receipt.resolution, NeedsYouResolution::Retired);
        assert!(monitor.approve_pending(&id, ApprovalChoice::Once).is_err());
        assert_eq!(monitor.grant_store().records().len(), grants);
        assert_eq!(
            monitor
                .host_records()
                .run("close-requester-op")
                .unwrap()
                .state,
            ContinuationState::Canceled
        );
        assert_eq!(
            monitor
                .host_records()
                .run(&id)
                .unwrap()
                .run_outcome
                .as_deref(),
            Some("ask_gone")
        );
    }

    #[test]
    fn closing_context_cancels_all_requesters_and_context_approvals() {
        use crate::broker::gate::{Admission, AdmitRequest, NeedsYouResolution};
        use crate::broker::{ActorScope, TargetType};
        use crate::host::context::{Context, Window};

        let mut h = HostHarness::new();
        let survivor = h.add_focused_terminal();
        let first = h.add_focused_terminal();
        let second = h.add_focused_terminal();
        let root = h.app.router.active().context_id;
        h.app.set_context_columns(root, vec![vec![survivor]]);
        let context = h.app.next_window_id;
        h.app.next_window_id += 1;
        let window_id = h.app.next_window_id;
        h.app.next_window_id += 1;
        let root_path = h.app.router.active().root.clone();
        h.app.router.push(Context {
            name: "Disposable".into(),
            root: root_path.clone(),
            description: None,
            context_id: context,
            parent_id: None,
            depth: 0,
            parked: false,
        });
        let panes = [first, second]
            .into_iter()
            .map(|id| (id, h.app.windows[0].take_pane(id).unwrap()))
            .collect();
        h.app.windows.push(Window {
            name: String::new(),
            path: root_path,
            tree: egui_tiles::Tree::empty("disposable"),
            panes,
            focused_pane: None,
            zoomed_pane: None,
            grid_x: 0,
            grid_y: 0,
            window_id,
            context_id: context,
            tree_history: Default::default(),
        });
        h.app
            .set_context_columns(context, vec![vec![first], vec![second]]);
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let workspace = h.workspace_root();
        let mut ids = Vec::new();
        for (i, (actor, ctx)) in [
            (first, root),
            (second, root),
            (survivor, context),
            (survivor, root),
        ]
        .into_iter()
        .enumerate()
        {
            let principal =
                crate::broker::principal::Principal::Pane(h.app.pane_principal(actor).unwrap());
            let call = format!("context-close-{i}");
            let args = format!(r#"{{"pane_id":42,"operation_id":"context-close-{i}"}}"#);
            let Admission::Required { pending_request_id } = monitor.admit(AdmitRequest {
                call_id: &call,
                tool: "pane.send",
                input_json: &args,
                principal: &principal,
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: &workspace,
                context_id: ctx,
                package_id: "",
                instance_id: 0,
                target_type: TargetType::Capability,
            }) else {
                panic!("expected approval")
            };
            ids.push(pending_request_id);
        }
        h.app.sync_attention_queue();
        let before = h.app.attention_queue.ask_count();
        let index = h.app.router.position(|c| c.context_id == context).unwrap();
        monitor.fail_audit(true);
        h.app.delete_context(index);
        monitor.fail_audit(false);
        h.app.sync_attention_queue();
        for id in &ids[..3] {
            assert_eq!(
                monitor.host_records().question(id).unwrap().resolution,
                Some(NeedsYouResolution::Retired)
            );
            assert!(monitor.approve_pending(id, ApprovalChoice::Once).is_err());
            assert_eq!(
                monitor.host_records().run(id).unwrap().state,
                crate::broker::gate::ContinuationState::Canceled
            );
        }
        assert!(monitor
            .host_records()
            .questions(true)
            .iter()
            .any(|row| row.id == ids[3]));
        assert_eq!(h.app.attention_queue.ask_count(), before - 3);
    }

    #[test]
    fn unpacking_context_cancels_context_approval_but_preserves_pane() {
        use crate::broker::gate::{Admission, AdmitRequest, NeedsYouResolution};
        use crate::broker::{ActorScope, TargetType};
        use crate::host::context::{Context, Window};
        use crate::host::pane::{Pane, PortalPane};

        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let context = h.app.next_window_id;
        h.app.next_window_id += 1;
        let window_id = h.app.next_window_id;
        h.app.next_window_id += 1;
        let parent = h.app.router.active().context_id;
        let path = h.app.router.active().root.clone();
        h.app.router.push(Context {
            name: "Child".into(),
            root: path.clone(),
            description: None,
            context_id: context,
            parent_id: Some(parent),
            depth: 1,
            parked: false,
        });
        let child_pane = h.app.windows[0].take_pane(pane).unwrap();
        let mut tiles = egui_tiles::Tiles::default();
        let tile = tiles.insert_pane(pane);
        h.app.windows.push(Window {
            name: "Child".into(),
            path,
            tree: egui_tiles::Tree::new("child", tile, tiles),
            panes: [(pane, child_pane)].into_iter().collect(),
            focused_pane: Some(tile),
            zoomed_pane: None,
            grid_x: 0,
            grid_y: 0,
            window_id,
            context_id: context,
            tree_history: Default::default(),
        });
        let portal = pane + 1000000;
        h.app.windows[0]
            .panes
            .insert(
                portal,
                Pane::Portal(Box::new(PortalPane {
                    pane_id: portal,
                    target_context_id: context,
                    context_state: None,
                })),
            )
            .unwrap();
        let mut tiles = egui_tiles::Tiles::default();
        let tile = tiles.insert_pane(portal);
        h.app.windows[0].tree = egui_tiles::Tree::new("parent", tile, tiles);
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let workspace = h.workspace_root();
        let principal =
            crate::broker::principal::Principal::Pane(h.app.pane_principal(pane).unwrap());
        let Admission::Required {
            pending_request_id: id,
        } = monitor.admit(AdmitRequest {
            call_id: "unpack-test",
            tool: "pane.send",
            input_json: r#"{"pane_id":42,"operation_id":"unpack-test"}"#,
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: context,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Capability,
        })
        else {
            panic!("expected approval")
        };
        h.app.dissolve_portal(context);
        assert!(h.app.windows.iter().any(|w| w.panes.contains_key(&pane)));
        assert_eq!(
            monitor.host_records().question(&id).unwrap().resolution,
            Some(NeedsYouResolution::Retired)
        );
        assert!(monitor.approve_pending(&id, ApprovalChoice::Once).is_err());
    }

    // ── Stint 1174: synthetic ingress can never decide a broker request ─────

    use crate::workspace::secrets::{
        InMemoryKeychain, ReadResult, SecretActor, SecretScope, SecretStore,
    };

    const PROTECTED_VALUE: &str = "protected-value";

    /// A real broker pending request (`secret.get` from a pane) with its
    /// Decision Overlay open. "Execution" is the protected read: it returns
    /// the value only after a genuine grant.
    struct BrokerDecision {
        h: HostHarness,
        pane_id: u64,
        monitor: std::sync::Arc<PermissionMonitor>,
        store: InMemoryKeychain,
        actor: SecretActor,
        scope: SecretScope,
        root: tempfile::TempDir,
        /// The fixture folder's own approval, not the decision under test.
        folder_grant: String,
        pending_id: String,
    }

    impl BrokerDecision {
        /// Open and armed, so a refusal in a test can only come from the
        /// input being synthetic, never from how fast the test ran.
        fn new() -> Self {
            let mut f = Self::just_opened();
            f.h.app.arm_decision_overlay_for_test();
            f
        }

        /// The overlay the host raised on its own, inside the arm delay.
        fn just_opened() -> Self {
            Self::opened(true)
        }

        /// The overlay the person opened themselves with real input.
        fn person_opened() -> Self {
            Self::opened(false)
        }

        fn opened(host_raised: bool) -> Self {
            let mut h = HostHarness::new();
            let pane_id = h.add_focused_terminal();
            let root = tempfile::tempdir().unwrap();
            let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
            let store = InMemoryKeychain::new();
            store.set("plexi:ws:CANARY", PROTECTED_VALUE).unwrap();
            let actor = SecretActor {
                // A named agent: a pane is offered no standing choices.
                kind: crate::broker::ActorType::Agent,
                id: "agent:decision-fixture".to_owned(),
            };
            let scope = SecretScope::Workspace {
                id: "ws".into(),
                root: root.path().to_owned(),
            };
            monitor.allow_secret_folder_for_test(root.path(), "ws");
            let folder_grant = monitor.grant_store().records()[0].grant_id.clone();
            let first = Self::read(&monitor, &store, &actor, &scope, root.path(), false);
            let ReadResult::PermissionRequired { pending_id, .. } = first else {
                panic!("expected a pending approval, got {first:?}");
            };
            h.app.sync_attention_queue();
            h.app.synthetic_input_frame = host_raised;
            assert!(h.app.open_decision_overlay_for_ask(&pending_id));
            h.app.synthetic_input_frame = false;
            h.run_frames(2);
            let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
            assert!(
                matches!(&overlay.source, QueueSource::BrokerPending { request_id } if *request_id == pending_id),
                "overlay is not bound to the broker pending request"
            );
            Self {
                h,
                pane_id,
                monitor,
                store,
                actor,
                scope,
                root,
                folder_grant,
                pending_id,
            }
        }

        /// The protected operation, retried exactly as the requester would.
        fn retry_read(&self) -> ReadResult {
            Self::read(
                &self.monitor,
                &self.store,
                &self.actor,
                &self.scope,
                self.root.path(),
                true,
            )
        }

        /// One protected read. A secret approval belongs to the call that
        /// filed it, so the first read and its retry share one call id.
        fn read(
            monitor: &PermissionMonitor,
            store: &InMemoryKeychain,
            actor: &SecretActor,
            scope: &SecretScope,
            root: &std::path::Path,
            claim: bool,
        ) -> ReadResult {
            use crate::broker::gate::AdmitRequest;
            crate::workspace::secrets::read_pane_secret_with(
                monitor,
                store,
                actor,
                crate::workspace::secrets::ReadTarget {
                    name: "CANARY",
                    scope,
                    global_root: root,
                },
                None,
                |req| {
                    let req = AdmitRequest {
                        call_id: "overlay-call",
                        ..req
                    };
                    Some(if claim {
                        monitor.admit_for_use_if(req, None, Some(&|| true))
                    } else {
                        monitor.admit_for_use(req, None)
                    })
                },
            )
            .unwrap()
            .unwrap()
            .result
        }

        /// Zero decision, zero grant, zero execution, overlay still open.
        fn assert_undecided(&self, origin: &str) {
            assert!(
                self.monitor
                    .host_records()
                    .pending_id(&self.pending_id)
                    .is_some(),
                "{origin}: pending request was resolved"
            );
            assert!(
                self.monitor.approval_resolution(&self.pending_id).is_none(),
                "{origin}: a decision was recorded"
            );
            assert!(
                !self
                    .monitor
                    .host_records()
                    .entries()
                    .iter()
                    .filter(|e| e.id != self.folder_grant)
                    .any(|e| e.kind == "allow" || e.kind == "deny"),
                "{origin}: a grant or denial was minted"
            );
            assert!(
                self.h.app.attention_queue.answered_ask_ids.is_empty(),
                "{origin}: ask marked answered"
            );
            assert!(
                self.h.app.attention_queue.decision_overlay.is_some(),
                "{origin}: overlay closed"
            );
            let again = Self::read(
                &self.monitor,
                &self.store,
                &self.actor,
                &self.scope,
                self.root.path(),
                false,
            );
            assert!(
                matches!(again, ReadResult::PermissionRequired { .. }),
                "{origin}: the protected operation executed or changed state"
            );
        }

        /// Queue one batch exactly as `plexi pane send` / `pane key` / `pane click`
        /// do, run a frame through `raw_input_hook`, and prove the synthetic
        /// marker was delivered with the frame (no vacuous pass).
        fn inject_queued(&mut self, events: Vec<egui::Event>, origin: &str) {
            // Production routes call `pane_navigate` before queueing.
            assert!(
                self.h.app.pane_navigate(self.pane_id),
                "{origin}: pane could not be focused"
            );
            self.h
                .app
                .pending_pane_inputs
                .entry(self.pane_id)
                .or_default()
                .push(egui::RawInput {
                    events,
                    ..Default::default()
                });
            self.h.run_frames(1);
            assert!(
                !self.h.app.pending_pane_inputs.contains_key(&self.pane_id),
                "{origin}: batch not delivered"
            );
            assert!(
                self.h.app.synthetic_input_frame,
                "{origin}: delivered frame was not marked synthetic"
            );
            self.assert_undecided(origin);
        }

        fn option_button_center(&self, option_idx: usize) -> egui::Pos2 {
            let button = self
                .h
                .app
                .approval_buttons
                .iter()
                .filter(|b| b.pending_request_id == self.pending_id)
                .nth(option_idx)
                .expect("decision overlay option button");
            egui::pos2(
                (button.bounds[0] + button.bounds[2]) / 2.0,
                (button.bounds[1] + button.bounds[3]) / 2.0,
            )
        }

        fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
            let button = egui::PointerButton::Primary;
            let modifiers = egui::Modifiers::NONE;
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers,
                },
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers,
                },
            ]
        }

        fn press_event(key: egui::Key) -> egui::Event {
            Self::key_edge(key, true)
        }

        fn key_edge(key: egui::Key, pressed: bool) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }
        }

        /// A keystroke as the OS delivers it: press then release.
        fn tap(key: egui::Key) -> Vec<egui::Event> {
            vec![Self::key_edge(key, true), Self::key_edge(key, false)]
        }

        /// Desktop frame releasing every decision key, so stages never leak held keys.
        fn release_keys(&mut self) {
            self.h.frame(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                events: [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Enter,
                ]
                .into_iter()
                .map(|key| Self::key_edge(key, false))
                .collect(),
                ..Default::default()
            });
        }

        pub const BARRAGE_STAGES: usize = 8;

        /// Every production synthetic ingress, aimed at `option_idx` / its digit key.
        fn synthetic_barrage(&mut self, option_idx: usize, digit: egui::Key) {
            for stage in 0..Self::BARRAGE_STAGES {
                self.barrage_stage(stage, option_idx, digit);
            }
        }

        fn barrage_stage(&mut self, stage: usize, option_idx: usize, digit: egui::Key) {
            let center = self.option_button_center(option_idx);
            match stage {
                0 => {
                    // pane key (view pane passthrough): queued Key batches. Text batches from
                    // pane send carry no Key event and are held until a text surface has focus.
                    self.inject_queued(Self::tap(digit), "pane key digit");
                    self.inject_queued(Self::tap(egui::Key::Enter), "pane key enter");
                }
                1 => {
                    // pane click on a builtin pane: queued pointer click on the button.
                    self.inject_queued(Self::click_events(center), "pane click");
                }
                2 => {
                    // pane drag pacing: one pointer batch per frame, press then release.
                    let button = egui::PointerButton::Primary;
                    let modifiers = egui::Modifiers::NONE;
                    let frames = std::collections::VecDeque::from([
                        egui::RawInput {
                            events: vec![
                                egui::Event::PointerMoved(center),
                                egui::Event::PointerButton {
                                    pos: center,
                                    button,
                                    pressed: true,
                                    modifiers,
                                },
                            ],
                            ..Default::default()
                        },
                        egui::RawInput {
                            events: vec![egui::Event::PointerButton {
                                pos: center,
                                button,
                                pressed: false,
                                modifiers,
                            }],
                            ..Default::default()
                        },
                    ]);
                    self.h
                        .app
                        .pending_pane_pointer_frames
                        .insert(self.pane_id, frames);
                    for _ in 0..2 {
                        // A pointer press can move focus to the pane under it; production
                        // re-focuses per request, so do the same before each paced frame.
                        assert!(
                            self.h.app.pane_navigate(self.pane_id),
                            "pane drag: pane could not be focused"
                        );
                        self.h.run_frames(1);
                        assert!(
                            self.h.app.synthetic_input_frame,
                            "pane drag frame not marked synthetic"
                        );
                        self.assert_undecided("pane drag");
                    }
                    assert!(
                        !self
                            .h
                            .app
                            .pending_pane_pointer_frames
                            .contains_key(&self.pane_id),
                        "drag schedule not drained"
                    );
                }
                3 => {
                    // host key IPC: serviced in one pass's `logic`, delivered by
                    // the next pass's `raw_input_hook`.
                    for key in [digit_str(option_idx), "enter".to_string()] {
                        let response = crate::testing::reply::expect(&format!("host-key-{key}"));
                        self.h.inject_ipc(plexi_protocol::HostRequest::HostKey {
                            key: key.clone(),
                            response_file: response.clone(),
                        });
                        self.h.run_frames(2);
                        let body = crate::testing::reply::read_to_string(&response)
                            .expect("host-key request was not handled");
                        assert!(
                            body.contains("\"ok\":true"),
                            "host-key {key} not accepted: {body}"
                        );
                        assert!(
                            self.h.app.synthetic_input_frame,
                            "host-key {key} frame not marked synthetic"
                        );
                        self.assert_undecided(&format!("host key {key}"));
                    }
                }
                4 => {
                    // pane key IPC to the terminal pane writes PTY bytes; it must not reach the overlay.
                    let response = crate::testing::reply::expect("key-pane");
                    self.h.inject_ipc(plexi_protocol::HostRequest::KeyPane {
                        pane_id: self.pane_id,
                        key: digit_str(option_idx),
                        response_file: Some(response.clone()),
                    });
                    self.h.run_frames(1);
                    assert!(crate::testing::reply::answered(&response), "key-pane request was not handled");
                    self.assert_undecided("key-pane ipc");
                }
                5 => {
                    // Mixed frame: a physical key beside injected input fails closed.
                    self.h.inject_ipc(plexi_protocol::HostRequest::HostKey {
                        key: digit_str(option_idx),
                        response_file: crate::testing::reply::expect("mixed"),
                    });
                    // Serviced here; the next pass's hook delivers it beside the press.
                    self.h.run_frames(1);
                    self.h.frame(egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1280.0, 800.0),
                        )),
                        events: Self::tap(digit),
                        ..Default::default()
                    });
                    assert!(self.h.app.synthetic_input_frame);
                    self.assert_undecided("mixed synthetic and physical frame");
                }
                6 => {
                    // egui rewrites `repeat` to `!first_press`: a key already down
                    // from injected input is a held key when a desktop press arrives.
                    self.inject_queued(vec![Self::press_event(digit)], "injected press left held");
                    self.h.press_key(digit, egui::Modifiers::NONE);
                    assert!(
                        !self.h.app.synthetic_input_frame,
                        "desktop frame was marked synthetic"
                    );
                    self.assert_undecided("desktop press of a key held by injected input");
                }
                7 => {
                    // The decision entry point itself refuses while the frame is marked.
                    self.h.app.synthetic_input_frame = true;
                    self.h.app.request_decision_overlay_option(option_idx);
                    self.h.app.synthetic_input_frame = false;
                    self.assert_undecided("direct decision request");
                }
                _ => unreachable!("barrage stage"),
            }
            self.release_keys();
            self.assert_undecided("after release");
        }

        fn physical_key(&mut self, digit: egui::Key) {
            self.h.press_key(digit, egui::Modifiers::NONE);
            assert!(
                !self.h.app.synthetic_input_frame,
                "physical frame was marked synthetic"
            );
        }

        fn physical_click(&mut self, option_idx: usize) {
            let center = self.option_button_center(option_idx);
            self.h.frame(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                events: Self::click_events(center),
                ..Default::default()
            });
            assert!(
                !self.h.app.synthetic_input_frame,
                "physical click frame was marked synthetic"
            );
        }

        fn assert_decided(&self, choice: crate::broker::gate::ApprovalChoice) {
            use crate::broker::gate::ApprovalChoice;
            assert!(
                self.monitor
                    .host_records()
                    .pending_id(&self.pending_id)
                    .is_none(),
                "genuine decision left the request pending"
            );
            assert_eq!(
                self.monitor.approval_resolution(&self.pending_id),
                Some(choice)
            );
            assert!(
                self.h.app.attention_queue.decision_overlay.is_none(),
                "overlay stayed open after decision"
            );
            assert_eq!(
                self.monitor
                    .host_records()
                    .audit()
                    .iter()
                    .filter(|fact| {
                        fact.call_id == "overlay-call"
                            && matches!(fact.kind.as_str(), "grant" | "deny")
                    })
                    .count(),
                1,
                "exactly one decision reached the broker"
            );
            let entry_kind = self
                .monitor
                .host_records()
                .entries()
                .iter()
                .map(|e| e.kind.clone())
                .collect::<Vec<_>>();
            match choice {
                ApprovalChoice::Deny | ApprovalChoice::DenyAlways => {
                    assert!(
                        !matches!(self.retry_read(), ReadResult::Value(_)),
                        "denied request executed"
                    );
                }
                ApprovalChoice::Once
                | ApprovalChoice::Always
                | ApprovalChoice::Session
                | ApprovalChoice::AllowTool => {
                    assert!(
                        matches!(self.retry_read(), ReadResult::Value(ref v) if v.as_str() == PROTECTED_VALUE),
                        "genuine allow did not permit the operation (entries: {entry_kind:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn seeded_broker_decision_overlay_renders_for_visual_review() {
        let mut f = BrokerDecision::new();
        f.h.run_frames(3);
        assert_eq!(
            f.h.app.approval_buttons.len(),
            3,
            "overlay shows the three decision rows"
        );
        let path = std::env::temp_dir().join("plexi-1174-decision-overlay.png");
        f.h.render_png(&path)
            .expect("render seeded decision overlay");
        assert!(path.exists(), "overlay screenshot was not written");
        log::info!(
            "decision_overlay: seeded screenshot written to {}",
            path.display()
        );
        eprintln!("SCREENSHOT {}", path.display());
    }

    fn digit_str(option_idx: usize) -> String {
        (option_idx + 1).to_string()
    }

    fn assert_option(f: &BrokerDecision, option_idx: usize, key: &str) {
        let overlay = f.h.app.attention_queue.decision_overlay.as_ref().unwrap();
        assert_eq!(
            overlay.options[option_idx].key, key,
            "option order changed; digits would target the wrong choice"
        );
    }

    #[test]
    fn armed_overlay_takes_a_physical_approval_at_once() {
        let mut f = BrokerDecision::new();
        f.physical_key(egui::Key::Num1);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
    }

    #[test]
    fn person_opened_overlay_takes_the_first_physical_input() {
        let mut f = BrokerDecision::person_opened();
        f.physical_key(egui::Key::Num1);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
    }

    #[test]
    fn synthetic_open_then_physical_pick_is_held_until_armed() {
        let mut f = BrokerDecision::just_opened();
        f.physical_key(egui::Key::Num1);
        f.assert_undecided("physical pick on a host-raised overlay inside the arm delay");
        f.release_keys();
        f.h.app.arm_decision_overlay_for_test();
        f.physical_key(egui::Key::Num1);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
    }

    #[test]
    fn person_opened_overlay_still_refuses_a_synthetic_pick() {
        let mut f = BrokerDecision::person_opened();
        f.synthetic_barrage(0, egui::Key::Num1);
        f.assert_undecided("synthetic pick on a person-opened overlay");
    }

    #[test]
    fn approval_inside_the_arm_delay_is_held_and_can_be_retried() {
        let mut f = BrokerDecision::just_opened();
        f.physical_key(egui::Key::Num2);
        f.assert_undecided("physical approval inside the arm delay");
        f.release_keys();
        f.h.app.arm_decision_overlay_for_test();
        f.physical_key(egui::Key::Num2);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Always);
    }

    #[test]
    fn synthetic_ingress_cannot_allow_once_but_physical_key_can() {
        let mut f = BrokerDecision::new();
        assert_option(&f, 0, "allow_once");
        f.synthetic_barrage(0, egui::Key::Num1);
        f.physical_key(egui::Key::Num1);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
    }

    #[test]
    fn synthetic_ingress_cannot_grant_always_but_physical_key_can() {
        let mut f = BrokerDecision::new();
        assert_option(&f, 1, "allow_always");
        f.synthetic_barrage(1, egui::Key::Num2);
        f.physical_key(egui::Key::Num2);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Always);
    }

    #[test]
    fn synthetic_ingress_cannot_deny_but_physical_key_can() {
        let mut f = BrokerDecision::new();
        assert_option(&f, 2, "deny");
        f.synthetic_barrage(2, egui::Key::Num3);
        f.physical_key(egui::Key::Num3);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Deny);
    }

    #[test]
    fn physical_enter_confirms_selected_option_after_synthetic_attempts() {
        let mut f = BrokerDecision::new();
        f.synthetic_barrage(0, egui::Key::Num1);
        f.physical_key(egui::Key::Enter);
        f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
    }

    #[test]
    fn synthetic_ingress_cannot_decide_but_physical_click_can_for_every_option() {
        use crate::broker::gate::ApprovalChoice;
        for (idx, key, digit, choice) in [
            (0, "allow_once", egui::Key::Num1, ApprovalChoice::Once),
            (1, "allow_always", egui::Key::Num2, ApprovalChoice::Always),
            (2, "deny", egui::Key::Num3, ApprovalChoice::Deny),
        ] {
            let mut f = BrokerDecision::new();
            assert_option(&f, idx, key);
            f.synthetic_barrage(idx, digit);
            f.physical_click(idx);
            f.assert_decided(choice);
        }
    }

    fn report_attention(h: &mut HostHarness, pane_id: u64) {
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state: plexi_protocol::AgentState::NeedsYou,
            agent: "test-agent".into(),
            detail: Some("Which branch should I use?".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        h.app.sync_attention_queue();
    }

    fn report_failure_state(h: &mut HostHarness, pane_id: u64, state: plexi_protocol::AgentState) {
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state,
            agent: "test-agent".into(),
            detail: None,
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        h.app.sync_attention_queue();
    }

    #[test]
    fn failed_activation_dismisses_and_rearms_after_recovery() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
        let id = format!("agent-failed-{pane_id}");
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == id)
            .unwrap()
            .clone();
        let count = h.app.attention_queue.items.len();
        assert_eq!(
            h.app.activate_attention_bar(&bar),
            AttentionDestination::SourcePane(pane_id)
        );
        assert!(!h.app.attention_queue.items.iter().any(|b| b.id == id));
        assert_eq!(h.app.attention_queue.items.len(), count - 1);
        report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
        assert!(!h.app.attention_queue.items.iter().any(|b| b.id == id));
        report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Working);
        report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
        assert!(h.app.attention_queue.items.iter().any(|b| b.id == id));
    }

    #[test]
    fn failed_bar_rearms_when_reports_arrive_before_queue_sync() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
        let id = format!("agent-failed-{pane_id}");
        assert!(h.app.dismiss_queue_bar(&id));
        for state in [
            plexi_protocol::AgentState::Working,
            plexi_protocol::AgentState::Failed,
        ] {
            h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
                pane_id,
                state,
                agent: "test-agent".into(),
                detail: None,
                session_id: None,
                event: None,
                blocked_reason: None,
                hook: None,
            });
        }
        h.hidden_frame();
        h.app.sync_attention_queue();
        assert!(h.app.attention_queue.items.iter().any(|b| b.id == id));
    }

    #[test]
    fn observed_agent_ask_only_navigates_to_its_pane() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        report_attention(&mut h, pane_id);
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.pane_id == pane_id && bar.category == QueueCategory::Ask)
            .expect("observed agent request must remain visible")
            .clone();
        assert!(
            bar.options.is_empty(),
            "an observed prompt cannot receive a Plexi verdict"
        );
        assert_eq!(
            h.app.resolve_attention_destination(&bar),
            AttentionDestination::SourcePane(pane_id)
        );
        let mut prior = bar.clone();
        prior.options = default_ask_options();
        h.app.attention_queue.decision_overlay = Some(DecisionOverlayState::from_bar(&prior));
        h.app.sync_attention_queue_layer();
        assert!(h.app.open_decision_overlay_for_ask(&bar.id));
        assert!(
            h.app.attention_queue.decision_overlay.is_none(),
            "navigation must close the previous decision"
        );
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        assert!(monitor
            .host_records()
            .question(&bar.id)
            .unwrap()
            .resolution
            .is_none());
    }

    #[test]
    fn blocked_run_without_choices_opens_pane_without_resolving_record() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state: plexi_protocol::AgentState::Blocked,
            agent: "codex".into(),
            detail: Some("Waiting for approval".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        h.app.sync_attention_queue();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let item = monitor
            .host_records()
            .open()
            .into_iter()
            .find(|item| item.kind == NeedsYouKind::BlockedRun)
            .unwrap();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == item.id)
            .unwrap()
            .clone();
        assert_eq!(
            h.app
                .attention_queue
                .items
                .iter()
                .filter(|bar| bar.pane_id == pane_id)
                .count(),
            1
        );
        assert!(bar.options.is_empty());
        assert_eq!(
            h.app.resolve_attention_destination(&bar),
            AttentionDestination::SourcePane(pane_id)
        );
        let other_pane = h.add_focused_terminal();
        assert_eq!(h.app.active_focused_pane_id(), Some(other_pane));
        h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
        h.frame(crate::app::key_str_to_egui_raw_input("enter").unwrap());
        assert_eq!(h.app.active_focused_pane_id(), Some(pane_id));
        assert!(h.app.attention_queue.decision_overlay.is_none());
        assert!(monitor
            .host_records()
            .question(&item.id)
            .unwrap()
            .resolution
            .is_none());
    }

    #[test]
    fn distinct_agent_requests_in_same_pane_are_not_coalesced() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        report_attention(&mut h, pane_id);
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state: plexi_protocol::AgentState::NeedsYou,
            agent: "test-agent".into(),
            detail: Some("Which test should I run?".into()),
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
        h.hidden_frame();
        h.app.sync_attention_queue();
        let asks: Vec<_> = h
            .app
            .attention_queue
            .items
            .iter()
            .filter(|bar| bar.pane_id == pane_id && bar.category == QueueCategory::Ask)
            .collect();
        assert_eq!(asks.len(), 2, "distinct requests must remain visible");
        assert_ne!(asks[0].id, asks[1].id);
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        for ask in &asks {
            assert_eq!(
                monitor
                    .host_records()
                    .run(&ask.id)
                    .and_then(|c| c.needs_you_id),
                Some(ask.id.clone()),
                "each request must keep its own continuation"
            );
        }
        monitor
            .resolve_needs_you_from(&asks[0].id, false, crate::broker::gate::ResolveSurface::Desktop)
            .unwrap();
        assert!(monitor
            .host_records()
            .question(&asks[1].id)
            .unwrap()
            .resolution
            .is_none());
        assert_eq!(
            monitor.host_records().run(&asks[1].id).unwrap().state,
            crate::broker::gate::ContinuationState::WaitingUser
        );
    }

    #[test]
    fn permission_with_unknown_outcome_does_not_report_success() {
        let mut h = HostHarness::new();
        h.add_focused_terminal();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::PermissionRequest,
                    actor: crate::broker::principal::RecordOwner::Host("test-agent".into()),
                    resource: "test-tool".into(),
                    summary: "Allow test tool?".into(),
                    expires_at: None,
                    run_tag: None,
                },
                None,
            )
            .unwrap();
        // No workspace or run is available to receive the grant.
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask(&id));
        h.app.arm_decision_overlay_for_test();
        assert!(!h.app.pick_decision_overlay_option(0));
        assert_eq!(
            h.app
                .attention_queue
                .decision_overlay
                .as_ref()
                .unwrap()
                .ask_id,
            id
        );
        assert!(h
            .app
            .approval_keyboard
            .last_error
            .as_ref()
            .unwrap()
            .1
            .to_string()
            .contains("unknown"));
    }

    #[test]
    fn ended_notification_source_has_no_action_choices() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "ended".into(),
                sender_pane_id: pane_id,
                title: "Approval".into(),
                tombstoned: true,
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        let item = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|item| item.id == "notify-ended")
            .unwrap();
        assert!(
            item.options.is_empty(),
            "ended sources cannot receive actions"
        );
    }

    #[test]
    fn failed_notification_response_is_not_reported_as_delivered() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "broken-response".into(),
                sender_pane_id: pane_id,
                title: "Choice".into(),
                response_file: Some("/dev/null/not-a-response".into()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h
            .app
            .open_decision_overlay_for_ask("notify-broken-response"));
        assert!(!h.app.pick_decision_overlay_option(0));
        assert!(h
            .app
            .pending_notifications
            .iter()
            .any(|n| n.notify_id == "broken-response" && n.delivery_unknown));
        assert!(h.app.approval_keyboard.last_error.is_some());
    }

    #[test]
    fn notification_without_live_receiver_is_not_delivered() {
        let mut h = HostHarness::new();
        let terminal = h.add_focused_terminal();
        for pane_id in [terminal, u64::MAX] {
            assert_eq!(
                h.app.deliver_notify_action(
                    pane_id,
                    "dead".into(),
                    "Continue".into(),
                    Some("go".into()),
                    None,
                    None
                ),
                crate::app::notifications::NotifyDelivery::Unavailable,
                "a terminal or missing pane cannot receive a plugin event"
            );
        }
    }

    #[test]
    fn builtin_without_notify_event_handler_is_not_a_receiver() {
        let mut h = HostHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "note").unwrap();
        h.app.open_builtin_view_pane(
            Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(path)),
            crate::app::permissions::PluginPermissions::builtin(),
            dir.path().to_path_buf(),
            None,
            Some("split_h"),
            None,
        );
        let pane_id = h.state().open_panes[0];
        assert_eq!(
            h.app.deliver_notify_action(
                pane_id,
                "builtin".into(),
                "Continue".into(),
                None,
                None,
                None
            ),
            crate::app::notifications::NotifyDelivery::Unavailable
        );
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "builtin".into(),
                sender_pane_id: pane_id,
                title: "Choice".into(),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == "notify-builtin")
            .unwrap()
            .options
            .is_empty());
    }

    #[test]
    fn notification_projection_keeps_only_supported_host_action_and_its_identity() {
        let mut h = HostHarness::new();
        let source = h.add_focused_terminal();
        let destination = h.add_test_pane();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "mixed".into(),
                sender_pane_id: source,
                title: "Choice".into(),
                options: vec![
                    plexi_protocol::NotifyOption {
                        label: "Unsupported".into(),
                        value: "bad".into(),
                        shortcut: None,
                        host_action: None,
                    },
                    plexi_protocol::NotifyOption {
                        label: "Open pane".into(),
                        value: "go".into(),
                        shortcut: None,
                        host_action: Some(format!("pane_focus:{destination}")),
                    },
                ],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == "notify-mixed")
            .unwrap();
        assert_eq!(bar.options.len(), 1);
        assert_eq!(bar.options[0].label, "Open pane");
        assert!(h.app.open_decision_overlay_for_ask("notify-mixed"));
        assert!(h.app.pick_decision_overlay_option(0));
        assert_eq!(h.app.active_focused_pane_id(), Some(destination));
    }

    #[test]
    fn notification_partial_delivery_cannot_repeat_host_action() {
        let mut h = HostHarness::new();
        let source = h.add_focused_terminal();
        let destination = h.add_test_pane();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "partial".into(),
                sender_pane_id: source,
                title: "Choice".into(),
                response_file: Some("/dev/null/not-a-response".into()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Go".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: Some(format!("pane_focus:{destination}")),
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask("notify-partial"));
        assert!(!h.app.pick_decision_overlay_option(0));
        assert_eq!(h.app.active_focused_pane_id(), Some(destination));
        assert!(h.app.pane_navigate(source));
        assert!(!h.app.pick_decision_overlay_option(0));
        assert_eq!(
            h.app.active_focused_pane_id(),
            Some(source),
            "retry must not replay host action"
        );
        assert!(h
            .app
            .pending_notifications
            .iter()
            .any(|n| n.notify_id == "partial" && n.delivery_unknown));
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("notifications.json");
        crate::app::notifications::save_pending_notifications_to(
            &h.app.pending_notifications,
            &snapshot,
        );
        h.app.pending_notifications =
            crate::app::notifications::load_pending_notifications_from(&snapshot);
        h.app.attention_queue = AttentionQueueState::default();
        h.app.sync_attention_queue();
        let restored = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == "notify-partial")
            .unwrap();
        assert!(
            restored.summary.contains("Outcome unknown"),
            "restart must retain uncertain outcome"
        );
        assert!(
            restored.options.is_empty(),
            "restart must not expose replayable actions"
        );
        assert_eq!(h.app.active_focused_pane_id(), Some(source));
    }

    #[test]
    fn notification_does_not_execute_when_attempt_cannot_be_persisted() {
        let mut h = HostHarness::new();
        let source = h.add_focused_terminal();
        let destination = h.add_test_pane();
        let blocked_path = crate::config::config_dir().join("notifications.json");
        std::fs::create_dir_all(&blocked_path).unwrap();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "persist-failure".into(),
                sender_pane_id: source,
                title: "Choice".into(),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Go".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: Some(format!("pane_focus:{destination}")),
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h
            .app
            .open_decision_overlay_for_ask("notify-persist-failure"));
        assert!(!h.app.pick_decision_overlay_option(0));
        assert_eq!(h.app.active_focused_pane_id(), Some(source));
        assert!(h
            .app
            .pending_notifications
            .iter()
            .any(|n| n.notify_id == "persist-failure" && !n.delivery_unknown));
        assert!(h
            .app
            .approval_keyboard
            .last_error
            .as_ref()
            .unwrap()
            .1
            .to_string()
            .contains("no action was sent"));
    }

    #[test]
    fn notification_decision_is_serviced_in_hidden_logic() {
        let mut h = HostHarness::new();
        let source = h.add_focused_terminal();
        let path = crate::testing::reply::expect("response");
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "deferred".into(),
                sender_pane_id: source,
                title: "Choice".into(),
                response_file: Some(path.clone()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Go".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask("notify-deferred"));
        let mut input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        assert!(matches!(
            h.app.handle_decision_overlay_input(&mut input),
            KeyDisposition::Consumed
        ));
        assert!(!crate::testing::reply::answered(&path), "UI input must not perform external I/O");
        h.hidden_frame();
        assert!(
            crate::testing::reply::answered(&path),
            "pending={:?} error={:?} overlay={:?}",
            h.app.attention_queue.pending_notification_decision,
            h.app.approval_keyboard.last_error,
            h.app
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|o| &o.ask_id)
        );
        assert_eq!(crate::testing::reply::text(&path), "go");
    }

    #[test]
    fn unbound_notifications_do_not_inherit_or_navigate_to_focused_pane() {
        let mut h = HostHarness::new();
        let focused = h.add_focused_terminal();
        if let Some(pane) = h.app.windows[0]
            .panes
            .get_mut(&focused)
            .and_then(|p| p.as_terminal_mut())
        {
            pane.name = Some("unrelated-codex".into());
        }
        let context = h.app.router.active().context_id;
        let response = crate::testing::reply::expect("response");
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "unbound-choice".into(),
                title: "CLI request".into(),
                source_context_id: context,
                response_file: Some(response.clone()),
                required: true,
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "restored".into(),
                title: "Old CLI request".into(),
                source_context_id: context,
                tombstoned: true,
                delivery_unknown: true,
                required: true,
                ..Default::default()
            });
        h.app.sync_attention_queue();
        for id in ["notify-unbound-choice", "notify-restored"] {
            let bar = h
                .app
                .attention_queue
                .items
                .iter()
                .find(|bar| bar.id == id)
                .unwrap();
            assert_eq!(bar.context_id, context);
            assert_eq!(bar.pane_id, 0, "{id} has no pane binding");
            assert_ne!(bar.pane_name, "unrelated-codex");
        }
        assert!(h.app.open_decision_overlay_for_ask("notify-unbound-choice"));
        assert!(h.app.pick_decision_overlay_option(0));
        assert_eq!(crate::testing::reply::text(&response), "go");
        assert_eq!(h.app.active_focused_pane_id(), Some(focused));
    }

    #[test]
    fn unbound_question_does_not_inherit_focused_pane() {
        let mut h = HostHarness::new();
        let focused = h.add_focused_terminal();
        let context = h.app.router.active().context_id;
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::requester(
                        &crate::broker::principal::Principal::agent("agent:unbound").unwrap(),
                    ),
                    resource: "task".into(),
                    summary: "Choose a branch".into(),
                    expires_at: None,
                    run_tag: None,
                },
                Some(crate::broker::gate::NeedsYouDetails {
                    context_id: Some(context),
                    choices: vec!["Alpha".into()],
                    ..Default::default()
                }),
            )
            .unwrap();
        h.app.sync_attention_queue();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == id)
            .unwrap();
        assert_eq!(bar.context_id, context);
        assert_eq!(bar.pane_id, 0);
        assert!(h.app.open_decision_overlay_for_ask(&id));
        h.app.arm_decision_overlay_for_test();
        assert!(h.app.pick_decision_overlay_option(0));
        assert_eq!(
            monitor
                .host_records()
                .question(&id)
                .unwrap()
                .answer
                .as_deref(),
            Some("Alpha")
        );
        assert_eq!(h.app.active_focused_pane_id(), Some(focused));
    }

    #[test]
    fn notification_response_file_and_host_action_are_valid_routes() {
        let mut h = HostHarness::new();
        let source = h.add_focused_terminal();
        let destination = h.add_test_pane();
        let response = crate::testing::reply::expect("response");
        assert_eq!(
            h.app.deliver_notify_action(
                u64::MAX,
                "file".into(),
                "Continue".into(),
                Some("go".into()),
                Some(response.clone()),
                None
            ),
            crate::app::notifications::NotifyDelivery::Delivered
        );
        assert_eq!(crate::testing::reply::text(&response), "go");
        assert_eq!(
            h.app.deliver_notify_action(
                source,
                "host".into(),
                "Open".into(),
                None,
                None,
                Some(format!("pane_focus:{destination}"))
            ),
            crate::app::notifications::NotifyDelivery::Delivered
        );
        assert_eq!(h.app.active_focused_pane_id(), Some(destination));
    }

    #[test]
    fn dead_sender_does_not_hide_live_response_file_route() {
        let mut h = HostHarness::new();
        h.add_focused_terminal();
        let path = crate::testing::reply::expect("response");
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "independent-file".into(),
                sender_pane_id: u64::MAX,
                title: "Choice".into(),
                response_file: Some(path.clone()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h
            .app
            .open_decision_overlay_for_ask("notify-independent-file"));
        assert!(h.app.pick_decision_overlay_option(0));
        assert_eq!(crate::testing::reply::text(&path), "go");
    }

    #[test]
    fn dead_sender_with_unknown_delivery_keeps_error_visible() {
        let mut h = HostHarness::new();
        h.add_focused_terminal();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "unknown-dead".into(),
                sender_pane_id: u64::MAX,
                title: "Choice".into(),
                response_file: Some("/dev/null/not-a-response".into()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask("notify-unknown-dead"));
        assert!(!h.app.pick_decision_overlay_option(0));
        h.app.sync_attention_queue();
        assert!(
            h.app.attention_queue.decision_overlay.is_some(),
            "outcome error must remain visible"
        );
        assert!(h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == "notify-unknown-dead")
            .unwrap()
            .summary
            .contains("Outcome unknown"));
        assert!(!h.app.pick_decision_overlay_option(0));
    }

    #[test]
    fn removed_notification_cannot_receive_a_verdict() {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        h.app
            .pending_notifications
            .push(crate::app::notifications::PendingNotification {
                notify_id: "stale".into(),
                sender_pane_id: pane_id,
                title: "Choice".into(),
                response_file: Some("/dev/null/not-a-response".into()),
                options: vec![plexi_protocol::NotifyOption {
                    label: "Continue".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: None,
                }],
                ..Default::default()
            });
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask("notify-stale"));
        h.app.pending_notifications.clear();
        assert!(!h.app.pick_decision_overlay_option(0));
        let (error_id, message) = h.app.approval_keyboard.last_error.as_ref().unwrap();
        assert_eq!(error_id, "notify-stale");
        assert!(
            message.to_string().contains("no longer available"),
            "expected unavailable error, got {message}"
        );
        assert!(!h
            .app
            .attention_queue
            .answered_ask_ids
            .contains("notify-stale"));
    }

    fn needs_you_failed_audit_is_retryable(with_choices: bool) {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let mut permission_id = None;
        let owner = h.app.pane_principal(pane_id).unwrap();
        if with_choices {
            // Rich asks use the answer branch; agent reports reuse the same run
            // tag, within the pane's own incarnation (stint 1743).
            monitor
                .file_needs_you_with_details(
                    NeedsYouFile {
                        kind: NeedsYouKind::Question,
                        actor: crate::broker::principal::RecordOwner::Pane(owner),
                        resource: format!("pane:{pane_id}"),
                        summary: "Which branch should I use?".into(),
                        expires_at: None,
                        run_tag: Some(format!("pane:{pane_id}")),
                    },
                    Some(crate::broker::gate::NeedsYouDetails {
                        choices: vec!["Alpha".into(), "Beta".into()],
                        pane_id: Some(pane_id),
                        ..Default::default()
                    }),
                )
                .unwrap();
        } else {
            permission_id = Some(
                monitor
                    .file_needs_you_with_details(
                        NeedsYouFile {
                            kind: NeedsYouKind::PermissionRequest,
                            actor: crate::broker::principal::RecordOwner::Pane(owner),
                            resource: "test-tool".into(),
                            summary: "Allow test tool?".into(),
                            expires_at: None,
                            run_tag: None,
                        },
                        Some(crate::broker::gate::NeedsYouDetails {
                            pane_id: Some(pane_id),
                            ..Default::default()
                        }),
                    )
                    .unwrap(),
            );
        }
        report_attention(&mut h, pane_id);
        let id = permission_id.unwrap_or_else(|| {
            monitor
                .host_records()
                .open()
                .into_iter()
                .find(|item| item.kind == NeedsYouKind::Question)
                .unwrap()
                .id
        });
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == id)
            .unwrap();
        assert!(
            matches!(bar.source, QueueSource::NeedsYou { is_question, .. } if is_question == with_choices)
        );
        assert!(h.app.open_decision_overlay_for_ask(&id));
        h.app.arm_decision_overlay_for_test();

        monitor.fail_audit(true);
        let accepted = h.app.pick_decision_overlay_option(0);
        // Prove the failure reached audit, rather than a desktop-origin refusal.
        assert!(monitor
            .host_records()
            .question(&id)
            .unwrap()
            .resolution
            .is_none());
        assert!(
            !accepted,
            "failed audit must not report a successful decision"
        );
        assert!(!h.app.attention_queue.answered_ask_ids.contains(&id));
        assert_eq!(
            h.app
                .attention_queue
                .decision_overlay
                .as_ref()
                .unwrap()
                .ask_id,
            id
        );
        let (error_id, message) = h.app.approval_keyboard.last_error.as_ref().unwrap();
        assert_eq!(error_id, &id);
        assert!(
            message.to_string().contains("audit"),
            "expected audit error, got {message}"
        );

        // Same report must keep the unresolved broker id visible, not just a fallback.
        report_attention(&mut h, pane_id);
        assert!(monitor
            .host_records()
            .open()
            .iter()
            .any(|item| item.id == id));
        assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == id));
        monitor.fail_audit(false);
        assert!(h.app.pick_decision_overlay_option(0));
        assert!(monitor
            .host_records()
            .question(&id)
            .unwrap()
            .resolution
            .is_some());
        if with_choices {
            assert_eq!(
                monitor
                    .host_records()
                    .question(&id)
                    .unwrap()
                    .answer
                    .as_deref(),
                Some("Alpha")
            );
        }
        assert!(h.app.approval_keyboard.last_error.is_none());
        assert!(h.app.attention_queue.decision_overlay.is_none());
        assert_eq!(
            monitor
                .host_records()
                .audit()
                .iter()
                .filter(|fact| fact.kind == "needs_you" && fact.operation_id == id)
                .count(),
            1,
            "exactly one decision reached the broker"
        );

        // Agent state remains an observed signal, not a second approval endpoint.
        h.app.sync_attention_queue();
        if let Some(fallback) = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| matches!(bar.source, QueueSource::AgentState { .. }))
        {
            assert!(fallback.options.is_empty());
        }
    }

    #[test]
    fn needs_you_resolve_failed_audit_remains_retryable() {
        needs_you_failed_audit_is_retryable(false);
    }

    #[test]
    fn needs_you_answer_failed_audit_remains_retryable() {
        needs_you_failed_audit_is_retryable(true);
    }

    #[test]
    fn per_context_ask_count_matches_queue_labels_and_sidebar_badge() {
        let mut h = HostHarness::new();
        let ctx_alpha = h.app.router.active().context_id;
        h.app.rename_context(0, "ctx-alpha");
        let a1 = h.add_test_pane();
        let a2 = h.add_test_pane();
        let a3 = h.add_focused_terminal();
        if let Some(p) = h.app.windows[0]
            .panes
            .get_mut(&a1)
            .and_then(|p| p.as_terminal_mut())
        {
            p.name = Some("a1".to_string());
        }
        if let Some(p) = h.app.windows[0]
            .panes
            .get_mut(&a2)
            .and_then(|p| p.as_terminal_mut())
        {
            p.name = Some("a2".to_string());
        }
        if let Some(p) = h.app.windows[0]
            .panes
            .get_mut(&a3)
            .and_then(|p| p.as_terminal_mut())
        {
            p.name = Some("a3".to_string());
        }

        let pane_5 = h.add_focused_terminal();
        let ctx_beta = h.app.create_context_without_pty("ctx-beta", None);
        let beta_idx = h.app.router.active_idx();
        h.app.set_context_columns(ctx_beta, vec![vec![pane_5]]);

        h.app
            .set_context_columns(ctx_alpha, vec![vec![a1], vec![a2], vec![a3]]);
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Pane(
                    h.app.pane_principal(a3).unwrap(),
                ),
                resource: format!("pane:{a3}"),
                summary: "claude-code is blocked".to_string(),
                expires_at: None,
                run_tag: Some(format!("pane:{a3}")),
            })
            .unwrap();
        monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Pane(
                    h.app.pane_principal(pane_5).unwrap(),
                ),
                resource: format!("pane:{pane_5}"),
                summary: "codex is blocked".to_string(),
                expires_at: None,
                run_tag: Some(format!("pane:{pane_5}")),
            })
            .unwrap();

        h.app
            .enqueue_ask("ask-a2", a2, "cargo test", 1_000, Vec::new());
        h.app
            .enqueue_ask("ask-pane5-2", pane_5, "git push", 2_000, Vec::new());

        for focus_idx in [beta_idx, 0] {
            h.app.switch_workspace(focus_idx);
            h.app.sync_attention_queue();

            for (cid, label) in [(ctx_alpha, "ctx-alpha"), (ctx_beta, "ctx-beta")] {
                let count = h.app.attention_queue.ask_count_for_context(cid);
                let label_count = h
                    .app
                    .attention_queue
                    .items
                    .iter()
                    .filter(|b| b.category == QueueCategory::Ask && b.context_path == label)
                    .count();
                assert_eq!(count, 2, "expected 2 asks in {label}");
                assert_eq!(
                    count, label_count,
                    "ask_count_for_context({label}) must equal ask bars labeled {label}"
                );
                assert_eq!(
                    h.app.sidebar_context_badge_count(cid),
                    count,
                    "sidebar badge for {label} must use ask_count_for_context"
                );
            }
        }
    }

    #[test]
    fn enter_on_notice_opens_decision_overlay_and_records_acknowledged_resolution() {
        let mut h = HostHarness::new();
        let pane_id = h.add_test_pane();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();

        let notice_id = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Integrity,
                actor: crate::broker::principal::RecordOwner::Host("app-update".to_string()),
                resource: format!("pane:{pane_id}"),
                summary: "Plexi updated in the background".to_string(),
                expires_at: None,
                run_tag: Some(format!("pane:{pane_id}")),
            })
            .unwrap();

        h.app.toggle_attention_queue_list();
        assert!(h.app.attention_queue.open);
        assert!(h
            .app
            .attention_queue
            .items
            .iter()
            .any(|b| b.id == notice_id && b.category == QueueCategory::Notice));
        h.app.attention_queue.selected_bar_id = Some(notice_id.clone());

        let mut enter_input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        let disp = h.app.handle_attention_queue_list_input(&mut enter_input);
        assert!(matches!(disp, KeyDisposition::Consumed));

        // Enter on Notice must open Decision Overlay with acknowledge_options() (Acknowledge starred)
        // and NOT immediately acknowledge the notice in the store.
        let overlay = h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .expect("Enter on Notice must open decision overlay");
        assert_eq!(overlay.ask_id, notice_id);
        assert_eq!(overlay.options, acknowledge_options());
        assert!(overlay.options[0].recommended);
        assert_eq!(overlay.options[0].label, "Acknowledge");
        assert!(
            monitor
                .host_records()
                .open()
                .iter()
                .any(|r| r.id == notice_id),
            "notice must remain open while Decision Overlay is displayed"
        );

        // Picking Acknowledge in the overlay resolves the notice with resolution=acknowledged.
        let mut pick_input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        let disp = h.app.handle_decision_overlay_input(&mut pick_input);
        assert!(matches!(disp, KeyDisposition::Consumed));
        assert!(h.app.attention_queue.decision_overlay.is_none());

        let record = monitor
            .host_records()
            .question(&notice_id)
            .expect("resolved notice record");
        assert_eq!(
            record.resolution,
            Some(crate::broker::gate::NeedsYouResolution::Acknowledged)
        );
        assert_eq!(record.resolution.map(|r| r.as_str()), Some("acknowledged"));

        // Verify auto-clear-once-seen still works when opening & closing the list without Enter.
        let auto_notice_id = monitor
            .file_needs_you(NeedsYouFile {
                kind: NeedsYouKind::Integrity,
                actor: crate::broker::principal::RecordOwner::Host("app-update".to_string()),
                resource: "auto-clear-resource".to_string(),
                summary: "Background maintenance completed".to_string(),
                expires_at: None,
                run_tag: None,
            })
            .unwrap();
        h.app.toggle_attention_queue_list();
        assert!(h.app.attention_queue.open);
        h.app.toggle_attention_queue_list();
        assert!(!h.app.attention_queue.open);
        let auto_record = monitor
            .host_records()
            .question(&auto_notice_id)
            .expect("auto-cleared notice record");
        assert_eq!(
            auto_record.resolution,
            Some(crate::broker::gate::NeedsYouResolution::Acknowledged)
        );
    }

    fn option_row_heights(recommend_first: bool) -> Vec<f32> {
        let mut h = HostHarness::new();
        let id = "ask-rows";
        let pane = h.add_test_pane();
        h.app.enqueue_ask(id, pane, "cargo test", 1_000, Vec::new());
        assert!(h.app.open_decision_overlay_for_ask(id));
        let overlay = h.app.attention_queue.decision_overlay.as_mut().unwrap();
        overlay.options = default_ask_options();
        overlay.options[0].recommended = recommend_first;
        overlay.options[1].label =
            "A very long option label that cannot possibly fit on a single line of the card, \
             and keeps going well past the modal width"
                .to_string();
        h.run_frames(3);
        h.app
            .approval_buttons
            .iter()
            .map(|b| b.bounds[3] - b.bounds[1])
            .collect()
    }

    #[test]
    fn decision_overlay_option_rows_have_equal_height() {
        for recommend_first in [true, false] {
            let heights = option_row_heights(recommend_first);
            assert_eq!(heights.len(), 3, "three option rows");
            assert!(
                heights.iter().all(|h| (h - heights[0]).abs() < 0.5),
                "rows differ (recommended={recommend_first}): {heights:?}"
            );
        }
        let with = option_row_heights(true);
        let without = option_row_heights(false);
        assert!(
            (with[0] - without[0]).abs() < 0.5,
            "tag must not inflate the row"
        );
    }

    #[test]
    fn attention_queue_header_never_duplicate_counts() {
        // total == 0
        let h_zero = format_attention_queue_header_count(0, 0);
        assert_eq!(h_zero, "0 items");

        // asks == 0, total > 0
        let h_no_asks = format_attention_queue_header_count(0, 3);
        assert_eq!(h_no_asks, "3 items");
        assert!(
            !h_no_asks.contains('0'),
            "asks==0 must not print ◆0: {h_no_asks}"
        );

        // asks == total (must show the number 3 only once!)
        let h_all_asks = format_attention_queue_header_count(3, 3);
        assert_eq!(h_all_asks, "◆3 items");
        assert_eq!(
            h_all_asks.matches('3').count(),
            1,
            "asks==total must print the count once: {h_all_asks}"
        );

        // singular asks == total == 1
        assert_eq!(format_attention_queue_header_count(1, 1), "◆1 item");

        // 0 < asks < total
        let h_mixed = format_attention_queue_header_count(2, 5);
        assert_eq!(h_mixed, "◆2 · 5 items");
    }

    #[test]
    fn attention_mailbox_formatting_states() {
        // Empty state: lowered flag, 0 count, Empty visual state
        let (icon, count, state) = format_attention_mailbox(0, 0, 0);
        assert_eq!(icon, "\u{1F4ED}");
        assert_eq!(count, "0");
        assert_eq!(state, AttentionMailboxVisualState::Empty);

        // Asks present: raised flag, asks count, AsksPresent state
        let (icon, count, state) = format_attention_mailbox(1, 0, 1);
        assert_eq!(icon, "\u{1F4EC}");
        assert_eq!(count, "1");
        assert_eq!(state, AttentionMailboxVisualState::AsksPresent);

        // Asks present with additional non-ask items: asks · total
        let (icon, count, state) = format_attention_mailbox(2, 1, 5);
        assert_eq!(icon, "\u{1F4EC}");
        assert_eq!(count, "2 · 5");
        assert_eq!(state, AttentionMailboxVisualState::AsksPresent);

        // Failure state: 0 asks, failed > 0: raised flag, total count, Failed state
        let (icon, count, state) = format_attention_mailbox(0, 2, 3);
        assert_eq!(icon, "\u{1F4EC}");
        assert_eq!(count, "3");
        assert_eq!(state, AttentionMailboxVisualState::Failed);

        // Result/notice state: 0 asks, 0 failed, total > 0: raised flag, total count, ResultOrNotice state
        let (icon, count, state) = format_attention_mailbox(0, 0, 4);
        assert_eq!(icon, "\u{1F4EC}");
        assert_eq!(count, "4");
        assert_eq!(state, AttentionMailboxVisualState::ResultOrNotice);
    }

    fn add_test_terminal_pane(
        h: &mut HostHarness,
        agent: Option<(&str, &str)>,
        parent_id: Option<u64>,
        spawned_by: Option<&str>,
    ) -> u64 {
        let id = h.app.host.alloc_pane_id();
        let mut term = crate::host::pane::TerminalPane::fixture(
            id,
            h.app.ctx.clone(),
            h.app.pty_event_tx.clone(),
            egui_term::BackendSettings {
                shell: "/bin/sh".into(),
                ..Default::default()
            },
            14.0,
        )
        .expect("create test terminal pane");
        if let Some((harness, role)) = agent {
            term.agent_harness = Some(harness.into());
            term.agent_role = Some(role.into());
            term.agent = Some(plexi_protocol::PaneAgentState {
                pane_id: id,
                state: plexi_protocol::AgentState::Idle,
                agent: harness.into(),
                detail: None,
                session_id: None,
            });
        }
        term.parent_pane_id = parent_id;
        term.spawned_by = spawned_by.map(str::to_string);
        let win = &mut h.app.windows[0];
        win.panes
            .insert(id, crate::host::pane::Pane::Terminal(Box::new(term)))
            .unwrap();
        let tile = win.tree.tiles.insert_pane(id);
        if win.tree.root().is_none() {
            win.tree.root = Some(tile);
        }
        id
    }

    /// Stint 1285 R6: the parent walk reads the typed spawner on both the
    /// live branch and the restored-history branch. A pane spawner continues
    /// to the recorded parent; a desktop, host, outside, queue or plugin
    /// spawner ends the walk even when a parent id was recorded.
    #[test]
    fn find_parent_pane_id_reads_the_typed_spawner_live_and_restored() {
        let mut h = HostHarness::new();
        let parent = add_test_terminal_pane(&mut h, None, None, None);
        let cases = [
            (Some(format!("pane:{parent}")), Some(parent)),
            (Some("agent:boss".to_string()), Some(parent)),
            (Some("human".to_string()), None),
            (Some("system".to_string()), None),
            (Some("outside".to_string()), None),
            (Some("queue".to_string()), None),
            (Some(format!("plugin:{parent}")), None),
        ];
        for (spawned_by, expected) in &cases {
            let live = add_test_terminal_pane(
                &mut h,
                Some(("claude", "child")),
                Some(parent),
                spawned_by.as_deref(),
            );
            assert_eq!(h.app.find_parent_pane_id(live), *expected, "live {spawned_by:?}");
        }
        for (index, (spawned_by, expected)) in cases.iter().enumerate() {
            let pane_id = 900_000 + index as u64;
            let record: crate::workspace::AgentHistoryRecord =
                serde_json::from_value(serde_json::json!({
                    "run_id": format!("run-{index}"),
                    "pane_id": pane_id,
                    "context_id": 1,
                    "context_name": "c",
                    "parent_pane_id": parent,
                    "spawned_by": spawned_by,
                    "harness": "claude",
                    "cwd": "/tmp",
                    "last_state": "completed",
                    "closed_at": 1,
                }))
                .unwrap();
            h.app.fleet_history.borrow_mut().push(record);
            assert_eq!(h.app.find_parent_pane_id(pane_id), *expected, "restored {spawned_by:?}");
        }
    }

    #[test]
    fn attention_result_nav_live_parent_with_closed_child() {
        let mut h = HostHarness::new();
        let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
        let p_child = add_test_terminal_pane(
            &mut h,
            Some(("claude", "worker")),
            Some(p_parent),
            Some("agent:lead"),
        );

        // Child records result
        h.app.record_child_agent_result(
            Some(p_parent),
            crate::workspace::QueuedChildResult {
                child_pane_id: p_child,
                child_agent: "worker".into(),
                status: "completed".into(),
                summary: Some("subtask finished".into()),
                result_json: "{}".into(),
                finished_at_epoch_secs: 1000,
            },
        );

        // Child pane is closed
        h.app.close_pane_by_id(p_child);
        assert!(h.app.find_pane_in_any_window(p_child).is_none());

        h.app.sync_attention_queue();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.pane_id == p_child)
            .expect("child result present in attention queue")
            .clone();

        assert_eq!(bar.pane_name, "worker");
        assert_eq!(bar.summary, "subtask finished");

        // Destination must resolve to live parent
        let dest = h.app.resolve_attention_destination(&bar);
        assert_eq!(dest, AttentionDestination::LiveParent(p_parent));

        // Enter activation jumps to parent
        h.app.toggle_attention_queue_list();
        assert!(h.app.attention_queue.open);
        h.app.attention_queue.selected_bar_id = Some(bar.id.clone());

        let mut enter_input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        let disp = h.app.handle_attention_queue_list_input(&mut enter_input);
        assert!(matches!(disp, KeyDisposition::Consumed));
        assert!(!h.app.attention_queue.open);
        assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));

        // Result remains reachable in the queue
        h.app.sync_attention_queue();
        assert!(
            h.app
                .attention_queue
                .items
                .iter()
                .any(|b| b.pane_id == p_child),
            "child result must remain reachable in the queue"
        );
    }

    #[test]
    fn attention_result_nav_human_started_live_and_closed() {
        let mut h = HostHarness::new();
        let p_child = add_test_terminal_pane(&mut h, Some(("claude", "solo")), None, Some("human"));

        h.app.record_child_agent_result(
            None,
            crate::workspace::QueuedChildResult {
                child_pane_id: p_child,
                child_agent: "solo".into(),
                status: "completed".into(),
                summary: Some("solo done".into()),
                result_json: "{}".into(),
                finished_at_epoch_secs: 1000,
            },
        );

        h.app.sync_attention_queue();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.pane_id == p_child)
            .unwrap()
            .clone();

        // 1. Live child: falls back to SourcePane
        let dest_live = h.app.resolve_attention_destination(&bar);
        assert_eq!(dest_live, AttentionDestination::SourcePane(p_child));

        // 2. Closed child: falls back to ResultArtifact
        h.app.close_pane_by_id(p_child);
        let dest_closed = h.app.resolve_attention_destination(&bar);
        match dest_closed {
            AttentionDestination::ResultArtifact(ref path) => {
                assert!(path.ends_with("RESULT.md"));
                assert!(
                    !path.exists(),
                    "resolving a destination must not create a result artifact"
                );
            }
            other => panic!("expected ResultArtifact, got {other:?}"),
        }

        // Activation opens text-editor viewer pane
        h.app.activate_attention_bar(&bar);
        match dest_closed {
            AttentionDestination::ResultArtifact(ref path) => {
                assert!(
                    path.is_file(),
                    "opening the fallback artifact must synthesize it only on activation"
                );
            }
            _ => unreachable!("checked ResultArtifact above"),
        }
        assert!(
            h.app
                .windows
                .iter()
                .flat_map(|w| w.panes.values())
                .any(|p| matches!(p, crate::host::pane::Pane::View(app) if app.manifest_id == "text-editor")),
            "activating closed human-started result must open text-editor"
        );
    }

    #[test]
    fn attention_result_nav_absent_parent_and_non_agent_parent() {
        let mut h = HostHarness::new();
        // Case A: Absent parent
        let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
        let p_child = add_test_terminal_pane(
            &mut h,
            Some(("claude", "child_a")),
            Some(p_parent),
            Some("agent:lead"),
        );
        h.app.record_child_agent_result(
            Some(p_parent),
            crate::workspace::QueuedChildResult {
                child_pane_id: p_child,
                child_agent: "child_a".into(),
                status: "completed".into(),
                summary: Some("done a".into()),
                result_json: "{}".into(),
                finished_at_epoch_secs: 1000,
            },
        );
        // Both parent and child close
        h.app.close_pane_by_id(p_parent);
        h.app.close_pane_by_id(p_child);
        h.app.sync_attention_queue();
        let bar_a = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.pane_id == p_child)
            .unwrap()
            .clone();
        let dest_a = h.app.resolve_attention_destination(&bar_a);
        assert!(matches!(dest_a, AttentionDestination::ResultArtifact(_)));

        // Case B: Non-agent parent (terminal with no agent harness/role)
        let p_shell = add_test_terminal_pane(&mut h, None, None, None);
        let p_child_b = add_test_terminal_pane(
            &mut h,
            Some(("claude", "child_b")),
            Some(p_shell),
            Some("agent:shell"),
        );
        h.app.record_child_agent_result(
            Some(p_shell),
            crate::workspace::QueuedChildResult {
                child_pane_id: p_child_b,
                child_agent: "child_b".into(),
                status: "completed".into(),
                summary: Some("done b".into()),
                result_json: "{}".into(),
                finished_at_epoch_secs: 1000,
            },
        );
        h.app.close_pane_by_id(p_child_b);
        h.app.sync_attention_queue();
        let bar_b = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.pane_id == p_child_b)
            .unwrap()
            .clone();
        assert_eq!(h.app.find_parent_pane_id(p_child_b), Some(p_shell));
        let (parent_window, _) = h
            .app
            .find_pane_in_any_window(p_shell)
            .expect("live non-agent parent");
        assert!(
            !h.app.windows[parent_window]
                .panes
                .get(&p_shell)
                .expect("live non-agent parent pane")
                .is_agent_pane(),
            "the parent branch must be reached and reject a live non-agent pane"
        );
        let dest_b = h.app.resolve_attention_destination(&bar_b);
        assert!(matches!(dest_b, AttentionDestination::ResultArtifact(_)));
    }

    #[test]
    fn attention_result_nav_enter_preserves_ask_overlay() {
        let mut h = HostHarness::new();
        let p_parent = add_test_terminal_pane(&mut h, Some(("claude", "lead")), None, None);
        let p_child = add_test_terminal_pane(
            &mut h,
            Some(("claude", "child")),
            Some(p_parent),
            Some("agent:lead"),
        );
        h.app.record_child_agent_result(
            Some(p_parent),
            crate::workspace::QueuedChildResult {
                child_pane_id: p_child,
                child_agent: "child".into(),
                status: "completed".into(),
                summary: Some("done".into()),
                result_json: "{}".into(),
                finished_at_epoch_secs: 1000,
            },
        );
        h.app.close_pane_by_id(p_child);

        // Also add an ask
        let p_ask = h.add_test_pane();
        h.app
            .enqueue_ask("ask-test", p_ask, "cargo test", 500, Vec::new());

        h.app.sync_attention_queue();
        let bar_res = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.pane_id == p_child)
            .unwrap()
            .clone();
        let bar_ask = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == "ask-test")
            .unwrap()
            .clone();

        // 1. Enter drives the real queue activation path to the live parent.
        h.app.toggle_attention_queue_list();
        h.app.attention_queue.selected_bar_id = Some(bar_res.id.clone());
        let mut enter_input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        assert!(matches!(
            h.app.handle_attention_queue_list_input(&mut enter_input),
            KeyDisposition::Consumed
        ));
        assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));

        // 2. Ask overlay semantics stay on the shared activation helper.
        let dest_ask = h.app.resolve_attention_destination(&bar_ask);
        assert_eq!(
            dest_ask,
            AttentionDestination::DecisionOverlay("ask-test".into())
        );
        h.app.activate_attention_bar(&bar_ask);
        assert_eq!(h.app.active_focused_pane_id(), Some(p_parent));
        assert!(h.app.attention_queue.decision_overlay.is_some());
        assert_eq!(
            h.app
                .attention_queue
                .decision_overlay
                .as_ref()
                .unwrap()
                .ask_id,
            "ask-test"
        );
    }

    /// Release run 45334300550: an unparented agent asks a question from its
    /// own pane (`plexi agent report --state blocked --event AskQuestion`,
    /// run as the pane's command over the real socket). The host files it,
    /// and the asking pane reads it back from `needs-you list`; a process
    /// outside every pane sees only what it filed (stint 1285).
    #[cfg(target_os = "macos")]
    #[test]
    fn pane_reads_back_the_question_its_agent_report_filed() {
        const QUESTION: &str = "Signing continuity acceptance question";
        let mut h = HostHarness::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("ask.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        crate::app::serve_test_socket(listener, h.ipc_tx.clone());
        // The frame `agent_report_cli` sends, with the pane id the host gave
        // this pane's environment.
        let script = dir.path().join("ask.sh");
        let frame = format!(
            r#"{{"type":"set_agent_state","pane_id":%s,"state":"blocked","agent":"signing-continuity","detail":"{QUESTION}","event":"AskQuestion"}}"#
        );
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '{frame}\\n' \"$PLEXI_PANE_ID\" | /usr/bin/nc -U '{}'\nexec /bin/sleep 60\n",
                sock.display()
            ),
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
        let context = h.app.router.active().context_id;
        let before = h.app.windows.len();
        let launch = h
            .app
            .test_terminal_launch(context, None, Some(&script.to_string_lossy()));
        h.app.create_page_at(91, 91, context, launch);
        assert_eq!(h.app.windows.len(), before + 1, "the pane's PTY spawned");
        let pane = *h.app.windows.last().unwrap().panes.keys().next().unwrap();

        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !monitor
            .host_records()
            .questions(true)
            .iter()
            .any(|item| item.summary == QUESTION)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the pane's own report filed no question"
            );
            h.run_frames(1);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let list =
            |h: &mut HostHarness, origin: crate::broker::caller::RequestOrigin, name: &str| {
                let path = crate::testing::reply::expect(name);
                h.app.observe_needs_you(&origin, "list", None, None, &path);
                let body = crate::testing::reply::json(&path);
                body["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["summary"] == QUESTION)
                    .count()
            };
        let own = h.origin_from_pane(pane);
        assert_eq!(
            list(&mut h, own, "pane.json"),
            1,
            "the asking pane sees its question"
        );
        let outside = h.app.socket_origin_for_pids(&[std::process::id()]);
        assert_eq!(
            list(&mut h, outside, "outside.json"),
            0,
            "an outside process sees only what it filed"
        );

        // A later incarnation under the same pane number, as after a
        // restart, reads nothing: not by list, not by id.
        let id = monitor
            .host_records()
            .questions(true)
            .into_iter()
            .find(|item| item.summary == QUESTION)
            .unwrap()
            .id;
        let show =
            |h: &mut HostHarness, origin: crate::broker::caller::RequestOrigin, name: &str| {
                let path = crate::testing::reply::expect(name);
                let payload = serde_json::json!({ "id": id });
                h.app.handle_needs_you_api("show", &payload, &origin, &path);
                let body = crate::testing::reply::json(&path);
                body["ok"] == true
            };
        let own = h.origin_from_pane(pane);
        assert!(
            show(&mut h, own, "show-own.json"),
            "the asking pane shows its question"
        );
        let terminal = h
            .app
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane))
            .and_then(crate::host::pane::Pane::terminal_incarnation_mut)
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);
        let later = h.origin_from_pane(pane);
        assert_eq!(
            list(&mut h, later.clone(), "later.json"),
            0,
            "a reused number lists nothing"
        );
        assert!(
            !show(&mut h, later, "show-later.json"),
            "a reused number shows nothing"
        );
    }

    fn claude_question_fixture() -> (serde_json::Value, serde_json::Value) {
        use serde_json::json;
        let permission: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/claude-question-permission-request.json"
        ))
        .unwrap();
        let mut pre = permission.clone();
        pre["hook_event_name"] = json!("PreToolUse");
        pre["tool_use_id"] = json!("toolu_015sfZe7qQJm5a7UZnFvtnHY");
        (pre, permission)
    }

    fn send_claude_question_event(
        h: &mut HostHarness,
        origin: &crate::broker::caller::RequestOrigin,
        payload: &serde_json::Value,
    ) -> String {
        let response = crate::testing::reply::expect("claude-hook");
        h.app
            .handle_needs_you_api("claude_hook", payload, origin, &response);
        response
    }

    fn read_claude_question_reply(response: &str) -> serde_json::Value {
        crate::testing::reply::json(response)
    }

    #[test]
    fn decision_overlay_answers_a_background_pane_without_moving_focus() {
        assert_background_pane_answer_keeps_key_until_release("enter", b"\r", false);
    }

    #[test]
    fn decision_overlay_digit_answer_keeps_key_and_text_until_release() {
        assert_background_pane_answer_keeps_key_until_release("2", b"2", false);
    }

    #[test]
    fn decision_overlay_held_key_is_released_when_the_window_loses_focus() {
        assert_background_pane_answer_keeps_key_until_release("2", b"2", true);
    }

    #[test]
    fn queue_ask_enter_answers_in_place() {
        assert_background_pane_answer("enter", b"\r", false, |h| {
            h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
            assert!(h.app.attention_queue.open);
            h.frame(crate::app::key_str_to_egui_raw_input("enter").unwrap());
        });
    }

    #[test]
    fn queue_ask_click_answers_in_place() {
        assert_background_pane_answer("2", b"2", false, |h| {
            h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
            assert!(h.app.attention_queue.open);
            h.run_frames(2);
            let bar_id = h.app.attention_queue.selected_bar_id.as_ref().unwrap();
            let row = h
                .app
                .ctx
                .read_response(egui::Id::new(("queue_bar_activate", bar_id)))
                .expect("rendered attention queue row");
            h.frame(egui::RawInput {
                events: BrokerDecision::click_events(row.rect.center()),
                ..Default::default()
            });
        });
    }

    fn assert_background_pane_answer_keeps_key_until_release(
        key: &str,
        terminal_bytes: &[u8],
        lose_focus_before_release: bool,
    ) {
        assert_background_pane_answer(key, terminal_bytes, lose_focus_before_release, |h| {
            h.frame(crate::app::key_str_to_egui_raw_input("cmd+alt+b").unwrap());
        });
    }

    fn assert_background_pane_answer(
        key: &str,
        terminal_bytes: &[u8],
        lose_focus_before_release: bool,
        open: impl FnOnce(&mut HostHarness),
    ) {
        let mut h = HostHarness::new();
        let focused = h.add_focused_terminal();
        let asking = h.add_focused_terminal();
        assert!(h
            .app
            .wrap_panes_to_subcontext(&[asking], asking, Some("Research".into())));
        let origin = h.origin_from_pane(asking);
        let (pre, permission) = claude_question_fixture();
        assert_eq!(
            read_claude_question_reply(&send_claude_question_event(&mut h, &origin, &pre))["ok"],
            true
        );
        let response = send_claude_question_event(&mut h, &origin, &permission);
        assert!(!crate::testing::reply::answered(&response));

        assert!(h.app.jump_to_pane_at_columns(focused));
        let win = h.app.active_window;
        let context = h.app.router.active().context_id;
        let tile = h.app.windows[win].focused_pane.unwrap();
        assert_ne!(h.app.find_pane_in_any_window(asking).unwrap().0, win);
        h.app.windows[win].zoom_to(tile);
        let assert_location = |h: &HostHarness| {
            assert_eq!(h.app.active_focused_pane_id(), Some(focused));
            assert_eq!(h.app.active_window, win);
            assert_eq!(h.app.router.active().context_id, context);
            assert_eq!(h.app.windows[win].zoomed_pane, Some(tile));
        };
        assert_location(&h);
        h.terminal_backend(focused).enable_input_tap();
        h.app
            .terminal_incarnation(asking)
            .unwrap()
            .backend
            .enable_input_tap();
        open(&mut h);
        assert_location(&h);
        h.run_frames(2);
        let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
        assert_eq!(overlay.pane_id, asking);
        assert_eq!(overlay.selected_idx, 0);

        h.frame(crate::app::key_str_to_egui_raw_input("y").unwrap());
        h.press_key(egui::Key::ArrowDown, egui::Modifiers::NONE);
        assert_location(&h);
        assert_eq!(
            h.app
                .attention_queue
                .decision_overlay
                .as_ref()
                .unwrap()
                .selected_idx,
            1,
            "ArrowDown must reach the decision overlay"
        );
        assert!(!crate::testing::reply::answered(&response));

        let key_tap = || crate::app::key_str_to_egui_raw_input(key).unwrap();
        let pick_input = || {
            let mut input = key_tap();
            input.events.pop(); // Hold the key across frames.
            input
        };
        h.frame(pick_input());
        assert_location(&h);
        assert!(h.app.attention_queue.decision_overlay.is_none());
        assert!(
            h.terminal_backend(focused).take_input_tap().is_empty(),
            "typing, navigation and submission must stay out of the focused terminal"
        );
        assert!(
            h.app
                .terminal_incarnation(asking)
                .unwrap()
                .backend
                .take_input_tap()
                .is_empty(),
            "only the hook reply should deliver the answer to the asking pane"
        );
        h.run_frames(2);
        let reply = read_claude_question_reply(&response);
        assert_eq!(
            reply["decision"]["hookSpecificOutput"]["decision"]["updatedInput"]["answers"]
                ["Which color do you pick?"],
            "Blue",
            "{reply}"
        );
        assert!(crate::testing::reply::take(&response).is_some());

        let mut repeat_input = pick_input();
        if let egui::Event::Key { repeat, .. } = &mut repeat_input.events[0] {
            *repeat = true;
        }
        h.frame(repeat_input);
        assert_location(&h);
        assert_eq!(
            h.terminal_backend(focused).take_input_tap(),
            b"",
            "held {key} must stay out of the focused terminal"
        );

        if lose_focus_before_release {
            // The key-up never arrives: another app owned it.
            // Covered by another app: eframe runs `logic` but never `ui`.
            h.hidden_frame_with(vec![egui::Event::WindowFocused(false)]);
            h.frame(egui::RawInput {
                events: vec![egui::Event::WindowFocused(true)],
                ..Default::default()
            });
        } else {
            let mut release_input = key_tap();
            release_input.events.drain(..release_input.events.len() - 1);
            h.frame(release_input);
        }
        assert_location(&h);
        assert!(h.terminal_backend(focused).take_input_tap().is_empty());

        h.frame(key_tap());
        assert_location(&h);
        assert_eq!(h.terminal_backend(focused).take_input_tap(), terminal_bytes);
        assert!(crate::testing::reply::take(&response).is_none());
    }

    #[test]
    fn claude_question_hook_files_one_answerable_card() {
        use serde_json::json;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (pre, permission) = claude_question_fixture();
        let registration = send_claude_question_event(&mut h, &origin, &pre);
        let registration = read_claude_question_reply(&registration);
        assert_eq!(registration["ok"], true, "{registration}");
        let response = send_claude_question_event(&mut h, &origin, &permission);
        assert!(
            !crate::testing::reply::answered(&response),
            "PermissionRequest waits for the person"
        );
        let rows = monitor.host_records().questions(true);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            rows[0].summary,
            permission["tool_input"]["questions"][0]["question"]
        );
        assert_eq!(rows[0].actor.pane().unwrap().number(), pane);
        let id = &rows[0].id;
        let grant_count = monitor.grant_store().records().len();
        let duplicate = send_claude_question_event(&mut h, &origin, &permission);
        assert!(read_claude_question_reply(&duplicate)["decision"].is_null());
        assert_eq!(monitor.host_records().questions(true).len(), 1);
        h.app.withdraw_agent_attention_items(
            pane,
            crate::broker::gate::AgentQuestionEnd::AgentDone,
        );
        assert_eq!(monitor.host_records().questions(true).len(), 1);

        h.app.sync_attention_queue();
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == *id)
            .unwrap();
        assert_eq!(
            bar.options
                .iter()
                .map(|opt| opt.label.as_str())
                .collect::<Vec<_>>(),
            ["Red", "Blue"]
        );
        assert_eq!(
            h.app.resolve_attention_destination(bar),
            AttentionDestination::DecisionOverlay(id.clone())
        );
        assert!(h.app.open_decision_overlay_for_ask(id));
        h.app.arm_decision_overlay_for_test();
        assert!(h.app.pick_decision_overlay_option(1));
        assert!(!h.app.pick_decision_overlay_option(0));
        let ctx = h.app.ctx.clone();
        h.app.service_claude_questions(&monitor, &ctx);

        let mut expected = permission["tool_input"].clone();
        expected["answers"] = json!({"Which color do you pick?": "Blue"});
        let reply = read_claude_question_reply(&response);
        assert_eq!(
            reply["decision"]["hookSpecificOutput"]["decision"],
            json!({
                "behavior": "allow", "updatedInput": expected,
            })
        );
        assert_eq!(
            monitor.host_records().run(id).unwrap().state,
            crate::broker::gate::ContinuationState::Running
        );
        let mut post = pre;
        post["hook_event_name"] = json!("PostToolUse");
        post["tool_input"] = expected.clone();
        post["tool_response"] = expected;
        let settled = send_claude_question_event(&mut h, &origin, &post);
        assert!(read_claude_question_reply(&settled)["decision"].is_null());
        let run = monitor.host_records().run(id).unwrap();
        assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&run.receipt.unwrap()).unwrap()["answers"]
                ["Which color do you pick?"],
            "Blue"
        );
        assert_eq!(monitor.grant_store().records().len(), grant_count);
    }

    #[test]
    fn claude_question_tui_wins_before_hook_reply() {
        use serde_json::json;
        for submit_desktop_in_same_frame in [false, true] {
            let mut h = HostHarness::new();
            let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
            let pane = h.add_focused_terminal();
            let origin = h.origin_from_pane(pane);
            let (mut pre, permission) = claude_question_fixture();
            send_claude_question_event(&mut h, &origin, &pre);
            let reply = send_claude_question_event(&mut h, &origin, &permission);
            let id = monitor.host_records().questions(true)[0].id.clone();
            assert!(h.app.open_decision_overlay_for_ask(&id));
            if submit_desktop_in_same_frame {
                h.app.arm_decision_overlay_for_test();
                assert!(h.app.pick_decision_overlay_option(1));
            }
            pre["hook_event_name"] = json!("PostToolUse");
            pre["tool_input"]["answers"] = json!({"Which color do you pick?": "Red"});
            pre["tool_response"] = pre["tool_input"].clone();
            send_claude_question_event(&mut h, &origin, &pre);

            assert!(read_claude_question_reply(&reply)["decision"].is_null());
            h.app.sync_attention_queue();
            assert!(h.app.attention_queue.decision_overlay.is_none());
            assert!(monitor.host_records().questions(true).is_empty());
            let run = monitor.host_records().run(&id).unwrap();
            assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&run.receipt.unwrap()).unwrap()
                    ["answers"]["Which color do you pick?"],
                "Red"
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&run.answer.unwrap()).unwrap()
                    ["Which color do you pick?"],
                "Red"
            );
            // A retry of the same permission request has no registered tool and
            // cannot obtain the old answer.
            let replay = send_claude_question_event(&mut h, &origin, &permission);
            assert!(read_claude_question_reply(&replay)["decision"].is_null());
        }
    }

    #[test]
    fn claude_question_group_submits_choices_in_order_and_other_text() {
        use serde_json::json;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (mut pre, mut permission) = claude_question_fixture();
        let mut second = pre["tool_input"]["questions"][0].clone();
        second["question"] = json!("Which colors should we include? ");
        second["multiSelect"] = json!(true);
        pre["tool_input"]["questions"]
            .as_array_mut()
            .unwrap()
            .push(second);
        permission["tool_input"] = pre["tool_input"].clone();
        let capture = crate::testing::test_log::capture();
        send_claude_question_event(&mut h, &origin, &pre);
        let response = send_claude_question_event(&mut h, &origin, &permission);
        let id = monitor.host_records().questions(true)[0].id.clone();
        assert!(h.app.open_decision_overlay_for_ask(&id));
        h.app.arm_decision_overlay_for_test();
        assert!(
            !h.app.pick_decision_overlay_option(1),
            "first choice is a draft"
        );
        assert!(!h.app.pick_decision_overlay_option(1));
        assert!(!h.app.pick_decision_overlay_option(0));
        assert!(!h.app.pick_decision_overlay_option(2));
        let group = h
            .app
            .attention_queue
            .decision_overlay
            .as_mut()
            .unwrap()
            .grouped
            .as_mut()
            .unwrap();
        assert_eq!(group.current, 1);
        group.drafts[1].other = Some("custom color canary".into());
        assert!(!crate::testing::reply::answered(&response));
        assert!(h.app.pick_decision_overlay_option(3));
        let ctx = h.app.ctx.clone();
        h.app.service_claude_questions(&monitor, &ctx);
        let expected_answers = json!({
            "Which color do you pick?": "Blue",
            "Which colors should we include? ": "Red, Blue, custom color canary",
        });
        assert_eq!(
            read_claude_question_reply(&response)["decision"]["hookSpecificOutput"]["decision"]
                ["updatedInput"]["answers"],
            expected_answers
        );

        let mut post = pre;
        post["hook_event_name"] = json!("PostToolUse");
        post["tool_response"] = json!({"answers": expected_answers});
        let settled = send_claude_question_event(&mut h, &origin, &post);
        assert!(read_claude_question_reply(&settled)["decision"].is_null());
        let run = monitor.host_records().run(&id).unwrap();
        assert_eq!(run.state, crate::broker::gate::ContinuationState::Completed);

        let bridge_traces = [
            "claude_question:",
            "consent_guard: witnessed",
            "needs_you: desktop answered",
            "permission_seal: desktop decision overlay answered",
            "continuation: completed",
        ];
        let records = capture.records();
        let traces: Vec<_> = records
            .iter()
            .filter(|(level, line)| {
                *level == log::Level::Info
                    && bridge_traces.iter().any(|prefix| line.starts_with(prefix))
            })
            .map(|(_, line)| line.as_str())
            .collect();
        assert_eq!(
            traces,
            [
                format!("claude_question: id={id} waiting for pane={pane}"),
                format!("consent_guard: witnessed id={id}"),
                format!("needs_you: desktop answered {id} run_outcome=unblocked"),
                format!(
                    "permission_seal: desktop decision overlay answered id={id} resolution=approved"
                ),
                format!("claude_question: id={id} answer sent=true awaiting PostToolUse"),
                format!(
                    "continuation: completed run_id={} state=completed",
                    run.run_id
                ),
                format!("claude_question: id={id} settled reason=PostToolUse"),
            ],
            "bridge INFO traces must contain only identifiers and outcomes"
        );
        for content in [
            "Which color do you pick?",
            "Which colors should we include?",
            "Blue",
            "Red",
            "custom color canary",
        ] {
            assert!(
                records.iter().all(|(_, line)| !line.contains(content)),
                "desktop answer leaked into logs"
            );
        }

        let desktop_choice = "desktop overlay choice canary";
        let desktop_id = monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::Pane(
                        h.app.pane_principal(pane).unwrap(),
                    ),
                    resource: format!("pane:{pane}"),
                    summary: "Choose a branch".into(),
                    expires_at: None,
                    run_tag: None,
                },
                Some(crate::broker::gate::NeedsYouDetails {
                    choices: vec![desktop_choice.into(), "another branch".into()],
                    pane_id: Some(pane),
                    ..Default::default()
                }),
            )
            .unwrap();
        assert!(h.app.open_decision_overlay_for_ask(&desktop_id));
        h.app.arm_decision_overlay_for_test();
        let before_answer = capture.records().len();
        h.app.request_decision_overlay_option(0);
        assert_eq!(
            monitor
                .host_records()
                .question(&desktop_id)
                .unwrap()
                .answer
                .as_deref(),
            Some(desktop_choice)
        );
        let records = capture.records();
        let decision_logs = &records[before_answer..];
        let outcome = format!("needs_you: resolved {desktop_id} answered");
        assert!(decision_logs
            .iter()
            .any(|(level, line)| *level == log::Level::Info && line == &outcome));
        for (_, line) in decision_logs {
            assert!(
                !line.contains("option=")
                    && !line.contains("option_idx=")
                    && !line.contains("choice_1")
                    && !line.contains(desktop_choice),
                "desktop overlay answer leaked into logs: {line}"
            );
        }
    }

    #[test]
    fn claude_question_stale_keys_pane_reuse_and_timeout_fall_back() {
        use serde_json::json;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (mut pre, permission) = claude_question_fixture();
        let fallback = send_claude_question_event(&mut h, &origin, &permission);
        assert!(read_claude_question_reply(&fallback)["decision"].is_null());
        let ctx = h.app.ctx.clone();

        send_claude_question_event(&mut h, &origin, &pre);
        let response = send_claude_question_event(&mut h, &origin, &permission);
        let expiry = monitor.host_records().questions(true)[0]
            .expires_at
            .unwrap();
        let mut wrong = pre.clone();
        wrong["hook_event_name"] = json!("PostToolUseFailure");
        wrong["tool_use_id"] = json!("toolu_other");
        send_claude_question_event(&mut h, &origin, &wrong);
        assert!(
            !crate::testing::reply::answered(&response),
            "a stale completion cannot withdraw the card"
        );
        monitor.set_now_for_test(expiry);
        h.app.service_claude_questions(&monitor, &ctx);
        assert!(monitor.host_records().questions(true).is_empty());
        assert!(read_claude_question_reply(&response)["decision"].is_null());

        pre["tool_use_id"] = json!("toolu_next");
        send_claude_question_event(&mut h, &origin, &pre);
        let response = send_claude_question_event(&mut h, &origin, &permission);
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);
        h.app.service_claude_questions(&monitor, &ctx);
        assert!(monitor.host_records().questions(true).is_empty());
        assert!(read_claude_question_reply(&response)["decision"].is_null());
        let later = h.origin_from_pane(pane);
        let response = send_claude_question_event(&mut h, &later, &permission);
        assert!(read_claude_question_reply(&response)["decision"].is_null());
    }

    #[test]
    fn claude_question_restart_retires_open_and_never_replays_submitted() {
        use crate::broker::gate::{ContinuationState, NeedsYouResolution};
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (mut pre, mut permission) = claude_question_fixture();
        send_claude_question_event(&mut h, &origin, &pre);
        let reply = send_claude_question_event(&mut h, &origin, &permission);
        let answered = monitor.host_records().questions(true)[0].id.clone();
        assert!(h.app.open_decision_overlay_for_ask(&answered));
        h.app.arm_decision_overlay_for_test();
        assert!(h.app.pick_decision_overlay_option(1));
        let ctx = h.app.ctx.clone();
        h.app.service_claude_questions(&monitor, &ctx);
        assert!(!read_claude_question_reply(&reply)["decision"].is_null());

        pre["tool_use_id"] = serde_json::json!("toolu_pending");
        pre["tool_input"]["questions"][0]["question"] = serde_json::json!("Another question?");
        permission["tool_input"] = pre["tool_input"].clone();
        send_claude_question_event(&mut h, &origin, &pre);
        send_claude_question_event(&mut h, &origin, &permission);
        let waiting = monitor.host_records().questions(true)[0].id.clone();

        let restored = PermissionMonitor::open_profile(h.profile_dir()).unwrap();
        assert!(restored
            .host_records()
            .questions(true)
            .iter()
            .all(|row| !row.is_claude_question()));
        assert_eq!(
            restored
                .host_records()
                .question(&waiting)
                .unwrap()
                .resolution,
            Some(NeedsYouResolution::Retired)
        );
        assert_eq!(
            restored.host_records().run(&waiting).unwrap().state,
            ContinuationState::Canceled
        );
        assert_eq!(
            restored.host_records().run(&answered).unwrap().state,
            ContinuationState::OutcomeUnknown
        );
    }

    #[test]
    fn claude_question_suppresses_only_the_native_fallback_while_live() {
        use plexi_protocol::{AgentState, HostRequest};
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (pre, permission) = claude_question_fixture();
        h.app.handle_pane_ipc_request(
            origin.clone(),
            HostRequest::SetAgentState {
                pane_id: pane,
                state: AgentState::Blocked,
                agent: "claude-code".into(),
                detail: Some("AskUserQuestion".into()),
                session_id: pre["session_id"].as_str().map(str::to_owned),
                event: Some("PermissionRequest".into()),
                blocked_reason: None,
                hook: None,
            },
        );
        h.app.sync_attention_queue();
        assert!(h.app.attention_queue.items.iter().any(|bar| {
            bar.category == QueueCategory::Ask
                && h.app.resolve_attention_destination(bar)
                    == AttentionDestination::SourcePane(pane)
        }));
        send_claude_question_event(&mut h, &origin, &pre);
        send_claude_question_event(&mut h, &origin, &permission);
        h.app.sync_attention_queue();
        let asks: Vec<_> = h
            .app
            .attention_queue
            .items
            .iter()
            .filter(|bar| bar.category == QueueCategory::Ask)
            .collect();
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert!(matches!(
            h.app.resolve_attention_destination(asks[0]),
            AttentionDestination::DecisionOverlay(_)
        ));
        assert_eq!(
            monitor
                .host_records()
                .questions(true)
                .iter()
                .filter(|row| row.is_claude_question())
                .count(),
            1
        );
    }

    #[test]
    fn claude_question_ambiguous_registration_leaves_claude_in_charge() {
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        let origin = h.origin_from_pane(pane);
        let (mut pre, permission) = claude_question_fixture();
        send_claude_question_event(&mut h, &origin, &pre);
        pre["tool_use_id"] = serde_json::json!("toolu_another");
        send_claude_question_event(&mut h, &origin, &pre);
        let response = send_claude_question_event(&mut h, &origin, &permission);
        assert!(read_claude_question_reply(&response)["decision"].is_null());
        assert!(monitor.host_records().questions(true).is_empty());
    }

    #[test]
    fn reused_pane_number_cannot_read_an_earlier_panes_ask() {
        use serde_json::{json, Value};

        let mut h = HostHarness::new();
        PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let pane = h.add_focused_terminal();
        h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap()
            .agent_role = Some("worker".into());
        let fleet_state = |h: &HostHarness| {
            h.app
                .agent_inputs()
                .into_iter()
                .find(|input| input.pane_id == pane && input.live)
                .unwrap()
                .state
        };
        let other = h.add_focused_terminal();
        let call = |h: &mut HostHarness, pane, op: &str, payload: &Value| -> Value {
            let origin = h.origin_from_pane(pane);
            assert_eq!(origin.class(), "pane", "{origin:?}");
            let response = crate::testing::reply::expect(op);
            if op == "list" {
                h.app.observe_needs_you(&origin, op, None, None, &response);
            } else {
                h.app.handle_needs_you_api(op, payload, &origin, &response);
            }
            serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
        };

        let ask = call(
            &mut h,
            pane,
            "ask",
            &json!({"summary": "Proceed?", "choices": ["yes", "no"]}),
        );
        assert_eq!(ask["ok"], true, "{ask}");
        let id = ask["id"].as_str().unwrap();
        let by_id = json!({"id": id});
        let listed = call(&mut h, pane, "list", &json!({}));
        assert_eq!(listed["items"][0]["id"], id, "{listed}");
        let shown = call(&mut h, pane, "show", &by_id);
        assert_eq!(shown["item"]["id"], id, "{shown}");
        assert_eq!(shown["continuation"]["needs_you_id"], id, "{shown}");
        assert_eq!(call(&mut h, other, "list", &json!({}))["items"], json!([]));
        assert_eq!(call(&mut h, other, "show", &by_id)["ok"], false);

        assert_eq!(fleet_state(&h), plexi_protocol::AgentState::NeedsYou);
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);
        assert_ne!(fleet_state(&h), plexi_protocol::AgentState::NeedsYou);
        h.app.sync_attention_queue();
        let historical = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == id)
            .unwrap();
        assert_eq!(
            historical.pane_id, 0,
            "desktop history must not navigate to the replacement"
        );

        assert_eq!(call(&mut h, pane, "list", &json!({}))["items"], json!([]));
        assert_eq!(call(&mut h, pane, "show", &by_id)["ok"], false);
        let completion = call(&mut h, pane, "complete", &by_id);
        assert_eq!(completion["ok"], false, "{completion}");
        // Another incarnation's record does not resolve at all.
        assert!(
            completion["error"]
                .as_str()
                .unwrap()
                .contains("unknown continuation"),
            "{completion}"
        );
    }

    /// A tagged retry and a later `done` report from a pane reusing an earlier
    /// pane's number touch only their own incarnation's rows (stint 1743).
    #[test]
    fn reused_pane_number_neither_reuses_nor_withdraws_an_earlier_panes_ask() {
        use serde_json::{json, Value};

        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let call = |h: &mut HostHarness, op: &str, payload: &Value| -> Value {
            let origin = h.origin_from_pane(pane);
            let response = crate::testing::reply::expect(op);
            h.app.handle_needs_you_api(op, payload, &origin, &response);
            serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
        };
        let retry = json!({"summary": "Proceed?", "run_tag": "op-1"});
        let first = call(&mut h, "ask", &retry);
        let first_id = first["id"].as_str().unwrap().to_string();
        let again = call(&mut h, "ask", &retry);
        assert_eq!(
            again["id"],
            first_id.as_str(),
            "same incarnation retries reuse"
        );

        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);

        let later = call(&mut h, "ask", &retry);
        let later_id = later["id"].as_str().unwrap();
        assert_ne!(
            later_id, first_id,
            "a reused number files its own row: {later}"
        );
        assert_eq!(call(&mut h, "show", &json!({"id": later_id}))["ok"], true);

        h.app.sync_attention_queue();
        for id in [first_id.as_str(), later_id] {
            assert!(
                h.app.attention_queue.items.iter().any(|item| item.id == id),
                "desktop missing {id}"
            );
        }

        // The later pane reporting done withdraws only its own question.
        h.app.withdraw_agent_attention_items(
            pane,
            crate::broker::gate::AgentQuestionEnd::AgentDone,
        );
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let open = |id: &str| {
            monitor
                .host_records()
                .question(id)
                .is_some_and(|i| i.resolution.is_none())
        };
        assert!(open(&first_id), "the earlier pane's question stays open");
        assert!(
            !open(later_id),
            "the later pane's own question is withdrawn"
        );
    }

    /// Two incarnations reusing one pane number and one operation id each show
    /// and complete their own record (stint 1743).
    #[test]
    fn reused_pane_number_completes_its_own_operation_id() {
        use serde_json::{json, Value};

        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let call = |h: &mut HostHarness, op: &str, payload: &Value| -> Value {
            let origin = h.origin_from_pane(pane);
            let response = crate::testing::reply::expect(op);
            h.app.handle_needs_you_api(op, payload, &origin, &response);
            serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
        };
        let ask = json!({"summary": "Proceed?", "run_tag": "op-1"});
        let op = json!({"id": "op-1", "state": "completed", "receipt": "done"});
        let first = call(&mut h, "ask", &ask)["id"]
            .as_str()
            .unwrap()
            .to_string();
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);
        let second = call(&mut h, "ask", &ask)["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(first, second);

        let shown = call(&mut h, "show", &op);
        assert_eq!(
            shown["continuation"]["needs_you_id"],
            second.as_str(),
            "{shown}"
        );
        let done = call(&mut h, "complete", &op);
        assert_eq!(done["ok"], true, "{done}");
        assert_eq!(
            done["continuation"]["needs_you_id"],
            second.as_str(),
            "{done}"
        );

        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let earlier = monitor.host_records().run(&first).unwrap();
        assert_ne!(
            earlier.state,
            crate::broker::gate::ContinuationState::Completed,
            "the earlier incarnation's record is untouched"
        );
    }

    fn ask_from_pane(h: &mut HostHarness, pane_id: u64, question: &str) -> serde_json::Value {
        let response = crate::testing::reply::expect("ask");
        h.inject_from_pane(
            pane_id,
            plexi_protocol::HostRequest::AgentAsk {
                pane_id,
                question: question.into(),
                response_file: response.clone(),
            },
        );
        h.hidden_frame();
        serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
    }

    fn assert_agent_ask_refuses_plain_shell(experiments: &[crate::release::ReleaseFeature]) {
        let _experiments = crate::release::set_test_experiments(experiments);
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let questions = monitor.host_records().questions(true);
        let terminal = h.app.terminal_incarnation(pane_id).unwrap();
        assert!(!terminal.is_agent_pane());
        let slots = terminal.slots.clone();
        let blocked_reason = terminal.last_blocked_reason;
        let waiter = crate::testing::reply::expect("parent-wait");
        h.app.park_agent_tool_wait(pane_id, waiter.as_str());

        let reply = ask_from_pane(&mut h, pane_id, "Which branch?");

        assert_eq!(reply["ok"], false, "{reply}");
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains("requires an agent terminal"), "{error}");
        assert!(error.contains("pane new --agent"), "{error}");
        let terminal = h.app.terminal_incarnation(pane_id).unwrap();
        assert!(!terminal.is_agent_pane());
        assert_eq!(terminal.last_blocked_reason, blocked_reason);
        assert_eq!(terminal.slots, slots);
        assert_eq!(monitor.host_records().questions(true), questions);
        h.app.sync_attention_queue();
        assert!(h.app.attention_queue.items.is_empty());
        assert!(!crate::testing::reply::answered(&waiter), "refused ask woke the parent waiter");
    }

    #[test]
    fn agent_ask_refuses_plain_shell_without_agent_mesh() {
        assert_agent_ask_refuses_plain_shell(&[]);
    }

    #[test]
    fn agent_ask_refuses_plain_shell_with_agent_mesh() {
        assert_agent_ask_refuses_plain_shell(&[crate::release::ReleaseFeature::AgentMesh]);
    }

    #[test]
    fn agent_ask_refuses_shell_after_own_state_report() {
        use plexi_protocol::AgentState;

        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        h.inject_from_pane(
            pane_id,
            plexi_protocol::HostRequest::SetAgentState {
                pane_id,
                state: AgentState::Working,
                agent: "codex".into(),
                detail: None,
                session_id: None,
                event: None,
                blocked_reason: None,
                hook: None,
            },
        );
        h.hidden_frame();
        let terminal = h.app.terminal_incarnation(pane_id).unwrap();
        assert_eq!(terminal.agent.as_ref().unwrap().state, AgentState::Working);
        let slots = terminal.slots.clone();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let questions = monitor.host_records().questions(true);
        let waiter = crate::testing::reply::expect("parent-wait");
        h.app
            .park_agent_tool_wait(pane_id, waiter.as_str());

        let reply = ask_from_pane(&mut h, pane_id, "Which branch?");

        assert_eq!(reply["ok"], false, "{reply}");
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains("requires an agent terminal"), "{error}");
        let terminal = h.app.terminal_incarnation(pane_id).unwrap();
        assert_eq!(terminal.agent.as_ref().unwrap().state, AgentState::Working);
        assert_eq!(terminal.slots, slots);
        assert_eq!(monitor.host_records().questions(true), questions);
        assert!(!crate::testing::reply::answered(&waiter), "refused ask woke the parent waiter");
    }

    fn add_unparented_agent(h: &mut HostHarness) -> u64 {
        let (pane_id, _) = h
            .app
            .spawn_agent_worker_pane(
                "reviewer", "codex", "sleep 30", "", None, false, None, None, None, None, false,
                None,
            )
            .unwrap();
        pane_id
    }

    fn needs_you_call(
        h: &mut HostHarness,
        pane: u64,
        op: &str,
        payload: &serde_json::Value,
    ) -> serde_json::Value {
        let origin = h.origin_from_pane(pane);
        let response = crate::testing::reply::expect(op);
        h.app.handle_needs_you_api(op, payload, &origin, &response);
        serde_json::from_str(&crate::testing::reply::text(&response)).unwrap()
    }

    fn file_ask(h: &mut HostHarness, pane: u64, choices: &[&str]) -> String {
        let payload = serde_json::json!({"summary": "Tea or coffee?", "choices": choices});
        let ask = needs_you_call(h, pane, "ask", &payload);
        ask["id"].as_str().unwrap_or_else(|| panic!("{ask}")).into()
    }

    fn report_state(
        h: &mut HostHarness,
        pane_id: u64,
        state: plexi_protocol::AgentState,
        event: Option<&str>,
    ) {
        h.inject_from_pane(
            pane_id,
            plexi_protocol::HostRequest::SetAgentState {
                pane_id,
                state,
                agent: "pi".into(),
                detail: None,
                session_id: None,
                event: event.map(str::to_string),
                blocked_reason: None,
                hook: None,
            },
        );
        h.hidden_frame();
    }

    fn is_open(h: &HostHarness, id: &str) -> bool {
        PermissionMonitor::for_profile(h.profile_dir())
            .unwrap()
            .host_records()
            .question(id)
            .is_some_and(|row| row.resolution.is_none())
    }

    #[test]
    fn pi_pane_reads_the_choice_picked_in_the_decision_overlay() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        report_state(
            &mut h,
            pane,
            plexi_protocol::AgentState::Idle,
            Some("session_start"),
        );
        let id = file_ask(&mut h, pane, &["tea", "coffee"]);

        h.app.summon_decision_overlay();
        let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
        assert_eq!(overlay.ask_id, id);
        let option = overlay
            .options
            .iter()
            .position(|row| row.label == "coffee")
            .unwrap();
        h.app.arm_decision_overlay_for_test();
        assert!(h.app.pick_decision_overlay_option(option));

        let show = needs_you_call(&mut h, pane, "show", &serde_json::json!({"id": id}));
        assert_eq!(show["ok"], true, "{show}");
        assert_eq!(show["item"]["answer"], "coffee");
        assert_eq!(show["continuation"]["answer"], "coffee");
    }

    /// The ask is itself a tool call, so every harness reports working after it
    /// (stint 1890), including older reports that omitted the event name.
    #[test]
    fn explicit_ask_stays_open_through_its_agents_state_reports() {
        use plexi_protocol::AgentState;
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
        let typed = file_ask(&mut h, pane, &[]);

        for (state, event) in [
            (AgentState::Working, None),
            (AgentState::Working, Some("PostToolUse")),
            (AgentState::Working, Some("tool_result")),
            (AgentState::Idle, None),
            (AgentState::Idle, Some("Stop")),
            (AgentState::Idle, Some("SessionEnd")),
            (AgentState::Completed, None),
        ] {
            report_state(&mut h, pane, state.clone(), event);
            assert!(is_open(&h, &choice), "choices: {state:?} {event:?}");
            assert!(is_open(&h, &typed), "no choices: {state:?} {event:?}");
        }
        h.app.sync_attention_queue();
        for id in [&choice, &typed] {
            assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == *id));
        }
    }

    #[test]
    fn new_turn_ends_only_an_ask_without_choices() {
        use plexi_protocol::AgentState;
        for event in ["UserPromptSubmit", "before_agent_start"] {
            let mut h = HostHarness::new();
            let pane = h.add_focused_terminal();
            let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
            let typed = file_ask(&mut h, pane, &[]);
            report_state(&mut h, pane, AgentState::Working, Some(event));
            assert!(is_open(&h, &choice), "{event}");
            assert!(!is_open(&h, &typed), "{event}");
        }
    }

    #[test]
    fn explicit_ask_ends_on_answer_cancel_reply_and_agent_done() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();

        let answered = file_ask(&mut h, pane, &["tea", "coffee"]);
        monitor
            .answer_needs_you_decided(
                crate::broker::consent::DecisionEvidence::for_test(&answered, "tea"),
                &answered,
                "tea",
            )
            .unwrap();
        assert!(!is_open(&h, &answered));

        let canceled = file_ask(&mut h, pane, &["tea", "coffee"]);
        let kept = file_ask(&mut h, pane, &["tea", "coffee"]);
        let payload = serde_json::json!({"id": canceled, "state": "canceled"});
        let reply = needs_you_call(&mut h, pane, "complete", &payload);
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(!is_open(&h, &canceled));
        assert_eq!(
            monitor.host_records().run(&canceled).unwrap().state,
            crate::broker::gate::ContinuationState::Canceled
        );
        assert!(is_open(&h, &kept), "cancel ends only its own question");

        let other = h.add_test_pane();
        h.app.reply_to_fleet_agent(pane, other, "tea".into());
        assert!(!is_open(&h, &kept));

        let done = file_ask(&mut h, pane, &["tea", "coffee"]);
        h.inject_from_pane(
            pane,
            plexi_protocol::HostRequest::AgentDone {
                pane_id: pane,
                result: None,
                summary: Some("finished".into()),
                response_file: crate::testing::reply::expect("done"),
            },
        );
        h.hidden_frame();
        assert!(!is_open(&h, &done));
    }

    #[test]
    fn agent_ask_survives_tool_reports_and_ends_on_the_next_turn() {
        use plexi_protocol::AgentState;
        let mut h = HostHarness::new();
        let pane = add_unparented_agent(&mut h);
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let reply = ask_from_pane(&mut h, pane, "Which branch?");
        assert_eq!(reply["ok"], true, "{reply}");
        let id = monitor
            .host_records()
            .open()
            .into_iter()
            .find(|row| row.summary == "Which branch?")
            .unwrap()
            .id;
        report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
        assert!(is_open(&h, &id));
        report_state(&mut h, pane, AgentState::Working, Some("UserPromptSubmit"));
        assert!(!is_open(&h, &id));
    }

    fn press_queue_key(h: &mut HostHarness, key: Key) {
        let mut input = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        assert!(matches!(
            h.app.handle_attention_queue_list_input(&mut input),
            KeyDisposition::Consumed
        ));
    }

    fn queue_with_results(count: usize) -> HostHarness {
        let mut h = HostHarness::new();
        h.app.attention_queue.synthetic_items = (0..count)
            .map(|i| QueueBar {
                ask: None,
                id: format!("row-{i}"),
                category: QueueCategory::Done,
                pane_id: 0,
                pane_name: format!("worker {i}"),
                context_id: 0,
                context_path: "workspace".into(),
                summary: "finished".into(),
                command_text: String::new(),
                options: vec![],
                created_at_ms: i as u64,
                locked: false,
                source: QueueSource::Synthetic {
                    id: format!("row-{i}"),
                },
            })
            .collect();
        h.app.toggle_attention_queue_list();
        queue_frames(&mut h, Vec::new());
        h
    }

    fn queue_screen() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))
    }

    /// Deliver `events`, then settle: a scroll request shows on the next pass.
    fn queue_frames(h: &mut HostHarness, events: Vec<egui::Event>) {
        for events in [events, Vec::new(), Vec::new()] {
            h.frame(egui::RawInput {
                screen_rect: Some(queue_screen()),
                events,
                ..Default::default()
            });
        }
    }

    /// Press and release: a key left down reads as a repeat, which `x` ignores.
    fn queue_key_tap(key: Key) -> Vec<egui::Event> {
        [true, false]
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
            .into()
    }

    fn assert_row_visible(h: &HostHarness, id: &str) {
        let row = h
            .app
            .ctx
            .read_response(egui::Id::new(("queue_bar_activate", &id.to_string())))
            .unwrap_or_else(|| panic!("{id} not laid out"));
        assert!(
            queue_screen().contains_rect(row.rect)
                && row.interact_rect.height() >= row.rect.height() - 0.5,
            "{id} clipped: row {:?}, visible {:?}",
            row.rect,
            row.interact_rect
        );
    }

    #[test]
    fn long_queue_list_fits_the_window_and_follows_the_selection() {
        let mut h = queue_with_results(40);
        let panel = h
            .app
            .ctx
            .memory(|m| m.area_rect(egui::Id::new("attention_queue_panel")))
            .expect("queue panel");
        assert!(queue_screen().contains_rect(panel), "{panel:?}");
        for (key, ids) in [(Key::J, 1..40), (Key::ArrowUp, 0..39)] {
            let mut ids: Vec<usize> = ids.collect();
            if key == Key::ArrowUp {
                ids.reverse();
            }
            for i in ids {
                queue_frames(&mut h, queue_key_tap(key));
                let id = format!("row-{i}");
                assert_eq!(h.app.attention_queue.selected_bar_id.as_ref(), Some(&id));
                assert_row_visible(&h, &id);
            }
        }

        // The wheel reaches the last row, and the selection does not snap it back.
        queue_frames(
            &mut h,
            vec![
                egui::Event::PointerMoved(panel.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -10_000.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                },
            ],
        );
        for _ in 0..20 {
            queue_frames(&mut h, Vec::new());
        }
        assert_row_visible(&h, "row-39");
    }

    fn dismiss_by_key(h: &mut HostHarness) {
        queue_frames(h, queue_key_tap(Key::X));
    }

    fn dismiss_by_click(h: &mut HostHarness) {
        let id = h
            .app
            .attention_queue
            .selected_bar_id
            .clone()
            .expect("selection");
        let pos = h
            .app
            .ctx
            .read_response(egui::Id::new(("queue_bar_dismiss", &id)))
            .expect("dismiss badge")
            .rect
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        queue_frames(h, vec![egui::Event::PointerMoved(pos)]);
        queue_frames(h, vec![button(true)]);
        queue_frames(h, vec![button(false)]);
    }

    #[test]
    fn dismiss_selects_the_next_row_then_the_previous_then_closes() {
        for dismiss in [dismiss_by_key, dismiss_by_click] {
            let mut h = queue_with_results(3);
            queue_frames(&mut h, queue_key_tap(Key::J));
            for expected in ["row-2", "row-0"] {
                dismiss(&mut h);
                assert!(h.app.attention_queue.open);
                assert_eq!(
                    h.app.attention_queue.selected_bar_id.as_deref(),
                    Some(expected)
                );
            }
            dismiss(&mut h);
            assert!(h.app.attention_queue.items.is_empty());
            assert!(!h.app.attention_queue.open, "an emptied list closes");
        }
    }

    #[test]
    fn dismissing_a_typed_question_selects_the_next_row() {
        let mut h = HostHarness::new();
        let panes = [h.add_focused_terminal(), h.add_focused_terminal()];
        for pane in panes {
            file_ask(&mut h, pane, &[]);
        }
        h.app.windows[0].focused_pane = None;
        h.app.toggle_attention_queue_list();
        let next = h.app.attention_queue.items[1].id.clone();
        press_queue_key(&mut h, Key::X);
        assert_eq!(h.app.attention_queue.selected_bar_id, Some(next));
    }

    #[test]
    fn host_integrity_notice_is_acknowledged_by_x_overlay_or_having_been_seen() {
        use crate::app::notifications::{condition_notify_id, NotifySource, PendingNotification};
        let id = "notify-host-condition:agent-load-failures";
        for route in ["x", "acknowledge", "seen"] {
            let mut h = HostHarness::new();
            h.app.enqueue_notification(
                NotifySource::HostIntegrity,
                PendingNotification {
                    notify_id: condition_notify_id("agent-load-failures"),
                    title: "Agent not loaded".into(),
                    body: "broken".into(),
                    scope: plexi_protocol::NotifyScope::Global,
                    required: true,
                    ..Default::default()
                },
            );
            h.app.sync_attention_queue();
            let bar = h.app.attention_queue.items[0].clone();
            assert_eq!(bar.id, id);
            assert_eq!(bar.category, QueueCategory::Notice);
            assert_eq!(bar.options, acknowledge_options());
            assert_eq!(bar.pane_name, "Host: agent definitions");
            assert_eq!(h.app.attention_queue.ask_count(), 0);
            match route {
                "x" => press_x(&mut h, id),
                "acknowledge" => {
                    assert!(h.app.open_decision_overlay_for_ask(id));
                    assert!(h.app.pick_decision_overlay_option(0));
                }
                _ => {
                    h.app.toggle_attention_queue_list();
                    h.app.toggle_attention_queue_list();
                }
            }
            assert!(h.app.pending_notifications.is_empty(), "{route}");
            assert!(h.app.attention_queue.items.is_empty(), "{route}");
        }
    }

    #[test]
    fn required_notification_with_no_answer_route_is_dismissible() {
        use crate::app::notifications::{
            load_pending_notifications_from, save_pending_notifications_to, PendingNotification,
        };
        let notice = |sender_pane_id| PendingNotification {
            notify_id: "orphan".into(),
            sender_pane_id,
            title: "Old request".into(),
            required: true,
            tombstoned: true,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("notifications.json");
        save_pending_notifications_to(&[notice(7)], &saved);
        // Restored after a restart, and left by a pane that closed this session.
        for pending in [
            load_pending_notifications_from(&saved),
            vec![notice(u64::MAX)],
        ] {
            let mut h = HostHarness::new();
            h.app.pending_notifications = pending;
            h.app.sync_attention_queue();
            let bar = &h.app.attention_queue.items[0];
            assert_eq!(bar.category, QueueCategory::Result);
            assert_eq!(bar.pane_id, 0);
            press_x(&mut h, "notify-orphan");
            assert!(h.app.pending_notifications.is_empty());
            assert!(h.app.attention_queue.items.is_empty());
        }
    }

    fn press_x(h: &mut HostHarness, id: &str) {
        h.app.attention_queue.open = true;
        h.app.sync_attention_queue();
        assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == id));
        h.app.attention_queue.selected_bar_id = Some(id.to_string());
        press_queue_key(h, Key::X);
    }

    fn assert_dismissed(h: &HostHarness, id: &str) {
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        assert!(!is_open(h, id));
        let run = monitor.host_records().run(id).unwrap();
        assert_eq!(run.run_outcome.as_deref(), Some("dismissed"));
        assert_eq!(run.state, crate::broker::gate::ContinuationState::Canceled);
        assert!(h.app.attention_queue.items.iter().all(|bar| bar.id != id));
    }

    #[test]
    fn queue_selection_x_keeps_its_target_after_insertion() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let other_pane = h.add_focused_terminal();
        file_ask(&mut h, pane, &[]);
        file_ask(&mut h, other_pane, &[]);
        h.app.windows[0].focused_pane = None;
        h.app.toggle_attention_queue_list();
        assert_eq!(h.app.attention_queue.items.len(), 2);
        let neighbor = h.app.attention_queue.items[0].id.clone();
        let target = h.app.attention_queue.items[1].id.clone();
        press_queue_key(&mut h, Key::J);

        h.app
            .enqueue_ask("arrival", 0, "New arrival", 0, Vec::new());
        assert_eq!(h.app.attention_queue.items[0].id, "arrival");
        assert_eq!(h.app.attention_queue.items[1].id, neighbor);
        assert_eq!(h.app.attention_queue.items[2].id, target);
        press_queue_key(&mut h, Key::X);

        assert!(is_open(&h, &neighbor), "the neighbor must remain open");
        assert_dismissed(&h, &target);
        assert_eq!(h.app.attention_queue.items[0].id, "arrival");
    }

    #[test]
    fn queue_selection_enter_keeps_its_target_after_focus_lock_reorder() {
        let mut h = HostHarness::new();
        let target_pane = h.add_focused_terminal();
        let neighbor_pane = h.add_focused_terminal();
        let target = file_ask(&mut h, target_pane, &[]);
        let neighbor = file_ask(&mut h, neighbor_pane, &[]);
        h.focus_pane(target_pane);
        h.app.toggle_attention_queue_list();
        assert_eq!(h.app.attention_queue.items[0].id, target);
        assert!(h.app.attention_queue.items[0].locked);

        h.focus_pane(neighbor_pane);
        h.app.sync_attention_queue();
        assert_eq!(h.app.attention_queue.items[0].id, neighbor);
        assert!(h.app.attention_queue.items[0].locked);
        press_queue_key(&mut h, Key::Enter);

        assert_eq!(h.app.active_focused_pane_id(), Some(target_pane));
        assert!(is_open(&h, &target));
        assert!(is_open(&h, &neighbor));
    }

    #[test]
    fn queue_selection_keys_refuse_a_vanished_target() {
        let mut h = HostHarness::new();
        let target_pane = h.add_focused_terminal();
        let neighbor_pane = h.add_focused_terminal();
        let target = file_ask(&mut h, target_pane, &[]);
        let neighbor = file_ask(&mut h, neighbor_pane, &[]);
        h.focus_pane(target_pane);
        h.app.toggle_attention_queue_list();
        assert_eq!(h.app.attention_queue.items[0].id, target);

        let canceled = serde_json::json!({"id": target, "state": "canceled"});
        let reply = needs_you_call(&mut h, target_pane, "complete", &canceled);
        assert_eq!(reply["ok"], true, "{reply}");
        for key in [Key::Enter, Key::X] {
            h.app.attention_queue.list_hint = None;
            press_queue_key(&mut h, key);
            assert_eq!(h.app.active_focused_pane_id(), Some(target_pane));
            assert!(h.app.attention_queue.open);
            assert!(is_open(&h, &neighbor));
            assert_eq!(
                h.app
                    .attention_queue
                    .list_hint
                    .as_ref()
                    .map(|(hint, _)| hint.as_str()),
                Some(MISSING_QUEUE_ROW_HINT)
            );
        }

        press_queue_key(&mut h, Key::J);
        press_queue_key(&mut h, Key::Enter);
        assert_eq!(h.app.active_focused_pane_id(), Some(neighbor_pane));
    }

    #[test]
    fn x_dismisses_a_typed_question_and_tells_its_live_agent() {
        let mut h = HostHarness::new();
        let pane = add_unparented_agent(&mut h);
        ask_from_pane(&mut h, pane, "Which branch?");
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let id = monitor.host_records().open()[0].id.clone();
        let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
        let typed = file_ask(&mut h, pane, &[]);

        h.app.synthetic_input_frame = true;
        press_x(&mut h, &id);
        assert!(is_open(&h, &id), "only the person dismisses a question");
        h.app.synthetic_input_frame = false;
        press_x(&mut h, &choice);
        assert!(is_open(&h, &choice), "choices are decided, not dismissed");

        press_x(&mut h, &id);
        assert_dismissed(&h, &id);
        assert!(is_open(&h, &choice));
        assert!(is_open(&h, &typed));
        let message: serde_json::Value =
            serde_json::from_str(&h.app.pane_mailboxes[&pane].back().unwrap().payload).unwrap();
        assert_eq!(message["status"], "dismissed");
        assert_eq!(message["needs_you_id"], id.as_str());
        let shown = needs_you_call(&mut h, pane, "show", &serde_json::json!({"id": id}));
        assert_eq!(shown["continuation"]["run_outcome"], "dismissed", "{shown}");
        assert!(
            h.app.attention_queue.items.iter().all(|bar| bar.summary != "Which branch?"),
            "the waiting agent leaves no second row"
        );
    }

    #[test]
    fn x_dismisses_a_typed_question_whose_pane_closed() {
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        h.add_test_pane();
        let typed = file_ask(&mut h, pane, &[]);
        let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
        h.app.close_pane_by_id(pane);
        h.hidden_frame();
        assert!(is_open(&h, &typed), "a question outlives its pane");
        press_x(&mut h, &typed);
        assert_dismissed(&h, &typed);
        assert!(is_open(&h, &choice));
        assert!(!h.app.pane_mailboxes.contains_key(&pane));
    }

    #[test]
    fn restored_explicit_ask_keeps_its_marker_and_can_be_dismissed() {
        use plexi_protocol::AgentState;
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        let typed = file_ask(&mut h, pane, &[]);
        let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
        let restored = PermissionMonitor::reload_for_test(h.profile_dir());
        let row = restored.host_records().question(&typed).unwrap();
        assert!(row.details.unwrap().explicit_ask, "the marker survives a restart");
        report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
        assert!(is_open(&h, &typed));

        // A restart gives the restored pane a new incarnation.
        let terminal = h.app.windows[0]
            .panes
            .get_mut(&pane)
            .unwrap()
            .terminal_incarnation_mut()
            .unwrap();
        let grant = terminal.authority().unwrap().grant().clone();
        terminal.replace_grant_for_test(grant);
        press_x(&mut h, &typed);
        assert_dismissed(&h, &typed);
        assert!(is_open(&h, &choice));
        assert!(
            !h.app.pane_mailboxes.contains_key(&pane),
            "a later incarnation is not told"
        );
        let again = PermissionMonitor::reload_for_test(h.profile_dir());
        assert!(again.host_records().open().iter().all(|row| row.id != typed));
    }

    #[test]
    fn agent_ask_does_not_reuse_a_state_reports_row() {
        use plexi_protocol::AgentState;
        let mut h = HostHarness::new();
        let pane = add_unparented_agent(&mut h);
        h.inject_from_pane(
            pane,
            plexi_protocol::HostRequest::SetAgentState {
                pane_id: pane,
                state: AgentState::NeedsYou,
                agent: "codex".into(),
                detail: Some("Which branch?".into()),
                session_id: None,
                event: None,
                blocked_reason: None,
                hook: None,
            },
        );
        h.hidden_frame();
        ask_from_pane(&mut h, pane, "Which branch?");
        report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let open = monitor.host_records().open();
        assert_eq!(open.len(), 1, "{open:?}");
        assert!(open[0].details.as_ref().unwrap().explicit_ask);
    }

    /// The marker is written only for an explicit ask, so a record without it
    /// keeps its earlier meaning.
    #[test]
    fn blocked_run_clears_when_the_run_resumes_and_carries_no_ask_marker() {
        use plexi_protocol::AgentState;
        let mut h = HostHarness::new();
        let pane = h.add_focused_terminal();
        report_state(&mut h, pane, AgentState::Blocked, None);
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let row = monitor
            .host_records()
            .open()
            .into_iter()
            .find(|row| row.kind == NeedsYouKind::BlockedRun)
            .unwrap();
        let details = serde_json::to_value(row.details.unwrap()).unwrap();
        assert!(details.get("explicit_ask").is_none(), "{details}");
        report_state(&mut h, pane, AgentState::Working, None);
        assert!(!is_open(&h, &row.id));
    }

    #[test]
    fn agent_ask_from_unparented_agent_files_human_question_without_agent_mesh() {
        let _experiments = crate::release::set_test_experiments(&[]);
        let mut h = HostHarness::new();
        let pane_id = add_unparented_agent(&mut h);
        let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
        let question = "Which branch?";

        let reply = ask_from_pane(&mut h, pane_id, question);

        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["state"], "blocked");
        assert!(reply["parent_pane_id"].is_null());
        let terminal = h.app.terminal_incarnation(pane_id).unwrap();
        assert_eq!(
            terminal.agent.as_ref().unwrap().state,
            plexi_protocol::AgentState::Blocked
        );
        let slot = std::fs::read(&terminal.slots["question"]).unwrap();
        let slot: serde_json::Value = serde_json::from_slice(&slot).unwrap();
        assert_eq!(slot["question"], question);
        let questions = monitor.host_records().questions(true);
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert_eq!(questions[0].kind, NeedsYouKind::Question);
        assert_eq!(questions[0].summary, question);
        assert_eq!(questions[0].actor.pane().unwrap().number(), pane_id);
        h.app.sync_attention_queue();
        assert!(h
            .app
            .attention_queue
            .items
            .iter()
            .any(|item| item.id == questions[0].id));
    }

    /// The queue is rebuilt several times a frame, so a question that outlives
    /// its pane must not trace the missing requester on every rebuild (stint 1892).
    #[test]
    fn open_question_traces_its_missing_requester_once_per_change() {
        let mut h = HostHarness::new();
        let pane = add_unparented_agent(&mut h);
        let kept = h.add_focused_terminal();
        ask_from_pane(&mut h, pane, "Which branch?");
        let traces = |logs: &crate::testing::test_log::LogCapture, pane: u64| {
            let line = format!("pane_authority: pane {pane} has no current requester");
            logs.lines().iter().filter(|l| **l == line).count()
        };

        let logs = crate::testing::test_log::capture();
        h.app.close_pane_by_id(pane);
        for _ in 0..5 {
            h.frame(egui::RawInput::default());
        }
        assert!(
            h.app.attention_queue.items.iter().any(|bar| bar.summary == "Which branch?"),
            "the question outlives its pane"
        );
        assert_eq!(traces(&logs, pane), 1);

        // Each time a pane loses its requester is its own fact.
        for lost in 1..=2 {
            let terminal = h.app.windows[0]
                .panes
                .get_mut(&kept)
                .unwrap()
                .terminal_incarnation_mut()
                .unwrap();
            let live = terminal.authority().unwrap().clone();
            assert!(h.app.pane_principal(kept).is_some());
            live.revoke();
            for _ in 0..5 {
                assert!(h.app.pane_principal(kept).is_none());
            }
            assert_eq!(traces(&logs, kept), lost);
            h.app.windows[0]
                .panes
                .get_mut(&kept)
                .unwrap()
                .terminal_incarnation_mut()
                .unwrap()
                .replace_grant_for_test(live.grant().clone());
        }
    }

    #[test]
    fn agent_ask_reports_a_question_that_was_not_filed() {
        let mut h = HostHarness::new();
        let pane_id = add_unparented_agent(&mut h);
        // An empty question is refused by the Needs You store.
        let body = ask_from_pane(&mut h, pane_id, "");
        assert_eq!(body["ok"], false, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("not filed"),
            "{body}"
        );
    }

    /// Stint 2038: typed scopes reach the overlay model as data. A card with
    /// one Run of four commands, one Connect and one Timer shows exactly those
    /// scopes, each argv argument its own element, nothing truncated.
    #[test]
    fn typed_scopes_reach_the_overlay_model_with_each_argument_separate() {
        let mut h = crate::testing::HostHarness::new();
        h.add_focused_terminal();
        let ws = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let fixture = crate::broker::ask::run_fixture();
        let admitted = monitor.admit_cli_operation(
            crate::broker::gate::AdmitRequest {
                call_id: "call-2038",
                tool: "cli.op.mutate",
                input_json: r#"{"cli_operation_id":"task.set","binding":"task.set#b","values":{}}"#,
                principal: &crate::broker::principal::Principal::plugin("board", None),
                actor_scope: crate::broker::ActorScope::User,
                trust_origin: "host",
                workspace_root: ws.path(),
                context_id: 0,
                package_id: "pkg",
                instance_id: 0,
                target_type: crate::broker::TargetType::CliOperation,
            },
            &fixture,
        );
        let crate::broker::gate::Admission::Required { pending_request_id } = admitted else {
            panic!("expected an ask");
        };
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask(&pending_request_id));
        let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
        let ask = overlay.ask.as_ref().expect("the overlay receives typed scopes");
        assert_eq!(ask.scopes, fixture.scopes);
        let crate::broker::ask::Scope::Run { commands, .. } = &ask.scopes[0] else {
            panic!("{:?}", ask.scopes);
        };
        assert_eq!(commands.len(), 4);
        assert_eq!(commands[0].argv, ["set", "--priority=p1", "--", "task one"]);
        for command in commands {
            for arg in &command.argv {
                assert!(overlay.command_text.contains(arg.as_str()), "{arg} cut from the overlay");
            }
        }
        assert_eq!(ask.lifetimes[0], crate::broker::ask::Lifetime::Once);
    }
}
