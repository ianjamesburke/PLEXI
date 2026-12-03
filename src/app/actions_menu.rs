//! The actions menu (stint 1940): one host-drawn menu of the registry
//! commands a view offers for its selection. Right-click on an item and
//! Ctrl+Enter on the selected item open the same menu, bound to the view and
//! selection captured when it opened (stint 1937). Up and Down (or K and J)
//! move, Enter runs, Esc closes and hands input back to the view untouched.
//!
//! Terminals and text being edited are exempt from Ctrl+Enter: the key goes
//! to them as before (`PlexiApp::show_actions_exempt`).

use super::{FocusKind, PlexiApp};
use crate::host::keys::{Action, CommandMark, DiscoveredCommand, ViewCommandKind, ViewCommandSet};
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

/// One row: a registry command bound to the captured target, or a group of
/// them that opens a submenu.
pub(crate) struct MenuEntry {
    pub(crate) command_id: String,
    pub(crate) title: String,
    /// The chord, spelled by the shared key convention.
    pub(crate) chord: Option<String>,
    /// Why the captured target cannot run it; the row is disabled.
    pub(crate) unavailable: Option<&'static str>,
    /// The state it is in, such as the active sort.
    pub(crate) mark: Option<CommandMark>,
    /// A group's commands, in order; empty for a command.
    pub(crate) children: Vec<MenuEntry>,
    /// What running it dispatches, with the fields it collects first; a
    /// group has none.
    command: Option<DiscoveredCommand>,
}

impl MenuEntry {
    fn new(command: DiscoveredCommand) -> Self {
        Self {
            command_id: command.action.command_id().into_owned(),
            title: command
                .menu_name
                .clone()
                .unwrap_or_else(|| command.name.clone())
                .into_owned(),
            chord: command.chord.map(crate::ui::shortcuts::egui_chord_label),
            unavailable: command.unavailable,
            mark: command.mark,
            children: Vec::new(),
            command: Some(command),
        }
    }

    fn group(title: &'static str) -> Self {
        Self {
            command_id: format!("group/{title}"),
            title: title.to_owned(),
            chord: None,
            unavailable: None,
            mark: None,
            children: Vec::new(),
            command: None,
        }
    }

    pub(crate) fn is_group(&self) -> bool {
        self.command.is_none()
    }
}

/// The rows of a menu: each group's commands gather under one row at the
/// place its first command came.
fn menu_entries(commands: Vec<DiscoveredCommand>) -> Vec<MenuEntry> {
    let mut entries: Vec<MenuEntry> = Vec::new();
    for command in commands {
        let Some(group) = command.group else {
            entries.push(MenuEntry::new(command));
            continue;
        };
        let at = match entries
            .iter()
            .position(|entry| entry.is_group() && entry.title == group)
        {
            Some(at) => at,
            None => {
                entries.push(MenuEntry::group(group));
                entries.len() - 1
            }
        };
        entries[at].children.push(MenuEntry::new(command));
    }
    for entry in entries.iter_mut().filter(|entry| entry.is_group()) {
        // A group is unavailable only when everything in it is.
        entry.unavailable = entry
            .children
            .iter()
            .map(|child| child.unavailable)
            .collect::<Option<Vec<_>>>()
            .and_then(|reasons| reasons.first().copied());
    }
    entries
}

/// An open submenu: the group row it belongs to and its highlighted row.
pub(crate) struct Submenu {
    pub(crate) parent: usize,
    pub(crate) cursor: Option<usize>,
}

/// Where the menu was last painted, for hit-testing the pointer's path.
#[derive(Default)]
pub(crate) struct Shown {
    pub(crate) rows: Vec<egui::Rect>,
    pub(crate) sub_rows: Vec<egui::Rect>,
    pub(crate) sub: Option<egui::Rect>,
}

/// What the pointer is over in one frame, as the painter reports it.
pub(crate) struct Pointer {
    pub(crate) at: Option<egui::Pos2>,
    /// The menu row under it, enabled or not.
    pub(crate) row: Option<usize>,
    /// The enabled submenu row under it.
    pub(crate) sub_row: Option<usize>,
    pub(crate) in_sub: bool,
}

/// How long the pointer rests on a group row before it opens.
const SUBMENU_HOVER_DELAY_SECS: f64 = 0.15;

/// An open actions menu and the target it was opened on.
pub(crate) struct ActionsMenu {
    pub(crate) pane_id: u64,
    pub(crate) route: MenuRoute,
    /// Where the menu's top-left corner goes, in screen points.
    pub(crate) anchor: egui::Pos2,
    pub(crate) entries: Vec<MenuEntry>,
    /// The highlighted row; never a disabled one.
    pub(crate) cursor: Option<usize>,
    pub(crate) submenu: Option<Submenu>,
    pub(crate) shown: Shown,
    /// The group row the pointer is resting on and since when.
    hover: Option<(usize, f64)>,
    /// Where the pointer last was on the group row: the apex of the path it
    /// may take into the submenu.
    exit_point: Option<egui::Pos2>,
    last_pointer: Option<egui::Pos2>,
}

impl ActionsMenu {
    /// The registry ids it lists, in order, a group's commands in place.
    #[cfg(test)]
    pub(crate) fn command_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .flat_map(|entry| {
                if entry.is_group() {
                    entry.children.iter().collect::<Vec<_>>()
                } else {
                    vec![entry]
                }
            })
            .map(|entry| entry.command_id.clone())
            .collect()
    }

    /// The rows the open list holds: the submenu's when one is open.
    fn open_rows(&self) -> &[MenuEntry] {
        match &self.submenu {
            Some(sub) => &self.entries[sub.parent].children,
            None => &self.entries,
        }
    }

    /// Move the highlight to the next enabled row below (or above) in the
    /// open list, staying put at the end as a Mac menu does.
    fn step(&mut self, down: bool) {
        let rows = self.open_rows();
        let enabled = |index: &usize| rows[*index].unavailable.is_none();
        let current = match &self.submenu {
            Some(sub) => sub.cursor,
            None => self.cursor,
        };
        let next = match (current, down) {
            (None, _) => (0..rows.len()).find(enabled),
            (Some(at), true) => (at + 1..rows.len()).find(enabled),
            (Some(at), false) => (0..at).rev().find(enabled),
        };
        if next.is_some() {
            match &mut self.submenu {
                Some(sub) => sub.cursor = next,
                None => self.cursor = next,
            }
        }
    }

    /// Open the submenu of group row `parent`; from the keyboard its first
    /// enabled row is highlighted.
    fn open_submenu(&mut self, parent: usize, route: &str) {
        let entry = &self.entries[parent];
        if !entry.is_group() || entry.unavailable.is_some() {
            return;
        }
        let cursor = (route == "keyboard")
            .then(|| {
                entry
                    .children
                    .iter()
                    .position(|child| child.unavailable.is_none())
            })
            .flatten();
        log::info!(
            "actions_menu: submenu opened group={} pane={} by={route}",
            entry.title,
            self.pane_id
        );
        self.cursor = Some(parent);
        self.hover = None;
        self.submenu = Some(Submenu { parent, cursor });
    }

    fn close_submenu(&mut self) {
        self.submenu = None;
        self.shown.sub = None;
        self.shown.sub_rows.clear();
    }

    /// Whether `at` lies on the straight way from the group row to the
    /// submenu's near edge, so crossing a sibling row on the way keeps it.
    fn on_path_to_submenu(&self, at: egui::Pos2) -> bool {
        let (Some(sub), Some(apex), Some(sub_rect)) =
            (&self.submenu, self.exit_point, self.shown.sub)
        else {
            return false;
        };
        let Some(group_row) = self.shown.rows.get(sub.parent) else {
            return false;
        };
        let near_x = if sub_rect.left() >= group_row.center().x {
            sub_rect.left()
        } else {
            sub_rect.right()
        };
        let a = egui::pos2(near_x, sub_rect.top());
        let b = egui::pos2(near_x, sub_rect.bottom());
        let side = |p: egui::Pos2, q: egui::Pos2, r: egui::Pos2| {
            (p.x - r.x) * (q.y - r.y) - (q.x - r.x) * (p.y - r.y)
        };
        let signs = [side(at, apex, a), side(at, a, b), side(at, b, apex)];
        let negative = signs.iter().any(|sign| *sign < 0.0);
        let positive = signs.iter().any(|sign| *sign > 0.0);
        !(negative && positive)
    }

    /// Follow the pointer: hovering a row highlights it, resting on a group
    /// row opens its submenu, moving to another row closes it unless the
    /// pointer is on its way into the submenu.
    pub(crate) fn follow_pointer(&mut self, pointer: Pointer, now: f64) {
        let moved = pointer.at != self.last_pointer;
        self.last_pointer = pointer.at;
        if pointer.in_sub {
            self.hover = None;
            if let (true, Some(row), Some(sub)) = (moved, pointer.sub_row, self.submenu.as_mut()) {
                sub.cursor = Some(row);
            }
            return;
        }
        if let (true, Some(row)) = (moved, pointer.row) {
            let open_group = self.submenu.as_ref().map(|sub| sub.parent);
            let enabled = self.entries[row].unavailable.is_none();
            if open_group == Some(row) {
                self.exit_point = pointer.at;
            } else if open_group.is_some()
                && pointer.at.is_some_and(|at| self.on_path_to_submenu(at))
            {
                // Still travelling toward the submenu.
            } else {
                self.close_submenu();
                if enabled {
                    self.cursor = Some(row);
                }
                if enabled && self.entries[row].is_group() {
                    if self.hover.map(|(hovered, _)| hovered) != Some(row) {
                        self.hover = Some((row, now));
                    }
                    self.exit_point = pointer.at;
                } else {
                    self.hover = None;
                }
            }
        }
        if let (None, Some((row, since)), true) = (&self.submenu, self.hover, pointer.row.is_some())
        {
            if pointer.row == Some(row) && now - since >= SUBMENU_HOVER_DELAY_SECS {
                self.open_submenu(row, "mouse");
            }
        }
    }

    /// Whether the pointer is resting on a group row that has yet to open.
    pub(crate) fn submenu_pending(&self) -> bool {
        self.submenu.is_none() && self.hover.is_some()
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
        let mut commands = self.pane_view_commands(pane_id, set);
        if set == ViewCommandSet::All {
            // The folder's commands first; the sort is stable, so each side
            // keeps the order the view declared.
            commands.sort_by_key(|command| command.on_selection);
        }
        let entries = menu_entries(commands);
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
            submenu: None,
            shown: Shown::default(),
            hover: None,
            exit_point: None,
            last_pointer: self.ctx.input(|input| input.pointer.latest_pos()),
        };
        menu.step(true);
        log::info!(
            "actions_menu: opened view={kind} pane={pane_id} route={} set={} commands={}",
            route.name(),
            set.name(),
            menu.entries
                .iter()
                .map(|entry| entry.children.len().max(1))
                .sum::<usize>()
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

    /// Up and Down, or bare K and J, move the highlight; Enter and Esc run and
    /// close; Right and Left drive the submenu; the show-actions chord closes
    /// it again. Esc and Left close only an open submenu. The menu is modal,
    /// so nothing else reaches the view.
    pub(crate) fn actions_menu_handle_key(
        &mut self,
        input: &mut crate::app::input_router::PlexiInput,
    ) -> crate::app::view_trait::KeyDisposition {
        use egui::{Key, Modifiers};
        let (mods, key) = self.key_bindings.show_actions;
        let mut run = None;
        let submenu_open = self
            .actions_menu
            .as_ref()
            .is_some_and(|menu| menu.submenu.is_some());
        if input.consume_key_exact(mods, key) {
            self.close_actions_menu("escape");
        } else if input.consume_key_exact(Modifiers::NONE, Key::Escape) {
            if submenu_open {
                if let Some(menu) = self.actions_menu.as_mut() {
                    menu.close_submenu();
                }
            } else {
                self.close_actions_menu("escape");
            }
        } else if let Some(menu) = self.actions_menu.as_mut() {
            let on_group = menu
                .cursor
                .is_some_and(|row| menu.entries[row].is_group() && !submenu_open);
            if input.consume_key_exact(Modifiers::NONE, Key::ArrowDown)
                || input.consume_key_exact(Modifiers::NONE, Key::J)
            {
                menu.step(true);
            } else if input.consume_key_exact(Modifiers::NONE, Key::ArrowUp)
                || input.consume_key_exact(Modifiers::NONE, Key::K)
            {
                menu.step(false);
            } else if input.consume_key_exact(Modifiers::NONE, Key::ArrowRight) {
                if let (true, Some(row)) = (on_group, menu.cursor) {
                    menu.open_submenu(row, "keyboard");
                }
            } else if input.consume_key_exact(Modifiers::NONE, Key::ArrowLeft) {
                menu.close_submenu();
            } else if input.consume_key_exact(Modifiers::NONE, Key::Enter) {
                let row = menu.cursor;
                if let Some(sub) = &menu.submenu {
                    run = sub.cursor.map(|child| (sub.parent, Some(child)));
                } else if let (true, Some(row)) = (on_group, row) {
                    menu.open_submenu(row, "keyboard");
                } else {
                    run = row.map(|row| (row, None));
                }
            }
        }
        if let Some((row, child)) = run {
            let origin = self.input_origin();
            self.run_actions_menu_entry(row, child, origin);
        }
        crate::app::view_trait::KeyDisposition::Consumed
    }

    /// Run row `index` (the `child` of group row `index`) on the target
    /// captured when the menu opened. A target that has closed since refuses
    /// by name; nothing retargets.
    pub(crate) fn run_actions_menu_entry(
        &mut self,
        index: usize,
        child: Option<usize>,
        origin: InputOrigin,
    ) {
        let Some(menu) = self.actions_menu.take() else {
            return;
        };
        self.sync_actions_menu_focus();
        let pane_id = menu.pane_id;
        let Some(mut entry) = menu.entries.into_iter().nth(index) else {
            return;
        };
        if let Some(child) = child {
            if child >= entry.children.len() {
                return;
            }
            entry = entry.children.swap_remove(child);
        }
        let Some(command) = entry.command else {
            return;
        };
        let action = command.action.clone();
        let id = crate::host::guest_text::shown(&entry.command_id);
        if let Some(reason) = entry.unavailable {
            log::info!("actions_menu: refused id={id} pane={pane_id} reason={reason}");
            return;
        }
        if let Action::RunViewCommand(target) = &action {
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
        if !command.fields.is_empty() {
            // The command collects typed input: the palette's form, on the
            // target captured when the menu opened (stint 1394).
            log::info!(
                "actions_menu: form id={id} pane={pane_id} route={}",
                menu.route.name()
            );
            self.open_command_palette_form(
                command,
                self.palette_invocation(),
                crate::overlays::command_palette::PaletteOpener::Palette,
            );
            return;
        }
        log::info!(
            "actions_menu: run id={id} pane={pane_id} route={}",
            menu.route.name()
        );
        let ctx = self.ctx.clone();
        self.dispatch_input_action(action, &ctx, origin);
    }

    pub(crate) fn draw_actions_menu(&mut self, ctx: &egui::Context) {
        let Some(menu) = self.actions_menu.as_ref() else {
            return;
        };
        fn row(entry: &MenuEntry) -> crate::ui::actions_menu::Row<'_> {
            crate::ui::actions_menu::Row {
                title: &entry.title,
                chord: entry.chord.as_deref(),
                unavailable: entry.unavailable,
                mark: entry.mark,
                submenu: entry.is_group(),
            }
        }
        let rows: Vec<_> = menu.entries.iter().map(row).collect();
        let sub_rows: Vec<_> = menu
            .submenu
            .as_ref()
            .map(|sub| menu.entries[sub.parent].children.iter().map(row).collect())
            .unwrap_or_default();
        let sub = menu
            .submenu
            .as_ref()
            .map(|sub| crate::ui::actions_menu::Sub {
                parent: sub.parent,
                rows: &sub_rows,
                cursor: sub.cursor,
            });
        let out =
            crate::ui::actions_menu::show(ctx, menu.anchor, &rows, menu.cursor, sub, &self.colors);
        let (at, now) = ctx.input(|input| (input.pointer.latest_pos(), input.time));
        let Some(menu) = self.actions_menu.as_mut() else {
            return;
        };
        menu.shown = Shown {
            rows: out.rows,
            sub_rows: out.sub_rows,
            sub: out.sub_rect,
        };
        menu.follow_pointer(
            Pointer {
                at,
                row: out.pointer_row,
                sub_row: out.sub_hovered,
                in_sub: matches!((at, out.sub_rect), (Some(at), Some(rect)) if rect.contains(at)),
            },
            now,
        );
        if menu.submenu_pending() {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(SUBMENU_HOVER_DELAY_SECS));
        }
        if let Some(index) = out.sub_clicked {
            let parent = menu.submenu.as_ref().map(|sub| sub.parent);
            if let Some(parent) = parent {
                self.run_actions_menu_entry(parent, Some(index), InputOrigin::Human);
            }
        } else if let Some(index) = out.clicked {
            if menu.entries[index].is_group() {
                menu.open_submenu(index, "mouse");
            } else {
                self.run_actions_menu_entry(index, None, InputOrigin::Human);
            }
        } else if out.dismissed {
            self.close_actions_menu("pointer outside");
        }
    }
}
