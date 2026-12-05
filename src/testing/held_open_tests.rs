//! Stint 2034: a plugin's first open waits for the person's Allow and then
//! opens the view it was asked for. The open is held with a live waiter and a
//! clock; when either ends, the hold is dropped and the ask stays an
//! ordinary ask under the bell: a later Allow grants and opens nothing.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::broker::gate::{ApprovalChoice, PermissionMonitor};

use super::HostHarness;

const ID: &str = "held-fixture";

struct Rig {
    h: HostHarness,
    workspace: PathBuf,
}

impl Rig {
    /// A Python plugin installed in the profile and not yet allowed.
    fn new() -> Self {
        let mut rig = Self {
            h: HostHarness::new(),
            workspace: PathBuf::new(),
        };
        rig.install(ID);
        rig.workspace = rig.h.workspace_root();
        rig
    }

    /// Install a Python plugin `id` in the profile, not yet allowed.
    fn install(&mut self, id: &str) {
        let plugins = self.h.profile_dir().join("plugins");
        let dir = plugins.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.toml"),
            format!(
                "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"Held Fixture\"\n\
                 version = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n\
                 [[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.py"),
            "from plexi_sdk.ui import Text\n\n\ndef view():\n    return Text(\"held\")\n",
        )
        .unwrap();
        self.h.app.registries =
            crate::app::registry_views::RegistryViews::new_with_global(&plugins);
    }

    fn monitor() -> std::sync::Arc<PermissionMonitor> {
        PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap()
    }

    /// The load ask waiting for the fixture, if any.
    fn ask() -> Option<String> {
        let asks: Vec<_> = Self::monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|row| row.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL)
            .collect();
        assert!(asks.len() <= 1, "one load ask at most: {asks:?}");
        asks.first().map(|row| row.pending_request_id.clone())
    }

    fn panes(&self) -> Vec<u64> {
        self.h
            .app
            .windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .filter(|(_, pane)| pane.as_view().is_some_and(|v| v.manifest_id == ID))
            .map(|(id, _)| *id)
            .collect()
    }

    fn open_from_palette(&mut self) {
        self.open_id_from_palette(ID);
    }

    fn open_id_from_palette(&mut self, id: &str) {
        let invocation = self.h.app.palette_invocation();
        self.h.app.run_registered_app(
            id,
            crate::app::registry::RegistrySource::Global,
            &invocation,
        );
    }

    /// Release every key a test pressed, as the OS does after a keystroke.
    fn release_keys(&mut self) {
        self.h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: [egui::Key::Num1, egui::Key::Enter]
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect(),
            ..Default::default()
        });
    }

    /// One frame carrying a press of Enter and 1: keys already down.
    fn frame_with_keys_down(&mut self) {
        self.h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: [egui::Key::Enter, egui::Key::Num1]
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect(),
            ..Default::default()
        });
    }

    /// A key in flight when the host raised the ask does not answer it; a
    /// fresh key after the arm delay does.
    fn assert_only_a_fresh_key_answers(&mut self, log: &crate::testing::test_log::LogCapture) {
        let ask = Self::ask().expect("the open filed its load ask");
        assert_eq!(
            self.h
                .app
                .attention_queue
                .decision_overlay
                .as_ref()
                .map(|overlay| overlay.ask_id.clone()),
            Some(ask.clone()),
            "the host raised the ask"
        );
        self.h.run_frames(2);
        assert_eq!(Self::ask(), Some(ask.clone()), "an in-flight key answered");
        assert!(
            self.panes().is_empty(),
            "an in-flight key started the plugin"
        );
        let lines = log.lines();
        assert!(
            !lines.iter().any(|l| l.contains("person-opened request")),
            "a host-raised ask was treated as person-opened: {lines:#?}"
        );
        self.release_keys();
        self.h.app.arm_decision_overlay_for_test();
        self.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
        self.until("the view to open", |rig| !rig.panes().is_empty());
        assert!(Self::ask().is_none());
    }

    fn spawn_request(&self, response_file: &str) -> plexi_protocol::HostRequest {
        serde_json::from_value(serde_json::json!({
            "type": "spawn_pane",
            "type_id": ID,
            "args": [],
            "cwd": self.workspace.to_string_lossy(),
            "response_file": response_file,
        }))
        .unwrap()
    }

    /// `plexi view open held-fixture` from inside the process (a `plexi run`
    /// step or a test): an in-process caller.
    fn open_in_process(&mut self) -> String {
        let reply = crate::testing::reply::expect("spawn-pane-response");
        self.h.inject_ipc(self.spawn_request(&reply));
        self.h.run_frames(1);
        reply
    }

    /// `plexi view open held-fixture` from the terminal `pane`, over a real
    /// socket pair. Returns the token and the CLI's end of the connection.
    fn open_from_pane(&mut self, pane: u64) -> (String, std::os::unix::net::UnixStream) {
        let ancestry = [self.h.shell_pid(pane)];
        self.open_from_pids(&ancestry)
    }

    /// The same, from the peer process chain `ancestry` (caller first).
    fn open_from_pids(&mut self, ancestry: &[u32]) -> (String, std::os::unix::net::UnixStream) {
        let token = crate::rpc::response_file("spawn-pane-response", "json");
        let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let line = serde_json::to_string(&self.spawn_request(&token)).unwrap();
        crate::app::handle_socket_line(&line, &self.h.ipc_tx, Some(ancestry), &mut server);
        drop(server);
        (token, client)
    }

    /// [`Self::open_from_pane`] with the client end registered as the CLI
    /// registers it before reading its reply.
    fn open_from_pane_registered(&mut self, pane: u64) -> String {
        let (token, client) = self.open_from_pane(pane);
        crate::rpc::register_client_stream(token.clone(), client);
        token
    }

    /// Frames until `done` holds, bounded.
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Rig) -> bool) {
        let start = Instant::now();
        loop {
            self.h.run_frames(1);
            if done(self) {
                return;
            }
            assert!(
                start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(40)),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Run frames for `period` of wall time.
    fn idle(&mut self, period: Duration) {
        let until = Instant::now() + period;
        while Instant::now() < until {
            self.h.run_frames(1);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Run the hold's clock out.
    fn expire_holds(&mut self) {
        for held in &mut self.h.app.held_opens {
            held.expires_at = Instant::now();
        }
        self.h.run_frames(2);
    }

    /// After the hold ended, its ask stays under the bell as on alpha; a
    /// later Allow grants the load and opens nothing (stint 2034 ruling B).
    fn assert_ask_stays_and_late_allow_opens_nothing(&mut self, ask: &str) {
        assert!(self.h.app.held_opens.is_empty(), "the hold was not dropped");
        assert_eq!(Self::ask().as_deref(), Some(ask), "a hold retired its ask");
        Self::monitor()
            .approve_pending(ask, ApprovalChoice::Always)
            .expect("the ask still takes the person's Allow");
        self.h.run_frames(3);
        assert!(self.panes().is_empty(), "a late Allow opened the view");
        assert_load_grant();
    }
}

/// Today's red: the palette refuses the first open with an error.
#[test]
fn a_palette_open_is_held_and_allow_opens_the_view_once() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().expect("the open filed its load ask");
    assert!(rig.panes().is_empty(), "nothing starts before Allow");
    assert!(
        rig.h.app.attention_queue.transient_hint.is_none(),
        "a held open is not reported as a failure: {:?}",
        rig.h.app.attention_queue.transient_hint
    );
    assert_eq!(rig.h.app.held_opens.len(), 1);
    assert_eq!(
        rig.h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|overlay| overlay.ask_id.as_str()),
        Some(ask.as_str()),
        "the host shows the ask"
    );
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the view to open", |rig| !rig.panes().is_empty());
    rig.h.run_frames(3);
    assert_eq!(rig.panes().len(), 1, "one view, no second open");
    assert!(rig.h.app.held_opens.is_empty());
    let lines = log.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("held_open: held") && l.contains("caller=palette")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("held_open: opened on Allow")),
        "{lines:#?}"
    );
}

#[test]
fn a_palette_deny_opens_nothing_and_says_so_once() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Deny)
        .unwrap();
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty());
    assert!(rig.h.app.held_opens.is_empty());
    let hint = rig.h.app.attention_queue.transient_hint.clone();
    assert!(
        hint.as_ref().is_some_and(|(text, _)| text.contains(ID)),
        "{hint:?}"
    );
    let ended = log
        .lines()
        .into_iter()
        .filter(|l| l.contains("held_open: ended") && l.contains("why=denied"))
        .count();
    assert_eq!(ended, 1, "said once");
}

#[test]
fn closing_the_palette_window_ends_the_held_open() {
    let mut rig = Rig::new();
    rig.h
        .app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    let window = rig.h.app.active_window;
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    rig.h.app.delete_window(window);
    rig.h.run_frames(2);
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

#[test]
fn the_clock_ends_a_held_palette_open() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    let before = Instant::now();
    rig.open_from_palette();
    let after = Instant::now();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    let expires_at = rig.h.app.held_opens[0].expires_at;
    assert!(
        expires_at >= before + Duration::from_secs(120)
            && expires_at <= after + Duration::from_secs(120),
        "the clock is two minutes from the hold"
    );
    rig.h.app.held_opens[0].expires_at = Instant::now() + Duration::from_secs(5);
    rig.h.run_frames(2);
    assert_eq!(
        rig.h.app.held_opens.len(),
        1,
        "held until the clock runs out"
    );
    rig.expire_holds();
    let hint = rig.h.app.attention_queue.transient_hint.clone();
    assert_eq!(
        hint.map(|(text, _)| text),
        Some(format!(
            "Did not open {ID}: no answer in 2 minutes. Its ask stays under the bell."
        ))
    );
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=timeout")),
        "{:#?}",
        log.lines()
    );
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// An in-process caller (a `plexi run` step) is held and answered with the
/// pane id after Allow.
#[test]
fn an_in_process_view_open_is_held_and_answered_after_allow() {
    let mut rig = Rig::new();
    let reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    assert!(
        crate::testing::reply::take(&reply).is_none(),
        "held, not refused"
    );
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the reply", |_| {
        crate::testing::reply::peek(&reply).is_some()
    });
    let reply = crate::testing::reply::json(&reply);
    let pane = reply["pane_id"].as_u64().expect("a pane id");
    assert_eq!(rig.panes(), vec![pane]);
}

#[test]
fn the_clock_ends_a_held_cli_open_with_approval_timeout() {
    let mut rig = Rig::new();
    let reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    rig.expire_holds();
    let reply = crate::testing::reply::json(&reply);
    assert_eq!(reply["error_code"], "approval_timeout", "{reply}");
    assert_eq!(reply["timeout"], true, "{reply}");
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// The in-pane `view open`, over a real socket with the real client
/// function: it outlives its ordinary reply deadline and gets the pane id.
#[test]
fn an_in_pane_view_open_outlives_its_deadline_and_gets_the_pane_after_allow() {
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let token = rig.open_from_pane_registered(terminal);
    let deadline = Duration::from_millis(300);
    rig.h.run_frames(2);
    let ask = Rig::ask().expect("the open filed its load ask");
    // The caller starts after the hold, so a loaded machine cannot spend its
    // short deadline before the host's frames run.
    let client = std::thread::spawn(move || crate::cli::poll_spawn_reply(&token, deadline));
    rig.idle(deadline * 3);
    assert!(!client.is_finished(), "the caller gave up on the person");
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the reply", |_| client.is_finished());
    let crate::cli::reply::HostReply::Payload(body) = client.join().unwrap() else {
        panic!("expected the pane id")
    };
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    // Review F12: the id the caller gets is the pane the Allow opened.
    assert_eq!(
        vec![reply["pane_id"].as_u64().expect("a pane id")],
        rig.panes()
    );
}

#[test]
fn an_in_pane_view_open_exits_nonzero_after_deny() {
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let token = rig.open_from_pane_registered(terminal);
    let client = std::thread::spawn(move || crate::cli::open::wait_for_response(&token));
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Deny)
        .unwrap();
    rig.until("the reply", |_| client.is_finished());
    assert_eq!(client.join().unwrap(), 1);
    assert!(rig.panes().is_empty());
}

#[test]
fn an_in_pane_view_open_exits_two_when_the_clock_runs_out() {
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let token = rig.open_from_pane_registered(terminal);
    let client = std::thread::spawn(move || crate::cli::open::wait_for_response(&token));
    rig.h.run_frames(2);
    assert!(Rig::ask().is_some());
    rig.expire_holds();
    rig.until("the reply", |_| client.is_finished());
    assert_eq!(client.join().unwrap(), 2);
}

#[test]
fn an_in_pane_caller_that_disconnects_ends_the_held_open() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let (_token, client) = rig.open_from_pane(terminal);
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    assert!(log
        .lines()
        .iter()
        .any(|l| l.contains("held_open: held") && l.contains("caller=socket")));
    // The CLI exits or is interrupted: its end of the connection closes.
    drop(client);
    rig.h.run_frames(2);
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=caller_gone")),
        "{:#?}",
        log.lines()
    );
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// Queue an outside-pane `view open` naming the receipt `label`, as
/// `plexi view open` from a terminal outside Plexi does, and wake the host.
fn queue_open(rig: &mut Rig, label: &str) {
    let dir = crate::config::config_dir().join("spawn-queue");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.json", uuid::Uuid::new_v4())),
        serde_json::json!({
            "type_id": ID,
            "cwd": rig.workspace.to_string_lossy(),
            "response_file": label,
            "origin": "pane new",
        })
        .to_string(),
    )
    .unwrap();
    rig.h.inject_ipc(plexi_protocol::HostRequest::Wake);
    rig.h.run_frames(2);
}

/// A receipt the host holds, as its spawn_receipt handler binds it.
fn held_receipt() -> (String, std::os::unix::net::UnixStream) {
    let label = format!("queued-spawn-response-{}", uuid::Uuid::new_v4());
    let (host, client) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(crate::rpc::ReplyRegistry::register(&label, host));
    crate::rpc::ReplyRegistry::hold_spawn_receipt(&label);
    (label, client)
}

/// The outside-pane `view open` goes through the spawn queue; held, it
/// outlives the queue's deadline and gets the pane id after Allow.
#[test]
fn a_queued_view_open_outlives_its_deadline_and_gets_the_pane_after_allow() {
    let mut rig = Rig::new();
    let (label, mut client) = held_receipt();
    let deadline = Duration::from_millis(300);
    let queue_file = crate::config::config_dir().join("spawn-queue/claimed.json");
    queue_open(&mut rig, &label);
    let ask = Rig::ask().expect("the open filed its load ask");
    // The caller starts after the hold, so a loaded machine cannot spend its
    // short deadline before the host drains the queue.
    let waiter = std::thread::spawn(move || {
        crate::cli::queued_spawn::wait(&queue_file, &mut client, deadline, Duration::from_secs(60))
    });
    rig.idle(deadline * 3);
    assert!(!waiter.is_finished(), "the outside caller gave up");
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the reply", |_| waiter.is_finished());
    let crate::cli::queued_spawn::SpawnOutcome::Answered(reply) = waiter.join().unwrap() else {
        panic!("no answer")
    };
    // Review F12: the id the caller gets is the pane the Allow opened.
    let pane = crate::cli::queued_spawn_pane_id(&reply).expect("a pane id");
    assert_eq!(vec![pane], rig.panes());
}

#[test]
fn a_queued_view_open_exits_nonzero_after_deny() {
    let mut rig = Rig::new();
    let (label, mut client) = held_receipt();
    let queue_file = crate::config::config_dir().join("spawn-queue/claimed.json");
    queue_open(&mut rig, &label);
    let ask = Rig::ask().unwrap();
    let waiter = std::thread::spawn(move || {
        crate::cli::queued_spawn::wait(
            &queue_file,
            &mut client,
            Duration::from_millis(300),
            Duration::from_secs(60),
        )
    });
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Deny)
        .unwrap();
    rig.until("the reply", |_| waiter.is_finished());
    let crate::cli::queued_spawn::SpawnOutcome::Answered(reply) = waiter.join().unwrap() else {
        panic!("no answer")
    };
    assert_eq!(
        crate::cli::queued_spawn_pane_id(&reply).map_err(|(_, code)| code),
        Err(1)
    );
    assert!(rig.panes().is_empty());
}

#[test]
fn a_queued_caller_that_disconnects_ends_the_held_open() {
    let mut rig = Rig::new();
    let (label, client) = held_receipt();
    queue_open(&mut rig, &label);
    let ask = Rig::ask().unwrap();
    assert_eq!(rig.h.app.held_opens.len(), 1);
    drop(client);
    rig.h.run_frames(2);
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// A queue file naming a label the host does not hold has no waiter, so the
/// open is refused as on alpha, never held.
#[test]
fn a_queued_open_without_a_held_receipt_is_refused_not_held() {
    let mut rig = Rig::new();
    let label = format!("queued-spawn-response-{}", uuid::Uuid::new_v4());
    queue_open(&mut rig, &label);
    assert!(rig.h.app.held_opens.is_empty());
    assert!(rig.panes().is_empty());
}

/// Only a person answers: the agent-reachable resolve path refuses to
/// approve the held open's ask, and the open stays held.
#[test]
fn an_agent_path_cannot_answer_the_held_load_ask() {
    let mut rig = Rig::new();
    let reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    assert!(Rig::monitor()
        .resolve_needs_you_from(&ask, true, crate::broker::gate::ResolveSurface::Socket)
        .is_err());
    rig.h.run_frames(2);
    assert_eq!(Rig::ask().as_deref(), Some(ask.as_str()));
    assert_eq!(rig.h.app.held_opens.len(), 1);
    assert!(rig.panes().is_empty());
    assert!(crate::testing::reply::take(&reply).is_none());
}

/// A palette Enter still held when the host raises the load ask cannot
/// answer it; a fresh key after the arm delay can.
#[test]
fn a_key_in_flight_when_a_palette_open_raises_the_ask_cannot_answer_it() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    // Review F12: the palette's own Enter is down on the very frame that
    // first paints the card, with no frame serviced in between.
    rig.open_from_palette();
    rig.frame_with_keys_down();
    rig.assert_only_a_fresh_key_answers(&log);
}

/// The same for an Enter timed with a CLI `view open`.
#[test]
fn a_key_in_flight_when_a_cli_open_raises_the_ask_cannot_answer_it() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    // Review F12: the Enter arrives in the same frame the host takes the
    // open and raises its card.
    let reply = crate::testing::reply::expect("spawn-pane-response");
    rig.h.inject_ipc(rig.spawn_request(&reply));
    rig.frame_with_keys_down();
    rig.assert_only_a_fresh_key_answers(&log);
}

/// A held open whose ask arrives while another decision is on screen keeps
/// that screen: its ask waits under the bell, and its open still holds and
/// times out on its own clock.
#[test]
fn a_held_open_behind_another_decision_waits_under_the_bell_and_times_out() {
    const OTHER: &str = "held-fixture-other";
    let mut rig = Rig::new();
    rig.install(OTHER);
    rig.open_id_from_palette(OTHER);
    rig.h.run_frames(2);
    let first = rig
        .h
        .app
        .attention_queue
        .decision_overlay
        .as_ref()
        .map(|overlay| overlay.ask_id.clone())
        .expect("the first ask is on screen");
    rig.open_from_palette();
    rig.h.run_frames(2);
    assert_eq!(rig.h.app.held_opens.len(), 2, "both opens are held");
    let loads: Vec<String> = Rig::monitor()
        .host_records()
        .pending()
        .into_iter()
        .filter(|row| row.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL)
        .map(|row| row.pending_request_id)
        .collect();
    assert_eq!(loads.len(), 2, "{loads:?}");
    let second = loads.iter().find(|id| **id != first).unwrap().clone();
    assert_eq!(
        rig.h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|overlay| overlay.ask_id.clone()),
        Some(first.clone()),
        "the screen stays on the first decision"
    );
    rig.h.app.sync_attention_queue();
    assert!(
        rig.h
            .app
            .attention_queue
            .items
            .iter()
            .any(|item| item.id == second),
        "the second ask is listed under the bell"
    );
    rig.h.app.held_opens[1].expires_at = Instant::now();
    rig.h.run_frames(2);
    assert_eq!(rig.h.app.held_opens.len(), 1, "only the second open ended");
    assert_eq!(
        rig.h
            .app
            .attention_queue
            .transient_hint
            .clone()
            .map(|(text, _)| text),
        Some(format!(
            "Did not open {ID}: no answer in 2 minutes. Its ask stays under the bell."
        ))
    );
    let pending: Vec<String> = Rig::monitor()
        .host_records()
        .pending()
        .into_iter()
        .map(|row| row.pending_request_id)
        .collect();
    assert!(pending.contains(&second), "the timed-out ask stays");
    assert!(pending.contains(&first), "the other ask still waits");
    assert_eq!(
        rig.h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|overlay| overlay.ask_id.clone()),
        Some(first),
        "the other decision stays on screen"
    );
}

/// Press `key` with `modifiers` as a fresh keystroke, then release it.
fn tap(rig: &mut Rig, key: egui::Key, modifiers: egui::Modifiers) {
    rig.h.press_key(key, modifiers);
    rig.h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        }],
        ..Default::default()
    });
}

/// A palette open held on its ask, the overlay closed, and the keyboard
/// banner focused on the ask and armed.
fn held_ask_on_the_keyboard_banner(rig: &mut Rig) -> String {
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    tap(rig, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(
        rig.h.app.attention_queue.decision_overlay.is_none(),
        "Escape closes the overlay"
    );
    assert_eq!(
        Rig::ask(),
        Some(ask.clone()),
        "closing the overlay answers nothing"
    );
    rig.h.app.focus_approval();
    rig.h.app.arm_approval_keyboard_for_test();
    ask
}

/// Review F2: on a held load ask the banner's A opens the card and decides
/// nothing; keys for choices the card does not show (Shift+A then Enter, S)
/// decide nothing; the card's own Allow then decides.
#[test]
fn the_keyboard_banner_a_opens_a_held_load_asks_card_and_decides_nothing() {
    let mut rig = Rig::new();
    let ask = held_ask_on_the_keyboard_banner(&mut rig);
    tap(&mut rig, egui::Key::A, egui::Modifiers::SHIFT);
    rig.h.app.arm_approval_keyboard_for_test();
    tap(&mut rig, egui::Key::Enter, egui::Modifiers::NONE);
    tap(&mut rig, egui::Key::S, egui::Modifiers::NONE);
    rig.h.run_frames(2);
    assert_eq!(
        Rig::ask(),
        Some(ask.clone()),
        "a key the card does not show decided"
    );
    tap(&mut rig, egui::Key::A, egui::Modifiers::NONE);
    rig.h.run_frames(2);
    assert_eq!(Rig::ask(), Some(ask.clone()), "A decided the load ask");
    assert!(rig.panes().is_empty());
    assert_eq!(
        rig.h
            .app
            .attention_queue
            .decision_overlay
            .as_ref()
            .map(|overlay| overlay.ask_id.clone()),
        Some(ask.clone()),
        "A opens the ask's card"
    );
    rig.h.app.arm_decision_overlay_for_test();
    tap(&mut rig, egui::Key::Num1, egui::Modifiers::NONE);
    rig.until("the view to open", |rig| !rig.panes().is_empty());
    assert_eq!(rig.panes().len(), 1);
    assert!(Rig::ask().is_none());
}

/// D on the banner is the card's Deny: the held open ends, saying so once.
#[test]
fn the_keyboard_banner_deny_ends_a_held_open() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    held_ask_on_the_keyboard_banner(&mut rig);
    tap(&mut rig, egui::Key::D, egui::Modifiers::NONE);
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty());
    assert!(rig.h.app.held_opens.is_empty());
    let ended = log
        .lines()
        .into_iter()
        .filter(|l| l.contains("held_open: ended") && l.contains("why=denied"))
        .count();
    assert_eq!(ended, 1);
}

/// Closing a palette open's window while another window has focus ends the
/// held open the same way.
#[test]
fn closing_an_unfocused_palette_window_ends_the_held_open() {
    let mut rig = Rig::new();
    rig.h
        .app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    let window = rig.h.app.active_window;
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    rig.h
        .app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    assert_ne!(rig.h.app.active_window, window, "another window has focus");
    rig.h.app.delete_window(window);
    rig.h.run_frames(2);
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

fn inventory_caller(agent: bool) -> crate::broker::gate::PermissionCaller {
    if agent {
        crate::broker::gate::PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Own,
            owner: crate::broker::principal::RecordOwner::stored(
                crate::broker::ActorType::Agent,
                "agent:test",
            ),
        }
    } else {
        crate::broker::gate::PermissionCaller {
            revoke_scope: crate::broker::gate::RevokeScope::Any,
            owner: crate::broker::principal::RecordOwner::Host("human".into()),
        }
    }
}

/// A revoke of the held open's ask from the permissions inventory is a
/// Deny: the open ends with no pane.
#[test]
fn an_inventory_revoke_of_the_load_ask_ends_the_held_open_as_denied() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    let outcome = Rig::monitor().mutate_entry(&ask, "revoke", &inventory_caller(false));
    assert!(
        matches!(
            outcome,
            crate::broker::gate::PermissionMutation::Applied { .. }
        ),
        "{outcome:?}"
    );
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty());
    assert!(rig.h.app.held_opens.is_empty());
    assert!(log
        .lines()
        .iter()
        .any(|l| l.contains("held_open: ended") && l.contains("why=denied")));
}

/// Approve the Needs-you card `id` the way a person does: open it, let it
/// arm, and pick Approve on the card.
fn approve_on_card(rig: &mut Rig, id: &str) -> bool {
    rig.h.app.attention_queue.decision_overlay = None;
    assert!(
        rig.h.app.open_decision_overlay_for_ask(id),
        "the card opens"
    );
    rig.h.app.arm_decision_overlay_for_test();
    let approve = rig
        .h
        .app
        .attention_queue
        .decision_overlay
        .as_ref()
        .unwrap()
        .options
        .iter()
        .position(|option| option.key == "approve")
        .expect("the card shows Approve");
    rig.h.app.pick_decision_overlay_option(approve)
}

/// An agent's inventory "allow" on the held open's ask, asking `requested`.
fn inventory_allow(requested: Option<ApprovalChoice>) -> (String, String) {
    let ask = Rig::ask().unwrap();
    let outcome =
        Rig::monitor().mutate_entry_for(&ask, "allow", &inventory_caller(true), requested);
    let crate::broker::gate::PermissionMutation::NeedsYou { needs_you_id, .. } = outcome else {
        panic!("an agent's allow files a card: {outcome:?}");
    };
    (ask, needs_you_id)
}

/// The standing load grants written for the fixture.
fn load_grants() -> Vec<crate::broker::gate::PermissionEntry> {
    Rig::monitor()
        .host_records()
        .entries()
        .into_iter()
        .filter(|entry| {
            entry.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL
                && entry.kind == "allow"
        })
        .collect()
}

/// The person's Allow wrote a standing load grant.
fn assert_load_grant() {
    assert!(!load_grants().is_empty(), "no load grant was written");
}

/// No standing load grant was written for the fixture.
fn assert_no_load_grant() {
    let grants: Vec<_> = Rig::monitor()
        .host_records()
        .entries()
        .into_iter()
        .filter(|entry| {
            entry.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL
                && entry.kind == "allow"
        })
        .collect();
    assert!(grants.is_empty(), "a load grant was written: {grants:?}");
}

/// An agent's inventory "allow" on the held open's ask files a second card
/// and grants nothing by itself. Approving that card on the desktop decides
/// the ask only with a choice the load ask takes: a bare allow (once) is
/// refused and the open still holds; an allow asking for always opens it.
#[test]
fn an_inventory_allow_of_the_load_ask_files_a_card_and_the_open_follows_it() {
    for (requested, opens) in [(None, false), (Some(ApprovalChoice::Always), true)] {
        let mut rig = Rig::new();
        rig.open_from_palette();
        rig.h.run_frames(2);
        let (ask, card) = inventory_allow(requested);
        rig.h.run_frames(2);
        assert_eq!(
            Rig::ask(),
            Some(ask.clone()),
            "filing the card decided nothing"
        );
        assert_eq!(rig.h.app.held_opens.len(), 1, "the open still holds");
        assert_eq!(approve_on_card(&mut rig, &card), opens, "{requested:?}");
        if opens {
            rig.until("the view to open", |rig| !rig.panes().is_empty());
            assert!(rig.h.app.held_opens.is_empty());
        } else {
            rig.h.run_frames(3);
            assert!(rig.panes().is_empty());
            assert_eq!(Rig::ask(), Some(ask.clone()));
            assert_eq!(rig.h.app.held_opens.len(), 1);
            assert_no_load_grant();
            rig.expire_holds();
            rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
        }
    }
}

/// The caller leaves before the inventory card is approved. The person's
/// approval still grants, as on alpha; the view does not open.
#[test]
fn an_inventory_confirmation_after_the_caller_left_grants_and_opens_nothing() {
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let (_token, client) = rig.open_from_pane(terminal);
    rig.h.run_frames(2);
    let (ask, card) = inventory_allow(Some(ApprovalChoice::Always));
    drop(client);
    approve_on_card(&mut rig, &card);
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty(), "a gone caller's open launched");
    assert!(rig.h.app.held_opens.is_empty());
    assert_load_grant();
    assert!(Rig::ask().is_none(), "the person's approval decided {ask}");
}

/// The clock ran out before the inventory card was approved. The approval
/// grants, as on alpha; the expired hold never launches.
#[test]
fn an_inventory_confirmation_after_the_clock_ran_out_grants_and_opens_nothing() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let (_ask, card) = inventory_allow(Some(ApprovalChoice::Always));
    rig.h.app.held_opens[0].expires_at = Instant::now();
    approve_on_card(&mut rig, &card);
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty(), "an expired hold launched");
    assert_load_grant();
    assert!(rig.h.app.held_opens.is_empty());
}

/// Review F3: an Allow recorded before the logic pass that sees the expired
/// clock does not launch.
#[test]
fn an_allow_recorded_after_the_clock_ran_out_does_not_launch() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    rig.h.app.held_opens[0].expires_at = Instant::now();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.h.run_frames(3);
    assert!(
        rig.panes().is_empty(),
        "an expired hold launched on a late Allow"
    );
    assert!(rig.h.app.held_opens.is_empty());
}

/// Closing the terminal pane a `view open` came from ends its held open,
/// even while the CLI process and its connection live on: the caller is
/// told, and a later Allow starts nothing.
#[test]
fn closing_the_asking_pane_ends_its_held_open() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    // A CLI that outlives its pane: the test process, under the pane's shell.
    let ancestry = [std::process::id(), rig.h.shell_pid(terminal)];
    let (token, client) = rig.open_from_pids(&ancestry);
    crate::rpc::register_client_stream(token.clone(), client);
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    assert_eq!(rig.h.app.held_opens.len(), 1);
    rig.h.app.close_pane_by_id(terminal);
    rig.h.run_frames(2);
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=origin_gone")),
        "{:#?}",
        log.lines()
    );
    match crate::cli::poll_spawn_reply(&token, Duration::from_secs(2)) {
        crate::cli::reply::HostReply::Refused(refusal) => {
            assert!(!refusal.timed_out, "{refusal:?}");
        }
        other => panic!("the caller is told the open ended: {other:?}"),
    }
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// Review F6: a saved-command `view open` names the pane it acts for (its
/// `from_pane_id`). Closing that pane ends the hold before any Allow, even
/// though the in-process reply slot is still waiting.
#[test]
fn closing_the_pane_a_saved_command_open_names_ends_its_held_open() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let reply = crate::testing::reply::expect("spawn-pane-response");
    let mut request = rig.spawn_request(&reply);
    if let plexi_protocol::HostRequest::SpawnPane { from_pane_id, .. } = &mut request {
        *from_pane_id = Some(terminal);
    }
    rig.h.inject_ipc(request);
    rig.h.run_frames(2);
    let ask = Rig::ask().expect("the open filed its load ask");
    assert_eq!(rig.h.app.held_opens.len(), 1);
    rig.h.app.close_pane_by_id(terminal);
    rig.h.run_frames(2);
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=origin_gone")),
        "{:#?}",
        log.lines()
    );
    assert!(rig.h.app.held_opens.is_empty());
    let reply = crate::testing::reply::json(&reply);
    assert_eq!(reply["error_code"], "permission_denied", "{reply}");
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// Review F6: a socket hold keeps the caller's process start time, so a
/// reused pid (alive, but a different process) is not the caller. Simulated
/// with this live pid and a start time it never had.
#[test]
fn a_socket_caller_whose_pid_was_reused_is_not_held() {
    let rig = &mut Rig::new();
    let token = crate::rpc::response_file("spawn-pane-response", "json");
    let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    crate::rpc::register_client_stream(token.clone(), client);
    let reused = crate::broker::caller::PeerWitness {
        pid: std::process::id(),
        hops: vec![crate::broker::caller::PeerHop {
            pid: std::process::id(),
            start: crate::platform::process::ProcStart::for_test(0),
        }],
        end: crate::broker::caller::AncestryEnd::ReachedRoot,
    };
    let line = serde_json::to_string(&rig.spawn_request(&token)).unwrap();
    crate::app::handle_socket_line_in(
        &crate::config::config_dir(),
        &line,
        &rig.h.ipc_tx,
        Some(&reused),
        &mut server,
    );
    drop(server);
    rig.h.run_frames(3);
    assert!(
        rig.h.app.held_opens.is_empty(),
        "a reused pid was taken for the caller"
    );
    assert!(rig.panes().is_empty());
}

/// Visual review: a palette open's held load ask, and the message when its
/// clock runs out, in a dark and a light theme. Writes
/// `plexi-2034-held-ask-<theme>.png` and `plexi-2034-timeout-<theme>.png` to
/// the temp directory.
#[test]
fn a_held_open_renders_its_ask_and_timeout_for_visual_review() {
    for theme in ["plexi-dusk", "plexi-dawn"] {
        let mut rig = Rig::new();
        let app = &mut rig.h.app;
        let cfg = crate::ui::theme::preset_colors(theme).unwrap();
        app.colors = crate::ui::theme::Colors::from_config(&cfg);
        app.theme = crate::ui::theme::terminal_theme(
            &cfg,
            crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
        );
        crate::ui::theme::setup_style(&app.ctx, &app.colors);
        rig.open_from_palette();
        rig.h.run_frames(3);
        assert!(rig.h.app.attention_queue.decision_overlay.is_some());
        let path = std::env::temp_dir().join(format!("plexi-2034-held-ask-{theme}.png"));
        rig.h.render_png(&path).expect("render the held ask");
        eprintln!("SCREENSHOT {}", path.display());
        rig.expire_holds();
        rig.h.run_frames(1);
        assert!(rig.h.app.attention_queue.transient_hint.is_some());
        let path = std::env::temp_dir().join(format!("plexi-2034-timeout-{theme}.png"));
        rig.h.render_png(&path).expect("render the timeout message");
        eprintln!("SCREENSHOT {}", path.display());
    }
}

/// Review F1: a host-raised card arms on the first frame it is painted, not
/// when it is raised. A second spent unpainted (an occluded window) arms
/// nothing; until armed, no choice key decides, Deny included.
#[test]
fn a_host_raised_card_arms_only_after_it_is_painted() {
    let mut rig = Rig::new();
    // Raised from the host's logic, with no frame painted yet.
    rig.open_from_palette();
    let ask = Rig::ask().unwrap();
    // The arm delay passes while the window shows nothing.
    rig.h.app.arm_decision_overlay_for_test();
    rig.h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    rig.release_keys();
    assert_eq!(
        Rig::ask(),
        Some(ask.clone()),
        "Enter on the first painted frame decided"
    );
    assert!(rig.panes().is_empty());
    rig.h.press_key(egui::Key::Num2, egui::Modifiers::NONE);
    rig.h.frame(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::Num2,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    });
    assert_eq!(Rig::ask(), Some(ask.clone()), "an unarmed Deny decided");
    assert_eq!(rig.h.app.held_opens.len(), 1);
    rig.h.app.arm_decision_overlay_for_test();
    rig.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    rig.until("the view to open", |rig| !rig.panes().is_empty());
    assert!(Rig::ask().is_none());
}

/// Review 2 finding 3: the check that guards a launch runs in the replay
/// itself, right before it starts, not only in the sweep that classified
/// the hold. An Allowed hold whose clock ran out, or whose socket caller
/// left, after classification does not launch.
#[test]
fn a_replay_checks_its_caller_and_clock_right_before_launching() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.h.app.held_opens[0].expires_at = Instant::now();
    rig.h.app.resume_first_held_open_for_test();
    rig.h.run_frames(1);
    assert!(rig.panes().is_empty(), "an expired replay launched");

    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let (_token, client) = rig.open_from_pane(terminal);
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    drop(client);
    rig.h.app.resume_first_held_open_for_test();
    rig.h.run_frames(1);
    assert!(rig.panes().is_empty(), "a gone caller's replay launched");
}

/// Review 2 finding 1: a `plexi host screenshot` of a covered window runs the
/// UI pass and paints offscreen, but nobody sees that frame. It must not
/// start the arm delay: a second later, Enter on the first frame the person
/// can see still decides nothing.
#[test]
fn a_capture_of_a_covered_window_does_not_arm_a_host_raised_card() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    let ask = Rig::ask().unwrap();
    // The capture frame: logic and UI run, the window reports hidden.
    let mut capture = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        ..Default::default()
    };
    capture
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .occluded = Some(true);
    rig.h.frame(capture);
    std::thread::sleep(crate::broker::consent::ARM_DELAY + Duration::from_millis(200));
    rig.h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    rig.release_keys();
    assert_eq!(
        Rig::ask(),
        Some(ask.clone()),
        "an Enter decided a card armed by an unseen capture"
    );
    assert!(rig.panes().is_empty());
    // Once seen for the delay, a fresh key decides.
    std::thread::sleep(crate::broker::consent::ARM_DELAY + Duration::from_millis(200));
    rig.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    rig.until("the view to open", |rig| !rig.panes().is_empty());
}

/// The context of the window holding `pane`.
fn context_of(rig: &Rig, pane: u64) -> u64 {
    rig.h
        .app
        .windows
        .iter()
        .find(|w| w.panes.contains_key(&pane))
        .map(|w| w.context_id)
        .expect("the pane is in a window")
}

/// Review F4: an open with no target context binds to the context active
/// when it was held. Switching contexts during the wait does not move it.
#[test]
fn a_held_open_replays_in_the_context_it_was_held_in() {
    let mut rig = Rig::new();
    let held_in = rig.h.app.windows[rig.h.app.active_window].context_id;
    let _reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    rig.h
        .app
        .new_context(crate::broker::pane_authority::GrantSource::DesktopInput);
    rig.h.run_frames(2);
    assert_ne!(
        rig.h.app.windows[rig.h.app.active_window].context_id, held_in,
        "another context is active"
    );
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the view to open", |rig| !rig.panes().is_empty());
    assert_eq!(
        context_of(&rig, rig.panes()[0]),
        held_in,
        "opened elsewhere"
    );
}

/// Review F4: if the id now resolves to a different copy of the plugin, the
/// hold ends with no launch and its ask stays.
#[test]
fn a_held_open_whose_plugin_now_resolves_elsewhere_ends_without_launching() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let ask = Rig::ask().unwrap();
    // The same id now resolves to another copy in another plugins folder.
    let elsewhere = tempfile::tempdir().unwrap();
    let dir = elsewhere.path().join(ID);
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["manifest.toml", "main.py"] {
        std::fs::copy(
            rig.h.profile_dir().join("plugins").join(ID).join(file),
            dir.join(file),
        )
        .unwrap();
    }
    rig.h.app.registries =
        crate::app::registry_views::RegistryViews::new_with_global(elsewhere.path());
    rig.h.run_frames(2);
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=origin_gone")),
        "{:#?}",
        log.lines()
    );
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// Review 2 finding 2: the plugin folder the ask named is swapped for a
/// symlink to another copy while the open waits. The id and its path are
/// unchanged; the copy is not, so the Allow grants and nothing opens.
#[test]
fn a_held_open_whose_plugin_folder_becomes_a_symlink_to_another_copy_opens_nothing() {
    let log = crate::testing::test_log::capture();
    let mut rig = Rig::new();
    let _reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    let held = rig.h.profile_dir().join("plugins").join(ID);
    let other = tempfile::tempdir().unwrap();
    let copy = other.path().join(ID);
    std::fs::rename(&held, &copy).unwrap();
    std::os::unix::fs::symlink(&copy, &held).unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty(), "the swapped copy opened");
    assert!(rig.h.app.held_opens.is_empty());
    assert!(
        log.lines()
            .iter()
            .any(|l| l.contains("held_open: ended") && l.contains("why=origin_gone")),
        "{:#?}",
        log.lines()
    );
}

/// Review 2 finding 2: the context's folder is a symlink retargeted while
/// the open waits. Its path reads the same; the folder is not the one held
/// for, so nothing opens.
#[test]
fn a_held_open_whose_workspace_symlink_is_retargeted_opens_nothing() {
    let mut rig = Rig::new();
    let folders = tempfile::tempdir().unwrap();
    let (first, second) = (folders.path().join("first"), folders.path().join("second"));
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let link = folders.path().join("workspace");
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let active = rig.h.app.router.active_idx();
    rig.h.app.router.get_mut(active).root = link.clone();
    let _reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty(), "opened in the retargeted folder");
    assert!(rig.h.app.held_opens.is_empty());
}

/// Review 2 finding 7: a `view open` of a view the plugin contributes (not
/// the plugin's own id) is held, and Allow opens it.
#[test]
fn a_held_open_of_a_contributed_view_id_opens_after_allow() {
    let mut rig = Rig::new();
    let reply = crate::testing::reply::expect("spawn-pane-response");
    let mut request = rig.spawn_request(&reply);
    if let plexi_protocol::HostRequest::SpawnPane { type_id, .. } = &mut request {
        *type_id = format!("{ID}.main");
    }
    rig.h.inject_ipc(request);
    rig.h.run_frames(2);
    let ask = Rig::ask().expect("the open filed its load ask");
    rig.h.run_frames(3);
    assert_eq!(rig.h.app.held_opens.len(), 1, "the hold ended by itself");
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.until("the reply", |_| {
        crate::testing::reply::peek(&reply).is_some()
    });
    let reply = crate::testing::reply::json(&reply);
    let pane = reply["pane_id"].as_u64().expect("a pane id");
    assert_eq!(rig.panes(), vec![pane]);
}

/// Review 2 finding 6: a socket caller names, as its reply label, a label a
/// saved command is waiting on in-process. The waiter is chosen by where
/// the request came from, so the socket caller leaving drops the hold; the
/// in-process slot does not keep it alive.
#[test]
fn a_socket_caller_reusing_an_in_process_label_is_held_as_a_socket() {
    let mut rig = Rig::new();
    let terminal = rig.h.add_focused_terminal();
    let label = crate::testing::reply::expect("spawn-pane-response");
    let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    let line = serde_json::to_string(&rig.spawn_request(&label)).unwrap();
    let ancestry = [rig.h.shell_pid(terminal)];
    crate::app::handle_socket_line(&line, &rig.h.ipc_tx, Some(&ancestry), &mut server);
    drop(server);
    rig.h.run_frames(2);
    let ask = Rig::ask().expect("the open filed its load ask");
    assert_eq!(rig.h.app.held_opens.len(), 1);
    drop(client);
    rig.h.run_frames(3);
    assert!(
        rig.h.app.held_opens.is_empty(),
        "an in-process slot kept a gone socket caller's hold"
    );
    Rig::monitor()
        .approve_pending(&ask, ApprovalChoice::Always)
        .unwrap();
    rig.h.run_frames(3);
    assert!(rig.panes().is_empty());
}

/// Review F4: closing the window a CLI open was held for ends it.
#[test]
fn closing_the_window_a_cli_open_was_held_for_ends_it() {
    let mut rig = Rig::new();
    rig.h
        .app
        .new_page_right(crate::broker::pane_authority::GrantSource::DesktopInput);
    let window = rig.h.app.active_window;
    let _reply = rig.open_in_process();
    let ask = Rig::ask().unwrap();
    rig.h.app.delete_window(window);
    rig.h.run_frames(2);
    rig.assert_ask_stays_and_late_allow_opens_nothing(&ask);
}

/// Review F7: only a profile install (one copy) is held. An id that resolves
/// to a plugin needing folder trust keeps alpha's refusal: nothing is held.
#[test]
fn an_open_that_needs_folder_trust_is_refused_not_held() {
    let mut rig = Rig::new();
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().join(ID);
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["manifest.toml", "main.py"] {
        std::fs::copy(
            rig.h.profile_dir().join("plugins").join(ID).join(file),
            dir.join(file),
        )
        .unwrap();
    }
    rig.h.app.registries =
        crate::app::registry_views::RegistryViews::new_with_global(folder.path());
    rig.open_from_palette();
    rig.h.run_frames(2);
    assert!(
        rig.h.app.held_opens.is_empty(),
        "a folder-trust open was held"
    );
    assert!(rig.panes().is_empty());
    let hint = rig.h.app.attention_queue.transient_hint.clone();
    assert!(
        hint.as_ref()
            .is_some_and(|(text, _)| text.contains("The request is waiting there")),
        "alpha's refusal: {hint:?}"
    );
    let _reply = rig.open_in_process();
    assert!(
        rig.h.app.held_opens.is_empty(),
        "a folder-trust CLI open was held"
    );
}
