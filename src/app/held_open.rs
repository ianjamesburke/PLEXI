//! A plugin's first open, held until a person answers its load ask.
//!
//! An id open that admission answers with [`LaunchError::Waiting`] is held
//! here instead of refused, when its caller can still hear the answer: a CLI
//! connection, an in-process caller or a palette window. The person's Allow
//! on the card is the only authority, as on alpha; a hold only decides
//! whether the view also opens. Each logic pass checks every hold: Allow
//! replays the open after checking caller, clock and destination once more;
//! Deny ends it; a caller that left, the asking pane gone or the clock
//! running out drops it, and its ask stays an ordinary ask under the bell.
//! The host raises the ask with the arm delay kept.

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
    /// Owns the ask: its decision is read through this principal.
    principal: Principal,
    /// The id the caller opened, for messages and replay.
    plugin: String,
    /// The plugin that id resolved to: the registry key the copy is
    /// checked under.
    owner: String,
    caller: HeldCaller,
    /// Where the open was held for; replay launches exactly there.
    dest: Destination,
    pub(crate) expires_at: Instant,
}

/// An open admission answered with Waiting: its ask, and where it goes.
pub(crate) struct Waiting {
    pub(crate) pending_request_id: String,
    pub(crate) principal: Principal,
    /// The plugin copy the ask names, and its plugin id.
    pub(crate) root: PathBuf,
    pub(crate) owner: String,
    /// The window the open was going to.
    pub(crate) target_win: usize,
}

/// The destination recorded when an open is held.
/// Folders are kept as resolved when held and never resolved again from the
/// saved side, so a symlink swapped later cannot follow it (review 2 #2).
struct Destination {
    window_id: u64,
    context_id: u64,
    context_root: ContextRoot,
    /// The resolved folder of the copy the ask named; `None` if it could
    /// not be resolved when held, which no later check matches.
    plugin_root: Option<PathBuf>,
}

/// A context's folder as named and as resolved.
#[derive(PartialEq)]
struct ContextRoot {
    named: Option<PathBuf>,
    resolved: Option<PathBuf>,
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
    },
}

enum CliWaiter {
    /// A socket connection: a pane's CLI (with its process, by pid and start
    /// time so a reused pid is not it) or a queued spawn whose receipt the
    /// host holds.
    Socket {
        peer: Option<crate::broker::caller::PeerHop>,
    },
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
        waiting: Waiting,
        origin: &crate::broker::caller::RequestOrigin,
        request: &plexi_protocol::HostRequest,
        reply: Option<&String>,
    ) -> bool {
        let Some(reply) = reply else {
            return false;
        };
        // The waiter follows where the request came from, never the label
        // alone: a socket caller can name any label (review 2 #6).
        let socket_borne = matches!(
            origin,
            crate::broker::caller::RequestOrigin::Socket(_)
                | crate::broker::caller::RequestOrigin::SpawnQueue
        );
        let waiter = if !socket_borne && crate::rpc::InProcessReply::waiting(reply) {
            CliWaiter::InProcess
        } else if socket_borne && crate::rpc::ReplyRegistry::connected(reply) == Some(true) {
            let peer = origin
                .socket_caller()
                .and_then(crate::broker::caller::SocketCaller::peer)
                .and_then(|peer| peer.hops.first().filter(|hop| hop.pid == peer.pid))
                .copied();
            if peer.as_ref().is_some_and(|hop| !hop.is_live())
                || !crate::rpc::ReplyRegistry::signal_awaiting_person(reply)
            {
                log::info!("held_open: not held plugin={} caller gone", shown(plugin));
                return false;
            }
            CliWaiter::Socket { peer }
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
                root,
                owner,
                ..
            }) => {
                self.hold_open(
                    id,
                    Waiting {
                        pending_request_id,
                        principal: *principal,
                        root,
                        owner,
                        target_win,
                    },
                    HeldCaller::Palette { source, workspace },
                );
                Ok(())
            }
            Err(LaunchError::Refused(reason)) => Err(reason),
        }
    }

    fn hold_open(&mut self, plugin: &str, waiting: Waiting, caller: HeldCaller) {
        let Waiting {
            pending_request_id,
            principal,
            root,
            owner,
            target_win,
        } = waiting;
        let window = &self.windows[target_win];
        let plugin_root = std::fs::canonicalize(&root)
            .inspect_err(|error| {
                log::warn!(
                    "held_open: plugin folder {} not resolved when held: {error}",
                    shown(&root.display().to_string())
                )
            })
            .ok();
        let dest = Destination {
            window_id: window.window_id,
            context_id: window.context_id,
            context_root: self.context_root(window.context_id),
            plugin_root,
        };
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
            owner,
            caller,
            dest,
            expires_at: Instant::now() + HELD_OPEN_TIMEOUT,
        });
        self.ctx.request_repaint();
    }

    fn held_caller_live(&self, caller: &HeldCaller) -> bool {
        match caller {
            HeldCaller::Cli {
                reply,
                waiter: CliWaiter::Socket { peer },
                ..
            } => {
                peer.as_ref()
                    .is_none_or(crate::broker::caller::PeerHop::is_live)
                    && crate::rpc::ReplyRegistry::connected(reply) == Some(true)
            }
            HeldCaller::Cli {
                reply,
                waiter: CliWaiter::InProcess,
                ..
            } => crate::rpc::InProcessReply::waiting(reply),
            // Its window is checked with the destination.
            HeldCaller::Palette { .. } => true,
        }
    }

    /// Whether the pane a held request names as its own (`from_pane_id`) is
    /// still open; a request naming none has nothing to lose.
    fn named_pane_open(&self, request: &plexi_protocol::HostRequest) -> bool {
        let plexi_protocol::HostRequest::SpawnPane {
            from_pane_id: Some(pane),
            ..
        } = request
        else {
            return true;
        };
        self.windows.iter().any(|win| win.panes.contains_key(pane))
    }

    /// Settle every held open, each logic pass. A hold only decides whether
    /// the view also opens: it never retires its ask. Deny ends it; Allow
    /// replays it; a caller gone, an origin or destination gone or the clock
    /// run out drops it, and the ask stays an ordinary ask under the bell.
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
        let mut allowed = Vec::new();
        for held in std::mem::take(&mut self.held_opens) {
            match monitor
                .records_for(&held.principal)
                .decision(&held.pending_request_id)
            {
                Some(ApprovalChoice::Deny | ApprovalChoice::DenyAlways) => {
                    self.end_held_open(held, End::Denied, false)
                }
                Some(_) => allowed.push(held),
                None => match self.held_open_check(&held) {
                    Ok(_) => self.held_opens.push(held),
                    Err(end) => self.end_held_open(held, end, true),
                },
            }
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

    /// Whether `held` may still open: its caller is live, its clock has not
    /// run out and where it came from and goes to are unchanged. The window
    /// it opens in, or why it may not.
    fn held_open_check(&mut self, held: &HeldOpen) -> Result<usize, End> {
        if !self.held_caller_live(&held.caller) {
            return Err(End::CallerGone);
        }
        if Instant::now() >= held.expires_at {
            return Err(End::Timeout);
        }
        if let HeldCaller::Cli {
            origin,
            request,
            scope_revision,
            ..
        } = &held.caller
        {
            if let Err(why) = self.deferred_origin_is_current(origin, *scope_revision) {
                log::info!(
                    "held_open: origin gone plugin={}: {why}",
                    shown(&held.plugin)
                );
                return Err(End::OriginGone);
            }
            // A saved command names the pane it acts for (review F6).
            if !self.named_pane_open(request) {
                return Err(End::OriginGone);
            }
        }
        self.destination_window(held).map_err(|why| {
            log::info!(
                "held_open: destination gone plugin={}: {why}",
                shown(&held.plugin)
            );
            End::OriginGone
        })
    }

    /// Drop `held` with no launch, telling a caller still there. `ask_open`:
    /// its ask is undecided and stays under the bell.
    fn end_held_open(&mut self, held: HeldOpen, end: End, ask_open: bool) {
        log::info!(
            "held_open: ended plugin={} caller={} why={} pending={}",
            shown(&held.plugin),
            held.caller.kind(),
            end.as_str(),
            held.pending_request_id
        );
        let stays = if ask_open {
            " Its ask stays under the bell."
        } else {
            ""
        };
        let message = match end {
            End::Denied => format!(
                "Did not open {}: loading it was denied in the Plexi window.",
                shown(&held.plugin)
            ),
            End::Timeout => format!(
                "Did not open {}: no answer in 2 minutes.{stays}",
                shown(&held.plugin)
            ),
            End::OriginGone => format!(
                "Did not open {}: where it was opened from closed or changed.{stays}",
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

    /// The window a held open still goes to: the one it was held for, in
    /// the same context and folder, with its id still naming the same copy.
    fn destination_window(&mut self, held: &HeldOpen) -> Result<usize, String> {
        let dest = &held.dest;
        let win = self
            .windows
            .iter()
            .position(|w| w.window_id == dest.window_id)
            .ok_or("its window closed")?;
        if self.windows[win].context_id != dest.context_id {
            return Err("its window now belongs to another context".to_string());
        }
        if self.context_root(dest.context_id) != dest.context_root {
            return Err("its context's folder changed".to_string());
        }
        // The registry the replay launches from, as the first launch read it.
        let registry_root = match &held.caller {
            HeldCaller::Palette { workspace, .. } => Some(
                crate::pane_ops::create::palette_registry_root(workspace.as_deref()),
            ),
            HeldCaller::Cli { .. } => None,
        };
        let root = self
            .launch_registry(dest.context_id, registry_root.as_deref())
            .get(&held.owner)
            .and_then(|app| std::fs::canonicalize(&app.plugin_dir).ok());
        if root.is_none() || root != dest.plugin_root {
            return Err("its id now names another copy of the plugin".to_string());
        }
        Ok(win)
    }

    fn context_root(&self, context_id: u64) -> ContextRoot {
        let named = self.context_root_for(context_id);
        let resolved = named
            .as_deref()
            .and_then(|root| std::fs::canonicalize(root).ok());
        ContextRoot { named, resolved }
    }

    /// Test hook: replay the first held open as if the sweep had found it
    /// Allowed, skipping the sweep's own classification.
    #[cfg(test)]
    pub(crate) fn resume_first_held_open_for_test(&mut self) {
        let held = self.held_opens.remove(0);
        self.resume_held_open(held);
    }

    fn resume_held_open(&mut self, held: HeldOpen) {
        // Checked again right before the launch: a caller can leave, or the
        // clock run out, after the sweep classified this hold (review 2 #3).
        let target_win = match self.held_open_check(&held) {
            Ok(win) => win,
            Err(end) => return self.end_held_open(held, end, false),
        };
        log::info!(
            "held_open: opened on Allow plugin={} caller={} pending={}",
            shown(&held.plugin),
            held.caller.kind(),
            held.pending_request_id
        );
        match held.caller {
            HeldCaller::Cli {
                origin, request, ..
            } => {
                // Replay launches exactly where it was held.
                self.held_replay_window = Some(self.windows[target_win].window_id);
                self.handle_pane_ipc_request(origin, *request);
                self.held_replay_window = None;
            }
            HeldCaller::Palette { source, workspace } => {
                if let Err(reason) =
                    self.open_from_palette(target_win, &held.plugin, source, workspace)
                {
                    self.attention_queue.transient_hint = Some((reason, Instant::now()));
                }
            }
        }
    }
}
