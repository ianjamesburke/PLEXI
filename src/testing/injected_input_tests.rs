//! Stint 1896: input injected through the command socket drives the host's
//! own UI, but nothing it opens is the person's. `pane key` and `host key`
//! are operator verbs: any same-user caller reaches them with no grant, so
//! the bound is on what the input opens.

use super::*;
use crate::broker::caller::PeerWitness;
use crate::broker::pane_authority::{PaneAuthority, Provenance};
use crate::host::keys::Action;
use plexi_host_model::picker::InputOrigin;

/// Every chord that opens a terminal, a page or a context, with the action it
/// is bound to.
fn opening_chords() -> Vec<(&'static str, Action, egui::Key, egui::Modifiers)> {
    use egui::{Key, Modifiers};
    let cmd = Modifiers::COMMAND;
    vec![
        ("cmd+d", Action::SplitHorizontal, Key::D, cmd),
        (
            "cmd+shift+d",
            Action::SplitVertical,
            Key::D,
            cmd | Modifiers::SHIFT,
        ),
        ("cmd+\\", Action::SplitRight, Key::Backslash, cmd),
        (
            "cmd+shift+\\",
            Action::SplitDown,
            Key::Backslash,
            cmd | Modifiers::SHIFT,
        ),
        ("cmd+t", Action::NewTab, Key::T, cmd),
        ("cmd+n", Action::NewPageRight, Key::N, cmd),
        (
            "cmd+shift+n",
            Action::NewContext,
            Key::N,
            cmd | Modifiers::SHIFT,
        ),
        (
            "cmd+shift+alt+n",
            Action::NewChildContext,
            Key::N,
            cmd | Modifiers::SHIFT | Modifiers::ALT,
        ),
    ]
}

/// Who sends the key over the socket.
#[derive(Clone, Copy, Debug)]
enum Sender {
    /// The shell of a terminal pane.
    Pane,
    /// A process outside Plexi.
    Outside,
    /// A peer the kernel did not name.
    Unidentified,
}

const SENDERS: [Sender; 3] = [Sender::Pane, Sender::Outside, Sender::Unidentified];

/// A view, which holds no grant, and a person's terminal beside it.
struct Desk {
    h: HostHarness,
    view: PaneId,
    terminal: PaneId,
    _shell: crate::host::shell::TestShellOverrideGuard,
    _home: tempfile::TempDir,
}

fn desk() -> Desk {
    let mut h = HostHarness::new();
    let home = tempfile::tempdir().unwrap();
    let shell = super::harness_tests::use_inert_agent_shell(home.path());
    let view = h.add_test_pane();
    h.focus_pane(view);
    let terminal = h.add_focused_terminal();
    h.run_frames(2);
    assert!(h.app.pane_authority(view).is_none());
    assert!(grant(&h, terminal).is_desktop());
    Desk {
        h,
        view,
        terminal,
        _shell: shell,
        _home: home,
    }
}

fn panes(h: &HostHarness) -> Vec<PaneId> {
    h.app
        .windows
        .iter()
        .flat_map(|w| w.panes.keys().copied())
        .collect()
}

fn grant(h: &HostHarness, pane: PaneId) -> PaneAuthority {
    h.app
        .terminal_incarnation(pane)
        .and_then(|t| t.authority())
        .expect("terminal with a grant")
        .grant()
        .clone()
}

/// The grants of the terminals opened since `before`.
fn opened(h: &HostHarness, before: &[PaneId]) -> Vec<PaneAuthority> {
    panes(h)
        .into_iter()
        .filter(|id| !before.contains(id) && h.app.terminal_incarnation(*id).is_some())
        .map(|id| grant(h, id))
        .collect()
}

fn holds_nothing(grant: &PaneAuthority, receiver: PaneId) {
    assert!(!grant.is_desktop(), "{grant:?}");
    assert!(
        !grant.secrets.workspace_terminal_env && !grant.secrets.folder,
        "{grant:?}"
    );
    assert_eq!(
        grant.provenance,
        Provenance::VerifiedPane { pane_id: receiver }
    );
    assert!(grant.sealed_reason().is_some(), "{grant:?}");
}

fn send(desk: &Desk, sender: Sender, request: HostRequest) {
    let peer = match sender {
        Sender::Pane => {
            desk.h.inject_from_pane(desk.terminal, request);
            return;
        }
        Sender::Outside => Some(PeerWitness::capture(std::process::id())),
        Sender::Unidentified => None,
    };
    desk.h.inject_socket(request, peer);
}

/// `pane key <view> <chord>`: what it opens is bounded by the view.
#[test]
fn a_chord_sent_by_pane_key_opens_nothing_the_person_owns() {
    for sender in SENDERS {
        for (chord, action, ..) in opening_chords() {
            // Mirroring a view opens a view, which has no grant to hold.
            if matches!(action, Action::SplitRight | Action::SplitDown) {
                continue;
            }
            let mut desk = desk();
            desk.h.focus_pane(desk.view);
            desk.h.run_frames(2);
            let before = panes(&desk.h);
            send(
                &desk,
                sender,
                HostRequest::KeyPane {
                    pane_id: desk.view,
                    key: chord.into(),
                    response_file: None,
                },
            );
            desk.h.run_frames(4);
            let grants = opened(&desk.h, &before);
            assert_eq!(grants.len(), 1, "{sender:?} {chord}");
            holds_nothing(&grants[0], desk.view);
        }
    }
}

/// `host key <chord>` reaches no pane, so nothing is opened.
#[test]
fn a_chord_sent_by_host_key_opens_nothing() {
    for sender in SENDERS {
        for (chord, ..) in opening_chords() {
            let mut desk = desk();
            let before = panes(&desk.h);
            let contexts = desk.h.app.router.len();
            let log = crate::testing::test_log::capture();
            send(
                &desk,
                sender,
                HostRequest::HostKey {
                    key: chord.into(),
                    response_file: String::new(),
                },
            );
            desk.h.run_frames(4);
            assert_eq!(panes(&desk.h), before, "{sender:?} {chord}");
            assert_eq!(desk.h.app.router.len(), contexts, "{sender:?} {chord}");
            assert!(
                log.lines()
                    .into_iter()
                    .any(|line| line.contains("refused origin=injected_input")),
                "{sender:?} {chord}: the refusal is traced"
            );
        }
    }
}

/// A person's own chord still opens their terminal, with its secrets.
#[test]
fn a_chord_a_person_presses_opens_their_own_terminal() {
    for (chord, _, key, modifiers) in opening_chords() {
        let mut desk = desk();
        let before = panes(&desk.h);
        desk.h.press_key(key, modifiers);
        desk.h.run_frames(4);
        let grants = opened(&desk.h, &before);
        assert_eq!(grants.len(), 1, "{chord}");
        assert_eq!(grants[0].provenance, Provenance::DesktopInput, "{chord}");
        assert!(grants[0].is_desktop(), "{chord}");
        assert!(grants[0].secrets.workspace_terminal_env, "{chord}");
        assert_eq!(grants[0].spawned_by, "human", "{chord}");
    }
}

/// The sidebar's new-context button, under an injected click.
#[test]
fn an_injected_click_on_new_context_is_not_the_persons() {
    for receiver in [true, false] {
        let mut desk = desk();
        let before = panes(&desk.h);
        desk.h.app.synthetic_input_frame = true;
        desk.h.app.synthetic_input_pane = receiver.then_some(desk.view);
        desk.h.app.new_context_from_input();
        let grants = opened(&desk.h, &before);
        if receiver {
            assert_eq!(grants.len(), 1);
            holds_nothing(&grants[0], desk.view);
        } else {
            assert!(grants.is_empty());
        }
    }
}

fn run_saved(desk: &mut Desk, definition: toml::Table, origin: InputOrigin) -> Vec<PaneId> {
    desk.h.write_saved_command_fixture("probe", definition);
    let before = panes(&desk.h);
    let ctx = desk.h.app.ctx.clone();
    desk.h
        .app
        .dispatch_input_action(Action::RunUserCommand("probe".into(), None), &ctx, origin);
    desk.h.run_frames(6);
    before
}

fn steps(step: &str) -> toml::Table {
    toml::Table::from_iter([("steps".into(), vec![step.to_string()].into())])
}

/// A saved command that opens a terminal: as one line, and as a step.
fn saved_terminals() -> Vec<toml::Table> {
    vec![
        toml::Table::from_iter([("run".into(), "true".into()), ("split".into(), true.into())]),
        steps("pane new true"),
    ]
}

#[test]
fn a_saved_command_opens_a_terminal_for_who_ran_it() {
    for definition in saved_terminals() {
        let mut desk = desk();
        desk.h.focus_pane(desk.view);
        let before = run_saved(&mut desk, definition.clone(), InputOrigin::Human);
        let grants = opened(&desk.h, &before);
        assert_eq!(grants.len(), 1, "{definition:?}");
        assert!(grants[0].is_desktop(), "{definition:?}");

        let mut desk = self::desk();
        desk.h.focus_pane(desk.view);
        let injected = InputOrigin::Synthetic(Some(desk.view));
        let before = run_saved(&mut desk, definition.clone(), injected);
        let grants = opened(&desk.h, &before);
        assert_eq!(grants.len(), 1, "{definition:?}");
        holds_nothing(&grants[0], desk.view);

        let mut desk = self::desk();
        let before = run_saved(&mut desk, definition.clone(), InputOrigin::Synthetic(None));
        assert_eq!(panes(&desk.h), before, "{definition:?}");
    }
}

#[test]
fn a_saved_view_open_is_refused_for_input_no_pane_received() {
    for (origin, opens) in [(InputOrigin::Human, 1), (InputOrigin::Synthetic(None), 0)] {
        let mut desk = desk();
        let before = run_saved(
            &mut desk,
            steps("view open file_browser --split right"),
            origin,
        );
        assert_eq!(panes(&desk.h).len(), before.len() + opens, "{origin:?}");
    }
}

/// Text a saved command types into the person's shell runs as the person.
#[test]
fn a_saved_command_types_into_a_shell_only_for_a_person() {
    let one_line = || toml::Table::from_iter([("run".into(), "echo probe".into())]);
    for (origin, typed) in [
        (InputOrigin::Human, true),
        (InputOrigin::Synthetic(None), false),
    ] {
        for step in [false, true] {
            let mut desk = desk();
            let terminal = desk.terminal;
            let definition = if step {
                steps(&format!("pane send {terminal} 'echo probe'"))
            } else {
                one_line()
            };
            desk.h.terminal_backend(terminal).enable_input_tap();
            let before = run_saved(&mut desk, definition, origin);
            assert_eq!(panes(&desk.h), before, "{origin:?} step={step}");
            let tapped = desk.h.terminal_backend(terminal).take_input_tap();
            assert_eq!(
                String::from_utf8_lossy(&tapped).contains("echo probe"),
                typed,
                "{origin:?} step={step}"
            );
        }
    }
    // Injected into a view: the step may not reach another pane's shell.
    let mut desk = desk();
    let terminal = desk.terminal;
    desk.h.focus_pane(desk.view);
    desk.h.terminal_backend(terminal).enable_input_tap();
    let injected = InputOrigin::Synthetic(Some(desk.view));
    run_saved(
        &mut desk,
        steps(&format!("pane send {terminal} 'echo probe'")),
        injected,
    );
    assert!(desk
        .h
        .terminal_backend(terminal)
        .take_input_tap()
        .is_empty());
}

/// A shell step is a child of the host, under no pane's grant.
#[test]
fn a_saved_shell_step_runs_only_for_a_person() {
    for person in [true, false] {
        let mut desk = desk();
        desk.h.focus_pane(desk.view);
        let marker = desk.h.workspace_root().join("ran");
        let origin = if person {
            InputOrigin::Human
        } else {
            InputOrigin::Synthetic(Some(desk.view))
        };
        run_saved(
            &mut desk,
            steps(&format!("touch '{}'", marker.display())),
            origin,
        );
        let deadline =
            std::time::Instant::now() + load_aware_timeout(std::time::Duration::from_secs(2));
        while person && !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            desk.h.run_frames(1);
        }
        if !person {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        assert_eq!(marker.exists(), person);
    }
}
