//! Keyboard handling, notice acknowledgement and dismissal.

use super::*;

impl PlexiApp {
    /// Called before host bindings and pane dispatch on every input frame.
    pub(crate) fn suppress_decision_key_repeats(&mut self, input: &mut PlexiInput) {
        input.suppress_held_keys(&mut self.attention_queue.held_decision_keys);
    }

    /// The OS can swallow a key-up while another app has focus.
    pub(crate) fn release_decision_keys_on_focus_loss(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(false))) {
            self.attention_queue.held_decision_keys.clear();
        }
    }

    pub(super) fn hold_decision_key_until_release(&mut self, key: Key) {
        // A press and release can arrive together. The overlay consumes both,
        // so there will be no later release to clear the hold in that case.
        if self.ctx.input(|input| input.key_down(key)) {
            self.attention_queue.held_decision_keys.insert(key);
        }
    }

    /// Acknowledge every open integrity record sharing the notice's resource,
    /// so a restart loop cannot leave duplicates behind.
    pub(super) fn acknowledge_notice(&mut self, notice_id: &str) {
        let notification = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == notice_id)
            .and_then(|b| match &b.source {
                QueueSource::Notification { notify_id, .. } => Some(notify_id.clone()),
                _ => None,
            });
        if let Some(notify_id) = notification {
            self.remove_notification(&notify_id);
            self.attention_queue
                .dismissed_ids
                .insert(notice_id.to_string());
            self.attention_queue.seen_notice_ids.remove(notice_id);
            log::info!("attention_queue: acknowledged notice {notice_id}");
            return;
        }
        let resource = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == notice_id)
            .and_then(|b| match &b.source {
                QueueSource::NeedsYou { request_id, .. } => Some(request_id.clone()),
                _ => None,
            })
            .and_then(|rid| {
                PermissionMonitor::for_profile(&crate::config::config_dir())
                    .ok()?
                    .host_records()
                    .open()
                    .into_iter()
                    .find(|r| r.id == rid)
                    .map(|r| r.resource)
            });
        let mut ids = vec![notice_id.to_string()];
        if let Some(resource) = resource {
            if let Ok(monitor) = PermissionMonitor::for_profile(&crate::config::config_dir()) {
                ids.extend(
                    monitor
                        .host_records()
                        .open()
                        .into_iter()
                        .filter(|r| r.kind == NeedsYouKind::Integrity && r.resource == resource)
                        .map(|r| r.id),
                );
            }
        }
        ids.sort();
        ids.dedup();
        for id in ids {
            if let Err(error) = self.refuse_from_desktop(&id, "notice acknowledge") {
                log::warn!("attention_queue: acknowledge {id} not persisted: {error}");
            }
            self.attention_queue.dismissed_ids.insert(id);
        }
        self.attention_queue.seen_notice_ids.remove(notice_id);
        log::info!("attention_queue: acknowledged notice {notice_id}");
    }

    fn remove_notification(&mut self, notify_id: &str) {
        self.pending_notifications
            .retain(|n| n.notify_id != notify_id);
        self.save_notifications();
    }

    /// Notices that were shown and are no longer on screen are acknowledged.
    pub(super) fn clear_seen_notices(&mut self) {
        if self.attention_queue.open {
            self.mark_notices_seen();
        }
        if self.attention_queue.seen_notice_ids.is_empty() {
            return;
        }
        let on_screen = self
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|o| o.ask_id.clone());
        let list_open = self.attention_queue.open;
        let stale: Vec<String> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| {
                b.category == QueueCategory::Notice
                    && self.attention_queue.seen_notice_ids.contains(&b.id)
                    && !list_open
                    && on_screen.as_deref() != Some(b.id.as_str())
            })
            .map(|b| b.id.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for id in &stale {
            self.acknowledge_notice(id);
        }
        self.attention_queue
            .items
            .retain(|b| !stale.contains(&b.id));
    }

    pub(super) fn mark_notices_seen(&mut self) {
        let ids: Vec<String> = self
            .attention_queue
            .items
            .iter()
            .filter(|b| b.category == QueueCategory::Notice)
            .map(|b| b.id.clone())
            .collect();
        self.attention_queue.seen_notice_ids.extend(ids);
    }

    /// Handle keyboard input when the Decision Overlay is open.
    /// Consumes all bare keys and `Esc` / `Cmd+Esc` / `Cmd+Alt+B`.
    pub(crate) fn handle_decision_overlay_input(
        &mut self,
        input: &mut PlexiInput,
    ) -> KeyDisposition {
        if self.attention_queue.decision_overlay.is_none() {
            return KeyDisposition::Passthrough;
        }
        if self.synthetic_input_frame {
            input.clear();
            log::info!("decision_overlay: rejected synthetic keyboard input");
            return KeyDisposition::Consumed;
        }

        // Plain Esc (and Cmd+Esc / Ctrl+Esc alias) closes the overlay leaving the ask queued.
        if input.consume_key(egui::Modifiers::NONE, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::Escape)
            || input.consume_key(egui::Modifiers::CTRL, Key::Escape)
        {
            log::info!("decision_overlay: closed via Esc (ask remains queued)");
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            self.sync_attention_queue();
            input.clear();
            return KeyDisposition::Consumed;
        }

        // Cmd+Alt+B inside the overlay defers and cycles to the next ask.
        let cmd_alt = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        let ctrl_alt = egui::Modifiers::CTRL | egui::Modifiers::ALT;
        if input.consume_key(cmd_alt, Key::B) || input.consume_key(ctrl_alt, Key::B) {
            self.summon_decision_overlay();
            input.clear();
            return KeyDisposition::Consumed;
        }

        if let Some(overlay) = self.attention_queue.decision_overlay.as_ref() {
            let editing_other = overlay
                .grouped
                .as_ref()
                .is_some_and(|group| group.current().1.other.is_some())
                && self
                    .ctx
                    .memory(|memory| memory.has_focus(egui::Id::new(OTHER_ANSWER_FIELD)));
            if editing_other {
                if input.consume_key(egui::Modifiers::NONE, Key::Enter) {
                    let option_idx = overlay.options.len() - 1;
                    self.hold_decision_key_until_release(Key::Enter);
                    self.request_decision_overlay_option(option_idx);
                    input.clear();
                }
                return KeyDisposition::Consumed;
            }
        }

        // Check non-repeating key presses for j/k, Enter, 1-9.
        let mut move_delta: i32 = 0;
        let mut pick_enter = false;
        let mut pick_digit: Option<usize> = None;
        let event_consent = self
            .attention_queue
            .decision_overlay
            .as_ref()
            .is_some_and(|overlay| matches!(overlay.source, QueueSource::EventConsent { .. }));

        for ev in input.events() {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = ev
            {
                if modifiers.command || modifiers.ctrl || modifiers.alt {
                    continue;
                }
                match key {
                    Key::Tab if event_consent => {
                        if let Some(overlay) = self.attention_queue.decision_overlay.as_mut() {
                            let len = overlay.options.len();
                            if len != 0 {
                                let step = if modifiers.shift { len - 1 } else { 1 };
                                overlay.selected_idx = (overlay.selected_idx + step) % len;
                            }
                        }
                    }
                    Key::J | Key::ArrowDown => {
                        move_delta = 1;
                    }
                    Key::K | Key::ArrowUp => {
                        move_delta = -1;
                    }
                    Key::Enter if !*repeat => {
                        self.hold_decision_key_until_release(*key);
                        pick_enter = true;
                    }
                    _ if !*repeat => {
                        if let Some(idx) = choice_index_for_key(*key) {
                            self.hold_decision_key_until_release(*key);
                            pick_digit = Some(idx);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(digit_idx) = pick_digit {
            let len = self
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|o| o.options.len())
                .unwrap_or(0);
            if digit_idx < len {
                self.request_decision_overlay_option(digit_idx);
            }
            input.clear();
            return KeyDisposition::Consumed;
        }

        if pick_enter {
            let idx = self
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|o| o.selected_idx)
                .unwrap_or(0);
            self.request_decision_overlay_option(idx);
            input.clear();
            return KeyDisposition::Consumed;
        }

        if move_delta != 0 {
            let bumped = if let Some(ref mut ov) = self.attention_queue.decision_overlay {
                let len = ov.options.len();
                if len == 0 {
                    false
                } else if move_delta > 0 {
                    if ov.selected_idx + 1 < len {
                        ov.selected_idx += 1;
                        false
                    } else {
                        true
                    }
                } else if ov.selected_idx > 0 {
                    ov.selected_idx -= 1;
                    false
                } else {
                    true
                }
            } else {
                false
            };
            if bumped {
                self.record_edge_bump(if move_delta > 0 {
                    crate::host::keys::Direction::Down
                } else {
                    crate::host::keys::Direction::Up
                });
            }
        }

        // Swallow all remaining bare keys and paste events while overlay is open.
        input.clear();
        KeyDisposition::Consumed
    }

    /// Handle keyboard input when the Attention Queue list (`Cmd+I`) is open.
    /// Bars never answer inline (`a`/`d` do nothing); `j`/`k` move selection,
    /// `Enter` opens the selected item,
    /// `x` dismisses non-ask bars and questions with nothing to pick.
    pub(crate) fn handle_attention_queue_list_input(
        &mut self,
        input: &mut PlexiInput,
    ) -> KeyDisposition {
        if !self.attention_queue.open {
            return KeyDisposition::Passthrough;
        }
        if input.consume_key(egui::Modifiers::NONE, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::Escape)
            || input.consume_key(egui::Modifiers::CTRL, Key::Escape)
            || input.consume_key(egui::Modifiers::COMMAND, Key::I)
            || input.consume_key(egui::Modifiers::CTRL, Key::I)
        {
            self.sync_attention_queue();
            self.attention_queue.open = false;
            self.sync_attention_queue_layer();
            self.sync_attention_queue();
            log::info!("attention_queue: closed list");
            input.clear();
            return KeyDisposition::Consumed;
        }

        let mut move_delta: i32 = 0;
        let mut press_enter = false;
        let mut press_x = false;

        for ev in input.events() {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = ev
            {
                if modifiers.command || modifiers.ctrl || modifiers.alt {
                    continue;
                }
                match key {
                    Key::J | Key::ArrowDown => move_delta = 1,
                    Key::K | Key::ArrowUp => move_delta = -1,
                    Key::Enter if !*repeat => press_enter = true,
                    Key::X if !*repeat => press_x = true,
                    _ => {}
                }
            }
        }

        if press_enter || press_x {
            if let Some(id) = self.attention_queue.selected_bar_id.clone() {
                if let Some(bar) = self.resolve_queue_bar(&id) {
                    if press_enter {
                        self.activate_attention_bar(&bar);
                    } else {
                        self.dismiss_queue_selection(&bar);
                    }
                }
            } else if press_enter {
                self.sync_attention_queue();
                if self.attention_queue.items.is_empty() {
                    self.attention_queue.open = false;
                    self.sync_attention_queue_layer();
                }
            }
        } else if move_delta != 0 {
            self.sync_attention_queue();
            let queue = &mut self.attention_queue;
            let selected_id = queue.selected_bar_id.as_deref();
            let position = queue
                .items
                .iter()
                .position(|bar| Some(bar.id.as_str()) == selected_id);
            let next = match position {
                None => queue.items.first(),
                Some(pos) if move_delta > 0 => queue.items.get(pos + 1),
                Some(pos) => pos.checked_sub(1).and_then(|prev| queue.items.get(prev)),
            };
            if let Some(bar) = next {
                queue.selected_bar_id = Some(bar.id.clone());
                queue.scroll_to_selected = true;
                queue.list_hint = None;
            } else {
                let direction = if move_delta > 0 {
                    crate::host::keys::Direction::Down
                } else {
                    crate::host::keys::Direction::Up
                };
                self.record_edge_bump(direction);
            }
        }

        // Unbound bare keys (including `a`, `d`, `1-9`) are swallowed and never answer or leak.
        input.clear();
        KeyDisposition::Consumed
    }

    /// Resolve an action against the current list, even if its last paint showed
    /// a different order or included a row that has since disappeared.
    pub(super) fn resolve_queue_bar(&mut self, bar_id: &str) -> Option<QueueBar> {
        self.sync_attention_queue();
        let bar = self
            .attention_queue
            .items
            .iter()
            .find(|b| b.id == bar_id)
            .cloned();
        self.attention_queue.list_hint = if bar.is_none() {
            log::info!("attention_queue: row action refused because id={bar_id} is gone");
            Some((MISSING_QUEUE_ROW_HINT.to_string(), Instant::now()))
        } else {
            None
        };
        bar
    }

    fn dismiss_queue_selection(&mut self, bar: &QueueBar) {
        if let QueueSource::NeedsYou {
            request_id,
            dismissible: true,
            ..
        } = &bar.source
        {
            let index = self.queue_row_index(&bar.id);
            if let Err(error) = self.dismiss_typed_question(request_id) {
                log::info!("attention: dismiss {request_id} not applied: {error}");
                self.attention_queue.list_hint = Some((error, Instant::now()));
                self.sync_attention_queue();
            } else {
                self.sync_attention_queue();
                self.select_row_after_dismiss(&bar.id, index);
            }
        } else if bar.category == QueueCategory::Ask {
            // `x` never dismisses an ask the person can decide (R37).
            self.record_edge_bump(crate::host::keys::Direction::Right);
        } else {
            self.dismiss_resolved_queue_bar(bar);
        }
    }

    /// Dismiss a non-ask bar by ID (`Failed`, `Result`, `Done`). Never dismisses an `Ask`.
    pub fn dismiss_queue_bar(&mut self, bar_id: &str) -> bool {
        self.resolve_queue_bar(bar_id)
            .is_some_and(|bar| self.dismiss_resolved_queue_bar(&bar))
    }

    fn dismiss_resolved_queue_bar(&mut self, bar: &QueueBar) -> bool {
        if bar.category == QueueCategory::Ask {
            return false;
        }
        let index = self.queue_row_index(&bar.id);
        self.attention_queue.dismissed_ids.insert(bar.id.clone());
        self.attention_queue
            .synthetic_items
            .retain(|b| b.id != bar.id);
        match &bar.source {
            QueueSource::Notification { notify_id, .. } => self.remove_notification(notify_id),
            QueueSource::NeedsYou { request_id, .. } => {
                match PermissionMonitor::for_profile(&crate::config::config_dir()) {
                    Ok(monitor) => {
                        if let Err(error) = monitor.dismiss_needs_you_at_desktop(request_id) {
                            log::info!("attention: dismiss {request_id} failed: {error:?}");
                        }
                    }
                    Err(error) => log::error!("attention: dismiss left item open: {error}"),
                }
            }
            // The outcome stays recorded for waits; `dismissed_ids` hides the item.
            QueueSource::ChildResult { .. }
            | QueueSource::AgentState { .. }
            | QueueSource::BrokerPending { .. }
            | QueueSource::EventConsent { .. }
            | QueueSource::RawWasmReview { .. }
            | QueueSource::CapabilityReview { .. }
            | QueueSource::Synthetic { .. } => {}
        }
        self.sync_attention_queue();
        self.select_row_after_dismiss(&bar.id, index);
        true
    }

    fn queue_row_index(&self, bar_id: &str) -> Option<usize> {
        self.attention_queue
            .items
            .iter()
            .position(|bar| bar.id == bar_id)
    }

    /// Both dismiss paths end here, after the queue has re-synced: select the
    /// row now at the dismissed row's `index`, else the one before it. An open
    /// list with nothing left closes.
    fn select_row_after_dismiss(&mut self, dismissed_id: &str, index: Option<usize>) {
        let items = &self.attention_queue.items;
        let next = index
            .and_then(|index| items.get(index).or_else(|| items.last()))
            .map(|bar| bar.id.clone());
        log::info!("attention_queue: dismissed id={dismissed_id} selected={next:?}");
        self.attention_queue.selected_bar_id = next;
        self.attention_queue.scroll_to_selected = true;
        if self.attention_queue.open && self.attention_queue.items.is_empty() {
            self.attention_queue.open = false;
            self.sync_attention_queue_layer();
            log::info!("attention_queue: closed emptied list");
        }
    }
}
