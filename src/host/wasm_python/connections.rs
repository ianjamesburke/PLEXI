//! The admissions a Python guest's connections hold (stint 1238): one per MCP
//! connection and one per directed pipe connection. Each send, and each MCP
//! line delivered to the guest, commits the connection's admission against
//! the live broker, so a revoke stops the next one. "Grant once" is that one
//! connection.

use std::collections::HashMap;
use std::sync::MutexGuard;

use plexi_protocol::PlexiEvent;

use super::consent::{Admitted, Refusal};
use crate::host::mcp_client::McpConnection;

/// Why a connection passes nothing.
#[derive(Debug)]
pub(super) enum NotLive {
    /// This guest holds no such connection.
    Gone,
    /// Its grant was withdrawn.
    Withdrawn(Refusal),
}

/// The MCP servers this guest is connected to, by server id, each with the
/// admission its connection holds. Dropping one kills its process.
#[derive(Default)]
pub(super) struct McpLinks {
    connections: HashMap<String, McpConnection>,
    admitted: HashMap<String, Admitted>,
    #[cfg(test)]
    unchecked: bool,
}

impl McpLinks {
    /// For pump tests, whose servers nobody admitted.
    #[cfg(test)]
    pub(super) fn unchecked(
        connections: impl IntoIterator<Item = (String, McpConnection)>,
    ) -> Self {
        Self {
            connections: connections.into_iter().collect(),
            unchecked: true,
            ..Self::default()
        }
    }

    pub(super) fn insert(&mut self, server_id: &str, connection: McpConnection, held: Admitted) {
        self.connections.insert(server_id.to_string(), connection);
        self.admitted.insert(server_id.to_string(), held);
    }

    pub(super) fn get(&self, server_id: &str) -> Option<&McpConnection> {
        self.connections.get(server_id)
    }

    pub(super) fn remove(&mut self, server_id: &str) -> Option<McpConnection> {
        self.admitted.remove(server_id);
        self.connections.remove(server_id)
    }

    pub(super) fn clear(&mut self) {
        self.admitted.clear();
        self.connections.clear();
    }

    /// The server ids of every connection, all closed by this call.
    pub(super) fn close_all(&mut self) -> Vec<String> {
        let closed = self.connections.keys().cloned().collect();
        self.clear();
        closed
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    /// Ask the live broker again for one line either way. The guard holds off
    /// a revoke until the line is handed over.
    pub(super) fn commit(&self, server_id: &str) -> Result<Option<MutexGuard<'_, ()>>, NotLive> {
        #[cfg(test)]
        if self.unchecked {
            return Ok(None);
        }
        self.admitted
            .get(server_id)
            .ok_or(NotLive::Gone)?
            .commit()
            .map(Some)
            .map_err(NotLive::Withdrawn)
    }
}

/// The directed pipe connections this guest was told of, with the admission
/// each one's sends commit.
#[derive(Default)]
pub(super) struct PipePermits {
    /// Admitted opens the host has not answered.
    opening: Vec<(String, String, Admitted)>,
    /// By generation; `None` until a send on it is admitted, for a connection
    /// another view opened to this one.
    live: HashMap<u64, Option<Admitted>>,
}

impl PipePermits {
    /// The dispatcher has taken an admitted open.
    pub(super) fn opening(&mut self, request_id: &str, pipe_id: &str, admitted: Admitted) {
        self.opening
            .push((request_id.to_string(), pipe_id.to_string(), admitted));
    }

    /// The guest was told `event`.
    pub(super) fn told(&mut self, event: &PlexiEvent) {
        match event {
            PlexiEvent::DirectedPipeOpened {
                request_id,
                pipe_id,
                generation,
            } => {
                if let Some(admitted) = self.take_opening(request_id, pipe_id) {
                    self.live.insert(*generation, Some(admitted));
                }
            }
            PlexiEvent::DirectedPipeOpenRefused {
                request_id,
                pipe_id,
                ..
            } => {
                self.take_opening(request_id, pipe_id);
            }
            PlexiEvent::DirectedPipeIncoming { generation, .. } => {
                self.live.entry(*generation).or_default();
            }
            PlexiEvent::PipeClosed { generation, .. } => self.closed(*generation),
            _ => {}
        }
    }

    fn take_opening(&mut self, request_id: &str, pipe_id: &str) -> Option<Admitted> {
        let index = self
            .opening
            .iter()
            .position(|(request, pipe, _)| request == request_id && pipe == pipe_id)?;
        Some(self.opening.remove(index).2)
    }

    pub(super) fn closed(&mut self, generation: u64) {
        self.live.remove(&generation);
    }

    pub(super) fn clear(&mut self) {
        self.opening.clear();
        self.live.clear();
    }

    /// Whether this guest holds connection `generation`.
    pub(super) fn holds(&self, generation: u64) -> bool {
        self.live.contains_key(&generation)
    }

    /// Whether a send on `generation` is already admitted.
    pub(super) fn is_admitted(&self, generation: u64) -> bool {
        matches!(self.live.get(&generation), Some(Some(_)))
    }

    /// A send on `generation` was admitted: the connection holds it.
    pub(super) fn admit(&mut self, generation: u64, admitted: Admitted) {
        if let Some(held) = self.live.get_mut(&generation) {
            *held = Some(admitted);
        }
    }

    /// Ask the live broker again for one send. A withdrawn admission is
    /// dropped, so the next send asks.
    pub(super) fn commit(&mut self, generation: u64) -> Result<(), NotLive> {
        let held = self.live.get_mut(&generation).ok_or(NotLive::Gone)?;
        let refusal = match held.as_ref().ok_or(NotLive::Gone)?.commit() {
            Ok(_live) => return Ok(()),
            Err(refusal) => refusal,
        };
        *held = None;
        Err(NotLive::Withdrawn(refusal))
    }
}
