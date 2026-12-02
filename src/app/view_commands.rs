//! View-targeted commands in discovery and dispatch (stint 1937): a plugin's
//! manifest commands (`[[contributes.commands]]`) and a built-in view's own
//! commands. Discovery binds each command to the live view that offers it
//! (pane, incarnation and, for a built-in view, the folder and selection it
//! acts on); dispatch revalidates that view and refuses by name when it is
//! gone, never retargeting to whatever is focused. Starting a plugin headless
//! to run a handler with no view open is later work.

use super::PlexiApp;
use crate::host::keys::{
    builtin_view_commands, plugin_view_commands, DiscoveredCommand, ViewCommandKind,
    ViewCommandSet, ViewCommandTarget,
};
use crate::host::pane::{ViewPane, ViewRuntime};
use crate::host::wasm_python::OutboundEventError;
use crate::ui::plugin_failure;
use plexi_host_model::picker::InputOrigin;
use plexi_protocol::PlexiEvent;

impl PlexiApp {
    /// Commands offered to a palette opened in `context_id` from
    /// `focused_pane`: everything the focused view offers, then the manifest
    /// commands of every other plugin open in the context. When a plugin has
    /// several views open, the focused pane wins, then the lowest pane ID.
    pub(crate) fn context_view_commands(
        &mut self,
        context_id: u64,
        focused_pane: Option<u64>,
    ) -> Vec<DiscoveredCommand> {
        let mut seen = std::collections::HashSet::new();
        let mut commands = Vec::new();
        if let Some(pane) = focused_pane {
            if let Some(view) = self.view_pane(pane) {
                seen.insert(view.manifest_id.clone());
            }
            commands = self.pane_view_commands(pane, ViewCommandSet::All);
        }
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
        views.sort_by_key(|(pane_id, ..)| *pane_id);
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

    /// The commands in `set` the view in `pane_id` offers, bound to that
    /// view and its current selection: what a menu opened on that view
    /// lists. Each entry carries its title, chord and any unavailability
    /// reason; dispatch its `action` to run it. A plugin's manifest commands
    /// declare no selection, so only `All` lists them.
    pub(crate) fn pane_view_commands(
        &mut self,
        pane_id: u64,
        set: ViewCommandSet,
    ) -> Vec<DiscoveredCommand> {
        let Some(view) = self.view_pane(pane_id) else {
            return Vec::new();
        };
        let mut commands = builtin_commands(view, set);
        if set == ViewCommandSet::Selection {
            return commands;
        }
        let (incarnation, plugin_id, root) = (
            view.incarnation,
            view.manifest_id.clone(),
            view.workspace_root.clone(),
        );
        if let Some(plugin) = self.registries.view_for_root(&root).get(&plugin_id) {
            commands.extend(plugin_view_commands(plugin, pane_id, incarnation));
        }
        commands
    }

    /// True while the view `target` was captured from is still open.
    pub(crate) fn view_command_target_live(&self, target: &ViewCommandTarget) -> bool {
        self.view_pane(target.pane_id)
            .is_some_and(|view| view.incarnation == target.incarnation)
    }

    pub(super) fn view_pane(&self, pane_id: u64) -> Option<&ViewPane> {
        self.windows
            .iter()
            .find_map(|window| window.panes.get(&pane_id))
            .and_then(|pane| pane.as_view())
    }

    /// Check a built-in view command's form values on the view captured at
    /// discovery, without running it (stint 1394). A closed view refuses by
    /// name; a plugin command has no form and is accepted.
    pub(crate) fn check_view_command(
        &self,
        target: &ViewCommandTarget,
        args: &[String],
    ) -> Result<(), String> {
        let ViewCommandKind::Builtin {
            owner,
            title,
            scope,
        } = &target.kind
        else {
            return Ok(());
        };
        match self
            .view_pane(target.pane_id)
            .filter(|view| view.incarnation == target.incarnation)
            .map(|view| &view.runtime)
        {
            Some(ViewRuntime::Builtin(view)) => view.check_command(&target.command, scope, args),
            _ => Err(format!(
                "{title} is unavailable: its {owner} closed. Reopen the command palette to try again."
            )),
        }
    }

    /// The completion of field `field` of a built-in view command's form,
    /// from the view captured at discovery; `None` when it closed or
    /// nothing completes.
    pub(crate) fn complete_view_command_field(
        &self,
        target: &ViewCommandTarget,
        field: usize,
        values: &[String],
    ) -> Option<String> {
        let ViewCommandKind::Builtin { scope, .. } = &target.kind else {
            return None;
        };
        match &self
            .view_pane(target.pane_id)
            .filter(|view| view.incarnation == target.incarnation)?
            .runtime
        {
            ViewRuntime::Builtin(view) => {
                view.complete_command_field(&target.command, scope, field, values)
            }
            _ => None,
        }
    }

    /// Run a view command on the view captured at discovery, with the values
    /// its form collected. Refuses when that view closed or was replaced,
    /// and refuses approval handlers from synthetic input.
    pub(crate) fn run_view_command(
        &mut self,
        target: ViewCommandTarget,
        origin: InputOrigin,
        args: Vec<String>,
    ) {
        let id = crate::host::guest_text::shown(&target.command_id());
        let pane_id = target.pane_id;
        let view = self
            .windows
            .iter_mut()
            .find_map(|window| window.panes.get_mut(&pane_id))
            .and_then(|pane| pane.as_view_mut())
            .filter(|view| view.incarnation == target.incarnation);
        let (plugin_id, plugin_name, handler) = match &target.kind {
            ViewCommandKind::Builtin {
                owner,
                title,
                scope,
            } => {
                let result = match view.map(|view| &mut view.runtime) {
                    Some(ViewRuntime::Builtin(view)) => {
                        view.run_command(&target.command, scope, &args)
                    }
                    _ => Err(format!(
                        "{title} is unavailable: its {owner} closed. Reopen the command palette to try again."
                    )),
                };
                match result {
                    Ok(()) => log::info!("command: view dispatch id={id} pane={pane_id}"),
                    Err(reason) => {
                        log::info!("command: rejected id={id} pane={pane_id} reason={reason}");
                        self.attention_queue.transient_hint =
                            Some((reason, std::time::Instant::now()));
                    }
                }
                self.ctx.request_repaint();
                return;
            }
            ViewCommandKind::Plugin {
                plugin,
                plugin_name,
                handler,
            } => (plugin.clone(), plugin_name.clone(), handler.clone()),
        };
        let view = view.filter(|view| view.manifest_id == plugin_id);
        let (reason, message) = match view {
            Some(view) => {
                let before = view.runtime.plugin_failures()
                    .and_then(|(failures, _)| failures.latest.as_ref().map(|failure| failure.at));
                match deliver_plugin_command(&mut view.runtime, target.command, handler, origin) {
                    Ok(()) => {
                        log::info!("command: view dispatch id={id} pane={pane_id}");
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

/// A built-in view's commands in `set`, bound to it.
fn builtin_commands(view: &ViewPane, set: ViewCommandSet) -> Vec<DiscoveredCommand> {
    let ViewRuntime::Builtin(runtime) = &view.runtime else {
        return Vec::new();
    };
    runtime
        .commands()
        .map(|commands| builtin_view_commands(commands, view.id, view.incarnation, set))
        .unwrap_or_default()
}

fn deliver_plugin_command(
    runtime: &mut ViewRuntime,
    command: String,
    handler: String,
    origin: InputOrigin,
) -> Result<(), String> {
    let declared = match &*runtime {
        ViewRuntime::Python(app) => {
            app.origin()
                .command_handlers()
                .get(&command)
                .ok_or_else(|| {
                    let id = crate::host::guest_text::shown(&command);
                    format!("{id} is unavailable: the view's plugin manifest does not declare it.")
                })?
        }
        _ => &handler,
    };
    if matches!(origin, InputOrigin::Synthetic(_))
        && super::plugin_call::is_approval_action(declared)
    {
        return Err("Approval commands need real keyboard input.".to_string());
    }

    match runtime {
        ViewRuntime::Python(app) if !app.can_receive_host_events() => {
            let id = crate::host::guest_text::shown(&command);
            Err(format!(
                "{id} is unavailable: its Python view is initializing or has stopped."
            ))
        }
        ViewRuntime::Python(app) => app
            .try_queue_outbound_event(PlexiEvent::CommandInvoked {
                command_id: command,
                args: Default::default(),
            })
            .map_err(|error| match error {
                OutboundEventError::Encode(reason) | OutboundEventError::Send(reason) => reason,
            }),
        _ => runtime.send_plugin_action(handler, Vec::new()),
    }
}
