//! An open that waits on its plugin's consent card (stint 2034). A palette
//! open or `view open <id>` of a plugin that still needs the person's consent
//! parks here; the logic pass resumes it when the card is decided.

use std::path::PathBuf;

use super::PlexiApp;
use crate::broker::gate::{ApprovalChoice, CardWaiter, PermissionMonitor};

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
    /// Refused without asking (a stored deny, an unreadable package, no
    /// grant store).
    Refused(String),
}

/// How a parked open continues.
pub(crate) enum Resume {
    Palette {
        id: String,
        source: crate::app::registry::RegistrySource,
        workspace: Option<PathBuf>,
        /// The window's stable id: an index can name another window once
        /// one closes.
        window_id: u64,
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
    /// This open, as the broker counts it among the card's waiters.
    pub waiter: CardWaiter,
}

/// The waiter a palette open is: held by the host until it resumes or ends.
pub(crate) fn palette_waiter() -> CardWaiter {
    CardWaiter::Held(format!("palette-{}", uuid::Uuid::new_v4()))
}

/// The waiter a CLI open is. A request on the caller's own socket, or a
/// queued spawn on the receipt the host bound to it, waits while that
/// connection lives; any other is held until it resumes or ends.
pub(crate) fn cli_waiter(
    origin: &crate::broker::caller::RequestOrigin,
    response_file: Option<&str>,
) -> CardWaiter {
    match (origin, response_file) {
        // The drain passes a queued spawn only a receipt the host bound to
        // it, once (`ReplyRegistry::take_spawn_receipt`).
        (
            crate::broker::caller::RequestOrigin::Socket(_)
            | crate::broker::caller::RequestOrigin::SpawnQueue,
            Some(token),
        ) => CardWaiter::Reply(token.to_string()),
        _ => CardWaiter::Held(format!("cli-{}", uuid::Uuid::new_v4())),
    }
}

impl PlexiApp {
    /// Hold `resume` until card `card` is decided, and show the card.
    pub(crate) fn park_plugin_open(
        &mut self,
        card: String,
        plugin_id: String,
        name: String,
        resume: Resume,
        waiter: CardWaiter,
    ) {
        log::info!(
            "plugin_open: {} waits on card {card} ({})",
            crate::host::guest_text::shown(&plugin_id),
            match resume {
                Resume::Palette { .. } => "palette",
                Resume::Cli { .. } => "cli",
            }
        );
        // A CLI caller drops its deadline and waits for the decision. Only a
        // stream the host bound to this request is told (its own socket).
        if let CardWaiter::Reply(token) = &waiter {
            let told = crate::rpc::ReplyRegistry::signal_awaiting_person(token);
            log::info!(
                "plugin_open: told the CLI caller of card {card} it waits on a person: {told}"
            );
        }
        self.parked_plugin_opens.push(ParkedOpen {
            card: card.clone(),
            plugin_id,
            name,
            resume,
            waiter,
        });
        // The host raised it, not the person: it keeps the arm delay.
        if self.attention_queue.decision_overlay.is_none() {
            self.raise_decision_overlay_for_ask(&card);
        }
    }

    /// Resume, refuse or drop each parked open whose card is settled. Safe
    /// every pass.
    pub(crate) fn service_parked_plugin_opens(&mut self) {
        let Some(monitor) = PermissionMonitor::loaded(&crate::config::config_dir()) else {
            return;
        };
        // A CLI caller that left no longer waits; a card nobody waits on ends.
        monitor.prune_card_waiters();
        if !self.parked_plugin_opens.is_empty() {
            let parked = std::mem::take(&mut self.parked_plugin_opens);
            for mut open in parked {
                let next = monitor.card_successor(&open.card);
                if let Some(crate::broker::gate::CardNext::Card(next)) = &next {
                    log::info!(
                        "plugin_open: card {} replaced by {next}; waiting there",
                        open.card
                    );
                    open.card = next.clone();
                }
                if !open.waiter.live() {
                    log::info!("plugin_open: caller of card {} left; dropped", open.card);
                    continue;
                }
                if next == Some(crate::broker::gate::CardNext::Settled) {
                    log::info!(
                        "plugin_open: card {} settled by stored answers; checking again",
                        open.card
                    );
                    self.resume_parked_open(open);
                    continue;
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
    }

    fn resume_parked_open(&mut self, open: ParkedOpen) {
        let monitor = PermissionMonitor::loaded(&crate::config::config_dir());
        if let Some(monitor) = &monitor {
            monitor.remove_card_waiter(&open.waiter);
        }
        match open.resume {
            Resume::Palette {
                id,
                source,
                workspace,
                window_id,
            } => {
                let Some(window) = self.windows.iter().position(|w| w.window_id == window_id)
                else {
                    log::info!(
                        "plugin_open: {} not opened: its window {window_id} closed",
                        crate::host::guest_text::shown(&id)
                    );
                    return;
                };
                // The package is read again: what starts is what is granted now.
                // A failure is shown in the window and logged where it happens.
                let _ = self.open_from_palette_gated(window, &id, source, workspace);
            }
            Resume::Cli {
                origin, request, ..
            } => self.handle_pane_ipc_request(origin, *request),
        }
    }

    /// A palette open of `id`: through the card when its plugin needs one,
    /// else launched now. Shared by the first open and its resume.
    pub(crate) fn open_from_palette_gated(
        &mut self,
        window: usize,
        id: &str,
        source: crate::app::registry::RegistrySource,
        workspace: Option<PathBuf>,
    ) -> Result<(), String> {
        let home = dirs::home_dir();
        let registry_root = workspace
            .as_deref()
            .or(home.as_deref())
            .unwrap_or(std::path::Path::new("/"))
            .to_path_buf();
        let waiter = palette_waiter();
        match self.plugin_open_gate(
            window,
            id,
            None,
            Some((&registry_root, source)),
            waiter.clone(),
        ) {
            OpenGate::Open => {}
            OpenGate::Wait {
                card,
                plugin_id,
                name,
            } => {
                let resume = Resume::Palette {
                    id: id.to_string(),
                    source,
                    workspace,
                    window_id: self.windows[window].window_id,
                };
                self.park_plugin_open(card, plugin_id, name, resume, waiter);
                return Ok(());
            }
            OpenGate::Refused(reason) => {
                self.attention_queue.transient_hint =
                    Some((reason.clone(), std::time::Instant::now()));
                return Err(reason);
            }
        }
        self.launch_discovered_app(window, id, source, workspace.as_deref())
            .inspect_err(|reason| {
                log::info!(
                    "plugin_open: palette open of {} failed: {reason}",
                    crate::host::guest_text::shown(id)
                );
                self.attention_queue.transient_hint =
                    Some((reason.clone(), std::time::Instant::now()));
            })
            .map(|_| ())
    }

    fn refuse_parked_open(&mut self, open: ParkedOpen, why: &str) {
        if let Some(monitor) = PermissionMonitor::loaded(&crate::config::config_dir()) {
            monitor.remove_card_waiter(&open.waiter);
        }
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
