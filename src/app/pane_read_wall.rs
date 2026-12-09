//! Stint 1969: a pane reads another pane's content (state, capture, status)
//! only in its own context or a context beneath it, so a parent still reads
//! the children `agent spawn` placed in their own context. Nothing upward,
//! nothing sideways. A caller outside every pane is not walled here, and
//! neither is the Assistant's Pi, whose cross-context reads pass a grant.

use crate::broker::caller::{RequestOrigin, SocketCaller};

use super::PlexiApp;

impl PlexiApp {
    /// `Err` with the refusal when the pane behind `origin` may not read
    /// `target`. Descent is the router's tree, as `QueryContextState` uses.
    pub(crate) fn pane_read_wall(
        &self,
        origin: &RequestOrigin,
        target: u64,
        surface: &str,
    ) -> Result<(), String> {
        let context_of = |pane: u64| {
            self.find_pane_in_any_window(pane)
                .map(|(window, _)| self.windows[window].context_id)
        };
        let caller = match origin {
            // The Assistant's wall is its consent gate: `admit_assistant_socket_request`
            // already refused every ungranted cross-context read before dispatch.
            RequestOrigin::Socket(socket) if self.assistant_socket_pane(socket).is_some() => None,
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => {
                Some((pane.terminal_pane, pane.context_id))
            }
            RequestOrigin::PluginGuest(instance) => instance
                .instance_id
                .and_then(|pane| context_of(pane).map(|context| (pane, context))),
            RequestOrigin::InjectedInput(Some(pane)) => {
                context_of(*pane).map(|context| (*pane, context))
            }
            _ => None,
        };
        let (Some((caller_pane, caller_context)), Some(target_context)) =
            (caller, context_of(target))
        else {
            return Ok(());
        };
        if self
            .router
            .is_self_or_ancestor(caller_context, target_context)
        {
            return Ok(());
        }
        log::info!(
            target: "plexi::scope",
            "pane_read_wall: refused surface={surface} caller_pane={caller_pane} caller_context={caller_context} target_pane={target} target_context={target_context}"
        );
        Err(format!(
            "pane {target} is in context {target_context}, outside the context wall of pane \
             {caller_pane} (context {caller_context}): a pane reads only panes in its own \
             context and the contexts beneath it"
        ))
    }
}
