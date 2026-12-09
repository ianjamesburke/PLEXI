//! Single-authority input ownership (stint 0429).
//!
//! Host pane focus and egui widget focus used to be reconciled by five
//! independent per-widget conventions (overlay focus registry special cases,
//! assistant/text-editor "request when active" rules, the terminal steal's
//! egui-focus gate, `modal_open` threading, one-shot overlay focus guards).
//! This module replaces all of them: [`PlexiApp::input_owner`] derives one
//! owner per frame from host state, text widgets register their egui ids in
//! `crate::ui::focus`, and [`PlexiApp::reconcile_egui_focus`] makes egui
//! focus a pure projection of that owner after every frame.
//!
//! This module is the only place in the crate allowed to call egui's
//! `request_focus`/`surrender_focus` (enforced by clippy `disallowed_methods`).

use crate::app::{FocusKind, PlexiApp};
use plexi_host_model::model::PaneId;
use crate::ui::focus::{SurfaceKey, SurfaceRegistry};
use egui::Id;

/// Who owns keyboard input this frame. Derived, never stored — host state is
/// the single source of truth and this is a pure function of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InputOwner {
    /// The OS window is unfocused; no surface receives keys.
    OsUnfocused,
    /// A host overlay surface owns input.
    Overlay(OverlaySurface),
    /// The focused pane of the active window owns input.
    Pane(PaneId),
    /// No overlay is open and the active window has no focused pane (empty
    /// window, or the focused tile is not a pane). Nothing owns input.
    Nobody,
}

impl InputOwner {
    /// The registry key of the surfaces this owner holds, if it holds any.
    fn surface_key(self) -> Option<SurfaceKey> {
        match self {
            InputOwner::Overlay(surface) => Some(SurfaceKey::Overlay(surface)),
            InputOwner::Pane(pane_id) => Some(SurfaceKey::Pane(pane_id)),
            InputOwner::OsUnfocused | InputOwner::Nobody => None,
        }
    }
}

/// The overlay surfaces that can own input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum OverlaySurface {
    /// The top of the modal focus stack.
    Layer(FocusKind),
    /// Decision overlay (`What would you do here?`).
    DecisionOverlay,
    /// Attention queue list (`Cmd+I`).
    AttentionQueue,
    /// Tree atlas level (`ZoomLevel::TreeAtlas`).
    TreeAtlas,
}

/// Memory slot for the trap member that held focus at the end of last frame.
const FOCUS_TRAP_LAST_ID: &str = "plexi_focus_trap_last";
/// Memory slot set while a focus trap owns input, so the next frame's Tab is
/// taken from egui before its own traversal runs (stint 1514).
const FOCUS_TRAP_ACTIVE_ID: &str = "plexi_focus_trap_active";
/// Memory slot for this frame's Tab (`Some(shift)`), noted before an overlay
/// owner takes the input buffer (stint 1505).
const FOCUS_TRAP_TAB_NOW_ID: &str = "plexi_focus_trap_tab_now";

/// Note this frame's Tab press for the focus trap, at the start of the frame:
/// an overlay that takes the whole input buffer (unsaved changes) would
/// otherwise hide it from the reconciler. While a trap owns input, egui's own
/// Tab traversal is cancelled here, before any widget registers, so the
/// trap's order is the only Tab order (stint 1514).
pub(crate) fn note_tab_key(ctx: &egui::Context) {
    let tab = ctx.input(|i| i.key_pressed(egui::Key::Tab).then_some(i.modifiers.shift));
    let trap_active = ctx.data(|d| d.get_temp::<bool>(egui::Id::new(FOCUS_TRAP_ACTIVE_ID)));
    if tab.is_some() && trap_active == Some(true) {
        ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
    }
    ctx.data_mut(|d| match tab {
        Some(shift) => {
            d.insert_temp(egui::Id::new(FOCUS_TRAP_TAB_NOW_ID), shift);
        }
        None => d.remove::<bool>(egui::Id::new(FOCUS_TRAP_TAB_NOW_ID)),
    });
}

impl PlexiApp {
    /// The overlay surface that owns input, if any: the top of the modal
    /// focus stack or other host overlays. This is the single
    /// derivation behind [`Self::input_captured_by_overlay`] and
    /// [`Self::input_owner`] — never re-derive it elsewhere.
    pub(crate) fn overlay_surface(&self) -> Option<OverlaySurface> {
        // The focus stack's top is the one answer (stint 1391).
        match self.focus_stack.top() {
            Some(FocusKind::AttentionQueue) => {
                Some(if self.attention_queue.decision_overlay.is_some() {
                    OverlaySurface::DecisionOverlay
                } else {
                    OverlaySurface::AttentionQueue
                })
            }
            Some(kind) => Some(OverlaySurface::Layer(kind)),
            None => match self.zoom.level {
                crate::app::zoom::ZoomLevel::Columns => None,
                crate::app::zoom::ZoomLevel::TreeAtlas => Some(OverlaySurface::TreeAtlas),
            },
        }
    }

    /// A press in this pass's remaining input belongs to the surface on top
    /// of the focus stack, which keeps it until every button is up. (The
    /// palette records its own presses as it routes them.)
    pub(crate) fn note_pointer_press_owner(&mut self, ctx: &egui::Context) {
        let pressed = ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::PointerButton { pressed: true, .. }))
        });
        if pressed && self.focus_stack.press_owner().is_none() {
            if let Some(top) = self.focus_stack.top() {
                self.focus_stack.own_press(top);
            }
        }
    }

    /// Whether egui's hit test for this pass could already see the surface
    /// that owns the press: it uses the layout of the pass before. When it
    /// could not, pane widgets may have been hit and must not act.
    pub(crate) fn press_owner_was_drawn(&self, ctx: &egui::Context) -> bool {
        let pass = ctx.cumulative_pass_nr();
        self.focus_stack
            .press_owner()
            .is_none_or(|owner| pass > 0 && self.focus_stack.drawn_in(owner, pass - 1))
    }

    /// Derive this frame's input owner from host state. Precedence:
    /// OS window focus > overlay surfaces > the focused pane.
    ///
    /// The OS-focus gate applies to key *routing* (`dispatch_plugin_key_events`,
    /// the terminal steal): while another window owns the keyboard, no pane
    /// receives keys. It does not apply to egui-focus *projection* — see
    /// [`Self::host_input_owner`].
    pub(crate) fn input_owner(&self, ctx: &egui::Context) -> InputOwner {
        if !ctx.input(|i| i.viewport().focused.unwrap_or(true)) {
            return InputOwner::OsUnfocused;
        }
        self.host_input_owner()
    }

    /// The owner derived from host state alone, ignoring OS window focus.
    /// This is what the reconciler projects onto egui focus: blurring the
    /// window does not un-own a surface — egui receives no OS keyboard while
    /// blurred, and synthetic input injected by `plexi pane send`, drive-host,
    /// and the harness (which always arrives with the window blurred, since
    /// the CLI runs in another window) must still land in the owner's surface.
    pub(crate) fn host_input_owner(&self) -> InputOwner {
        if let Some(surface) = self.overlay_surface() {
            return InputOwner::Overlay(surface);
        }
        if let Some(parent) = self.conjoined_parent() {
            if self.conjoined_parent_focus == Some(parent) {
                return if self.pane_qualifies_for_input(parent) {
                    InputOwner::Pane(parent)
                } else {
                    InputOwner::Nobody
                };
            }
        }
        let win = &self.windows[self.active_window];
        if let Some(focused_tile) = win.focused_pane {
            // `focused_pane` can transiently point at a container after
            // egui_tiles simplification re-tabs a tree; resolve to the visible
            // pane inside it, the same healing `reconcile_stale_tiles` applies
            // to removed tiles.
            let pane_tile = match win.tree.tiles.get(focused_tile) {
                Some(egui_tiles::Tile::Pane(_)) => Some(focused_tile),
                Some(egui_tiles::Tile::Container(_)) => win.find_first_pane_in(focused_tile),
                None => None,
            };
            if let Some(pane_tile) = pane_tile {
                if let Some(egui_tiles::Tile::Pane(pane_id)) = win.tree.tiles.get(pane_tile) {
                    if self.pane_qualifies_for_input(*pane_id) {
                        return InputOwner::Pane(*pane_id);
                    }
                }
            }
        }
        InputOwner::Nobody
    }

    /// The pane painted at full opacity. OS blur does not dim it: ghost
    /// applies to the other panes only. An overlay still returns `None`, so
    /// every pane dims under a modal. Key routing stays on [`Self::input_owner`],
    /// which keeps the OS-focus gate.
    pub(crate) fn visual_owner_pane(&self) -> Option<PaneId> {
        match self.host_input_owner() {
            InputOwner::Pane(pane_id) => Some(pane_id),
            _ => None,
        }
    }

    /// Project the frame's input owner onto egui widget focus. Called exactly
    /// once, at the end of `update()`, after every overlay and pane has
    /// rendered and registered its text surfaces.
    ///
    /// Rules:
    /// - A focused surface registered (this frame or last) under a key other
    ///   than the owner's surrenders focus — stale focus cannot survive.
    /// - The owner's last claim this frame is granted.
    /// - Without a claim, the owner keeps whichever of its own surfaces holds
    ///   focus, else its default surface is granted.
    /// - A focused id that no registration knows about is left alone (egui's
    ///   native click-to-focus on transient widgets).
    /// - OS window focus is ignored: projection follows
    ///   [`Self::host_input_owner`], so a blurred window keeps its owner's
    ///   surface focused and CLI-injected text still lands.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn reconcile_egui_focus(&mut self, ctx: &egui::Context) {
        let owner = self.host_input_owner();
        let registry = crate::ui::focus::drain_text_surfaces(ctx);
        let previous = take_previous_surfaces(ctx);

        let owner_key = owner.surface_key();

        // A modal that traps focus keeps it on its own controls (stint 1493).
        // egui's Tab traversal walks every focusable widget in the frame, so
        // Tab past the modal's last control lands on chrome behind it; that is
        // turned back into the next (or previous) control here, in the one
        // focus authority, rather than in the modal.
        if let Some(trap) = owner_key.and_then(|key| registry.trap_for(key)) {
            // The trap order is the one Tab order (stint 1514): every Tab
            // steps from the member focused last frame (entering at the
            // first, safe member with none, stint 1505); egui's own
            // traversal was cancelled in `note_tab_key`.
            let last_id = egui::Id::new(FOCUS_TRAP_LAST_ID);
            let last: Option<egui::Id> = ctx.data(|d| d.get_temp(last_id));
            let noted: Option<bool> =
                ctx.data(|d| d.get_temp(egui::Id::new(FOCUS_TRAP_TAB_NOW_ID)));
            let tab = noted.or_else(|| {
                ctx.input(|i| i.key_pressed(egui::Key::Tab).then_some(i.modifiers.shift))
            });
            let focused = ctx.memory(|m| m.focused());
            match tab.and_then(|backwards| crate::ui::focus::trap_step(trap, last, backwards)) {
                Some(target) if focused != Some(target) => {
                    log::info!("input_owner: focus trap moved Tab to {target:?}");
                    ctx.memory_mut(|m| m.request_focus(target));
                }
                Some(_) => {}
                None => {
                    if let Some(id) = focused.filter(|id| !trap.contains(id)) {
                        log::info!("input_owner: focus trap surrendered {id:?}");
                        ctx.memory_mut(|m| m.surrender_focus(id));
                    }
                }
            }
            let now = ctx.memory(|m| m.focused()).filter(|id| trap.contains(id));
            ctx.data_mut(|d| {
                match now {
                    Some(id) => {
                        d.insert_temp(last_id, id);
                    }
                    None => d.remove::<egui::Id>(last_id),
                }
                d.insert_temp(egui::Id::new(FOCUS_TRAP_ACTIVE_ID), true);
            });
        } else {
            // No trap this frame: forget the last trapped position, so a
            // dialog that reopens enters at its first action.
            ctx.data_mut(|d| {
                d.remove::<egui::Id>(egui::Id::new(FOCUS_TRAP_LAST_ID));
                d.remove::<bool>(egui::Id::new(FOCUS_TRAP_ACTIVE_ID));
            });
        }

        // Surrender a focused surface that does not belong to the owner.
        // Last frame's registrations cover surfaces whose overlay/pane just
        // closed and therefore did not render (and register) this frame.
        if let Some(focused_id) = ctx.memory(|m| m.focused()) {
            let owned = owner_key.is_some_and(|key| registry.is_surface_of(key, focused_id));
            let known = registry.contains(focused_id)
                || previous.contains(focused_id);
            if known && !owned {
                log::info!(
                    "input_owner: surrendering egui focus {focused_id:?} — owner is {owner:?}"
                );
                ctx.memory_mut(|m| m.surrender_focus(focused_id));
            }
        }

        // Grant the owner its surface by the one grant rule, `grant_target`.
        if let Some(key) = owner_key {
            let current = ctx.memory(|m| m.focused());
            let owner_changed = ctx.data(|data| {
                data.get_temp::<InputOwner>(Id::new(PREVIOUS_OWNER_ID)) != Some(owner)
            });
            let target = grant_target(&registry, &previous, key, current, owner_changed)
                .filter(|target| !behind_trap(registry.trap_for(key), *target));
            if let Some(target) = target {
                if current != Some(target) {
                    log::debug!("input_owner: granting egui focus {target:?} to {owner:?}");
                    ctx.memory_mut(|m| m.request_focus(target));
                }
            }
        }

        // A focused terminal owns every key: egui's built-in focus traversal
        // (Tab → next widget, arrows → spatial nav, Escape → blur) must never
        // repurpose a keystroke the PTY is entitled to. Without this lock the
        // default `EventFilter` lets egui claim plain Tab, the arrow keys, and
        // Escape out from under the focused terminal (the stint 0505 regression:
        // TUIs stopped receiving `\x09`). The lock lives here, in the single
        // focus authority, rather than in the vendored widget — the terminal
        // never touches egui focus itself (stint 0429). `set_focus_lock_filter`
        // self-guards on the id actually holding focus, so this is a no-op for
        // every unfocused terminal.
        let mut locked_terminal = None;
        if let InputOwner::Pane(pane_id) = owner {
            if self
                .windows
                .iter()
                .find_map(|w| w.panes.get(&pane_id))
                .is_some_and(|pane| pane.as_terminal().is_some())
            {
                let terminal_id = egui_term::terminal_widget_id(pane_id);
                if ctx.memory(|m| m.focused()) == Some(terminal_id) {
                    ctx.memory_mut(|m| {
                        m.set_focus_lock_filter(
                            terminal_id,
                            egui::EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                            },
                        );
                    });
                    locked_terminal = Some(pane_id);
                }
            }
        }
        if self.terminal_traversal_lock != locked_terminal {
            if let Some(pane_id) = locked_terminal {
                log::info!(
                    "input_owner: locking traversal keys (tab/arrows/escape) to focused terminal pane_id={pane_id} — egui focus traversal will not steal them"
                );
            }
            self.terminal_traversal_lock = locked_terminal;
        }

        store_previous_surfaces(ctx, registry);
        store_previous_owner(ctx, owner);
    }
}

/// True when egui's focused widget is a text surface registered for
/// `pane_id` on the previous frame. Key dispatch runs before the render
/// pass, so the current frame's registry is still empty — the previous
/// frame's registrations are the freshest complete picture. Used by
/// `dispatch_plugin_key_events` to keep keystrokes with a focused declarative
/// `TextInput` instead of forwarding them to the plugin as raw key events
/// (stint 0456).
pub(crate) fn focused_pane_text_surface(ctx: &egui::Context, pane_id: PaneId) -> bool {
    let id = Id::new(PREVIOUS_SURFACES_ID);
    ctx.memory_mut(|memory| {
        let Some(focused) = memory.focused() else {
            return false;
        };
        memory
            .data
            .get_temp::<SurfaceRegistry>(id)
            .is_some_and(|registry| registry.is_text_surface_of(SurfaceKey::Pane(pane_id), focused))
    })
}

/// Memory slot for the pass in which a bare Escape left a pane's focused
/// declarative `TextInput` (stint 2033).
const TEXT_INPUT_ESCAPE_ID: &str = "plexi_text_input_escape";

/// Record that this pass's bare Escape left `pane_id`'s focused `TextInput`.
/// Key dispatch knows the pane but not the field; the field's render pass
/// pairs this with egui's `lost_focus` to find the field that was left.
pub(crate) fn note_text_input_escape(ctx: &egui::Context, pane_id: PaneId) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(Id::new((TEXT_INPUT_ESCAPE_ID, pane_id)), pass));
}

/// True when [`note_text_input_escape`] ran for `pane_id` in this pass.
pub(crate) fn text_input_escaped_this_pass(ctx: &egui::Context, pane_id: PaneId) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| d.get_temp::<u64>(Id::new((TEXT_INPUT_ESCAPE_ID, pane_id)))) == Some(pass)
}

/// True when the production pass can deliver queued IPC text to `pane_id`
/// (stint 0537). egui delivers `Event::Text` to the focused widget, so text is
/// deliverable when that widget is either a text surface registered for the
/// pane on the previous frame, or an id no registration knows about — a widget
/// managing its own raw egui focus, which the reconciler deliberately leaves
/// alone. An unknown id can only be attributed to the pane by history: it
/// counts only when the pane already owned input on the last reconciled
/// frame, otherwise a raw widget belonging to the previously focused pane
/// would swallow text meant for a target the host focused this frame. With no
/// focused widget at all (a pane created during hidden passes that has not
/// rendered its text surface yet), the text must keep waiting.
pub(crate) fn pane_receives_ipc_text(ctx: &egui::Context, pane_id: PaneId) -> bool {
    let surfaces_id = Id::new(PREVIOUS_SURFACES_ID);
    ctx.memory_mut(|memory| {
        let Some(focused) = memory.focused() else {
            return false;
        };
        let registry = memory.data.get_temp::<SurfaceRegistry>(surfaces_id);
        let registered = registry
            .as_ref()
            .is_some_and(|r| r.is_text_surface_of(SurfaceKey::Pane(pane_id), focused));
        let unknown = registry.as_ref().is_none_or(|r| !r.contains(focused));
        let owned_last_frame = memory
            .data
            .get_temp::<InputOwner>(Id::new(PREVIOUS_OWNER_ID))
            == Some(InputOwner::Pane(pane_id));
        registered || (unknown && owned_last_frame)
    })
}

pub(crate) fn focused_pane_action(ctx: &egui::Context, pane_id: PaneId) -> bool {
    let Some(focused) = ctx.memory(|memory| memory.focused()) else {
        return false;
    };
    take_previous_surfaces(ctx).actions.contains(&(SurfaceKey::Pane(pane_id), focused))
}

pub(crate) fn focused_pane_list_row(ctx: &egui::Context, pane_id: PaneId) -> bool {
    let Some(focused) = ctx.memory(|memory| memory.focused()) else {
        return false;
    };
    take_previous_surfaces(ctx).list_rows.contains(&(SurfaceKey::Pane(pane_id), focused))
}

pub(crate) fn previous_list_item_action_matches(
    ctx: &egui::Context,
    list: Id,
    mut matches: impl FnMut(Id) -> bool,
) -> bool {
    take_previous_surfaces(ctx)
        .list_item_actions
        .iter()
        .any(|&(owner, action)| owner == list && matches(action))
}

const PREVIOUS_SURFACES_ID: &str = "plexi_text_surfaces_previous_frame";
const PREVIOUS_OWNER_ID: &str = "plexi_input_owner_previous_frame";
const FRAME_INPUT_OWNER_ID: &str = "plexi_frame_input_owner";
const POINTER_ADMITTED_ID: &str = "plexi_pointer_admitted";

/// Publish the host input owner for the frame that is about to render.
/// egui widget focus is only reconciled at the end of the frame, so a pane
/// that just lost host focus can still `has_focus` its text widget while
/// `ui()` runs. Editors must consult this value before inserting keystrokes.
pub(crate) fn publish_frame_input_owner(ctx: &egui::Context, owner: InputOwner) {
    ctx.memory_mut(|memory| {
        memory
            .data
            .insert_temp(Id::new(FRAME_INPUT_OWNER_ID), owner);
    });
}

/// Publish whether panes and tab strips may act on this pass's pointer
/// buttons: false while a surface on the focus stack owns the press.
pub(crate) fn publish_pointer_admission(ctx: &egui::Context, admitted: bool) {
    ctx.memory_mut(|memory| {
        memory
            .data
            .insert_temp(Id::new(POINTER_ADMITTED_ID), admitted);
    });
}

/// This pass's published admission. Isolated widget renders that are not a
/// host frame publish nothing, and nothing owns their pointer.
pub(crate) fn pointer_admitted(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.data.get_temp::<bool>(Id::new(POINTER_ADMITTED_ID)))
        .unwrap_or(true)
}

/// A trapping modal shows and `id` is not one of its controls: the modal keeps
/// focus off the surfaces behind it (stint 2185).
fn behind_trap(trap: Option<&[Id]>, id: Id) -> bool {
    trap.is_some_and(|trap| !trap.contains(&id))
}

/// The one grant rule (stint 2136): the surface of `key`, the owner's key,
/// that holds egui focus. An explicit claim, else a default that appeared
/// this frame (a field revealed with `autofocus` takes focus from a focused
/// list row or button, so revealing an entry field and typing into it is one
/// keypress, stint 2033), else the owner's focused surface, else its default,
/// else its list default when that list just appeared, the owner changed or
/// nothing holds focus. `previous` is last frame's registry: a surface
/// registered later in this frame still counts as the owner's.
fn grant_target(
    registry: &SurfaceRegistry,
    previous: &SurfaceRegistry,
    key: SurfaceKey,
    current: Option<Id>,
    owner_changed: bool,
) -> Option<Id> {
    let appeared_default = registry
        .default_for(key)
        .filter(|id| previous.default_for(key) != Some(*id) && current != Some(*id));
    if let Some(id) = appeared_default {
        log::info!("input_owner: default text surface {id:?} appeared for {key:?}, granting focus");
    }
    registry.claim_for(key).or(appeared_default).or_else(|| {
        if current
            .is_some_and(|id| registry.is_surface_of(key, id) || previous.is_surface_of(key, id))
        {
            return current;
        }
        registry.default_for(key).or_else(|| {
            let list_appeared = !previous
                .list_defaults
                .iter()
                .any(|(owner, _)| *owner == key);
            if current.is_some() && !owner_changed && !list_appeared {
                return None;
            }
            registry
                .list_defaults
                .iter()
                .find_map(|(owner, id)| (*owner == key).then_some(*id))
        })
    })
}

/// Grant egui focus to a surface as it registers, by [`grant_target`], when
/// its key is this frame's published owner (stint 2084). egui's
/// `request_focus` takes effect immediately, so a surface registered before
/// its widget draws reads this frame's events. The reconciler still runs
/// and has the last word.
#[expect(clippy::disallowed_methods)]
pub(crate) fn grant_on_register(ctx: &egui::Context, key: SurfaceKey, id: Id) {
    ctx.memory_mut(|memory| {
        let owner = memory
            .data
            .get_temp::<InputOwner>(Id::new(FRAME_INPUT_OWNER_ID));
        let current = memory.focused();
        if owner.and_then(InputOwner::surface_key) != Some(key) || current == Some(id) {
            return;
        }
        let registry = |slot: &str| {
            memory
                .data
                .get_temp::<SurfaceRegistry>(Id::new(slot))
                .unwrap_or_default()
        };
        let this_frame = registry(crate::ui::focus::TEXT_SURFACE_REGISTRY_ID);
        let previous = registry(PREVIOUS_SURFACES_ID);
        let owner_changed = memory
            .data
            .get_temp::<InputOwner>(Id::new(PREVIOUS_OWNER_ID))
            != owner;
        // The modal may register its trap after this surface, so last frame's counts.
        let trap = this_frame.trap_for(key).or_else(|| previous.trap_for(key));
        if grant_target(&this_frame, &previous, key, current, owner_changed) == Some(id)
            && !behind_trap(trap, id)
        {
            log::info!("input_owner: granting egui focus {id:?} at registration to {key:?}");
            memory.request_focus(id);
        }
    });
}

/// `Some(true)` when this frame's published owner is `pane_id`, `Some(false)`
/// when another owner was published, `None` when nothing was published
/// (isolated widget renders that are not a host frame).
pub(crate) fn published_frame_owner_is_pane(ctx: &egui::Context, pane_id: PaneId) -> Option<bool> {
    published_frame_owner_holds(ctx, SurfaceKey::Pane(pane_id))
}

/// [`published_frame_owner_is_pane`] for any surface key: whether this
/// frame's published owner holds `key`'s surfaces.
pub(crate) fn published_frame_owner_holds(ctx: &egui::Context, key: SurfaceKey) -> Option<bool> {
    ctx.memory(|memory| {
        memory
            .data
            .get_temp::<InputOwner>(Id::new(FRAME_INPUT_OWNER_ID))
            .map(|owner| owner.surface_key() == Some(key))
    })
}

fn store_previous_owner(ctx: &egui::Context, owner: InputOwner) {
    ctx.memory_mut(|memory| {
        memory.data.insert_temp(Id::new(PREVIOUS_OWNER_ID), owner);
    });
}

fn take_previous_surfaces(ctx: &egui::Context) -> SurfaceRegistry {
    ctx.memory(|memory| memory.data.get_temp(Id::new(PREVIOUS_SURFACES_ID)).unwrap_or_default())
}

fn store_previous_surfaces(ctx: &egui::Context, registry: SurfaceRegistry) {
    let id = Id::new(PREVIOUS_SURFACES_ID);
    ctx.memory_mut(|memory| memory.data.insert_temp(id, registry));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 0456: the dispatch gate reads the previous frame's surface
    /// registrations (dispatch runs before render, when the current frame's
    /// registry is still empty) and answers true only for a focused id
    /// registered to that exact pane.
    #[test]
    #[allow(clippy::disallowed_methods)] // this module owns egui focus
    fn focused_pane_text_surface_matches_previous_frame_registrations() {
        let ctx = egui::Context::default();
        let field = Id::new("l1_field");
        let mut registry = SurfaceRegistry::default();
        registry.surfaces.push((SurfaceKey::Pane(7), field, false));
        store_previous_surfaces(&ctx, registry);

        // Nothing focused → gate off.
        assert!(!focused_pane_text_surface(&ctx, 7));

        ctx.memory_mut(|m| m.request_focus(field));
        assert!(
            focused_pane_text_surface(&ctx, 7),
            "focused id registered for pane 7 flips the gate on"
        );
        assert!(
            !focused_pane_text_surface(&ctx, 8),
            "another pane's lookup must not match pane 7's surface"
        );

        // A focused id no registration knows about (transient widget) → off.
        ctx.memory_mut(|m| m.request_focus(Id::new("unrelated")));
        assert!(!focused_pane_text_surface(&ctx, 7));
    }

    /// Stint 0537: IPC text is deliverable when the focused widget is the
    /// pane's registered surface OR an id the registry has never seen (a
    /// widget holding raw egui focus, which the reconciler leaves alone) —
    /// but a raw-focus id only counts for the pane that already owned input
    /// on the last reconciled frame. It must keep waiting when nothing is
    /// focused or when the focused id belongs to some other surface.
    #[test]
    #[allow(clippy::disallowed_methods)] // this module owns egui focus
    fn pane_receives_ipc_text_accepts_registered_and_raw_focus() {
        let ctx = egui::Context::default();
        let field = Id::new("pane_field");
        let mut registry = SurfaceRegistry::default();
        registry.surfaces.push((SurfaceKey::Pane(7), field, false));
        store_previous_surfaces(&ctx, registry);
        store_previous_owner(&ctx, InputOwner::Pane(7));

        // Nothing focused → the queued text must wait.
        assert!(!pane_receives_ipc_text(&ctx, 7));

        // Focused id registered for the pane → deliverable.
        ctx.memory_mut(|m| m.request_focus(field));
        assert!(pane_receives_ipc_text(&ctx, 7));

        // Same focused id, different pane → that pane must keep waiting.
        assert!(!pane_receives_ipc_text(&ctx, 8));

        // A raw-focus widget the registry has never seen → deliverable for
        // the pane that owned input last frame: the reconciler leaves
        // unknown ids alone, so this is that pane's own misbehaving widget
        // and egui will hand it the text.
        ctx.memory_mut(|m| m.request_focus(Id::new("raw_focus_widget")));
        assert!(pane_receives_ipc_text(&ctx, 7));

        // The same raw-focus id must NOT deliver text queued for a pane that
        // was host-focused only this frame — the widget belongs to the
        // previous owner and would swallow the other pane's text.
        assert!(!pane_receives_ipc_text(&ctx, 8));
        store_previous_owner(&ctx, InputOwner::Pane(8));
        assert!(pane_receives_ipc_text(&ctx, 8));
    }
}
