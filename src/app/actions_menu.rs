//! The actions menu (stint 1940): one host-drawn menu of the registry
//! commands a view offers for its selection. Right-click on an item and
//! Ctrl+Enter on the selected item open the same menu, bound to the view and
//! selection captured when it opened (stint 1937). Up and Down move, Enter
//! runs, Esc closes and hands input back to the view untouched.
//!
//! Terminals and text being edited are exempt from Ctrl+Enter: the key goes
//! to them as before (`PlexiApp::show_actions_exempt`).

use super::{FocusKind, PlexiApp};
use crate::host::keys::{Action, DiscoveredCommand, ViewCommandKind, ViewCommandSet};
use plexi_host_model::picker::InputOrigin;

/// How the menu was asked for, for the trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuRoute {
    /// Ctrl+Enter, or the `show_actions` chord it is rebound to.
    Keyboard,
    /// Right-click on an item.
    Pointer,
}

impl MenuRoute {
    fn name(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Pointer => "pointer",
        }
    }
}

/// One row: a registry command bound to the captured target.
pub(crate) struct MenuEntry {
    pub(crate) command_id: String,
    pub(crate) title: String,
    /// The chord, spelled by the shared key convention.
    pub(crate) chord: Option<String>,
    /// Why the captured target cannot run it; the row is disabled.
    pub(crate) unavailable: Option<&'static str>,
    action: Action,
}

impl MenuEntry {
    fn new(command: DiscoveredCommand) -> Self {
        Self {
            command_id: command.action.command_id().into_owned(),
            title: command.menu_name.unwrap_or(command.name).into_owned(),
            chord: command.chord.map(crate::ui::shortcuts::egui_chord_label),
            unavailable: command.unavailable,
            action: command.action,
        }
    }
}

/// An open actions menu and the target it was opened on.
pub(crate) struct ActionsMenu {
    pub(crate) pane_id: u64,
    pub(crate) route: MenuRoute,
    /// Where the menu's top-left corner goes, in screen points.
    pub(crate) anchor: egui::Pos2,
    pub(crate) entries: Vec<MenuEntry>,
    /// The highlighted row; never a disabled one.
    pub(crate) cursor: Option<usize>,
}

impl ActionsMenu {
    /// The registry ids it lists, in order.
    #[cfg(test)]
    pub(crate) fn command_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.command_id.clone())
            .collect()
    }

    /// Move the highlight to the next enabled row below (or above), staying
    /// put at the end as a Mac menu does.
    fn step(&mut self, down: bool) {
        let enabled = |index: &usize| self.entries[*index].unavailable.is_none();
        let next = match (self.cursor, down) {
            (None, _) => (0..self.entries.len()).find(enabled),
            (Some(at), true) => (at + 1..self.entries.len()).find(enabled),
            (Some(at), false) => (0..at).rev().find(enabled),
        };
        if next.is_some() {
            self.cursor = next;
        }
    }
}

impl PlexiApp {
    /// Whether the `show_actions` chord must reach the focused pane instead
    /// of opening the menu: a terminal (the key goes to its program), a
    /// focused editor, or a text field being edited.
    pub(crate) fn show_actions_exempt(&self, ctx: &egui::Context) -> bool {
        let (view_active, _) = self.focused_view_capture_state();
        !view_active
            || self.focused_builtin_editor_captures_shortcuts()
            || ctx.egui_wants_keyboard_input()
    }

    /// Open the menu for the view in `pane_id`. `at` is the clicked point
    /// and the commands the clicked control lists; the keyboard route asks
    /// the view where its selection is and which menu that means.
    pub(crate) fn open_actions_menu(
        &mut self,
        pane_id: u64,
        route: MenuRoute,
        at: Option<(egui::Pos2, ViewCommandSet)>,
    ) {
        if let Some(top) = self.focus_stack.top() {
            log::info!(
                "actions_menu: not opened pane={pane_id} route={} reason={} owns input",
                route.name(),
                top.name()
            );
            return;
        }
        let Some(view) = self.view_pane(pane_id) else {
            log::info!(
                "actions_menu: not opened pane={pane_id} route={} reason=not a view",
                route.name()
            );
            return;
        };
        let kind = view.manifest_id.clone();
        let name = view.name.clone();
        let (anchor, set) = at
            .or_else(|| view.runtime.keyboard_actions_menu())
            .unwrap_or_else(|| {
                let corner = self.visible_pane_rect(pane_id).map(|rect| {
                    rect.left_top()
                        + egui::vec2(crate::ui::style::SPACE_MD, crate::ui::style::SPACE_MD)
                });
                (corner.unwrap_or_default(), ViewCommandSet::All)
            });
        let entries: Vec<_> = self
            .pane_view_commands(pane_id, set)
            .into_iter()
            .map(MenuEntry::new)
            .collect();
        if entries.is_empty() {
            log::info!(
                "actions_menu: not opened view={kind} pane={pane_id} route={} reason=no commands",
                route.name()
            );
            self.attention_queue.transient_hint =
                Some((format!("{name} has no actions."), std::time::Instant::now()));
            return;
        }
        let mut menu = ActionsMenu {
            pane_id,
            route,
            anchor,
            entries,
            cursor: None,
        };
        menu.step(true);
        log::info!(
            "actions_menu: opened view={kind} pane={pane_id} route={} set={} commands={}",
            route.name(),
            set.name(),
            menu.entries.len()
        );
        self.actions_menu = Some(menu);
        self.push_focus_layer(FocusKind::ActionsMenu);
        self.ctx.request_repaint();
    }

    /// Close the menu; the view below gets input back as it left it.
    pub(crate) fn close_actions_menu(&mut self, why: &str) {
        if let Some(menu) = self.actions_menu.take() {
            log::info!("actions_menu: closed pane={} by={why}", menu.pane_id);
        }
        self.sync_actions_menu_focus();
    }

    pub(crate) fn sync_actions_menu_focus(&mut self) {
        self.reconcile_focus_layer(FocusKind::ActionsMenu, self.actions_menu.is_some());
    }

    /// Up, Down, Enter and Esc drive the menu; the show-actions chord closes
    /// it again. The menu is modal, so nothing else reaches the view.
    pub(crate) fn actions_menu_handle_key(
        &mut self,
        input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        use egui::{Key, Modifiers};
        let (mods, key) = self.key_bindings.show_actions;
        if input.consume_key_exact(Modifiers::NONE, Key::Escape)
            || input.consume_key_exact(mods, key)
        {
            self.close_actions_menu("escape");
        } else if let Some(menu) = self.actions_menu.as_mut() {
            if input.consume_key_exact(Modifiers::NONE, Key::ArrowDown) {
                menu.step(true);
            } else if input.consume_key_exact(Modifiers::NONE, Key::ArrowUp) {
                menu.step(false);
            } else if input.consume_key_exact(Modifiers::NONE, Key::Enter) {
                if let Some(index) = menu.cursor {
                    let origin = self.input_origin();
                    self.run_actions_menu_entry(index, origin);
                }
            }
        }
        crate::app::view_trait::KeyDisposition::Consumed
    }

    /// Run row `index` on the target captured when the menu opened. A target
    /// that has closed since refuses by name; nothing retargets.
    pub(crate) fn run_actions_menu_entry(&mut self, index: usize, origin: InputOrigin) {
        let Some(menu) = self.actions_menu.take() else {
            return;
        };
        self.sync_actions_menu_focus();
        let pane_id = menu.pane_id;
        let Some(entry) = menu.entries.into_iter().nth(index) else {
            return;
        };
        let id = crate::host::guest_text::shown(&entry.command_id);
        if let Some(reason) = entry.unavailable {
            log::info!("actions_menu: refused id={id} pane={pane_id} reason={reason}");
            return;
        }
        if let Action::RunViewCommand(target) = &entry.action {
            if !self.view_command_target_live(target) {
                let owner = match &target.kind {
                    ViewCommandKind::Builtin { owner, .. } => *owner,
                    ViewCommandKind::Plugin { plugin_name, .. } => plugin_name.as_str(),
                };
                let reason = format!("{} is unavailable: its {owner} closed.", entry.title);
                log::info!("actions_menu: refused id={id} pane={pane_id} reason={reason}");
                self.attention_queue.transient_hint = Some((reason, std::time::Instant::now()));
                self.ctx.request_repaint();
                return;
            }
        }
        log::info!(
            "actions_menu: run id={id} pane={pane_id} route={}",
            menu.route.name()
        );
        let ctx = self.ctx.clone();
        self.dispatch_input_action(entry.action, &ctx, origin);
    }

    pub(crate) fn draw_actions_menu(&mut self, ctx: &egui::Context) {
        let Some(menu) = self.actions_menu.as_ref() else {
            return;
        };
        let rows: Vec<_> = menu
            .entries
            .iter()
            .map(|entry| crate::ui::actions_menu::Row {
                title: &entry.title,
                chord: entry.chord.as_deref(),
                unavailable: entry.unavailable,
            })
            .collect();
        let out = crate::ui::actions_menu::show(ctx, menu.anchor, &rows, menu.cursor, &self.colors);
        if let Some(index) = out.hovered {
            if let Some(menu) = self.actions_menu.as_mut() {
                menu.cursor = Some(index);
            }
        }
        if let Some(index) = out.clicked {
            self.run_actions_menu_entry(index, InputOrigin::Human);
        } else if out.dismissed {
            self.close_actions_menu("pointer outside");
        }
    }
}
