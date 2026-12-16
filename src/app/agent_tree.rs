//! The same context-local projection feeds the CLI and authorized plugin reads.
//! Group labels and result metadata are untrusted display text, never targets.
use super::attention_queue::{QueueCategory, QueueSource};
use super::PlexiApp;
use crate::agent::fleet::{child_rollups, ChildRollup};
use crate::host::pane_result::{PaneResultState, WorkOrigin};
use crate::release::{feature_enabled, ReleaseFeature};
use plexi_protocol::AgentState;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Serialize)]
struct Row {
    pane_id: u64,
    parent_pane_id: Option<u64>,
    role: String,
    title: String,
    state: AgentState,
    rollup: Option<ChildRollup>,
    live: bool,
    turn: usize,
    work_ref: Option<String>,
    owner: Option<String>,
    summary: Option<String>,
    artifact: Option<String>,
    question: Option<String>,
    attention: Option<&'static str>,
}

fn label(text: &str) -> String {
    crate::host::guest_text::bound_line(text, 384).0
}

pub(crate) fn reference(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()
        && text.len() <= 128
        && !text
            .chars()
            .any(crate::host::guest_text::is_unsafe_to_print))
    .then(|| text.to_owned())
}

impl Row {
    fn new(pane_id: u64, role: &str, title: &str, state: AgentState) -> Self {
        Self {
            pane_id,
            role: label(role),
            title: label(title),
            state,
            parent_pane_id: None,
            rollup: None,
            live: false,
            turn: 1,
            work_ref: None,
            owner: None,
            artifact: None,
            summary: None,
            attention: None,
            question: None,
        }
    }

    fn apply_result(&mut self, result: &PaneResultState, context: u64) {
        let Some((turn, committed)) = result.settled() else {
            self.turn = result.latest().map_or(1, |(n, _)| n + 1);
            return;
        };
        self.turn = turn;
        if let Some(origin) = &result.work_origin {
            if origin.context_id != context {
                return;
            }
            if turn == origin.turn {
                self.summary.clone_from(&origin.summary);
            }
        }
        let field = |key: &str| committed.get(key).and_then(Value::as_str);
        if self.work_ref.is_none() {
            self.work_ref = field("work_ref").and_then(reference);
        }
        self.owner = field("owner").and_then(reference);
        self.artifact = field("artifact").map(label);
        if self.summary.is_none() {
            self.summary = field("summary").map(label);
        }
    }
}

impl PlexiApp {
    pub(super) fn remember_work_origin(
        &mut self,
        parent: Option<u64>,
        item: &crate::workspace::QueuedChildResult,
    ) {
        let id = item.child_pane_id;
        let Some((context_id, t)) = self
            .windows
            .iter()
            .find_map(|w| Some((w.context_id, w.panes.get(&id)?.as_terminal()?)))
        else {
            return;
        };
        let Some(result) = self.pane_results.get_mut(&id) else {
            return;
        };
        let Some((turn, _)) = result.settled() else {
            return;
        };
        result.work_origin = Some(WorkOrigin {
            context_id,
            parent,
            turn,
            role: label(&item.child_agent),
            title: label(t.name.as_deref().unwrap_or(&item.child_agent)),
            work_ref: t.work_ref.clone(),
            summary: item.summary.as_deref().map(label),
        });
    }

    pub(crate) fn agent_tree_snapshot(&self, context_id: u64) -> Value {
        if !feature_enabled(ReleaseFeature::FollowWork) {
            return json!({"ok":false, "error":"Enable the follow_work experiment to inspect agent work"});
        }
        let mut rows = BTreeMap::new();
        for win in self.windows.iter().filter(|w| w.context_id == context_id) {
            for (&id, pane) in win.panes.iter() {
                let Some(report) = pane.effective_agent() else {
                    continue;
                };
                let t = pane.as_terminal();
                let role = t
                    .and_then(|t| t.agent_role.as_deref())
                    .unwrap_or(&report.agent);
                let title = t.and_then(|t| t.name.as_deref()).unwrap_or(role);
                let mut row = Row::new(id, role, title, report.state);
                row.live = t.is_none_or(|t| !t.exited && !t.is_standby());
                row.parent_pane_id = t.and_then(|t| t.parent_pane_id);
                row.work_ref = t.and_then(|t| t.work_ref.clone());
                if let Some(result) = self.pane_results.get(&id) {
                    row.apply_result(result, context_id);
                }
                // A rolled-up colour is never a second question. Only the host
                // queue decides whether there is a human action and where it goes.
                if let Some(ask) = self.attention_queue.items.iter().find(|a| {
                    a.pane_id == id
                        && a.context_id == context_id
                        && a.category == QueueCategory::Ask
                }) {
                    let permission = ask.ask.is_some()
                        || matches!(
                            ask.source,
                            QueueSource::BrokerPending { .. }
                                | QueueSource::EventConsent { .. }
                                | QueueSource::NeedsYou {
                                    is_question: false,
                                    ..
                                }
                        );
                    row.attention = Some(if permission {
                        "permission"
                    } else if matches!(ask.source, QueueSource::AgentState { .. }) {
                        // The hook supplies no response endpoint or permission kind.
                        "pane"
                    } else {
                        "person"
                    });
                    if !permission {
                        row.question = Some(label(&ask.summary));
                    }
                } else if row.state == AgentState::Blocked && self.live_agent_parent(id).is_some() {
                    row.attention = Some("parent");
                    row.question = report.detail.as_deref().map(label);
                }
                rows.insert(id, row);
            }
        }
        // A worker may close before its parent opens the breakdown. Use only
        // provenance recorded with a settled turn in this context and host.
        for (&id, result) in &self.pane_results {
            let Some(origin) = result
                .work_origin
                .as_ref()
                .filter(|o| o.context_id == context_id)
            else {
                continue;
            };
            if self.windows.iter().any(|w| w.panes.contains_key(&id))
                || !result.settled().is_some_and(|(n, _)| n == origin.turn)
            {
                continue;
            }
            let mut row = Row::new(id, &origin.role, &origin.title, AgentState::Completed);
            row.parent_pane_id = origin.parent;
            row.work_ref.clone_from(&origin.work_ref);
            row.apply_result(result, context_id);
            rows.insert(id, row);
        }
        let live: Vec<_> = rows
            .values()
            .filter(|r| r.live)
            .map(|r| (r.pane_id, r.parent_pane_id, r.state.clone()))
            .collect();
        let mut rollups = child_rollups(&live);
        let visible: std::collections::BTreeSet<_> = rows.keys().copied().collect();
        for row in rows.values_mut() {
            row.parent_pane_id = row.parent_pane_id.filter(|id| visible.contains(id));
            row.rollup = rollups.remove(&row.pane_id);
        }
        let rows: Vec<_> = rows.into_values().collect();
        json!({"ok":true,"context_id":context_id,"rows":rows})
    }
}
