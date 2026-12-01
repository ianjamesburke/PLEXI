//! Plugin manifest commands (`[[contributes.commands]]`) in discovery and dispatch.
//! A command is offered only while its plugin has a view open in the invoking
//! context, and its handler runs on that live view. Starting a plugin headless
//! to run a handler with no view open is later work.

use super::PlexiApp;
use crate::host::keys::{plugin_view_commands, DiscoveredCommand, PluginCommandTarget};
use crate::host::pane::ViewRuntime;
use crate::host::wasm_python::OutboundEventError;
use crate::ui::plugin_failure;
use plexi_host_model::picker::InputOrigin;
use plexi_protocol::PlexiEvent;

impl PlexiApp {
    /// Commands offered by plugin views open in `context_id`. When a plugin has
    /// several views open, the focused pane wins, then the lowest pane ID.
    pub(crate) fn context_plugin_commands(
        &mut self,
        context_id: u64,
        focused_pane: Option<u64>,
    ) -> Vec<DiscoveredCommand> {
        let mut views: Vec<_> = self
            .windows
            .iter()
            .filter(|window| window.context_id == context_id)
            .flat_map(|window| window.panes.values())
            .filter_map(|pane| pane.as_view())
            .map(|view| {
                (
                    view.id,
                    view.incarnation,
                    view.manifest_id.clone(),
                    view.workspace_root.clone(),
                )
            })
            .collect();
        views.sort_by_key(|(pane_id, ..)| (Some(*pane_id) != focused_pane, *pane_id));
        let mut seen = std::collections::HashSet::new();
        let mut commands = Vec::new();
        for (pane_id, incarnation, plugin_id, root) in views {
            if !seen.insert(plugin_id.clone()) {
                continue;
            }
            if let Some(plugin) = self.registries.view_for_root(&root).get(&plugin_id) {
                commands.extend(plugin_view_commands(plugin, pane_id, incarnation));
            }
        }
        commands
    }

    /// Deliver a plugin command to the view captured at discovery.
    /// Refuses when that view closed or was replaced, and refuses
    /// approval handlers from synthetic input.
    pub(crate) fn run_plugin_command(&mut self, target: PluginCommandTarget, origin: InputOrigin) {
        let id = crate::host::guest_text::shown(&target.command);
        let pane_id = target.pane_id;
        let plugin_id = target.plugin.clone();
        let plugin_name = target.plugin_name.clone();
        let view = self
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .and_then(|pane| pane.as_view_mut())
            .filter(|view| {
                view.incarnation == target.incarnation && view.manifest_id == target.plugin
            });
        let (reason, message) = match view {
            Some(view) => {
                let before = view.runtime.plugin_failures()
                    .and_then(|(failures, _)| failures.latest.as_ref().map(|failure| failure.at));
                match deliver_plugin_command(&mut view.runtime, target, origin) {
                    Ok(()) => {
                        log::info!("command: plugin dispatch id={id} pane={pane_id}");
                        return;
                    }
                    Err(reason) => {
                        if let Some((failures, _)) = view.runtime.plugin_failures() {
                            if failures.latest.as_ref().map(|failure| failure.at) == before {
                                failures.record(&plugin_id, &reason, "The host refused a palette command.");
                            }
                            self.ctx.request_repaint();
                            return;
                        }
                        (reason, "Reopen the plugin view and try the command again.")
                    }
                }
            }
            None => (
                format!(
                    "{id} is unavailable: its view closed or was replaced. Reopen the command palette to try again."
                ),
                "This command is unavailable because the plugin view was closed. Reopen the view and try again.",
            ),
        };

        self.plugin_failure_toasts
            .entry(plugin_id.clone())
            .or_default()
            .record(&plugin_id, &plugin_name, message, &reason);
        self.ctx.request_repaint();
    }

    pub(crate) fn draw_plugin_failure_toasts(&mut self, ctx: &egui::Context) {
        plugin_failure::toast(ctx, &self.colors, &mut self.plugin_failure_toasts);
    }
}

fn deliver_plugin_command(
    runtime: &mut ViewRuntime,
    target: PluginCommandTarget,
    origin: InputOrigin,
) -> Result<(), String> {
    let handler = match &*runtime {
        ViewRuntime::Python(app) => app
            .origin()
            .command_handlers()
            .get(&target.command)
            .ok_or_else(|| {
                let id = crate::host::guest_text::shown(&target.command);
                format!("{id} is unavailable: the view's plugin manifest does not declare it.")
            })?,
        _ => &target.handler,
    };
    if matches!(origin, InputOrigin::Synthetic(_))
        && super::plugin_call::is_approval_action(handler)
    {
        return Err("Approval commands need real keyboard input.".to_string());
    }

    match runtime {
        ViewRuntime::Python(app) if !app.can_receive_host_events() => {
            let id = crate::host::guest_text::shown(&target.command);
            Err(format!(
                "{id} is unavailable: its Python view is initializing or has stopped."
            ))
        }
        ViewRuntime::Python(app) => app
            .try_queue_outbound_event(PlexiEvent::CommandInvoked {
                command_id: target.command,
                args: Default::default(),
            })
            .map_err(|error| match error {
                OutboundEventError::Encode(reason) | OutboundEventError::Send(reason) => reason,
            }),
        _ => runtime.send_plugin_action(target.handler, Vec::new()),
    }
}
