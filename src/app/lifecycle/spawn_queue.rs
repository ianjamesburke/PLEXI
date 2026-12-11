//! The spawn-queue drain and Python pane runtime servicing.

use crate::app::PlexiApp;

/// Age of a spawn-queue file in whole seconds, from its `queued_at_ms` stamp.
/// `None` when the file predates the stamp (written by an older CLI) or the
/// clock went backwards.
fn spawn_file_age_secs(queued_at_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    queued_at_ms
        .and_then(|q| now_ms.checked_sub(q))
        .map(|ms| ms / 1000)
}

impl PlexiApp {
    pub(in crate::app) fn drain_spawn_queue(&mut self) {
        const STALE_SPAWN_WARN_SECS: u64 = 60;
        // A CLI that opened a spawn receipt and then failed to queue its
        // request has gone; its receipt stream is released here.
        self.spawn_receipts
            .retain(|token| !crate::rpc::ReplyRegistry::release_if_disconnected(token));
        let queue_dir = crate::config::config_dir().join("spawn-queue");
        let Ok(entries) = std::fs::read_dir(&queue_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Err(e) = std::fs::remove_file(&path) {
                log::error!("spawn-queue: failed to remove spawn file {path:?}: {e}");
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            let type_id = val["type_id"].as_str().unwrap_or("").to_string();
            let path_target = val["path"].as_str().map(str::to_string);
            let args: Vec<String> = val["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let request = plexi_protocol::HostRequest::SpawnPane {
                type_id,
                layout: val["layout"].as_str().map(str::to_string),
                args,
                from_pane_id: None,
                request_id: None,
                response_file: val["response_file"].as_str().map(str::to_string),
                ephemeral: val["ephemeral"].as_bool().unwrap_or(false),
                cwd: val["cwd"].as_str().map(str::to_string),
                no_focus: val["no_focus"].as_bool().unwrap_or(false),
                path: path_target,
                workspace_root: val["workspace_root"].as_str().map(str::to_string),
                target_context: val["target_context"].as_u64(),
                context_name: val["context_name"].as_str().map(str::to_string),
                name: val["name"].as_str().map(str::to_string),
                // Never from the queue: an agent boot owes its caller a reply
                // on a response file, and a queued spawn has no live caller.
                // `pane new --agent` requires PLEXI_SOCKET for this reason.
                agent: None,
                boot_timeout_secs: None,
                worktree: val["worktree"].as_str().map(str::to_string),
                result_schema: val.get("result_schema").cloned().filter(|v| !v.is_null()),
            };
            let Ok(spec) = crate::app::launch_spec::PaneLaunchSpec::from_spawn_pane(
                &request,
                crate::broker::caller::RequestOrigin::SpawnQueue,
            ) else {
                log::warn!("spawn-queue: invalid spawn request, skipping");
                continue;
            };
            let origin = val["origin"].as_str().unwrap_or("unknown");
            let age_secs = spawn_file_age_secs(
                val["queued_at_ms"].as_u64(),
                crate::platform::clock::now_millis() as u64,
            );
            // A spawn file older than the queue's promised ~1 s pickup was
            // written while this host was not servicing — surface who queued
            // it and how long it sat, so a late-materializing pane is
            // attributable instead of a silent surprise (stint 0532).
            if let Some(age) = age_secs.filter(|a| *a > STALE_SPAWN_WARN_SECS) {
                log::warn!(
                    "spawn-queue: draining stale spawn file queued {age}s ago (origin={origin}) — request predates this host servicing the queue"
                );
            }
            log::info!(
                "spawn-queue: launching target={} origin={origin} age_secs={age_secs:?} layout={:?} argc={} ephemeral={} no_focus={} cwd={:?} workspace_root={:?}",
                spec.target_for_log(),
                spec.layout,
                spec.args.len(),
                spec.ephemeral,
                spec.no_focus,
                spec.cwd,
                spec.workspace_root
            );
            self.handle_pane_ipc_request(crate::broker::caller::RequestOrigin::SpawnQueue, request);
        }
    }

    /// Service every WASM Python pane's external I/O from the logic pass.
    /// `LivePythonPane::ui` also drains, but eframe skips `App::ui` entirely
    /// while the window is hidden — a drain that lives only in the paint path
    /// wedges whenever the pane is idle or the window is occluded (CLAUDE.md
    /// trap; the MCP handshake stall this fixes is documented on
    /// `LivePythonPane::service_external_io`).
    pub(in crate::app) fn service_python_pane_runtimes(&mut self, ctx: &egui::Context) {
        for win in &mut self.windows {
            for pane in win.panes.values_mut() {
                if let Some(app) = pane.as_view_mut() {
                    if let crate::host::pane::ViewRuntime::Python(python) = &mut app.runtime {
                        python.service_external_io(ctx);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod spawn_queue_age_tests {
    use super::spawn_file_age_secs;

    #[test]
    fn age_from_stamp() {
        assert_eq!(spawn_file_age_secs(Some(1_000), 91_000), Some(90));
        assert_eq!(spawn_file_age_secs(Some(5_000), 5_400), Some(0));
    }

    #[test]
    fn missing_or_future_stamp_is_none() {
        assert_eq!(spawn_file_age_secs(None, 91_000), None);
        assert_eq!(spawn_file_age_secs(Some(91_000), 1_000), None);
    }
}
