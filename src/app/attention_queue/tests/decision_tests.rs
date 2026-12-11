use super::*;

// ── Stint 1174: synthetic ingress can never decide a broker request ─────

use crate::workspace::secrets::{
    InMemoryKeychain, ReadResult, SecretActor, SecretScope, SecretStore,
};

const PROTECTED_VALUE: &str = "protected-value";

/// A real broker pending request (`secret.get` from a pane) with its
/// Decision Overlay open. "Execution" is the protected read: it returns
/// the value only after a genuine grant.
pub(super) struct BrokerDecision {
    h: HostHarness,
    pane_id: u64,
    monitor: std::sync::Arc<PermissionMonitor>,
    store: InMemoryKeychain,
    actor: SecretActor,
    scope: SecretScope,
    root: tempfile::TempDir,
    /// The fixture folder's own approval, not the decision under test.
    folder_grant: String,
    pending_id: String,
}

impl BrokerDecision {
    /// Open and armed, so a refusal in a test can only come from the
    /// input being synthetic, never from how fast the test ran.
    fn new() -> Self {
        let mut f = Self::just_opened();
        f.h.app.arm_decision_overlay_for_test();
        f
    }

    /// The overlay the host raised on its own, inside the arm delay.
    fn just_opened() -> Self {
        Self::opened(true)
    }

    /// The overlay the person opened themselves with real input.
    fn person_opened() -> Self {
        Self::opened(false)
    }

    fn opened(host_raised: bool) -> Self {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let root = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let store = InMemoryKeychain::new();
        store.set("plexi:ws:CANARY", PROTECTED_VALUE).unwrap();
        let actor = SecretActor {
            // A named agent: a pane is offered no standing choices.
            kind: crate::broker::ActorType::Agent,
            id: "agent:decision-fixture".to_owned(),
        };
        let scope = SecretScope::Workspace {
            id: "ws".into(),
            root: root.path().to_owned(),
        };
        monitor.allow_secret_folder_for_test(root.path(), "ws");
        let folder_grant = monitor.grant_store().records()[0].grant_id.clone();
        let first = Self::read(&monitor, &store, &actor, &scope, root.path(), false);
        let ReadResult::PermissionRequired { pending_id, .. } = first else {
            panic!("expected a pending approval, got {first:?}");
        };
        h.app.sync_attention_queue();
        h.app.synthetic_input_frame = host_raised;
        assert!(h.app.open_decision_overlay_for_ask(&pending_id));
        h.app.synthetic_input_frame = false;
        h.run_frames(2);
        let overlay = h.app.attention_queue.decision_overlay.as_ref().unwrap();
        assert!(
            matches!(&overlay.source, QueueSource::BrokerPending { request_id } if *request_id == pending_id),
            "overlay is not bound to the broker pending request"
        );
        Self {
            h,
            pane_id,
            monitor,
            store,
            actor,
            scope,
            root,
            folder_grant,
            pending_id,
        }
    }

    /// The protected operation, retried exactly as the requester would.
    fn retry_read(&self) -> ReadResult {
        Self::read(
            &self.monitor,
            &self.store,
            &self.actor,
            &self.scope,
            self.root.path(),
            true,
        )
    }

    /// One protected read. A secret approval belongs to the call that
    /// filed it, so the first read and its retry share one call id.
    fn read(
        monitor: &PermissionMonitor,
        store: &InMemoryKeychain,
        actor: &SecretActor,
        scope: &SecretScope,
        root: &std::path::Path,
        claim: bool,
    ) -> ReadResult {
        use crate::broker::gate::AdmitRequest;
        crate::workspace::secrets::read_pane_secret_with(
            monitor,
            store,
            actor,
            crate::workspace::secrets::ReadTarget {
                name: "CANARY",
                scope,
                global_root: root,
            },
            None,
            |req| {
                let req = AdmitRequest {
                    call_id: "overlay-call",
                    ..req
                };
                Some(if claim {
                    monitor.admit_for_use_if(req, None, Some(&|| true))
                } else {
                    monitor.admit_for_use(req, None)
                })
            },
        )
        .unwrap()
        .unwrap()
        .result
    }

    /// Zero decision, zero grant, zero execution, overlay still open.
    fn assert_undecided(&self, origin: &str) {
        assert!(
            self.monitor
                .host_records()
                .pending_id(&self.pending_id)
                .is_some(),
            "{origin}: pending request was resolved"
        );
        assert!(
            self.monitor.approval_resolution(&self.pending_id).is_none(),
            "{origin}: a decision was recorded"
        );
        assert!(
            !self
                .monitor
                .host_records()
                .entries()
                .iter()
                .filter(|e| e.id != self.folder_grant)
                .any(|e| e.kind == "allow" || e.kind == "deny"),
            "{origin}: a grant or denial was minted"
        );
        assert!(
            self.h.app.attention_queue.answered_ask_ids.is_empty(),
            "{origin}: ask marked answered"
        );
        assert!(
            self.h.app.attention_queue.decision_overlay.is_some(),
            "{origin}: overlay closed"
        );
        let again = Self::read(
            &self.monitor,
            &self.store,
            &self.actor,
            &self.scope,
            self.root.path(),
            false,
        );
        assert!(
            matches!(again, ReadResult::PermissionRequired { .. }),
            "{origin}: the protected operation executed or changed state"
        );
    }

    /// Queue one batch exactly as `plexi pane send` / `pane key` / `pane click`
    /// do, run a frame through `raw_input_hook`, and prove the synthetic
    /// marker was delivered with the frame (no vacuous pass).
    fn inject_queued(&mut self, events: Vec<egui::Event>, origin: &str) {
        // Production routes call `pane_navigate` before queueing.
        assert!(
            self.h.app.pane_navigate(self.pane_id),
            "{origin}: pane could not be focused"
        );
        self.h
            .app
            .pending_pane_inputs
            .entry(self.pane_id)
            .or_default()
            .push(egui::RawInput {
                events,
                ..Default::default()
            });
        self.h.run_frames(1);
        assert!(
            !self.h.app.pending_pane_inputs.contains_key(&self.pane_id),
            "{origin}: batch not delivered"
        );
        assert!(
            self.h.app.synthetic_input_frame,
            "{origin}: delivered frame was not marked synthetic"
        );
        self.assert_undecided(origin);
    }

    fn option_button_center(&self, option_idx: usize) -> egui::Pos2 {
        let button = self
            .h
            .app
            .approval_buttons
            .iter()
            .filter(|b| b.pending_request_id == self.pending_id)
            .nth(option_idx)
            .expect("decision overlay option button");
        egui::pos2(
            (button.bounds[0] + button.bounds[2]) / 2.0,
            (button.bounds[1] + button.bounds[3]) / 2.0,
        )
    }

    pub(super) fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        let button = egui::PointerButton::Primary;
        let modifiers = egui::Modifiers::NONE;
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers,
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers,
            },
        ]
    }

    fn press_event(key: egui::Key) -> egui::Event {
        Self::key_edge(key, true)
    }

    fn key_edge(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// A keystroke as the OS delivers it: press then release.
    fn tap(key: egui::Key) -> Vec<egui::Event> {
        vec![Self::key_edge(key, true), Self::key_edge(key, false)]
    }

    /// Desktop frame releasing every decision key, so stages never leak held keys.
    fn release_keys(&mut self) {
        self.h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Enter,
            ]
            .into_iter()
            .map(|key| Self::key_edge(key, false))
            .collect(),
            ..Default::default()
        });
    }

    pub const BARRAGE_STAGES: usize = 8;

    /// Every production synthetic ingress, aimed at `option_idx` / its digit key.
    fn synthetic_barrage(&mut self, option_idx: usize, digit: egui::Key) {
        for stage in 0..Self::BARRAGE_STAGES {
            self.barrage_stage(stage, option_idx, digit);
        }
    }

    fn barrage_stage(&mut self, stage: usize, option_idx: usize, digit: egui::Key) {
        let center = self.option_button_center(option_idx);
        match stage {
            0 => {
                // pane key (view pane passthrough): queued Key batches. Text batches from
                // pane send carry no Key event and are held until a text surface has focus.
                self.inject_queued(Self::tap(digit), "pane key digit");
                self.inject_queued(Self::tap(egui::Key::Enter), "pane key enter");
            }
            1 => {
                // pane click on a builtin pane: queued pointer click on the button.
                self.inject_queued(Self::click_events(center), "pane click");
            }
            2 => {
                // pane drag pacing: one pointer batch per frame, press then release.
                let button = egui::PointerButton::Primary;
                let modifiers = egui::Modifiers::NONE;
                let frames = std::collections::VecDeque::from([
                    egui::RawInput {
                        events: vec![
                            egui::Event::PointerMoved(center),
                            egui::Event::PointerButton {
                                pos: center,
                                button,
                                pressed: true,
                                modifiers,
                            },
                        ],
                        ..Default::default()
                    },
                    egui::RawInput {
                        events: vec![egui::Event::PointerButton {
                            pos: center,
                            button,
                            pressed: false,
                            modifiers,
                        }],
                        ..Default::default()
                    },
                ]);
                self.h
                    .app
                    .pending_pane_pointer_frames
                    .insert(self.pane_id, frames);
                for _ in 0..2 {
                    // A pointer press can move focus to the pane under it; production
                    // re-focuses per request, so do the same before each paced frame.
                    assert!(
                        self.h.app.pane_navigate(self.pane_id),
                        "pane drag: pane could not be focused"
                    );
                    self.h.run_frames(1);
                    assert!(
                        self.h.app.synthetic_input_frame,
                        "pane drag frame not marked synthetic"
                    );
                    self.assert_undecided("pane drag");
                }
                assert!(
                    !self
                        .h
                        .app
                        .pending_pane_pointer_frames
                        .contains_key(&self.pane_id),
                    "drag schedule not drained"
                );
            }
            3 => {
                // host key IPC: serviced in one pass's `logic`, delivered by
                // the next pass's `raw_input_hook`.
                for key in [digit_str(option_idx), "enter".to_string()] {
                    let response = crate::testing::reply::expect(&format!("host-key-{key}"));
                    self.h.inject_ipc(plexi_protocol::HostRequest::HostKey {
                        key: key.clone(),
                        response_file: response.clone(),
                    });
                    self.h.run_frames(2);
                    let body = crate::testing::reply::read_to_string(&response)
                        .expect("host-key request was not handled");
                    assert!(
                        body.contains("\"ok\":true"),
                        "host-key {key} not accepted: {body}"
                    );
                    assert!(
                        self.h.app.synthetic_input_frame,
                        "host-key {key} frame not marked synthetic"
                    );
                    self.assert_undecided(&format!("host key {key}"));
                }
            }
            4 => {
                // pane key IPC to the terminal pane writes PTY bytes; it must not reach the overlay.
                let response = crate::testing::reply::expect("key-pane");
                self.h.inject_ipc(plexi_protocol::HostRequest::KeyPane {
                    pane_id: self.pane_id,
                    key: digit_str(option_idx),
                    response_file: Some(response.clone()),
                });
                self.h.run_frames(1);
                assert!(
                    crate::testing::reply::answered(&response),
                    "key-pane request was not handled"
                );
                self.assert_undecided("key-pane ipc");
            }
            5 => {
                // Mixed frame: a physical key beside injected input fails closed.
                self.h.inject_ipc(plexi_protocol::HostRequest::HostKey {
                    key: digit_str(option_idx),
                    response_file: crate::testing::reply::expect("mixed"),
                });
                // Serviced here; the next pass's hook delivers it beside the press.
                self.h.run_frames(1);
                self.h.frame(egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 800.0),
                    )),
                    events: Self::tap(digit),
                    ..Default::default()
                });
                assert!(self.h.app.synthetic_input_frame);
                self.assert_undecided("mixed synthetic and physical frame");
            }
            6 => {
                // egui rewrites `repeat` to `!first_press`: a key already down
                // from injected input is a held key when a desktop press arrives.
                self.inject_queued(vec![Self::press_event(digit)], "injected press left held");
                self.h.press_key(digit, egui::Modifiers::NONE);
                assert!(
                    !self.h.app.synthetic_input_frame,
                    "desktop frame was marked synthetic"
                );
                self.assert_undecided("desktop press of a key held by injected input");
            }
            7 => {
                // The decision entry point itself refuses while the frame is marked.
                self.h.app.synthetic_input_frame = true;
                self.h.app.request_decision_overlay_option(option_idx);
                self.h.app.synthetic_input_frame = false;
                self.assert_undecided("direct decision request");
            }
            _ => unreachable!("barrage stage"),
        }
        self.release_keys();
        self.assert_undecided("after release");
    }

    fn physical_key(&mut self, digit: egui::Key) {
        self.h.press_key(digit, egui::Modifiers::NONE);
        assert!(
            !self.h.app.synthetic_input_frame,
            "physical frame was marked synthetic"
        );
    }

    fn physical_click(&mut self, option_idx: usize) {
        let center = self.option_button_center(option_idx);
        self.h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: Self::click_events(center),
            ..Default::default()
        });
        assert!(
            !self.h.app.synthetic_input_frame,
            "physical click frame was marked synthetic"
        );
    }

    fn assert_decided(&self, choice: crate::broker::gate::ApprovalChoice) {
        use crate::broker::gate::ApprovalChoice;
        assert!(
            self.monitor
                .host_records()
                .pending_id(&self.pending_id)
                .is_none(),
            "genuine decision left the request pending"
        );
        assert_eq!(
            self.monitor.approval_resolution(&self.pending_id),
            Some(choice)
        );
        assert!(
            self.h.app.attention_queue.decision_overlay.is_none(),
            "overlay stayed open after decision"
        );
        assert_eq!(
            self.monitor
                .host_records()
                .audit()
                .iter()
                .filter(|fact| {
                    fact.call_id == "overlay-call" && matches!(fact.kind.as_str(), "grant" | "deny")
                })
                .count(),
            1,
            "exactly one decision reached the broker"
        );
        let entry_kind = self
            .monitor
            .host_records()
            .entries()
            .iter()
            .map(|e| e.kind.clone())
            .collect::<Vec<_>>();
        match choice {
            ApprovalChoice::Deny | ApprovalChoice::DenyAlways => {
                assert!(
                    !matches!(self.retry_read(), ReadResult::Value(_)),
                    "denied request executed"
                );
            }
            ApprovalChoice::Once
            | ApprovalChoice::Always
            | ApprovalChoice::Session
            | ApprovalChoice::AllowTool => {
                assert!(
                    matches!(self.retry_read(), ReadResult::Value(ref v) if v.as_str() == PROTECTED_VALUE),
                    "genuine allow did not permit the operation (entries: {entry_kind:?})"
                );
            }
        }
    }
}

#[test]
fn seeded_broker_decision_overlay_renders_for_visual_review() {
    let mut f = BrokerDecision::new();
    f.h.run_frames(3);
    assert_eq!(
        f.h.app.approval_buttons.len(),
        4,
        "overlay shows the four decision rows"
    );
    let path = std::env::temp_dir().join("plexi-1174-decision-overlay.png");
    f.h.render_png(&path)
        .expect("render seeded decision overlay");
    assert!(path.exists(), "overlay screenshot was not written");
    log::info!(
        "decision_overlay: seeded screenshot written to {}",
        path.display()
    );
    eprintln!("SCREENSHOT {}", path.display());
}

fn digit_str(option_idx: usize) -> String {
    (option_idx + 1).to_string()
}

fn assert_option(f: &BrokerDecision, option_idx: usize, key: &str) {
    let overlay = f.h.app.attention_queue.decision_overlay.as_ref().unwrap();
    assert_eq!(
        overlay.options[option_idx].key, key,
        "option order changed; digits would target the wrong choice"
    );
}

#[test]
fn armed_overlay_takes_a_physical_approval_at_once() {
    let mut f = BrokerDecision::new();
    f.physical_key(egui::Key::Num1);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
}

#[test]
fn person_opened_overlay_takes_the_first_physical_input() {
    let mut f = BrokerDecision::person_opened();
    f.physical_key(egui::Key::Num1);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
}

#[test]
fn synthetic_open_then_physical_pick_is_held_until_armed() {
    let mut f = BrokerDecision::just_opened();
    f.physical_key(egui::Key::Num1);
    f.assert_undecided("physical pick on a host-raised overlay inside the arm delay");
    f.release_keys();
    f.h.app.arm_decision_overlay_for_test();
    f.physical_key(egui::Key::Num1);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
}

#[test]
fn person_opened_overlay_still_refuses_a_synthetic_pick() {
    let mut f = BrokerDecision::person_opened();
    f.synthetic_barrage(0, egui::Key::Num1);
    f.assert_undecided("synthetic pick on a person-opened overlay");
}

#[test]
fn approval_inside_the_arm_delay_is_held_and_can_be_retried() {
    let mut f = BrokerDecision::just_opened();
    f.physical_key(egui::Key::Num2);
    f.assert_undecided("physical approval inside the arm delay");
    f.release_keys();
    f.h.app.arm_decision_overlay_for_test();
    f.physical_key(egui::Key::Num2);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Always);
}

#[test]
fn synthetic_ingress_cannot_allow_once_but_physical_key_can() {
    let mut f = BrokerDecision::new();
    assert_option(&f, 0, "allow_once");
    f.synthetic_barrage(0, egui::Key::Num1);
    f.physical_key(egui::Key::Num1);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
}

#[test]
fn synthetic_ingress_cannot_grant_always_but_physical_key_can() {
    let mut f = BrokerDecision::new();
    assert_option(&f, 1, "allow_always");
    f.synthetic_barrage(1, egui::Key::Num2);
    f.physical_key(egui::Key::Num2);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Always);
}

#[test]
fn synthetic_ingress_cannot_deny_but_physical_key_can() {
    let mut f = BrokerDecision::new();
    assert_option(&f, 2, "deny");
    f.synthetic_barrage(2, egui::Key::Num3);
    f.physical_key(egui::Key::Num3);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Deny);
}

#[test]
fn physical_enter_confirms_selected_option_after_synthetic_attempts() {
    let mut f = BrokerDecision::new();
    f.synthetic_barrage(0, egui::Key::Num1);
    f.physical_key(egui::Key::Enter);
    f.assert_decided(crate::broker::gate::ApprovalChoice::Once);
}

#[test]
fn synthetic_ingress_cannot_decide_but_physical_click_can_for_every_option() {
    use crate::broker::gate::ApprovalChoice;
    for (idx, key, digit, choice) in [
        (0, "allow_once", egui::Key::Num1, ApprovalChoice::Once),
        (1, "allow_always", egui::Key::Num2, ApprovalChoice::Always),
        (2, "deny", egui::Key::Num3, ApprovalChoice::Deny),
        (
            3,
            "deny_always",
            egui::Key::Num4,
            ApprovalChoice::DenyAlways,
        ),
    ] {
        let mut f = BrokerDecision::new();
        assert_option(&f, idx, key);
        f.synthetic_barrage(idx, digit);
        f.physical_click(idx);
        f.assert_decided(choice);
    }
}

impl BrokerDecision {
    /// The same protected read as a new call, after the first was decided.
    fn next_identical_read(&self) -> ReadResult {
        use crate::broker::gate::AdmitRequest;
        crate::workspace::secrets::read_pane_secret_with(
            &self.monitor,
            &self.store,
            &self.actor,
            crate::workspace::secrets::ReadTarget {
                name: "CANARY",
                scope: &self.scope,
                global_root: self.root.path(),
            },
            None,
            |req| {
                Some(self.monitor.admit_for_use(
                    AdmitRequest {
                        call_id: "next-call",
                        ..req
                    },
                    None,
                ))
            },
        )
        .unwrap()
        .unwrap()
        .result
    }
}

/// Stint 1950: the bell offers Always deny on a gate ask, as the deleted
/// Shift+A did. It stores a durable denial, so the next identical request
/// is refused without asking; a plain Deny asks again.
#[test]
fn always_deny_from_the_bell_refuses_the_next_identical_request() {
    use crate::broker::gate::ApprovalChoice;
    let mut f = BrokerDecision::new();
    assert_option(&f, 2, "deny");
    f.physical_key(egui::Key::Num3);
    f.assert_decided(ApprovalChoice::Deny);
    assert!(
        matches!(
            f.next_identical_read(),
            ReadResult::PermissionRequired { .. }
        ),
        "control: a plain Deny asks again"
    );

    let mut f = BrokerDecision::new();
    assert_option(&f, 3, "deny_always");
    f.physical_key(egui::Key::Num4);
    f.assert_decided(ApprovalChoice::DenyAlways);
    let open_before = f.monitor.host_records().pending().len();
    assert!(
        matches!(f.next_identical_read(), ReadResult::Denied),
        "Always deny refuses the next identical request"
    );
    assert_eq!(
        f.monitor.host_records().pending().len(),
        open_before,
        "nothing asks again"
    );
}

fn report_attention(h: &mut HostHarness, pane_id: u64) {
    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id,
        state: plexi_protocol::AgentState::NeedsYou,
        agent: "test-agent".into(),
        detail: Some("Which branch should I use?".into()),
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    h.app.sync_attention_queue();
}

fn report_failure_state(h: &mut HostHarness, pane_id: u64, state: plexi_protocol::AgentState) {
    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id,
        state,
        agent: "test-agent".into(),
        detail: None,
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    h.app.sync_attention_queue();
}

#[test]
fn failed_activation_dismisses_and_rearms_after_recovery() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
    let id = format!("agent-failed-{pane_id}");
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|b| b.id == id)
        .unwrap()
        .clone();
    let count = h.app.attention_queue.items.len();
    assert_eq!(
        h.app.activate_attention_bar(&bar),
        AttentionDestination::SourcePane(pane_id)
    );
    assert!(!h.app.attention_queue.items.iter().any(|b| b.id == id));
    assert_eq!(h.app.attention_queue.items.len(), count - 1);
    report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
    assert!(!h.app.attention_queue.items.iter().any(|b| b.id == id));
    report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Working);
    report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
    assert!(h.app.attention_queue.items.iter().any(|b| b.id == id));
}

#[test]
fn failed_bar_rearms_when_reports_arrive_before_queue_sync() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    report_failure_state(&mut h, pane_id, plexi_protocol::AgentState::Failed);
    let id = format!("agent-failed-{pane_id}");
    assert!(h.app.dismiss_queue_bar(&id));
    for state in [
        plexi_protocol::AgentState::Working,
        plexi_protocol::AgentState::Failed,
    ] {
        h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
            pane_id,
            state,
            agent: "test-agent".into(),
            detail: None,
            session_id: None,
            event: None,
            blocked_reason: None,
            hook: None,
        });
    }
    h.hidden_frame();
    h.app.sync_attention_queue();
    assert!(h.app.attention_queue.items.iter().any(|b| b.id == id));
}

#[test]
fn observed_agent_ask_only_navigates_to_its_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    report_attention(&mut h, pane_id);
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.pane_id == pane_id && bar.category == QueueCategory::Ask)
        .expect("observed agent request must remain visible")
        .clone();
    assert!(
        bar.options.is_empty(),
        "an observed prompt cannot receive a Plexi verdict"
    );
    assert_eq!(
        h.app.resolve_attention_destination(&bar),
        AttentionDestination::SourcePane(pane_id)
    );
    let mut prior = bar.clone();
    prior.options = default_ask_options();
    h.app.attention_queue.decision_overlay = Some(DecisionOverlayState::from_bar(&prior));
    h.app.sync_attention_queue_layer();
    assert!(h.app.open_decision_overlay_for_ask(&bar.id));
    assert!(
        h.app.attention_queue.decision_overlay.is_none(),
        "navigation must close the previous decision"
    );
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    assert!(monitor
        .host_records()
        .question(&bar.id)
        .unwrap()
        .resolution
        .is_none());
}

#[test]
fn blocked_run_without_choices_opens_pane_without_resolving_record() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id,
        state: plexi_protocol::AgentState::Blocked,
        agent: "codex".into(),
        detail: Some("Waiting for approval".into()),
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    h.app.sync_attention_queue();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let item = monitor
        .host_records()
        .open()
        .into_iter()
        .find(|item| item.kind == NeedsYouKind::BlockedRun)
        .unwrap();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == item.id)
        .unwrap()
        .clone();
    assert_eq!(
        h.app
            .attention_queue
            .items
            .iter()
            .filter(|bar| bar.pane_id == pane_id)
            .count(),
        1
    );
    assert!(bar.options.is_empty());
    assert_eq!(
        h.app.resolve_attention_destination(&bar),
        AttentionDestination::SourcePane(pane_id)
    );
    let other_pane = h.add_focused_terminal();
    assert_eq!(h.app.active_focused_pane_id(), Some(other_pane));
    h.frame(crate::app::key_str_to_egui_raw_input("cmd+i").unwrap());
    h.frame(crate::app::key_str_to_egui_raw_input("enter").unwrap());
    assert_eq!(h.app.active_focused_pane_id(), Some(pane_id));
    assert!(h.app.attention_queue.decision_overlay.is_none());
    assert!(monitor
        .host_records()
        .question(&item.id)
        .unwrap()
        .resolution
        .is_none());
}

#[test]
fn distinct_agent_requests_in_same_pane_are_not_coalesced() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    report_attention(&mut h, pane_id);
    h.inject_ipc(plexi_protocol::HostRequest::SetAgentState {
        pane_id,
        state: plexi_protocol::AgentState::NeedsYou,
        agent: "test-agent".into(),
        detail: Some("Which test should I run?".into()),
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
    h.hidden_frame();
    h.app.sync_attention_queue();
    let asks: Vec<_> = h
        .app
        .attention_queue
        .items
        .iter()
        .filter(|bar| bar.pane_id == pane_id && bar.category == QueueCategory::Ask)
        .collect();
    assert_eq!(asks.len(), 2, "distinct requests must remain visible");
    assert_ne!(asks[0].id, asks[1].id);
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    for ask in &asks {
        assert_eq!(
            monitor
                .host_records()
                .run(&ask.id)
                .and_then(|c| c.needs_you_id),
            Some(ask.id.clone()),
            "each request must keep its own continuation"
        );
    }
    monitor
        .resolve_needs_you_from(
            &asks[0].id,
            false,
            crate::broker::gate::ResolveSurface::Desktop,
        )
        .unwrap();
    assert!(monitor
        .host_records()
        .question(&asks[1].id)
        .unwrap()
        .resolution
        .is_none());
    assert_eq!(
        monitor.host_records().run(&asks[1].id).unwrap().state,
        crate::broker::gate::ContinuationState::WaitingUser
    );
}

#[test]
fn permission_with_unknown_outcome_does_not_report_success() {
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = monitor
        .file_needs_you_with_details(
            NeedsYouFile {
                kind: NeedsYouKind::PermissionRequest,
                actor: crate::broker::principal::RecordOwner::Host("test-agent".into()),
                resource: "test-tool".into(),
                summary: "Allow test tool?".into(),
                expires_at: None,
                run_tag: None,
            },
            None,
        )
        .unwrap();
    // No workspace or run is available to receive the grant.
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask(&id));
    h.app.arm_decision_overlay_for_test();
    assert!(!h.app.pick_decision_overlay_option(0));
    assert_eq!(
        h.app
            .attention_queue
            .decision_overlay
            .as_ref()
            .unwrap()
            .ask_id,
        id
    );
    assert!(h
        .app
        .attention_queue
        .decision_error
        .as_ref()
        .unwrap()
        .1
        .to_string()
        .contains("unknown"));
}

#[test]
fn ended_notification_source_has_no_action_choices() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "ended".into(),
            sender_pane_id: pane_id,
            title: "Approval".into(),
            tombstoned: true,
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    let item = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|item| item.id == "notify-ended")
        .unwrap();
    assert!(
        item.options.is_empty(),
        "ended sources cannot receive actions"
    );
}

#[test]
fn failed_notification_response_is_not_reported_as_delivered() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "broken-response".into(),
            sender_pane_id: pane_id,
            title: "Choice".into(),
            response_file: Some("/dev/null/not-a-response".into()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h
        .app
        .open_decision_overlay_for_ask("notify-broken-response"));
    assert!(!h.app.pick_decision_overlay_option(0));
    assert!(h
        .app
        .pending_notifications
        .iter()
        .any(|n| n.notify_id == "broken-response" && n.delivery_unknown));
    assert!(h.app.attention_queue.decision_error.is_some());
}

#[test]
fn notification_without_live_receiver_is_not_delivered() {
    let mut h = HostHarness::new();
    let terminal = h.add_focused_terminal();
    for pane_id in [terminal, u64::MAX] {
        assert_eq!(
            h.app.deliver_notify_action(
                pane_id,
                "dead".into(),
                "Continue".into(),
                Some("go".into()),
                None,
                None
            ),
            crate::app::notifications::NotifyDelivery::Unavailable,
            "a terminal or missing pane cannot receive a plugin event"
        );
    }
}

#[test]
fn builtin_without_notify_event_handler_is_not_a_receiver() {
    let mut h = HostHarness::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    std::fs::write(&path, "note").unwrap();
    h.app.open_builtin_view_pane(
        Box::new(crate::app::text_editor_view::TextEditorView::new_for_test_note(path)),
        crate::app::permissions::PluginPermissions::builtin(),
        dir.path().to_path_buf(),
        None,
        Some("split_h"),
        None,
    );
    let pane_id = h.state().open_panes[0];
    assert_eq!(
        h.app.deliver_notify_action(
            pane_id,
            "builtin".into(),
            "Continue".into(),
            None,
            None,
            None
        ),
        crate::app::notifications::NotifyDelivery::Unavailable
    );
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "builtin".into(),
            sender_pane_id: pane_id,
            title: "Choice".into(),
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == "notify-builtin")
        .unwrap()
        .options
        .is_empty());
}

#[test]
fn notification_projection_keeps_only_supported_host_action_and_its_identity() {
    let mut h = HostHarness::new();
    let source = h.add_focused_terminal();
    let destination = h.add_test_pane();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "mixed".into(),
            sender_pane_id: source,
            title: "Choice".into(),
            options: vec![
                plexi_protocol::NotifyOption {
                    label: "Unsupported".into(),
                    value: "bad".into(),
                    shortcut: None,
                    host_action: None,
                },
                plexi_protocol::NotifyOption {
                    label: "Open pane".into(),
                    value: "go".into(),
                    shortcut: None,
                    host_action: Some(format!("pane_focus:{destination}")),
                },
            ],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == "notify-mixed")
        .unwrap();
    assert_eq!(bar.options.len(), 1);
    assert_eq!(bar.options[0].label, "Open pane");
    assert!(h.app.open_decision_overlay_for_ask("notify-mixed"));
    assert!(h.app.pick_decision_overlay_option(0));
    assert_eq!(h.app.active_focused_pane_id(), Some(destination));
}

#[test]
fn notification_partial_delivery_cannot_repeat_host_action() {
    let mut h = HostHarness::new();
    let source = h.add_focused_terminal();
    let destination = h.add_test_pane();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "partial".into(),
            sender_pane_id: source,
            title: "Choice".into(),
            response_file: Some("/dev/null/not-a-response".into()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Go".into(),
                value: "go".into(),
                shortcut: None,
                host_action: Some(format!("pane_focus:{destination}")),
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask("notify-partial"));
    assert!(!h.app.pick_decision_overlay_option(0));
    assert_eq!(h.app.active_focused_pane_id(), Some(destination));
    assert!(h.app.pane_navigate(source));
    assert!(!h.app.pick_decision_overlay_option(0));
    assert_eq!(
        h.app.active_focused_pane_id(),
        Some(source),
        "retry must not replay host action"
    );
    assert!(h
        .app
        .pending_notifications
        .iter()
        .any(|n| n.notify_id == "partial" && n.delivery_unknown));
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("notifications.json");
    crate::app::notifications::save_pending_notifications_to(
        &h.app.pending_notifications,
        &snapshot,
    );
    h.app.pending_notifications =
        crate::app::notifications::load_pending_notifications_from(&snapshot);
    h.app.attention_queue = AttentionQueueState::default();
    h.app.sync_attention_queue();
    let restored = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == "notify-partial")
        .unwrap();
    assert!(
        restored.summary.contains("Outcome unknown"),
        "restart must retain uncertain outcome"
    );
    assert!(
        restored.options.is_empty(),
        "restart must not expose replayable actions"
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(source));
}

#[test]
fn notification_does_not_execute_when_attempt_cannot_be_persisted() {
    let mut h = HostHarness::new();
    let source = h.add_focused_terminal();
    let destination = h.add_test_pane();
    let blocked_path = crate::config::config_dir().join("notifications.json");
    std::fs::create_dir_all(&blocked_path).unwrap();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "persist-failure".into(),
            sender_pane_id: source,
            title: "Choice".into(),
            options: vec![plexi_protocol::NotifyOption {
                label: "Go".into(),
                value: "go".into(),
                shortcut: None,
                host_action: Some(format!("pane_focus:{destination}")),
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h
        .app
        .open_decision_overlay_for_ask("notify-persist-failure"));
    assert!(!h.app.pick_decision_overlay_option(0));
    assert_eq!(h.app.active_focused_pane_id(), Some(source));
    assert!(h
        .app
        .pending_notifications
        .iter()
        .any(|n| n.notify_id == "persist-failure" && !n.delivery_unknown));
    assert!(h
        .app
        .attention_queue
        .decision_error
        .as_ref()
        .unwrap()
        .1
        .to_string()
        .contains("no action was sent"));
}

#[test]
fn notification_decision_is_serviced_in_hidden_logic() {
    let mut h = HostHarness::new();
    let source = h.add_focused_terminal();
    let path = crate::testing::reply::expect("response");
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "deferred".into(),
            sender_pane_id: source,
            title: "Choice".into(),
            response_file: Some(path.clone()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Go".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask("notify-deferred"));
    let mut input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert!(matches!(
        h.app.handle_decision_overlay_input(&mut input),
        KeyDisposition::Consumed
    ));
    assert!(
        !crate::testing::reply::answered(&path),
        "UI input must not perform external I/O"
    );
    h.hidden_frame();
    assert!(
        crate::testing::reply::answered(&path),
        "pending={:?} error={:?} overlay={:?}",
        h.app.attention_queue.pending_notification_decision,
        h.app.attention_queue.decision_error,
        h.app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|o| &o.ask_id)
    );
    assert_eq!(crate::testing::reply::text(&path), "go");
}

#[test]
fn unbound_notifications_do_not_inherit_or_navigate_to_focused_pane() {
    let mut h = HostHarness::new();
    let focused = h.add_focused_terminal();
    if let Some(pane) = h.app.windows[0]
        .panes
        .get_mut(&focused)
        .and_then(|p| p.as_terminal_mut())
    {
        pane.name = Some("unrelated-codex".into());
    }
    let context = h.app.router.active().context_id;
    let response = crate::testing::reply::expect("response");
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "unbound-choice".into(),
            title: "CLI request".into(),
            source_context_id: context,
            response_file: Some(response.clone()),
            required: true,
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "restored".into(),
            title: "Old CLI request".into(),
            source_context_id: context,
            tombstoned: true,
            delivery_unknown: true,
            required: true,
            ..Default::default()
        });
    h.app.sync_attention_queue();
    for id in ["notify-unbound-choice", "notify-restored"] {
        let bar = h
            .app
            .attention_queue
            .items
            .iter()
            .find(|bar| bar.id == id)
            .unwrap();
        assert_eq!(bar.context_id, context);
        assert_eq!(bar.pane_id, 0, "{id} has no pane binding");
        assert_ne!(bar.pane_name, "unrelated-codex");
    }
    assert!(h.app.open_decision_overlay_for_ask("notify-unbound-choice"));
    assert!(h.app.pick_decision_overlay_option(0));
    assert_eq!(crate::testing::reply::text(&response), "go");
    assert_eq!(h.app.active_focused_pane_id(), Some(focused));
}

#[test]
fn unbound_question_does_not_inherit_focused_pane() {
    let mut h = HostHarness::new();
    let focused = h.add_focused_terminal();
    let context = h.app.router.active().context_id;
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = monitor
        .file_needs_you_with_details(
            NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::requester(
                    &crate::broker::principal::Principal::agent("agent:unbound").unwrap(),
                ),
                resource: "task".into(),
                summary: "Choose a branch".into(),
                expires_at: None,
                run_tag: None,
            },
            Some(crate::broker::gate::NeedsYouDetails {
                context_id: Some(context),
                choices: vec!["Alpha".into()],
                ..Default::default()
            }),
        )
        .unwrap();
    h.app.sync_attention_queue();
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == id)
        .unwrap();
    assert_eq!(bar.context_id, context);
    assert_eq!(bar.pane_id, 0);
    assert!(h.app.open_decision_overlay_for_ask(&id));
    h.app.arm_decision_overlay_for_test();
    assert!(h.app.pick_decision_overlay_option(0));
    assert_eq!(
        monitor
            .host_records()
            .question(&id)
            .unwrap()
            .answer
            .as_deref(),
        Some("Alpha")
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(focused));
}

#[test]
fn notification_response_file_and_host_action_are_valid_routes() {
    let mut h = HostHarness::new();
    let source = h.add_focused_terminal();
    let destination = h.add_test_pane();
    let response = crate::testing::reply::expect("response");
    assert_eq!(
        h.app.deliver_notify_action(
            u64::MAX,
            "file".into(),
            "Continue".into(),
            Some("go".into()),
            Some(response.clone()),
            None
        ),
        crate::app::notifications::NotifyDelivery::Delivered
    );
    assert_eq!(crate::testing::reply::text(&response), "go");
    assert_eq!(
        h.app.deliver_notify_action(
            source,
            "host".into(),
            "Open".into(),
            None,
            None,
            Some(format!("pane_focus:{destination}"))
        ),
        crate::app::notifications::NotifyDelivery::Delivered
    );
    assert_eq!(h.app.active_focused_pane_id(), Some(destination));
}

#[test]
fn dead_sender_does_not_hide_live_response_file_route() {
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    let path = crate::testing::reply::expect("response");
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "independent-file".into(),
            sender_pane_id: u64::MAX,
            title: "Choice".into(),
            response_file: Some(path.clone()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h
        .app
        .open_decision_overlay_for_ask("notify-independent-file"));
    assert!(h.app.pick_decision_overlay_option(0));
    assert_eq!(crate::testing::reply::text(&path), "go");
}

#[test]
fn dead_sender_with_unknown_delivery_keeps_error_visible() {
    let mut h = HostHarness::new();
    h.add_focused_terminal();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "unknown-dead".into(),
            sender_pane_id: u64::MAX,
            title: "Choice".into(),
            response_file: Some("/dev/null/not-a-response".into()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask("notify-unknown-dead"));
    assert!(!h.app.pick_decision_overlay_option(0));
    h.app.sync_attention_queue();
    assert!(
        h.app.attention_queue.decision_overlay.is_some(),
        "outcome error must remain visible"
    );
    assert!(h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == "notify-unknown-dead")
        .unwrap()
        .summary
        .contains("Outcome unknown"));
    assert!(!h.app.pick_decision_overlay_option(0));
}

#[test]
fn removed_notification_cannot_receive_a_verdict() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app
        .pending_notifications
        .push(crate::app::notifications::PendingNotification {
            notify_id: "stale".into(),
            sender_pane_id: pane_id,
            title: "Choice".into(),
            response_file: Some("/dev/null/not-a-response".into()),
            options: vec![plexi_protocol::NotifyOption {
                label: "Continue".into(),
                value: "go".into(),
                shortcut: None,
                host_action: None,
            }],
            ..Default::default()
        });
    h.app.sync_attention_queue();
    assert!(h.app.open_decision_overlay_for_ask("notify-stale"));
    h.app.pending_notifications.clear();
    assert!(!h.app.pick_decision_overlay_option(0));
    let (error_id, message) = h.app.attention_queue.decision_error.as_ref().unwrap();
    assert_eq!(error_id, "notify-stale");
    assert!(
        message.to_string().contains("no longer available"),
        "expected unavailable error, got {message}"
    );
    assert!(!h
        .app
        .attention_queue
        .answered_ask_ids
        .contains("notify-stale"));
}

fn needs_you_failed_audit_is_retryable(with_choices: bool) {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let mut permission_id = None;
    let owner = h.app.pane_principal(pane_id).unwrap();
    if with_choices {
        // Rich asks use the answer branch; agent reports reuse the same run
        // tag, within the pane's own incarnation (stint 1743).
        monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: crate::broker::principal::RecordOwner::Pane(owner),
                    resource: format!("pane:{pane_id}"),
                    summary: "Which branch should I use?".into(),
                    expires_at: None,
                    run_tag: Some(format!("pane:{pane_id}")),
                },
                Some(crate::broker::gate::NeedsYouDetails {
                    choices: vec!["Alpha".into(), "Beta".into()],
                    pane_id: Some(pane_id),
                    ..Default::default()
                }),
            )
            .unwrap();
    } else {
        permission_id = Some(
            monitor
                .file_needs_you_with_details(
                    NeedsYouFile {
                        kind: NeedsYouKind::PermissionRequest,
                        actor: crate::broker::principal::RecordOwner::Pane(owner),
                        resource: "test-tool".into(),
                        summary: "Allow test tool?".into(),
                        expires_at: None,
                        run_tag: None,
                    },
                    Some(crate::broker::gate::NeedsYouDetails {
                        pane_id: Some(pane_id),
                        ..Default::default()
                    }),
                )
                .unwrap(),
        );
    }
    report_attention(&mut h, pane_id);
    let id = permission_id.unwrap_or_else(|| {
        monitor
            .host_records()
            .open()
            .into_iter()
            .find(|item| item.kind == NeedsYouKind::Question)
            .unwrap()
            .id
    });
    let bar = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| bar.id == id)
        .unwrap();
    assert!(
        matches!(bar.source, QueueSource::NeedsYou { is_question, .. } if is_question == with_choices)
    );
    assert!(h.app.open_decision_overlay_for_ask(&id));
    h.app.arm_decision_overlay_for_test();

    monitor.fail_audit(true);
    let accepted = h.app.pick_decision_overlay_option(0);
    // Prove the failure reached audit, rather than a desktop-origin refusal.
    assert!(monitor
        .host_records()
        .question(&id)
        .unwrap()
        .resolution
        .is_none());
    assert!(
        !accepted,
        "failed audit must not report a successful decision"
    );
    assert!(!h.app.attention_queue.answered_ask_ids.contains(&id));
    assert_eq!(
        h.app
            .attention_queue
            .decision_overlay
            .as_ref()
            .unwrap()
            .ask_id,
        id
    );
    let (error_id, message) = h.app.attention_queue.decision_error.as_ref().unwrap();
    assert_eq!(error_id, &id);
    assert!(
        message.to_string().contains("audit"),
        "expected audit error, got {message}"
    );

    // Same report must keep the unresolved broker id visible, not just a fallback.
    report_attention(&mut h, pane_id);
    assert!(monitor
        .host_records()
        .open()
        .iter()
        .any(|item| item.id == id));
    assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == id));
    monitor.fail_audit(false);
    assert!(h.app.pick_decision_overlay_option(0));
    assert!(monitor
        .host_records()
        .question(&id)
        .unwrap()
        .resolution
        .is_some());
    if with_choices {
        assert_eq!(
            monitor
                .host_records()
                .question(&id)
                .unwrap()
                .answer
                .as_deref(),
            Some("Alpha")
        );
    }
    assert!(h.app.attention_queue.decision_error.is_none());
    assert!(h.app.attention_queue.decision_overlay.is_none());
    assert_eq!(
        monitor
            .host_records()
            .audit()
            .iter()
            .filter(|fact| fact.kind == "needs_you" && fact.operation_id == id)
            .count(),
        1,
        "exactly one decision reached the broker"
    );

    // Agent state remains an observed signal, not a second approval endpoint.
    h.app.sync_attention_queue();
    if let Some(fallback) = h
        .app
        .attention_queue
        .items
        .iter()
        .find(|bar| matches!(bar.source, QueueSource::AgentState { .. }))
    {
        assert!(fallback.options.is_empty());
    }
}

#[test]
fn needs_you_resolve_failed_audit_remains_retryable() {
    needs_you_failed_audit_is_retryable(false);
}

#[test]
fn needs_you_answer_failed_audit_remains_retryable() {
    needs_you_failed_audit_is_retryable(true);
}

fn file_needs_you(
    monitor: &PermissionMonitor,
    kind: NeedsYouKind,
    pane_id: u64,
    choices: &[&str],
) -> String {
    monitor
        .file_needs_you_with_details(
            NeedsYouFile {
                kind,
                actor: crate::broker::principal::RecordOwner::Pane(
                    crate::broker::principal::PanePrincipal::for_test(pane_id),
                ),
                resource: format!("pane:{pane_id}"),
                summary: format!("{} ask", kind.as_str()),
                expires_at: None,
                run_tag: Some(format!("run-{}", kind.as_str())),
            },
            Some(crate::broker::gate::NeedsYouDetails {
                choices: choices.iter().map(|c| c.to_string()).collect(),
                pane_id: Some(pane_id),
                ..Default::default()
            }),
        )
        .unwrap()
}

/// Stint 1950: Cmd+Alt+P no longer enters an invisible approval mode. With a
/// request pending, the old chord then `a` decides nothing and `a` is typed
/// into the focused pane.
#[test]
fn old_approval_chord_then_a_decides_nothing_and_reaches_the_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = file_needs_you(&monitor, NeedsYouKind::PermissionRequest, pane_id, &[]);
    h.app.sync_attention_queue();
    h.terminal_backend(pane_id).enable_input_tap();
    h.frame(crate::app::key_str_to_egui_raw_input("cmd+alt+p").unwrap());
    h.run_frames(2);
    h.terminal_backend(pane_id).take_input_tap();
    h.frame(crate::app::key_str_to_egui_raw_input("a").unwrap());
    h.run_frames(1);
    assert_eq!(h.terminal_backend(pane_id).take_input_tap(), b"a");
    assert!(
        monitor
            .host_records()
            .question(&id)
            .is_some_and(|record| record.resolution.is_none()),
        "the request is still pending"
    );
}

/// Stint 1950: every Needs-you kind the deleted keyboard mode decided is
/// decided from the bell's Decision Overlay. Gate approvals are covered by
/// the `BrokerDecision` tests above; an optionless blocked run by
/// `blocked_run_without_choices_opens_pane_without_resolving_record`.
#[test]
fn every_needs_you_kind_is_decided_from_the_bell() {
    use crate::release::ReleaseFeature;
    let cases: [(NeedsYouKind, &[&str], Option<&str>); 5] = [
        (NeedsYouKind::PermissionRequest, &[], None),
        (NeedsYouKind::PermissionChange, &[], None),
        (NeedsYouKind::PolicyChange, &[], None),
        (
            NeedsYouKind::Question,
            &["Proceed", "Abort"],
            Some("Proceed"),
        ),
        (NeedsYouKind::BlockedRun, &["Retry"], Some("Retry")),
    ];
    for (kind, choices, answer) in cases {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let dir = crate::config::config_dir();
        let monitor = PermissionMonitor::for_profile(&dir).unwrap();
        let id = if kind == NeedsYouKind::PolicyChange {
            let crate::broker::gate::PolicyRequest::NeedsYou(id) = monitor.request_experiment(
                ReleaseFeature::Ledger,
                true,
                crate::broker::principal::RecordOwner::Host("pane-7".into()),
            ) else {
                panic!("enable must file a request");
            };
            id
        } else {
            file_needs_you(&monitor, kind, pane_id, choices)
        };
        h.app.sync_attention_queue();
        assert!(h.app.open_decision_overlay_for_ask(&id), "{kind:?} opens");
        h.app.arm_decision_overlay_for_test();
        // A hand-filed permission ask resolves with an unknown outcome: nothing
        // stands behind it to apply. The record's resolution is the decision.
        h.app.pick_decision_overlay_option(0);
        let record = monitor.host_records().question(&id).unwrap();
        assert!(record.resolution.is_some(), "{kind:?} resolved");
        assert_eq!(record.answer.as_deref(), answer, "{kind:?}");
        if kind == NeedsYouKind::PolicyChange {
            assert!(crate::broker::host_policy::enabled(
                &dir,
                ReleaseFeature::Ledger
            ));
        }
    }
}
