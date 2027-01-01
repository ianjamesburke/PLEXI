//! Handing this frame's keyboard input to the focused terminal.

use super::PlexiApp;
use crate::app::input_owner::InputOwner;

impl PlexiApp {
    /// End the key holds of every terminal that does not own the keyboard
    /// this frame (stint 1564). Such a terminal never receives the physical
    /// releases (window blurred, focus moved, an overlay took input), and a
    /// hidden pane (behind a zoom, in another context) never renders, so this
    /// runs from `App::logic` over all panes rather than from the view.
    pub(super) fn release_unowned_terminal_holds(&mut self, ctx: &egui::Context) {
        let owner = match self.input_owner(ctx) {
            InputOwner::Pane(pane_id) => Some(pane_id),
            _ => None,
        };
        for (pane_id, pane) in self.windows.iter_mut().flat_map(|w| w.panes.iter_mut()) {
            if Some(*pane_id) != owner {
                pane.backend.release_held_keys();
            }
        }
    }

    /// When a pane owns the keyboard, take this frame's input events out of
    /// `ctx` for its terminal, before any egui widget can consume them
    /// (stint 0387). `None` leaves `ctx` untouched: a dialog, or nobody, has
    /// the keyboard.
    pub(super) fn take_focused_terminal_input(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<crate::render::terminal_pane::TerminalInput> {
        let InputOwner::Pane(pane_id) = self.input_owner(ctx) else {
            return None;
        };
        let router = crate::app::input_router::PlexiInput::take_from(ctx);
        let (keyboard_events, modifiers) = router.into_events_and_modifiers();
        // Feature instrumentation (stint 0387): confirm the structural handoff
        // delivered Cmd+A (egui's built-in select-all, the bug's signature) to
        // the terminal rather than letting a widget swallow it. Targeted — only
        // fires on the select-all chord, never per keystroke.
        if keyboard_events.iter().any(|e| {
            matches!(
                e,
                egui::Event::Key { key: egui::Key::A, pressed: true, modifiers: m, .. }
                    if m.command
            )
        }) {
            log::info!(
                "terminal_input: routed Cmd+A (select-all) to focused terminal pane_id={pane_id} via ownership transfer"
            );
        }

        Some(crate::render::terminal_pane::TerminalInput {
            keyboard_events,
            modifiers,
        })
    }
}
