//! Explicit desktop keyboard ownership for the permission banner.
use super::input_router::PlexiInput;
use super::view_trait::KeyDisposition;
use super::{FocusKind, PlexiApp};
use crate::broker::consent::{
    consent_request_key, ConsentDecision, ConsentGuard, DecisionFailure, ARM_DELAY,
};
use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
use std::collections::HashSet;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct ApprovalKeyboard {
    pub id: Option<String>,
    /// Armed for the focused request; issues the evidence for its decision.
    pub(super) guard: ConsentGuard,
    pub confirm_always: bool,
    /// Last decision failure `(request_id, reason)` so the banner can display
    /// an explicit error message while keeping the ask open and actionable.
    pub last_error: Option<(String, crate::broker::consent::DecisionFailure)>,
    /// Decision keys remain owned after the deciding surface closes until their key-up.
    /// This stops OS auto-repeat from being delivered to the previously focused pane.
    held_decision_keys: HashSet<egui::Key>,
}

impl ApprovalKeyboard {
    fn focus(&mut self, id: String, now: Instant) {
        if self
            .last_error
            .as_ref()
            .is_some_and(|(err_id, _)| err_id != &id)
        {
            self.last_error = None;
        }
        self.guard.focus(consent_request_key(&id), now);
        self.id = Some(id);
        self.confirm_always = false;
    }

    fn leave_focus(&mut self) {
        self.id = None;
        self.guard.clear();
        self.confirm_always = false;
    }
    #[allow(dead_code)]
    pub fn remaining(&self, now: Instant) -> Duration {
        self.guard.remaining(now)
    }

    pub fn armed(&self, now: Instant) -> bool {
        self.id.is_some() && self.guard.input(now, false).armed
    }

    /// Evidence for one decision on the focused request.
    fn witness(
        &self,
        id: &str,
        choice: &str,
        refuses: bool,
        now: Instant,
        synthetic: bool,
    ) -> Result<crate::broker::consent::DecisionEvidence, crate::broker::consent::ConsentRefusal>
    {
        self.guard.witness(ConsentDecision {
            displayed: consent_request_key(id),
            target: id,
            choice,
            refuses,
            now,
            synthetic,
        })
    }
}

/// Needs-you kinds the keyboard controller can decide besides gate approvals.
pub(crate) fn is_keyboard_actionable(kind: crate::broker::gate::NeedsYouKind) -> bool {
    use crate::broker::gate::NeedsYouKind as K;
    matches!(
        kind,
        K::PermissionRequest | K::PermissionChange | K::PolicyChange | K::Question | K::BlockedRun
    )
}

/// The oldest open item the keyboard controller decides (ties broken by id).
pub(crate) fn keyboard_actionable(
    items: &[crate::broker::gate::NeedsYouRecord],
) -> Option<crate::broker::gate::NeedsYouRecord> {
    items
        .iter()
        .filter(|item| is_keyboard_actionable(item.kind))
        .min_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        })
        .cloned()
}

/// Digit keys `1`-`9` map to choice indexes `0..9`.
pub(crate) fn choice_index_for_key(key: egui::Key) -> Option<usize> {
    use egui::Key;
    [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ]
    .iter()
    .position(|k| *k == key)
}

impl PlexiApp {
    pub(crate) fn focus_approval(&mut self) {
        if self.synthetic_input_frame {
            return;
        }
        let Ok(monitor) = PermissionMonitor::for_profile(&crate::config::config_dir()) else {
            log::error!("approval: no permission monitor in this process");
            return;
        };
        if let Some(request) = monitor.host_records().pending().first() {
            self.approval_keyboard
                .focus(request.pending_request_id.clone(), Instant::now());
            self.focus_stack.open(
                FocusKind::ApprovalBanner,
                Some(request.pending_request_id.clone()),
            );
            log::info!("approval: focused id={}", request.pending_request_id);
            self.ctx.request_repaint_after(ARM_DELAY);
        } else if let Some(item) =
            keyboard_actionable(&crate::app::attention_queue::open_needs_you_items())
        {
            self.approval_keyboard
                .focus(item.id.clone(), Instant::now());
            self.focus_stack
                .open(FocusKind::ApprovalBanner, Some(item.id.clone()));
            log::info!(
                "approval: focused needs_you id={} kind={}",
                item.id,
                item.kind.as_str()
            );
            self.ctx.request_repaint_after(ARM_DELAY);
        } else if let Some(done_item) = crate::app::attention_queue::open_needs_you_items()
            .into_iter()
            .find(|item| item.kind == crate::broker::gate::NeedsYouKind::AgentDone)
        {
            self.approval_keyboard
                .focus(done_item.id.clone(), Instant::now());
            self.focus_stack
                .open(FocusKind::ApprovalBanner, Some(done_item.id.clone()));
            log::info!("approval: focused agent_done id={}", done_item.id);
            self.ctx.request_repaint_after(ARM_DELAY);
        }
    }

    /// A fresh key press before the focused request armed (stint 1735): the
    /// guard's own refusal is recorded so the press is answered, not
    /// swallowed. Escape and chords are not decisions.
    fn refuse_unarmed_press(&mut self, id: &str, owned: &PlexiInput, now: Instant) {
        let pressed = owned.events().iter().any(|event| {
            matches!(event,
                egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
                    if *key != egui::Key::Escape
                        && !(modifiers.command || modifiers.ctrl || modifiers.alt)
            )
        });
        if !pressed {
            return;
        }
        if let Err(refusal) = self.approval_keyboard.witness(
            id,
            "early press",
            false,
            now,
            self.synthetic_input_frame,
        ) {
            self.approval_keyboard.last_error = Some((id.to_string(), refusal.into()));
        }
    }

    pub(super) fn leave_approval(&mut self) {
        self.approval_keyboard.leave_focus();
        self.focus_stack.dismiss(FocusKind::ApprovalBanner);
    }

    /// Whether the stack's top is the banner's opening for the request the
    /// keyboard is focused on.
    pub(super) fn approval_banner_on_top(&self) -> bool {
        self.focus_stack.top_opening().is_some_and(|opening| {
            opening.kind == FocusKind::ApprovalBanner
                && opening.request.is_some()
                && opening.request == self.approval_keyboard.id
        })
    }

    /// Called before host bindings and pane dispatch on every input frame.
    pub(crate) fn suppress_approval_decision_repeats(&mut self, input: &mut PlexiInput) {
        input.suppress_held_keys(&mut self.approval_keyboard.held_decision_keys);
    }

    /// The OS can swallow a key-up while another app has focus.
    pub(super) fn release_decision_keys_on_focus_loss(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(false))) {
            self.approval_keyboard.held_decision_keys.clear();
        }
    }

    pub(super) fn hold_decision_key_until_release(&mut self, key: egui::Key) {
        // A press and release can arrive together. The overlay consumes both,
        // so there will be no later release to clear the hold in that case.
        if self.ctx.input(|input| input.key_down(key)) {
            self.approval_keyboard.held_decision_keys.insert(key);
        }
    }

    pub(crate) fn approval_handle_key(&mut self, input: &mut PlexiInput) -> KeyDisposition {
        self.approval_key_at(input, Instant::now())
    }

    fn approval_key_at(&mut self, input: &mut PlexiInput, now: Instant) -> KeyDisposition {
        let Some(id) = self.approval_keyboard.id.clone() else {
            return KeyDisposition::Passthrough;
        };
        // Own text and key edges even on the frame that returns focus to the pane.
        let globals = input.events().iter().filter(|event| matches!(event,
            egui::Event::Key { modifiers, .. } if modifiers.command || modifiers.ctrl || modifiers.alt
        )).cloned().collect();
        let owned = std::mem::replace(input, PlexiInput::synthetic(globals, input.modifiers()));
        if self.synthetic_input_frame {
            return KeyDisposition::Consumed;
        }
        let Ok(monitor) = PermissionMonitor::for_profile(&crate::config::config_dir()) else {
            log::error!("approval: no permission monitor in this process");
            return KeyDisposition::Passthrough;
        };
        let pending = monitor.host_records().pending_id(&id);
        if pending.is_none() {
            if let Some(record) = monitor
                .host_records()
                .question(&id)
                .filter(|r| r.resolution.is_none() && is_keyboard_actionable(r.kind))
            {
                self.needs_you_key_at(&record, &owned, now);
                return KeyDisposition::Consumed;
            }
            if let Some(done_record) = monitor.host_records().question(&id).filter(|r| {
                r.resolution.is_none() && r.kind == crate::broker::gate::NeedsYouKind::AgentDone
            }) {
                let key = owned.events().iter().find_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if *modifiers == egui::Modifiers::NONE => Some(*key),
                    _ => None,
                });
                match key {
                    Some(egui::Key::Escape) => {
                        self.leave_approval();
                    }
                    Some(egui::Key::Enter) => {
                        log::info!("approval: opening agent_done result id={id} via=keyboard");
                        self.open_agent_done_result(&done_record);
                        self.approval_keyboard
                            .held_decision_keys
                            .insert(egui::Key::Enter);
                        self.leave_approval();
                    }
                    Some(egui::Key::D) => {
                        if let Err(error) = monitor.dismiss_needs_you_at_desktop(&id) {
                            log::info!("approval: dismiss {id} failed: {error:?}");
                        }
                        self.approval_keyboard
                            .held_decision_keys
                            .insert(egui::Key::D);
                        self.leave_approval();
                    }
                    _ => {}
                }
                return KeyDisposition::Consumed;
            }
            self.leave_approval();
            return KeyDisposition::Consumed;
        }
        if !self.approval_keyboard.armed(now) {
            self.refuse_unarmed_press(&id, &owned, now);
            return KeyDisposition::Consumed;
        }
        // Exact modifiers and fresh presses only: held keys cannot become consent.
        let key = owned.events().iter().find_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if *modifiers == egui::Modifiers::NONE || *modifiers == egui::Modifiers::SHIFT => {
                Some((*key, *modifiers))
            }
            _ => None,
        });
        let choice = match key {
            Some((egui::Key::Escape, egui::Modifiers::NONE)) => {
                self.leave_approval();
                return KeyDisposition::Consumed;
            }
            Some((egui::Key::A, egui::Modifiers::SHIFT))
                if pending
                    .as_ref()
                    .is_some_and(|r| ApprovalChoice::DenyAlways.allowed_for(&r.owner)) =>
            {
                self.approval_keyboard.confirm_always = true;
                // Require a second deliberate press after another arm interval.
                self.approval_keyboard.guard.rearm(now);
                self.ctx.request_repaint_after(ARM_DELAY);
                None
            }
            Some((egui::Key::Enter, egui::Modifiers::NONE))
                if self.approval_keyboard.confirm_always =>
            {
                Some(ApprovalChoice::DenyAlways)
            }
            Some((egui::Key::A, egui::Modifiers::NONE))
                if !self.approval_keyboard.confirm_always =>
            {
                Some(ApprovalChoice::Once)
            }
            Some((egui::Key::S, egui::Modifiers::NONE))
                if !self.approval_keyboard.confirm_always
                    && pending.as_ref().is_some_and(|r| {
                        r.allow_tool && ApprovalChoice::AllowTool.allowed_for(&r.owner)
                    }) =>
            {
                Some(ApprovalChoice::AllowTool)
            }
            Some((egui::Key::D, egui::Modifiers::NONE))
                if !self.approval_keyboard.confirm_always =>
            {
                Some(ApprovalChoice::Deny)
            }
            _ => None,
        };
        if let Some(choice) = choice {
            if matches!(
                choice,
                ApprovalChoice::Once
                    | ApprovalChoice::AllowTool
                    | ApprovalChoice::Deny
                    | ApprovalChoice::DenyAlways
            ) {
                if let Some((key, _)) = key {
                    self.approval_keyboard.held_decision_keys.insert(key);
                }
            }
            let decided = self
                .approval_keyboard
                .witness(
                    &id,
                    &format!("{choice:?}"),
                    matches!(choice, ApprovalChoice::Deny | ApprovalChoice::DenyAlways),
                    now,
                    self.synthetic_input_frame,
                )
                .map_err(DecisionFailure::from)
                .and_then(|evidence| {
                    monitor
                        .decide_pending(&evidence, &id, choice)
                        .map_err(DecisionFailure::from)
                });
            match decided {
                Ok(()) => {
                    log::info!("approval: decided id={id} decision={choice:?} via=keyboard");
                    self.approval_keyboard.last_error = None;
                    self.leave_approval();
                }
                Err(error) => {
                    log::warn!("approval: decision failed id={id} via=keyboard: {error}");
                    self.approval_keyboard.last_error = Some((id, error));
                }
            }
        }
        KeyDisposition::Consumed
    }

    /// Keys for a focused permission request/change, question or blocked run.
    /// Same guards as gate approvals: armed focus, exact modifiers, fresh presses.
    fn needs_you_key_at(
        &mut self,
        record: &crate::broker::gate::NeedsYouRecord,
        owned: &PlexiInput,
        now: Instant,
    ) {
        use crate::broker::gate::NeedsYouKind as K;
        if !self.approval_keyboard.armed(now) {
            self.refuse_unarmed_press(&record.id, owned, now);
            return;
        }
        let Some(key) = owned.events().iter().find_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if *modifiers == egui::Modifiers::NONE => Some(*key),
            _ => None,
        }) else {
            return;
        };
        let id = record.id.as_str();
        let is_question = matches!(record.kind, K::Question | K::BlockedRun);
        let choices = record
            .details
            .as_ref()
            .map(|d| d.choices.as_slice())
            .unwrap_or(&[]);
        let outcome = match key {
            egui::Key::Escape => {
                self.leave_approval();
                return;
            }
            egui::Key::A if !is_question => self
                .approval_keyboard
                .witness(id, "approve", false, now, self.synthetic_input_frame)
                .map_err(DecisionFailure::from)
                .and_then(|evidence| {
                    self.approve_from_desktop(evidence, id, "approval keyboard")
                        .map_err(DecisionFailure::from)
                }),
            egui::Key::D if !is_question => self
                .refuse_from_desktop(id, "approval keyboard")
                .map_err(DecisionFailure::from),
            egui::Key::Enter if is_question && choices.is_empty() => {
                let hint = record.details.as_ref().and_then(|d| d.pane_id).or_else(|| {
                    record
                        .resource
                        .strip_prefix("pane:")
                        .and_then(|s| s.parse().ok())
                });
                let pane = self.record_source_pane(&record.actor, hint);
                if let Some((win, tile)) = pane.and_then(|p| self.find_pane_in_any_window(p)) {
                    self.active_window = win;
                    self.set_window_focused_pane(win, tile);
                    log::info!("approval: jumped to asking pane id={id} via=keyboard");
                }
                self.approval_keyboard.held_decision_keys.insert(key);
                self.leave_approval();
                return;
            }
            other if is_question => {
                match choice_index_for_key(other).and_then(|i| choices.get(i)) {
                    Some(answer) => self
                        .approval_keyboard
                        .witness(id, answer, false, now, self.synthetic_input_frame)
                        .map_err(DecisionFailure::from)
                        .and_then(|evidence| {
                            self.answer_from_desktop(evidence, id, answer, "approval keyboard")
                                .map_err(DecisionFailure::from)
                        }),
                    None => return,
                }
            }
            _ => return,
        };
        let decided = outcome.is_ok();
        log::info!(
            "approval: decided needs_you id={id} kind={} key={key:?} ok={decided} via=keyboard",
            record.kind.as_str()
        );
        self.approval_keyboard.held_decision_keys.insert(key);
        match outcome {
            Ok(()) => {
                self.approval_keyboard.last_error = None;
                self.leave_approval();
            }
            Err(error) => {
                self.approval_keyboard.last_error = Some((id.to_string(), error));
            }
        }
    }

    // The nonmodal banner is painted once, alongside the other desktop banners.
    pub(crate) fn approval_focus_draw(&mut self, _ctx: &egui::Context) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::HostHarness;

    fn pending(monitor: &PermissionMonitor, name: &str, root: &std::path::Path) -> String {
        monitor.allow_secret_folder_for_test(root, "ws");
        let result = crate::workspace::secrets::read_pane_secret(
            monitor,
            &crate::workspace::secrets::InMemoryKeychain::new(),
            &crate::workspace::secrets::SecretActor {
                kind: crate::broker::ActorType::Pane,
                id: crate::broker::principal::PanePrincipal::for_test(4)
                    .actor_id()
                    .to_owned(),
            },
            name,
            &crate::workspace::secrets::SecretScope::Workspace {
                id: "ws".into(),
                root: root.to_owned(),
            },
            root,
        )
        .unwrap();
        match result {
            crate::workspace::secrets::ReadResult::PermissionRequired { pending_id, .. } => {
                pending_id
            }
            _ => panic!("expected permission request"),
        }
    }
    fn input(key: egui::Key, modifiers: egui::Modifiers) -> PlexiInput {
        let ctx = egui::Context::default();
        ctx.input_mut(|i| {
            i.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            })
        });
        PlexiInput::take_from(&ctx)
    }
    #[test]
    fn approval_keyboard_arm_oldest_escape_and_pane_typing() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let first = pending(&monitor, "FIRST", root.path());
        let second = pending(&monitor, "SECOND", root.path());
        let now = Instant::now();
        assert_eq!(
            h.app
                .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now),
            KeyDisposition::Passthrough
        );
        assert_eq!(monitor.host_records().pending().len(), 2);
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&first));
        h.app.approval_keyboard.guard.set_since(now);
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY - Duration::from_millis(1),
        );
        assert_eq!(monitor.host_records().pending().len(), 2);
        // Stint 1735: the early press is refused by the guard, not swallowed.
        assert_eq!(
            h.app
                .approval_keyboard
                .last_error
                .as_ref()
                .map(|(id, error)| (id.as_str(), error.to_string())),
            Some((
                first.as_str(),
                "Wait a moment, then press again.".to_string()
            ))
        );
        h.app.approval_key_at(
            &mut input(egui::Key::Escape, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(h.app.approval_keyboard.id.is_none());
        assert!(monitor
            .host_records()
            .open()
            .iter()
            .any(|row| row.id == first));
        h.app.focus_approval();
        h.app.approval_keyboard.guard.set_since(now);
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(monitor.host_records().pending_id(&first).is_none());
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&second));
        h.app.approval_keyboard.guard.set_since(now);
        h.app.approval_key_at(
            &mut input(egui::Key::D, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(monitor.host_records().pending().is_empty());
    }
    #[test]
    fn approval_keyboard_rejects_synthetic_and_repeat_input() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = pending(&monitor, "SECRET", root.path());
        h.app.focus_approval();
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app.synthetic_input_frame = true;
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(monitor.host_records().pending_id(&id).is_some());
        h.app.synthetic_input_frame = false;
        let mut repeated = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        h.app.approval_key_at(&mut repeated, now);
        assert!(monitor.host_records().pending_id(&id).is_some());
        assert!(repeated.is_empty());
    }

    #[test]
    /// Stint 1498: pins existing behaviour (this passes on alpha too). The
    /// banner gives up its request the frame it loses the keyboard, so it can
    /// only come back through an explicit (real) focus, which re-arms it; an
    /// armed banner never decides on return.
    fn approval_keyboard_drops_its_request_when_it_loses_the_keyboard() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = pending(&monitor, "SECRET", root.path());
        h.app.focus_approval();
        h.run_frames(1);
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&id));
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app.focus_stack.dismiss(FocusKind::ApprovalBanner);
        h.run_frames(1);
        h.app.push_focus_layer(FocusKind::ApprovalBanner);
        assert!(h.app.approval_keyboard.id.is_none());
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(
            monitor.host_records().pending_id(&id).is_some(),
            "the banner decided the instant it regained the keyboard"
        );
    }

    #[test]
    fn approval_keyboard_always_requires_confirmation_and_rearms() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = pending(&monitor, "SECRET", root.path());
        h.app.focus_approval();
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::SHIFT), now);
        assert!(h.app.approval_keyboard.confirm_always);
        h.app
            .approval_key_at(&mut input(egui::Key::Enter, egui::Modifiers::NONE), now);
        assert!(monitor.host_records().pending_id(&id).is_some());
        h.app.approval_key_at(
            &mut input(egui::Key::Enter, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(monitor.host_records().pending_id(&id).is_none());
    }

    #[test]
    fn approval_decision_key_stays_owned_until_release() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let id = pending(&monitor, "SECRET", root.path());
        h.app.focus_approval();
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(monitor.host_records().pending_id(&id).is_none());

        let mut held_repeat = PlexiInput::synthetic(
            vec![
                egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("a".to_string()),
            ],
            egui::Modifiers::NONE,
        );
        h.app.suppress_approval_decision_repeats(&mut held_repeat);
        assert!(
            held_repeat.is_empty(),
            "held approval key must not reach the pane"
        );

        let mut release = PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        h.app.suppress_approval_decision_repeats(&mut release);
        assert!(release.is_empty(), "approval key-up remains host-owned");

        let mut next_key = input(egui::Key::A, egui::Modifiers::NONE);
        h.app.suppress_approval_decision_repeats(&mut next_key);
        assert!(
            !next_key.is_empty(),
            "input resumes after the decision key is released"
        );
    }

    #[test]
    fn human_started_agent_done_surfaces_persists_opens_result_and_survives_close() {
        let mut h = HostHarness::new();
        let root = h.workspace_root();
        h.app.set_context_root(root.clone(), None);
        let (pane_id, _) = h
            .app
            .spawn_agent_worker_pane(
                "researcher",
                "pi",
                "sleep 30",
                "Audit auth",
                None,
                false,
                None,
                None,
                None,
                None,
                false,
                None,
            )
            .unwrap();
        if let Some((wi, _)) = h.app.find_pane_in_any_window(pane_id) {
            if let Some(crate::host::pane::Pane::Terminal(t)) =
                h.app.windows[wi].panes.get_mut(&pane_id)
            {
                t.spawned_by = Some("human".to_string());
                t.agent_session_id = Some("sess-0962".to_string());
                t.initial_cwd = Some(root.clone());
            }
        }
        h.app.agent_attention.pending_os.clear();

        let done_reply = crate::testing::reply::expect("done");
        h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
            pane_id,
            result: Some("{\"answer\":\"42\"}".into()),
            summary: Some("Audit complete".into()),
            response_file: done_reply.clone(),
        });
        h.hidden_frame();

        let reply: serde_json::Value =
            serde_json::from_str(&crate::testing::reply::read_to_string(&done_reply).unwrap())
                .unwrap();
        assert_eq!(reply["ok"], true);
        let md_path = std::path::PathBuf::from(reply["result_path"].as_str().unwrap());
        let json_path = std::path::PathBuf::from(reply["json_path"].as_str().unwrap());
        assert!(md_path.exists(), "RESULT.md must be persisted on disk");
        assert!(json_path.exists(), "result.json must be persisted on disk");
        assert!(std::fs::read_to_string(&md_path)
            .unwrap()
            .contains("Audit complete"));

        // OS notification queued for human-started completed agent.
        h.app.agent_attention.reports.remove(&pane_id);
        h.app.report_agent_attention(
            pane_id,
            &plexi_protocol::AgentState::Completed,
            Some("Audit complete"),
        );
        assert!(
            h.app
                .agent_attention
                .pending_os
                .iter()
                .any(|(id, state, _)| {
                    id.number() == pane_id && *state == plexi_protocol::AgentState::Completed
                }),
            "human-started agent done must queue an OS notification"
        );

        // AgentDone NeedsYou item is open with "<agent> done: <summary>".
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let open = monitor.host_records().open();
        let done_item = open
            .iter()
            .find(|r| r.kind == crate::broker::gate::NeedsYouKind::AgentDone)
            .expect("human-started agent done must file a NeedsYouKind::AgentDone item");
        assert_eq!(done_item.summary, "researcher done: Audit complete");

        // Agent state remains Completed (not overridden to NeedsYou).
        let agent_input = h
            .app
            .agent_inputs()
            .into_iter()
            .find(|a| a.pane_id == pane_id)
            .unwrap();
        assert_eq!(agent_input.state, plexi_protocol::AgentState::Completed);

        // Keyboard-only flow: focus_approval (Cmd+Alt+P) -> Enter opens RESULT.md in text-editor split and settles item.
        let now = Instant::now();
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&done_item.id));
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app
            .approval_key_at(&mut input(egui::Key::Enter, egui::Modifiers::NONE), now);
        assert!(
            monitor
                .host_records()
                .open()
                .iter()
                .all(|r| r.id != done_item.id),
            "Enter must settle the AgentDone attention item"
        );
        assert!(
            h.app
                .windows
                .iter()
                .flat_map(|w| w.panes.values())
                .any(|p| matches!(p, crate::host::pane::Pane::View(app) if app.manifest_id == "text-editor")),
            "Enter must open RESULT.md in a text-editor viewer pane"
        );

        // Close the pane and verify `read_persisted_agent_result_in` still resolves by pane_id, session_id, role, and latest.
        h.app.close_pane_by_id(pane_id);
        for selector in [
            None,
            Some(pane_id.to_string()),
            Some("sess-0962".to_string()),
            Some("researcher".to_string()),
        ] {
            let (_, _, persisted) = crate::cli::agent::read_persisted_agent_result_in(
                selector.as_deref(),
                Some(&root),
                &crate::config::config_dir(),
            )
            .expect("persisted result must remain readable after pane close");
            assert_eq!(persisted["summary"], "Audit complete");
            assert_eq!(persisted["result"]["answer"], "42");
        }

        // Verify a child agent with a parent agent does NOT file a human AgentDone item.
        let (parent, _) = h
            .app
            .spawn_agent_worker_pane(
                "lead",
                "pi",
                "sleep 30",
                "Lead task",
                None,
                false,
                None,
                None,
                None,
                None,
                false,
                None,
            )
            .unwrap();
        let (child, _) = h
            .app
            .spawn_agent_worker_pane(
                "worker",
                "pi",
                "sleep 30",
                "Subtask",
                None,
                true,
                Some(parent),
                None,
                None,
                None,
                false,
                None,
            )
            .unwrap();
        let child_reply = crate::testing::reply::expect("child_done");
        h.inject_ipc(plexi_protocol::HostRequest::AgentDone {
            pane_id: child,
            result: Some("{\"sub\":1}".into()),
            summary: Some("Child done".into()),
            response_file: child_reply.clone(),
        });
        h.hidden_frame();
        assert!(
            monitor
                .host_records()
                .open()
                .iter()
                .all(|r| r.kind != crate::broker::gate::NeedsYouKind::AgentDone),
            "child agent with parent agent must not file a human AgentDone attention item"
        );
    }

    fn file_item(
        monitor: &PermissionMonitor,
        kind: crate::broker::gate::NeedsYouKind,
        tag: &str,
        choices: &[&str],
    ) -> String {
        monitor
            .file_needs_you_with_details(
                crate::broker::gate::NeedsYouFile {
                    kind,
                    actor: crate::broker::principal::RecordOwner::Pane(
                        crate::broker::principal::PanePrincipal::for_test(7),
                    ),
                    resource: format!("res-{tag}"),
                    summary: format!("summary {tag}"),
                    expires_at: None,
                    run_tag: Some(tag.to_string()),
                },
                Some(crate::broker::gate::NeedsYouDetails {
                    choices: choices.iter().map(|c| c.to_string()).collect(),
                    pane_id: Some(7),
                    ..Default::default()
                }),
            )
            .unwrap()
    }

    fn is_open(monitor: &PermissionMonitor, id: &str) -> bool {
        monitor.host_records().open().iter().any(|r| r.id == id)
    }

    #[test]
    fn keyboard_a_resolves_permission_request_and_change_after_arm() {
        use crate::broker::gate::NeedsYouKind as K;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let req = file_item(&monitor, K::PermissionRequest, "run-a", &[]);
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&req));
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now);
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY - Duration::from_millis(1),
        );
        assert!(
            is_open(&monitor, &req),
            "must not decide before the arm guard"
        );
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(!is_open(&monitor, &req));
        assert!(h
            .app
            .approval_keyboard
            .last_error
            .as_ref()
            .unwrap()
            .1
            .to_string()
            .contains("unknown"));
        h.app.leave_approval();

        let change = file_item(&monitor, K::PermissionChange, "run-b", &[]);
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&change));
        h.app.approval_keyboard.guard.set_since(now);
        h.app.approval_key_at(
            &mut input(egui::Key::D, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(!is_open(&monitor, &change));
    }

    /// Stint 1288: an experiment request is approved from the keyboard like a
    /// permission change, and a synthetic frame cannot approve it.
    #[test]
    fn keyboard_a_approves_policy_change_after_arm() {
        use crate::release::ReleaseFeature;
        let mut h = HostHarness::new();
        let dir = crate::config::config_dir();
        let monitor = PermissionMonitor::for_profile(&dir).unwrap();
        let crate::broker::gate::PolicyRequest::NeedsYou(id) = monitor.request_experiment(
            ReleaseFeature::Ledger,
            true,
            crate::broker::principal::RecordOwner::Host("pane-7".into()),
        ) else {
            panic!("enable must file a request");
        };
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&id));
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app.synthetic_input_frame = true;
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(is_open(&monitor, &id), "a synthetic frame cannot approve");
        h.app.synthetic_input_frame = false;
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(!is_open(&monitor, &id));
        assert!(crate::broker::host_policy::enabled(
            &dir,
            ReleaseFeature::Ledger
        ));
    }

    #[test]
    fn keyboard_digit_answers_question_and_blocked_run() {
        use crate::broker::gate::NeedsYouKind as K;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let now = Instant::now();
        let q = file_item(&monitor, K::Question, "run-q", &["Proceed", "Abort"]);
        h.app.focus_approval();
        assert_eq!(h.app.approval_keyboard.id.as_ref(), Some(&q));
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        // An out-of-range digit does nothing.
        h.app
            .approval_key_at(&mut input(egui::Key::Num3, egui::Modifiers::NONE), now);
        assert!(is_open(&monitor, &q));
        // `a` never answers a question.
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(is_open(&monitor, &q));
        h.app
            .approval_key_at(&mut input(egui::Key::Num2, egui::Modifiers::NONE), now);
        assert!(!is_open(&monitor, &q));
        assert_eq!(
            monitor
                .host_records()
                .question(&q)
                .unwrap()
                .answer
                .as_deref(),
            Some("Abort")
        );

        let blocked = file_item(&monitor, K::BlockedRun, "run-blocked", &["Retry"]);
        h.app.focus_approval();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app
            .approval_key_at(&mut input(egui::Key::Num1, egui::Modifiers::NONE), now);
        assert!(!is_open(&monitor, &blocked));
        assert_eq!(
            monitor
                .host_records()
                .question(&blocked)
                .unwrap()
                .answer
                .as_deref(),
            Some("Retry")
        );
    }

    #[test]
    fn keyboard_needs_you_rejects_synthetic_and_modified_keys() {
        use crate::broker::gate::NeedsYouKind as K;
        let mut h = HostHarness::new();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let req = file_item(&monitor, K::PermissionRequest, "run-s", &[]);
        h.app.focus_approval();
        let now = Instant::now();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        h.app.synthetic_input_frame = true;
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::NONE), now);
        assert!(is_open(&monitor, &req));
        h.app.synthetic_input_frame = false;
        h.app
            .approval_key_at(&mut input(egui::Key::A, egui::Modifiers::SHIFT), now);
        assert!(is_open(&monitor, &req));
    }

    #[test]
    fn approval_decision_failure_keeps_request_pending_and_surfaces_error() {
        let mut h = HostHarness::new();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let first = pending(&monitor, "FIRST", root.path());
        let _done = file_item(
            &monitor,
            crate::broker::gate::NeedsYouKind::AgentDone,
            "run-done",
            &[],
        );

        let now = Instant::now();
        h.app.focus_approval();
        h.app.approval_keyboard.guard.set_since(now - ARM_DELAY);
        assert_eq!(h.app.approval_keyboard.id.as_deref(), Some(first.as_str()));

        monitor.fail_audit(true);
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(
            monitor.host_records().pending_id(&first).is_some(),
            "failed approval decision must keep pending request open and not swap to another banner"
        );
        assert_eq!(
            h.app.approval_keyboard.id.as_deref(),
            Some(first.as_str()),
            "failed approval decision must keep focus on the actionable ask"
        );
        assert_eq!(
            h.app
                .approval_keyboard
                .last_error
                .as_ref()
                .map(|(id, msg)| (id.as_str(), msg.to_string())),
            Some((first.as_str(), "audit write failed".to_string()))
        );

        // Once the underlying error clears, pressing `a` again succeeds and clears last_error.
        monitor.fail_audit(false);
        h.app.approval_key_at(
            &mut input(egui::Key::A, egui::Modifiers::NONE),
            now + ARM_DELAY,
        );
        assert!(monitor.host_records().pending_id(&first).is_none());
        assert!(h.app.approval_keyboard.last_error.is_none());
        assert!(h.app.approval_keyboard.id.is_none());
    }
}
