//! Which input the palette owns and the order it is applied in.

use super::*;

/// Where this delivery's commands go relative to the draw.
#[derive(Default)]
struct DrawOrder {
    /// The field took an edit this pass: a later command waits for it.
    field_dirty: bool,
    /// A command, an activation or an edit already waits for the draw, so
    /// everything after it waits too.
    deferring: bool,
    /// The pointer moved: a command after it waits for the hover.
    moved: bool,
}

/// Person input a palette session owns: keys, text, clipboard, IME and
/// pointer edges, moves and scrolling. Window, screenshot and accessibility
/// events stay where they are.
fn is_palette_input(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key { .. }
            | egui::Event::Text(_)
            | egui::Event::Paste(_)
            | egui::Event::Copy
            | egui::Event::Cut
            | egui::Event::Ime(_)
            | egui::Event::PointerMoved(_)
            | egui::Event::MouseMoved(_)
            | egui::Event::PointerButton { .. }
            | egui::Event::PointerGone
            | egui::Event::MouseWheel { .. }
            | egui::Event::Touch { .. }
    )
}

impl PlexiApp {
    /// Whether this session's palette is the surface that owns input: its
    /// opening is the focus stack's top, not merely open beneath a surface
    /// it handed focus to.
    pub(crate) fn palette_owns_input(&self) -> bool {
        self.command_palette_open()
            && self.focus_stack.top_opening().is_some_and(|top| {
                top.kind == crate::app::FocusKind::CommandPalette
                    && Some(top.id) == self.palette_input.opening
            })
    }

    /// Note, in `App::logic`, that this pass's input belongs to the open
    /// session, before a deferred activation can close it and hand the
    /// pass to whatever takes focus next.
    pub(crate) fn note_palette_input_owner(&mut self, ctx: &egui::Context) {
        self.palette_input.owned_pass = self.palette_owns_input().then(|| ctx.cumulative_pass_nr());
    }

    /// The palette's ordered input adapter, run once at the start of
    /// `App::ui`, before close-key rewriting, Quick Note preemption or any
    /// owner takes input (stint 1391). egui has already folded the delivery,
    /// so it saw both edges of every key and drives the results' scroll area
    /// natively; this reads egui's ordered `events` and gives the palette its
    /// share in arrival order:
    /// - while the palette owns input, host chords and picker keys resolve at
    ///   their own position (the close chord, Quick Note, the binding table
    ///   with overlay rules, then the picker's keys). The field is egui's own
    ///   text edit and reads its edits when it draws, so a command that
    ///   follows an edit (or a pointer activation) waits until the field and
    ///   rows have drawn this pass, then acts in order
    ///   (`finish_palette_draw`). An edit that follows such a command waits
    ///   for the next pass's field, ahead of that pass's own input;
    /// - a Cmd+P from a pane ends the old owner's share at its position. The
    ///   input before it finishes through the normal host and pane dispatch
    ///   of this pass; the session opens after that (`finish_palette_opening`)
    ///   and what followed the chord is its own;
    /// - once a session closes, the rest of its delivery is still its own, as
    ///   is the input of a pass whose logic closed it, and a press or phased
    ///   scroll it began stays its own until released or ended.
    ///
    /// What the palette takes leaves `events`, so no later reader (the
    /// binding table, a pane, a terminal) acts on it. Key releases stay, so
    /// the binding table retires the release claims of the chords it saw.
    /// A press the palette owns is recorded on the focus stack, which is what
    /// pane and tab readers of egui's folded pointer state check.
    pub(crate) fn route_palette_input(&mut self, ctx: &egui::Context) {
        let pass = ctx.cumulative_pass_nr();
        let logic_owned = self.palette_input.owned_pass.take() == Some(pass);
        self.palette_input.fed.clear();
        let stale = std::mem::take(&mut self.palette_input.after_draw);
        if !stale.is_empty() {
            log::info!(
                "palette: {} input event(s) waiting for a draw that never came were dropped",
                stale.len()
            );
        }
        self.palette_input.activation_at = None;
        self.palette_input.hover_at = None;
        let mut waiting = std::mem::take(&mut self.palette_input.waiting);
        if !waiting.is_empty() && !self.palette_owns_input() {
            log::info!(
                "palette: {} waiting field edit(s) expired with their session",
                waiting.len()
            );
            waiting.clear();
        }
        // A release lost to another window: egui holds no button and this
        // delivery releases none, so every gesture is over.
        if ctx.input(|i| {
            !i.pointer.any_down()
                && !i
                    .events
                    .iter()
                    .any(|e| matches!(e, egui::Event::PointerButton { pressed: false, .. }))
        }) {
            self.palette_input.held.clear();
            self.palette_input.pane_held.clear();
        }
        let owns = self.palette_owns_input();
        let continuing = !self.palette_input.held.is_empty() || self.palette_input.scrolling;
        if !owns && !logic_owned && !continuing {
            let opening = self.overlay_surface().is_none()
                && ctx.input(|i| i.events.iter().any(|e| self.palette_toggle_chord(e)));
            if !opening {
                let events = ctx.input(|i| i.events.clone());
                for event in &events {
                    self.note_pane_pointer(event);
                }
                return;
            }
        }
        let events = ctx.input_mut(|i| std::mem::take(&mut i.events));
        let mut kept = Vec::with_capacity(waiting.len() + events.len());
        let origin = self.input_origin();
        let events = waiting
            .into_iter()
            .chain(events.into_iter().map(|event| (event, origin)));
        let mut closed_session = logic_owned;
        let mut dropped = 0usize;
        // Whether the field has focus to edit with. egui's own begin-of-pass
        // handling (an Escape in this delivery) may have dropped focus the
        // field held last pass; the reconciler gives it back.
        let field_focused = ctx.memory(|m| {
            m.has_focus(palette_field_id()) || m.had_focus_last_frame(palette_field_id())
        });
        let mut order = DrawOrder::default();
        for (index, (event, origin)) in events.enumerate() {
            let release = matches!(event, egui::Event::Key { pressed: false, .. });
            // A gesture a pane took keeps its moves and release, whoever
            // owns input now.
            if self.pane_gesture_continues(&event) {
                self.note_pane_pointer(&event);
                kept.push(event);
                continue;
            }
            if self.palette_owns_input() {
                closed_session = true;
                self.note_palette_pointer(&event);
                if self.take_owned_palette_event(
                    ctx,
                    index,
                    &event,
                    origin,
                    field_focused,
                    &mut order,
                ) {
                    continue;
                }
                if release || !is_palette_input(&event) || is_field_input(&event) {
                    kept.push(event);
                }
                continue;
            }
            if self.palette_input.opener.is_some() {
                if release || !is_palette_input(&event) {
                    kept.push(event);
                } else if is_field_input(&event) {
                    self.palette_input.opening_tail.push((event, origin));
                } else {
                    self.note_palette_pointer(&event);
                }
                continue;
            }
            if closed_session || self.palette_pointer_continues(&event) {
                if release || !is_palette_input(&event) {
                    kept.push(event);
                } else {
                    self.note_palette_pointer(&event);
                    dropped += 1;
                }
                continue;
            }
            if self.overlay_surface().is_none() && self.palette_toggle_chord(&event) {
                log::info!("palette: opening chord at input {index} of its delivery");
                // Resolved here, so the chord's release claim is in place for
                // a key-up later in this delivery; it acts after the old
                // owner has finished what came before it.
                self.palette_input.opener =
                    Some(self.palette_host_actions(&event).unwrap_or_default());
                continue;
            }
            self.note_pane_pointer(&event);
            kept.push(event);
        }
        if dropped > 0 {
            log::info!("palette: {dropped} input event(s) after its session closed were its own");
        }
        if !ctx.input(|i| i.pointer.any_down()) {
            self.palette_input.held.clear();
            self.palette_input.pane_held.clear();
        }
        ctx.input_mut(|i| {
            let late = std::mem::replace(&mut i.events, kept);
            i.events.extend(late);
        });
    }

    /// One event while the palette owns input. Returns whether a host chord
    /// or the picker took it (a release nobody claimed stays for egui's
    /// other readers).
    fn route_owned_palette_event(
        &mut self,
        ctx: &egui::Context,
        index: usize,
        event: &egui::Event,
        origin: InputOrigin,
    ) -> bool {
        let close = self.key_bindings.close_pane;
        let quick_note = self.key_bindings.open_quick_note;
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = event
        {
            if *key == close.1 && modifiers.matches_logically(close.0) {
                self.claimed_host_key_releases.insert(close.1);
                self.close_command_palette();
                return true;
            }
            if *key == quick_note.1
                && crate::host::keys::modifiers_match_exact_for_os(
                    modifiers,
                    &quick_note.0,
                    cfg!(target_os = "macos"),
                )
                && self.is_quick_note_preemptable()
            {
                self.dismiss_preemptable_modal();
                self.open_quick_note_modal();
                self.sync_command_palette_focus();
                log::info!("quick_note: opened by preempting the palette at input {index}");
                return true;
            }
        }
        let command = picker_key(event, self.palette_input.composing);
        // Zoom In is a global binding. Cmd+Enter belongs to the picker
        // while this focus owner is active.
        if command == Some(PickerCommand::ShowActions) {
            self.claimed_host_key_releases.insert(egui::Key::Enter);
            self.apply_palette_command(PickerCommand::ShowActions);
            return true;
        }
        if let Some(actions) = self.palette_host_actions(event) {
            for action in actions {
                log::debug!("palette: input {index} -> host {action:?}");
                self.dispatch_input_action(action, ctx, origin);
            }
            // A chord that handed focus to another surface (the Attention
            // Queue, an approval) ends the session, and any Enter it froze.
            if self.command_palette_open() && !self.palette_owns_input() {
                log::info!(
                    "palette: handed off to {:?}; closing",
                    self.overlay_surface()
                );
                self.close_command_palette();
            }
            return true;
        }
        match command {
            Some(PickerCommand::Accept(action, _)) => {
                let input = self.capture_palette_activation(origin);
                self.apply_palette_command(PickerCommand::Accept(action, input));
                true
            }
            Some(command) => {
                log::debug!("palette: input {index} -> {command:?}");
                self.apply_palette_command(command);
                true
            }
            None => false,
        }
    }

    /// Whether the palette acts on this key press itself rather than leaving
    /// it to the field: its close chord, Quick Note, a host chord, or a
    /// picker key. Nothing is claimed by asking.
    fn palette_command_key(&self, event: &egui::Event) -> bool {
        let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = event
        else {
            return false;
        };
        let close = self.key_bindings.close_pane;
        let quick_note = self.key_bindings.open_quick_note;
        if *key == close.1 && modifiers.matches_logically(close.0) {
            return true;
        }
        if *key == quick_note.1
            && crate::host::keys::modifiers_match_exact_for_os(
                modifiers,
                &quick_note.0,
                cfg!(target_os = "macos"),
            )
            && self.is_quick_note_preemptable()
        {
            return true;
        }
        if picker_key::<crate::host::context::PaneCwd>(event, self.palette_input.composing)
            .is_some()
        {
            return true;
        }
        let mut single =
            crate::app::input_router::PlexiInput::synthetic(vec![event.clone()], *modifiers);
        let mut releases = self.claimed_host_key_releases.clone();
        crate::host::keys::poll_actions(
            &mut single,
            &self.binding_table,
            &mut releases,
            false,
            false,
            true,
            self.show_shortcuts,
        );
        single.is_empty()
    }

    /// After this pass's host and pane dispatch: apply a Cmd+P found in the
    /// delivery. The input that followed it waits for the new field.
    pub(crate) fn finish_palette_opening(&mut self, ctx: &egui::Context) {
        let Some(actions) = self.palette_input.opener.take() else {
            return;
        };
        let tail = std::mem::take(&mut self.palette_input.opening_tail);
        for action in actions {
            self.dispatch_host_action(action, ctx);
        }
        if self.palette_owns_input() {
            log::info!(
                "palette: opened; {} input event(s) after its chord wait for its field",
                tail.len()
            );
            self.palette_input.waiting = tail;
            ctx.request_repaint();
        } else if !tail.is_empty() {
            log::info!(
                "palette: the opening chord opened nothing; {} input event(s) after it dropped",
                tail.len()
            );
        }
    }

    /// One event while the palette owns input, in order. Returns whether the
    /// palette took it; what it leaves stays in `events` for egui (field
    /// edits, unclaimed key releases, accessibility requests).
    fn take_owned_palette_event(
        &mut self,
        ctx: &egui::Context,
        index: usize,
        event: &egui::Event,
        origin: InputOrigin,
        field_focused: bool,
        order: &mut DrawOrder,
    ) -> bool {
        match event {
            egui::Event::PointerButton {
                button: egui::PointerButton::Primary,
                pressed: false,
                ..
            }
            | egui::Event::AccessKitActionRequest(_) => {
                // The draw decides whether this activated a row or the scrim;
                // commands after it wait for that.
                self.palette_input
                    .activation_at
                    .get_or_insert((index, origin));
                order.deferring = true;
                // egui reads accessibility requests from `events`.
                return !matches!(event, egui::Event::AccessKitActionRequest(_));
            }
            egui::Event::PointerMoved(_) | egui::Event::MouseMoved(_) => {
                // A hover lands when the rows draw; a command after it waits.
                self.palette_input.hover_at = Some(index);
                order.moved = true;
                return true;
            }
            egui::Event::Key { pressed: false, .. } => {
                return self.palette_host_actions(event).is_some();
            }
            _ => {}
        }
        if self.palette_command_key(event) {
            if matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::ArrowUp | egui::Key::ArrowDown,
                    ..
                }
            ) {
                // The arrow moves the picker's selection; egui must not also
                // walk focus out of the field with it.
                ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            }
            if order.deferring || order.field_dirty || order.moved {
                order.deferring = true;
                self.palette_input
                    .after_draw
                    .push((index, event.clone(), origin));
            } else {
                self.route_owned_palette_event(ctx, index, event, origin);
            }
            return true;
        }
        if is_field_input(event) {
            if order.deferring || !field_focused {
                order.deferring = true;
                self.palette_input
                    .after_draw
                    .push((index, event.clone(), origin));
                return true;
            }
            self.note_palette_composition(event);
            order.field_dirty = true;
            self.palette_input.fed.push(event.clone());
            return false;
        }
        is_palette_input(event)
    }

    /// Follow the field's IME composition: preedit text means composing,
    /// a commit or the IME going away ends it.
    fn note_palette_composition(&mut self, event: &egui::Event) {
        if let egui::Event::Ime(ime) = event {
            self.palette_input.composing = match ime {
                egui::ImeEvent::Preedit(text) => !text.is_empty(),
                egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => false,
                egui::ImeEvent::Enabled => self.palette_input.composing,
            };
        }
    }

    /// After the field and rows drew this pass: publish the field's
    /// committed text, then act on what followed it in the delivery, in
    /// arrival order: commands, a row or scrim activation, a hover. An edit
    /// behind one of them waits for the next pass's field; a pointer action
    /// behind such an edit bound rows that edit replaces, so it is dropped.
    pub(super) fn finish_palette_draw(
        &mut self,
        ctx: &egui::Context,
        rows: crate::ui::picker::RowsResponse,
        dismissed: bool,
    ) {
        // The field has read its edits: no later reader may act on them.
        // Input before an opening Cmd+P stays the pane's.
        let fed = std::mem::take(&mut self.palette_input.fed);
        ctx.input_mut(|i| {
            for event in fed.iter().rev() {
                if let Some(at) = i.events.iter().rposition(|e| e == event) {
                    i.events.remove(at);
                }
            }
        });
        let after = std::mem::take(&mut self.palette_input.after_draw);
        let activation_at = self.palette_input.activation_at.take();
        let hover_at = self.palette_input.hover_at.take();
        if !self.palette_owns_input() {
            return;
        }
        let query = self
            .host
            .picker(PickerId::Palette)
            .map(|picker| picker.field_text().to_owned());
        if !self.palette_input.composing && query.as_deref() != Some(&self.palette_input.draft) {
            let draft = self.palette_input.draft.clone();
            log::debug!("palette: field committed {} char(s)", draft.chars().count());
            self.apply_palette_command(PickerCommand::QueryEdited(draft));
        }
        enum Step {
            Input(egui::Event, InputOrigin),
            Picker(PickerCommand<crate::host::context::PaneCwd>),
        }
        let mut steps: Vec<(usize, Step)> = after
            .into_iter()
            .map(|(index, event, origin)| (index, Step::Input(event, origin)))
            .collect();
        if let Some((at, origin)) = activation_at {
            if let Some((hit, opening, action)) = rows.action {
                steps.push((
                    at,
                    Step::Picker(PickerCommand::ClickAction(
                        hit,
                        opening,
                        action,
                        self.capture_palette_activation(origin),
                    )),
                ));
            } else if let Some(stop) = rows.stop {
                steps.push((at, Step::Picker(PickerCommand::SetStop(stop))));
            } else if let Some(hit) = rows.clicked {
                steps.push((
                    at,
                    Step::Picker(PickerCommand::Click(
                        hit,
                        self.capture_palette_activation(origin),
                    )),
                ));
            } else if dismissed {
                steps.push((at, Step::Picker(PickerCommand::Close)));
            }
        }
        if let (Some(at), Some(hit)) = (hover_at, rows.hovered) {
            steps.push((at, Step::Picker(PickerCommand::Hover(hit))));
        }
        steps.sort_by_key(|(index, _)| *index);
        let mut steps = steps.into_iter();
        let mut dropped = 0usize;
        while let Some((index, step)) = steps.next() {
            if !self.palette_owns_input() {
                dropped += 1 + steps.len();
                break;
            }
            match step {
                Step::Picker(command) => {
                    log::debug!("palette: input {index} -> {command:?} after the draw");
                    self.apply_palette_command(command);
                }
                Step::Input(event, origin) if self.palette_command_key(&event) => {
                    self.route_owned_palette_event(ctx, index, &event, origin);
                }
                Step::Input(event, origin) => {
                    self.palette_input.waiting.push((event, origin));
                    for (_, rest) in steps.by_ref() {
                        match rest {
                            Step::Input(event, origin) => {
                                self.palette_input.waiting.push((event, origin))
                            }
                            Step::Picker(_) => dropped += 1,
                        }
                    }
                    log::debug!(
                        "palette: {} input event(s) wait for the next field pass",
                        self.palette_input.waiting.len()
                    );
                    ctx.request_repaint();
                }
            }
        }
        if dropped > 0 {
            log::info!("palette: {dropped} input step(s) after the session's end were dropped");
        }
    }

    /// Whether the binding table reads `event` as the palette's own chord,
    /// by its matching rules (exact chords and their order).
    fn palette_toggle_chord(&self, event: &egui::Event) -> bool {
        let egui::Event::Key {
            pressed: true,
            modifiers,
            ..
        } = event
        else {
            return false;
        };
        let mut single =
            crate::app::input_router::PlexiInput::synthetic(vec![event.clone()], *modifiers);
        let mut releases = self.claimed_host_key_releases.clone();
        crate::host::keys::poll_actions(
            &mut single,
            &self.binding_table,
            &mut releases,
            false,
            false,
            true,
            self.show_shortcuts,
        )
        .iter()
        .any(|(_, action)| *action == crate::host::keys::Action::ToggleCommandPalette)
    }

    /// Whether `event` continues a gesture pressed before the palette owned
    /// input: its moves and release stay with the pane that took the press.
    fn pane_gesture_continues(&self, event: &egui::Event) -> bool {
        match event {
            egui::Event::PointerButton {
                button,
                pressed: false,
                ..
            } => self.palette_input.pane_held.contains(button),
            egui::Event::PointerMoved(_) | egui::Event::MouseMoved(_) => {
                !self.palette_input.pane_held.is_empty()
            }
            _ => false,
        }
    }

    fn note_pane_pointer(&mut self, event: &egui::Event) {
        if let egui::Event::PointerButton {
            button, pressed, ..
        } = event
        {
            let held = &mut self.palette_input.pane_held;
            if *pressed {
                if !held.contains(button) {
                    held.push(*button);
                }
            } else {
                held.retain(|b| b != button);
            }
        }
    }

    /// Whether `event` continues a press or phased scroll a session began.
    fn palette_pointer_continues(&self, event: &egui::Event) -> bool {
        match event {
            egui::Event::PointerButton { .. }
            | egui::Event::PointerMoved(_)
            | egui::Event::MouseMoved(_) => !self.palette_input.held.is_empty(),
            egui::Event::MouseWheel { .. } => self.palette_input.scrolling,
            _ => false,
        }
    }

    /// Track the pointer gestures a session owns; its presses are recorded
    /// on the focus stack.
    fn note_palette_pointer(&mut self, event: &egui::Event) {
        match event {
            egui::Event::PointerButton {
                button, pressed, ..
            } => {
                let held = &mut self.palette_input.held;
                if *pressed {
                    if !held.contains(button) {
                        held.push(*button);
                    }
                    self.focus_stack
                        .own_press(crate::app::FocusKind::CommandPalette);
                } else {
                    held.retain(|b| b != button);
                }
            }
            egui::Event::MouseWheel { phase, .. } => match phase {
                egui::TouchPhase::Start => self.palette_input.scrolling = true,
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    self.palette_input.scrolling = false;
                }
                egui::TouchPhase::Move => {}
            },
            _ => {}
        }
    }

    /// The host actions a key event triggers while the palette owns input,
    /// or `None` when no binding claims it. Releases of claimed host chords
    /// are claimed too.
    fn palette_host_actions(
        &mut self,
        event: &egui::Event,
    ) -> Option<Vec<crate::host::keys::Action>> {
        let egui::Event::Key { modifiers, .. } = event else {
            return None;
        };
        let mut single =
            crate::app::input_router::PlexiInput::synthetic(vec![event.clone()], *modifiers);
        let actions = crate::host::keys::poll_actions(
            &mut single,
            &self.binding_table,
            &mut self.claimed_host_key_releases,
            false,
            false,
            true,
            self.show_shortcuts,
        );
        single
            .is_empty()
            .then(|| actions.into_iter().map(|(_, action)| action).collect())
    }
}
