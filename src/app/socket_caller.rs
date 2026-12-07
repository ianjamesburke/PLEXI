//! The one classification of a command-socket peer (stint 1285). It runs on
//! the host thread, once per request, before any handler or stream service.

use crate::broker::caller::{PaneCaller, PeerWitness, SocketCaller, UnidentifiedReason};

use super::PlexiApp;

impl PlexiApp {
    /// The nearest recorded terminal shell or builtin agent child, matched
    /// by PID and kernel start time, identifies its pane.
    pub(crate) fn classify_socket_peer(&self, peer: Option<&PeerWitness>) -> SocketCaller {
        self.classify_socket_peer_excluding(peer, None)
    }

    /// [`Self::classify_socket_peer`] as it will be once pane `excluded` is
    /// gone: the classification a request launches under when its own work
    /// first closes that pane (stint 1285, Codex 3290 r4).
    pub(crate) fn classify_socket_peer_excluding(
        &self,
        peer: Option<&PeerWitness>,
        excluded: Option<plexi_host_model::model::PaneId>,
    ) -> SocketCaller {
        let Some(peer) = peer else {
            return SocketCaller::Unidentified(UnidentifiedReason::NoPeerCredential);
        };
        // No process facts at all: the peer itself could not be read.
        if peer.hops.is_empty() {
            return SocketCaller::Unidentified(UnidentifiedReason::LineageIncomplete(peer.end));
        }
        for hop in &peer.hops {
            let mut matches = self.windows.iter().flat_map(|window| {
                window.panes.iter().filter_map(move |(visible_pane, pane)| {
                    if excluded == Some(*visible_pane) {
                        return None;
                    }
                    if let Some(terminal) = pane
                        .terminal_incarnation()
                        .filter(|terminal| terminal.is_shell_process(hop.pid, hop.start))
                    {
                        return Some((window, *visible_pane, terminal.id, terminal.authority()));
                    }
                    let binding = pane.child_call_binding()?;
                    (binding.pid == hop.pid && binding.start == hop.start).then_some((
                        window,
                        *visible_pane,
                        *visible_pane,
                        Some(binding.authority),
                    ))
                })
            });
            let Some((window, visible_pane, pane_id, authority)) = matches.next() else {
                continue;
            };
            if matches.next().is_some() {
                return SocketCaller::Unidentified(UnidentifiedReason::Ambiguous);
            }
            let Some(authority) = authority.cloned() else {
                return SocketCaller::Unidentified(UnidentifiedReason::PaneWithoutAuthority);
            };
            return SocketCaller::Pane(PaneCaller {
                terminal_pane: pane_id,
                visible_pane,
                context_id: window.context_id,
                window_id: window.window_id,
                peer: peer.clone(),
                scope_revision: authority.scope().revision,
                authority,
            });
        }
        match peer.end {
            crate::broker::caller::AncestryEnd::ReachedRoot => SocketCaller::External(peer.clone()),
            end => SocketCaller::Unidentified(UnidentifiedReason::LineageIncomplete(end)),
        }
    }
}

#[cfg(test)]
impl PlexiApp {
    /// The origin a socket request from these live processes would get.
    pub(crate) fn socket_origin_for_pids(
        &self,
        pids: &[u32],
    ) -> crate::broker::caller::RequestOrigin {
        crate::broker::caller::RequestOrigin::Socket(
            self.classify_socket_peer(Some(&PeerWitness::for_live_pids(pids))),
        )
    }
}

/// How a pane-IPC message entered the host's queue.
#[derive(Debug)]
pub(crate) enum Ingress {
    /// The command socket: the kernel witness captured at accept (absent
    /// when the kernel gave none) and the request's reply token.
    Socket {
        peer: Option<PeerWitness>,
        reply: Option<String>,
    },
    /// A host thread (stream services waking the host).
    Host,
}

/// One message on the pane-IPC queue. The host thread classifies a socket
/// ingress once, at drain, before any handler or stream service runs.
#[derive(Debug)]
pub(crate) enum PaneIpcMessage {
    /// A `HostRequest` and where it came from.
    Request {
        ingress: Ingress,
        request: Box<plexi_protocol::HostRequest>,
    },
    /// A streaming frame the socket thread serves itself, waiting for the
    /// host thread's admission of its peer.
    Admit {
        peer: Option<PeerWitness>,
        frame: super::socket_policy::StreamFrame,
        /// The workspace a `command_view_follow` names, checked against the
        /// caller's scope on the host thread.
        scope: Option<String>,
        reply: std::sync::mpsc::SyncSender<Result<StreamAdmission, super::socket_policy::Refusal>>,
    },
}

/// What the host thread admitted a streaming frame to: the classified caller,
/// and for a dashboard follow the permit every emission commits against.
#[derive(Debug)]
pub(crate) struct StreamAdmission {
    pub(crate) caller: SocketCaller,
    pub(crate) dashboard:
        Option<crate::broker::permit::Permit<crate::broker::permit::ReadDashboard>>,
}

impl PaneIpcMessage {
    pub(crate) fn host(request: plexi_protocol::HostRequest) -> Self {
        Self::Request {
            ingress: Ingress::Host,
            request: Box::new(request),
        }
    }
}
