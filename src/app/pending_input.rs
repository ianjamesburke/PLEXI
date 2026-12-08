//! Injected input waiting for a UI pass (stints 2141, 1573).
//!
//! `raw_input_hook` merges queued input into a pass that runs `ui`; a hidden
//! window gets such a pass only while something is queued
//! (`App::wants_hidden_ui_pass`). So every queue here must drain or be dropped:
//! an entry that can never be delivered would force UI passes all session.
//!
//! A host key replies only once a UI pass takes it. One that no pass takes
//! within [`HOST_KEY_DEADLINE`] gets a typed error and is dropped, so it never
//! runs after its caller was told it failed.

use super::PlexiApp;
use crate::rpc::write_json_response;
use std::time::{Duration, Instant};

/// How long a host key waits for a UI pass. Under the CLI's wait, so the caller
/// reads this error rather than its own timeout, and anything the caller gave
/// up on is already dropped here.
pub(crate) const HOST_KEY_DEADLINE: Duration = Duration::from_secs(3);
const _: () = assert!(HOST_KEY_DEADLINE.as_secs() < crate::rpc::DEFAULT_TIMEOUT.as_secs());

pub(crate) struct PendingHostKey {
    pub key: String,
    pub batch: egui::RawInput,
    pub response_file: String,
    pub expires_at: Instant,
}

impl PlexiApp {
    pub(crate) fn queue_host_key(&mut self, key: &str, batch: egui::RawInput, response_file: &str) {
        self.pending_host_keys.push_back(PendingHostKey {
            key: key.to_string(),
            batch,
            response_file: response_file.to_string(),
            expires_at: Instant::now() + HOST_KEY_DEADLINE,
        });
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// Merge the oldest live host key into this pass and reply that a UI pass
    /// took it. One per pass, so a key lands on the state the previous one
    /// left (cmd+w's dialog is up before Esc arrives).
    pub(crate) fn deliver_next_host_key(&mut self, raw_input: &mut egui::RawInput) -> bool {
        self.expire_host_keys(raw_input.viewport().visible());
        let Some(next) = self.pending_host_keys.pop_front() else {
            return false;
        };
        log::info!(
            "pane_ipc: host_key: delivered key={:?} visible={:?} queued_after={}",
            next.key,
            raw_input.viewport().visible(),
            self.pending_host_keys.len()
        );
        raw_input.modifiers = next.batch.modifiers;
        raw_input.events.extend(next.batch.events);
        write_json_response(&next.response_file, serde_json::json!({"ok": true}));
        true
    }

    /// From `App::logic`: expire host keys even when no UI pass comes, keep
    /// passes coming while any wait, and drop pane input that can no longer be
    /// delivered.
    pub(crate) fn service_pending_input(&mut self, ctx: &egui::Context) {
        self.expire_host_keys(ctx.input(|input| input.viewport().visible()));
        if let Some(first) = self.pending_host_keys.front() {
            ctx.request_repaint_after(first.expires_at.saturating_duration_since(Instant::now()));
        }
        self.drop_undeliverable_pane_input();
    }

    fn expire_host_keys(&mut self, visible: Option<bool>) {
        let now = Instant::now();
        // Deadlines are a constant past enqueue, so expired keys are a prefix.
        while self
            .pending_host_keys
            .front()
            .is_some_and(|key| now >= key.expires_at)
        {
            let Some(expired) = self.pending_host_keys.pop_front() else {
                break;
            };
            let error = format!(
                "host key {:?} not delivered: no host UI pass ran within {}s (window visible={visible:?}); it was discarded and will not run later",
                expired.key,
                HOST_KEY_DEADLINE.as_secs()
            );
            log::warn!("pane_ipc: host_key: {error}");
            write_json_response(&expired.response_file, serde_json::json!({"error": error}));
        }
    }

    /// The pane `raw_input_hook` feeds queued pane input to.
    pub(crate) fn pane_input_target(&self) -> Option<plexi_host_model::model::PaneId> {
        let window = self.windows.get(self.active_window)?;
        match window.tree.tiles.get(window.focused_pane?)? {
            egui_tiles::Tile::Pane(pane_id) => Some(*pane_id),
            egui_tiles::Tile::Container(_) => None,
        }
    }

    /// Key and pointer batches go only to the input target; clicks and drags
    /// only to a pane that still exists. Anything else would wait forever.
    fn drop_undeliverable_pane_input(&mut self) {
        let target = self.pane_input_target();
        let mut dropped = Vec::new();
        self.pending_pane_inputs.retain(|pane, _| {
            Some(*pane) == target || {
                dropped.push(("input", *pane));
                false
            }
        });
        self.pending_pane_pointer_frames.retain(|pane, _| {
            Some(*pane) == target || {
                dropped.push(("pointer", *pane));
                false
            }
        });
        let gone: Vec<_> = self
            .pending_pane_clicks
            .keys()
            .chain(self.pending_pane_drags.keys())
            .copied()
            .filter(|pane| self.find_pane_in_any_window(*pane).is_none())
            .collect();
        for pane in gone {
            self.pending_pane_clicks.remove(&pane);
            self.pending_pane_drags.remove(&pane);
            dropped.push(("click", pane));
        }
        for (kind, pane) in dropped {
            log::info!("pane_ipc: dropped queued {kind} for pane_id={pane}: it is closed or no longer focused");
        }
    }
}
