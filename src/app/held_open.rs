//! A plugin's first open, held until a person answers its load ask.
//!
//! An id open that admission answers with [`LaunchError::Waiting`] is held
//! here instead of refused, when its caller can still hear the answer: a CLI
//! connection, an in-process caller or a palette window. Each logic pass, and
//! right before a desktop decision is applied, every held open is checked.
//! Allow replays the open; Deny, a caller that left, the asking pane gone or
//! the clock running out ends it, and an undecided ask is retired so a later
//! click starts nothing. The host raises the ask with the arm delay kept.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::app::PlexiApp;
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
use crate::broker::principal::Principal;
use crate::host::guest_text::shown;
use crate::host::plugin_admission::LaunchError;

/// How long the host holds an open on a person's answer before ending it.
pub(crate) const HELD_OPEN_TIMEOUT: Duration = Duration::from_secs(120);

/// One open waiting on a person's answer to its plugin's load ask.
pub(crate) struct HeldOpen {
    pending_request_id: String,
    /// Owns the ask: it is read and retired through this principal.
    principal: Principal,
    /// The id the caller opened, for messages.
    plugin: String,
    caller: HeldCaller,
    pub(crate) expires_at: Instant,
}

/// Who waits for the open, and how it resumes on Allow.
enum HeldCaller {
    /// A `view open` request, replayed through `handle_pane_ipc_request`.
    Cli {
        origin: crate::broker::caller::RequestOrigin,
        request: Box<plexi_protocol::HostRequest>,
        reply: String,
        scope_revision: Option<u64>,
        waiter: CliWaiter,
    },
    /// A palette launch, reopened in the window it came from.
    Palette {
        source: crate::app::registry::RegistrySource,
        workspace: Option<PathBuf>,
        window_id: u64,
    },
}

enum CliWaiter {
    /// A socket connection: a pane's CLI (with its process) or a queued spawn
    /// whose receipt the host holds.
    Socket { pid: Option<u32> },
    /// A caller inside the host process (a `plexi run` step).
    InProcess,
}

impl HeldCaller {
    fn kind(&self) -> &'static str {
        match self {
            Self::Cli {
                waiter: CliWaiter::Socket { .. },
                ..
            } => "socket",
            Self::Cli {
                waiter: CliWaiter::InProcess,
                ..
            } => "in_process",
            Self::Palette { .. } => "palette",
        }
    }
}

#[derive(Clone, Copy)]
enum End {
    Denied,
    CallerGone,
    /// The pane the request came from closed, or its scope changed.
    OriginGone,
    Timeout,
}

impl End {
    fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::CallerGone => "caller_gone",
            Self::OriginGone => "origin_gone",
            Self::Timeout => "timeout",
        }
    }
}

impl PlexiApp {
    /// Hold a `view open` request admission answered with Waiting. `false`
    /// when its caller cannot hear an answer: the open is then refused.
    pub(crate) fn hold_cli_open(
        &mut self,
        plugin: &str,
        waiting: (String, Principal),
        origin: &crate::broker::caller::RequestOrigin,
        request: &plexi_protocol::HostRequest,
        reply: Option<&String>,
    ) -> bool {
        let Some(reply) = reply else {
            return false;
        };
        let waiter = if crate::rpc::InProcessReply::waiting(reply) {
            CliWaiter::InProcess
        } else if crate::rpc::ReplyRegistry::connected(reply) == Some(true) {
            let pid = origin
                .socket_caller()
                .and_then(crate::broker::caller::SocketCaller::peer)
                .map(|peer| peer.pid);
            if pid.is_some_and(|pid| !crate::host::pane_liveness::pid_is_alive(pid))
                || !crate::rpc::ReplyRegistry::signal_awaiting_person(reply)
            {
                log::info!("held_open: not held plugin={} caller gone", shown(plugin));
                return false;
            }
            CliWaiter::Socket { pid }
        } else {
            log::info!(
                "held_open: not held plugin={} no live caller",
                shown(plugin)
            );
            return false;
        };
        let scope_revision = origin
            .socket_caller()
            .and_then(crate::broker::caller::SocketCaller::pane)
            .map(|pane| pane.authority.scope().revision);
        self.hold_open(
            plugin,
            waiting,
            HeldCaller::Cli {
                origin: origin.clone(),
                request: Box::new(request.clone()),
                reply: reply.clone(),
                scope_revision,
                waiter,
            },
        );
        true
    }

    /// Open `id` from the palette in window `target_win`, holding the open
    /// when it waits on a person.
    pub(crate) fn open_from_palette(
        &mut self,
        target_win: usize,
        id: &str,
        source: crate::app::registry::RegistrySource,
        workspace: Option<PathBuf>,
    ) -> Result<(), String> {
        match self.launch_discovered_app(target_win, id, source, workspace.as_deref()) {
            Ok(_) => Ok(()),
            Err(LaunchError::Waiting {
                pending_request_id,
                principal,
                ..
            }) => {
                let window_id = self.windows[target_win].window_id;
                self.hold_open(
                    id,
                    (pending_request_id, principal),
                    HeldCaller::Palette {
                        source,
                        workspace,
                        window_id,
                    },
                );
                Ok(())
            }
            Err(LaunchError::Refused(reason)) => Err(reason),
        }
    }

    fn hold_open(&mut self, plugin: &str, waiting: (String, Principal), caller: HeldCaller) {
        let (pending_request_id, principal) = waiting;
        log::info!(
            "held_open: held plugin={} caller={} pending={pending_request_id}",
            shown(plugin),
            caller.kind()
        );
        // Another decision on screen keeps the screen; this ask waits in
        // Needs you.
        if self.attention_queue.decision_overlay.is_none() {
            self.raise_decision_overlay_for_ask(&pending_request_id);
        }
        self.held_opens.push(HeldOpen {
            pending_request_id,
            principal,
            plugin: plugin.to_string(),
            caller,
            expires_at: Instant::now() + HELD_OPEN_TIMEOUT,
        });
        self.ctx.request_repaint();
    }

    fn held_caller_live(&self, caller: &HeldCaller) -> bool {
        match caller {
            HeldCaller::Cli {
                reply,
                waiter: CliWaiter::Socket { pid },
                ..
            } => {
                pid.is_none_or(crate::host::pane_liveness::pid_is_alive)
                    && crate::rpc::ReplyRegistry::connected(reply) == Some(true)
            }
            HeldCaller::Cli {
                reply,
                waiter: CliWaiter::InProcess,
                ..
            } => crate::rpc::InProcessReply::waiting(reply),
            HeldCaller::Palette { window_id, .. } => {
                self.windows.iter().any(|w| w.window_id == *window_id)
            }
        }
    }

    /// Settle every held open: run each logic pass and right before a desktop
    /// decision is applied, so a caller that left cannot be answered.
    pub(crate) fn service_held_opens(&mut self) {
        if self.held_opens.is_empty() {
            return;
        }
        let monitor = match PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => monitor,
            Err(error) => {
                log::error!("held_open: opens left held, no permission monitor: {error}");
                return;
            }
        };
        let now = Instant::now();
        let mut allowed = Vec::new();
        let mut ended = Vec::new();
        for held in std::mem::take(&mut self.held_opens) {
            let decision = monitor
                .records_for(&held.principal)
                .decision(&held.pending_request_id);
            let origin_current = match &held.caller {
                HeldCaller::Cli {
                    origin,
                    scope_revision,
                    ..
                } => self
                    .deferred_origin_is_current(origin, *scope_revision)
                    .is_ok(),
                HeldCaller::Palette { .. } => true,
            };
            match (decision, self.held_caller_live(&held.caller)) {
                (Some(ApprovalChoice::Deny | ApprovalChoice::DenyAlways), _) => {
                    ended.push((held, End::Denied))
                }
                (_, false) => ended.push((held, End::CallerGone)),
                _ if !origin_current => ended.push((held, End::OriginGone)),
                // An Allow recorded after the clock ran out does not launch.
                _ if now >= held.expires_at => ended.push((held, End::Timeout)),
                (Some(_), true) => allowed.push(held),
                (None, true) => self.held_opens.push(held),
            }
        }
        let mut retired = std::collections::HashSet::new();
        for (held, end) in ended {
            let undecided = monitor
                .records_for(&held.principal)
                .decision(&held.pending_request_id)
                .is_none();
            let still_held = self
                .held_opens
                .iter()
                .any(|other| other.pending_request_id == held.pending_request_id);
            if undecided && !still_held && retired.insert(held.pending_request_id.clone()) {
                monitor
                    .records_for(&held.principal)
                    .retire_pending(std::slice::from_ref(&held.pending_request_id));
                // The ask is gone with its open; so is its overlay.
                if self
                    .attention_queue
                    .decision_overlay
                    .as_ref()
                    .is_some_and(|overlay| overlay.ask_id == held.pending_request_id)
                {
                    self.attention_queue.decision_overlay = None;
                    self.sync_attention_queue_layer();
                }
            }
            self.end_held_open(held, end);
        }
        for held in allowed {
            self.resume_held_open(held);
        }
        if let Some(next) = self.held_opens.iter().map(|held| held.expires_at).min() {
            // Callers leave without telling the host: look again soon.
            let until = next.saturating_duration_since(Instant::now());
            self.ctx
                .request_repaint_after(until.min(Duration::from_millis(500)));
        }
    }

    fn end_held_open(&mut self, held: HeldOpen, end: End) {
        log::info!(
            "held_open: ended plugin={} caller={} why={} pending={}",
            shown(&held.plugin),
            held.caller.kind(),
            end.as_str(),
            held.pending_request_id
        );
        let message = match end {
            End::Denied => format!(
                "Did not open {}: loading it was denied in the Plexi window.",
                shown(&held.plugin)
            ),
            End::Timeout => format!(
                "Did not open {}: no answer in 2 minutes.",
                shown(&held.plugin)
            ),
            End::OriginGone => format!(
                "Did not open {}: the pane that asked closed or changed scope.",
                shown(&held.plugin)
            ),
            End::CallerGone => {
                if let HeldCaller::Cli { reply, .. } = &held.caller {
                    crate::rpc::ReplyRegistry::remove(reply);
                }
                return;
            }
        };
        match held.caller {
            HeldCaller::Cli { reply, .. } => {
                let body = match end {
                    End::Timeout => serde_json::json!({
                        "ok": false, "timeout": true,
                        "error_code": "approval_timeout", "error": message,
                    }),
                    _ => serde_json::json!({"error_code": "permission_denied", "error": message}),
                };
                crate::rpc::write_json_response(&reply, body);
            }
            HeldCaller::Palette { .. } => {
                self.attention_queue.transient_hint = Some((message, Instant::now()));
            }
        }
    }

    fn resume_held_open(&mut self, held: HeldOpen) {
        log::info!(
            "held_open: opened on Allow plugin={} caller={} pending={}",
            shown(&held.plugin),
            held.caller.kind(),
            held.pending_request_id
        );
        match held.caller {
            HeldCaller::Cli {
                origin,
                request,
                reply,
                scope_revision,
                ..
            } => {
                if let Err(error) = self.deferred_origin_is_current(&origin, scope_revision) {
                    log::info!("held_open: not replayed: {error}");
                    crate::rpc::write_json_response(
                        &reply,
                        serde_json::json!({"error": error, "error_code": "permission_denied"}),
                    );
                    return;
                }
                self.handle_pane_ipc_request(origin, *request);
            }
            HeldCaller::Palette {
                source,
                workspace,
                window_id,
            } => {
                let Some(target_win) = self.windows.iter().position(|w| w.window_id == window_id)
                else {
                    return;
                };
                if let Err(reason) =
                    self.open_from_palette(target_win, &held.plugin, source, workspace)
                {
                    self.attention_queue.transient_hint = Some((reason, Instant::now()));
                }
            }
        }
    }
}
