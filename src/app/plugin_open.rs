//! An open that waits on its plugin's consent card (stint 2034). A palette
//! open or `view open <id>` of a plugin that still needs the person's consent
//! parks here; the logic pass resumes it when the card is decided.

use std::path::PathBuf;

use super::PlexiApp;
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};

/// What an open must do before it starts a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenGate {
    /// Open now: nothing needs the person, or the start decides.
    Open,
    /// Wait on consent card `card`.
    Wait {
        card: String,
        plugin_id: String,
        name: String,
    },
    /// Refused without asking (a stored deny, no grant store).
    Refused(String),
}

/// How a parked open continues.
pub(crate) enum Resume {
    Palette {
        id: String,
        source: crate::app::registry::RegistrySource,
        workspace: Option<PathBuf>,
        window: usize,
    },
    Cli {
        origin: crate::broker::caller::RequestOrigin,
        request: Box<plexi_protocol::HostRequest>,
        response_file: Option<String>,
    },
}

pub(crate) struct ParkedOpen {
    pub card: String,
    pub plugin_id: String,
    pub name: String,
    pub resume: Resume,
}

impl PlexiApp {
    /// Hold `resume` until card `card` is decided, and show the card.
    pub(crate) fn park_plugin_open(
        &mut self,
        card: String,
        plugin_id: String,
        name: String,
        resume: Resume,
    ) {
        log::info!(
            "plugin_open: {} waits on card {card} ({})",
            crate::host::guest_text::shown(&plugin_id),
            match resume {
                Resume::Palette { .. } => "palette",
                Resume::Cli { .. } => "cli",
            }
        );
        // A CLI caller drops its deadline and waits for the decision.
        if let Resume::Cli {
            response_file: Some(file),
            ..
        } = &resume
        {
            let told = crate::rpc::ReplyRegistry::signal_awaiting_person(file);
            log::info!(
                "plugin_open: told the CLI caller of card {card} it waits on a person: {told}"
            );
        }
        self.parked_plugin_opens.push(ParkedOpen {
            card: card.clone(),
            plugin_id,
            name,
            resume,
        });
        if self.attention_queue.decision_overlay.is_none()
            && self.open_decision_overlay_for_ask(&card)
        {
            // The host raised it, not the person: it keeps the arm delay, so a
            // key already on its way cannot answer it.
            self.attention_queue.decision_guard.focus(
                crate::broker::consent::consent_request_key(&card),
                std::time::Instant::now(),
            );
        }
    }

    /// Resume, refuse or drop each parked open whose card is settled, then end
    /// every "this run" grant whose plugin has no open pane. Safe every pass.
    pub(crate) fn service_parked_plugin_opens(&mut self) {
        let Some(monitor) = PermissionMonitor::loaded(&crate::config::config_dir()) else {
            return;
        };
        if !self.parked_plugin_opens.is_empty() {
            let parked = std::mem::take(&mut self.parked_plugin_opens);
            for open in parked {
                if let Resume::Cli {
                    response_file: Some(file),
                    ..
                } = &open.resume
                {
                    // The caller went away: the card ends with no grant.
                    if crate::rpc::ReplyRegistry::connected(file) == Some(false) {
                        log::info!("plugin_open: caller of card {} left; ending it", open.card);
                        if !self.parked_plugin_opens.iter().any(|o| o.card == open.card) {
                            if let Err(error) = monitor.cancel_pending(&open.card) {
                                log::info!(
                                    "plugin_open: card {} not cancelled: {error}",
                                    open.card
                                );
                            }
                        }
                        continue;
                    }
                }
                match monitor.approval_resolution(&open.card) {
                    None if monitor.pending_exists(&open.card) => {
                        self.parked_plugin_opens.push(open);
                    }
                    Some(ApprovalChoice::Deny | ApprovalChoice::DenyAlways) => {
                        log::info!(
                            "plugin_open: {} not opened: card {} denied",
                            crate::host::guest_text::shown(&open.plugin_id),
                            open.card
                        );
                        self.refuse_parked_open(
                            open,
                            "its permissions were denied in the Plexi window",
                        );
                    }
                    None => {
                        log::info!("plugin_open: card {} ended undecided", open.card);
                        self.refuse_parked_open(open, "its permission card was closed undecided");
                    }
                    Some(choice) => {
                        log::info!(
                            "plugin_open: {} opening after card {} ({choice:?})",
                            crate::host::guest_text::shown(&open.plugin_id),
                            open.card
                        );
                        self.resume_parked_open(open);
                    }
                }
            }
        }
        let open_plugins: Vec<String> = self
            .windows
            .iter()
            .flat_map(|w| w.panes.values())
            .filter_map(|pane| pane.as_view().map(|view| view.manifest_id.clone()))
            .chain(self.parked_plugin_opens.iter().map(|o| o.plugin_id.clone()))
            .collect();
        monitor.end_plugin_runs(|plugin| open_plugins.iter().any(|id| id == plugin));
    }

    fn resume_parked_open(&mut self, open: ParkedOpen) {
        match open.resume {
            Resume::Palette {
                id,
                source,
                workspace,
                window,
            } => {
                let window = window.min(self.windows.len().saturating_sub(1));
                if let Err(reason) =
                    self.launch_discovered_app(window, &id, source, workspace.as_deref())
                {
                    log::info!(
                        "plugin_open: palette open of {} failed after Allow: {reason}",
                        crate::host::guest_text::shown(&id)
                    );
                    self.attention_queue.transient_hint = Some((reason, std::time::Instant::now()));
                }
            }
            Resume::Cli {
                origin, request, ..
            } => self.handle_pane_ipc_request(origin, *request),
        }
    }

    fn refuse_parked_open(&mut self, open: ParkedOpen, why: &str) {
        let message = format!(
            "{} was not opened: {why}.",
            crate::host::guest_text::shown(&open.name)
        );
        match open.resume {
            Resume::Palette { .. } => {
                self.attention_queue.transient_hint = Some((message, std::time::Instant::now()));
            }
            Resume::Cli {
                response_file: Some(file),
                ..
            } => {
                if !crate::rpc::write_json_response(&file, serde_json::json!({ "error": message }))
                {
                    log::warn!("plugin_open: could not answer {file}: {message}");
                }
            }
            Resume::Cli { .. } => {}
        }
    }
}
