//! Stint 1798: an agent opened from the host's own UI takes its authority
//! from who acted. A person at the desktop opens it as themselves, whatever
//! pane had focus. Input injected through the command socket never does.

use super::harness_tests::{
    agent_spawn_reply, pane_total, read_json_response, researcher_history_record, seed_pi_session,
    use_inert_agent_shell, AgentFocusFixture,
};
use super::*;
use crate::broker::pane_authority::{PaneAuthority, Provenance};
use plexi_host_model::picker::{InputOrigin, PickerCommand, AGENTS_SOURCE};

/// How the palette's Enter arrives.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Enter {
    Person,
    /// `pane key <editor> enter` from outside Plexi, as in the stint 1401 run.
    PaneKey,
    /// `host key enter`.
    HostKey,
}

struct Desk {
    h: HostHarness,
    fx: AgentFocusFixture,
    editor: PaneId,
    _shell: crate::host::shell::TestShellOverrideGuard,
}

/// A workspace whose focused pane is a text editor, which holds no grant.
fn desk() -> Desk {
    // The fixture's profile replaces the harness's.
    let mut h = HostHarness::new();
    let fx = AgentFocusFixture::new();
    let shell = use_inert_agent_shell(fx.home.path());
    h.add_test_pane();
    let file = h.workspace_root().join("area.md");
    std::fs::write(&file, "notes\n").unwrap();
    h.app.open_text_editor_at_path(file).expect("editor");
    h.run_frames(2);
    let editor = h.app.active_focused_pane_id().expect("focused editor");
    assert!(
        h.app.pane_authority(editor).is_none(),
        "an editor has no grant"
    );
    Desk {
        h,
        fx,
        editor,
        _shell: shell,
    }
}

fn panes(h: &HostHarness) -> Vec<PaneId> {
    h.app
        .windows
        .iter()
        .flat_map(|w| w.panes.keys().copied())
        .collect()
}

fn inject_key(h: &HostHarness, how: Enter, editor: PaneId) {
    let request = match how {
        Enter::PaneKey => HostRequest::KeyPane {
            pane_id: editor,
            key: "enter".into(),
            response_file: None,
        },
        _ => HostRequest::HostKey {
            key: "enter".into(),
            response_file: String::new(),
        },
    };
    h.inject_socket(
        request,
        Some(crate::broker::caller::PeerWitness::capture(
            std::process::id(),
        )),
    );
}

/// Choose `researcher` in the palette's Agents stop and press Enter. Returns
/// the pane it opened.
fn open_from_palette(desk: &mut Desk, how: Enter) -> Option<PaneId> {
    let Desk { h, editor, .. } = desk;
    h.focus_pane(*editor);
    h.run_frames(1);
    let before = panes(h);
    h.app.open_command_palette("");
    h.app
        .apply_palette_command(PickerCommand::SetStop(AGENTS_SOURCE));
    h.app.set_palette_query("researcher");
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(10));
    while h.app.palette_agents_load_pending() || h.app.palette_selected_index().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the Agents row never loaded"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.run_frames(1);
    }
    match how {
        Enter::Person => {
            h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
        }
        injected => inject_key(h, injected, *editor),
    }
    h.run_frames(4);
    assert!(
        !h.app.command_palette_open(),
        "{how:?}: Enter was delivered"
    );
    let opened: Vec<_> = panes(h)
        .into_iter()
        .filter(|id| !before.contains(id))
        .collect();
    assert!(opened.len() <= 1, "{how:?}: {opened:?}");
    opened.first().copied()
}

fn grant(h: &HostHarness, pane: PaneId) -> PaneAuthority {
    h.app
        .terminal_incarnation(pane)
        .and_then(|t| t.authority())
        .expect("terminal with a grant")
        .grant()
        .clone()
}

/// `pane` is the person's: unsealed, with no parent and nothing of the editor's.
fn assert_desktop_opened(h: &HostHarness, pane: PaneId, editor: PaneId) {
    let grant = grant(h, pane);
    assert_eq!(grant.sealed_reason(), None, "{grant:?}");
    assert_eq!(grant.provenance, Provenance::DesktopInput);
    assert_eq!((grant.parent, grant.spawned_by.as_str()), (None, "human"));
    // It stays an agent: no desktop ownership and no secrets.
    assert!(!grant.is_desktop());
    assert!(!grant.secrets.workspace_terminal_env && !grant.secrets.folder);
    let t = h.app.terminal_incarnation(pane).unwrap();
    assert_eq!(t.parent_pane_id, None);
    assert!(!h.app.child_agent_strips().contains_key(&editor), "no chip");
    assert_eq!(h.app.active_focused_pane_id(), Some(pane));
}

fn assert_sealed_under(h: &HostHarness, pane: PaneId, editor: PaneId) {
    let grant = grant(h, pane);
    assert!(grant.sealed_reason().is_some(), "{grant:?}");
    assert_eq!(
        grant.provenance,
        Provenance::VerifiedPane { pane_id: editor }
    );
    assert_eq!(grant.parent, Some(editor));
}

/// Give `pane`'s chat a session and close it, so the next open resumes it.
fn close_resumable(desk: &mut Desk, pane: PaneId) -> crate::cli::agent::TestPiSessionsDirGuard {
    let sessions = seed_pi_session(&desk.fx.home.path().join("pi-sessions"), "sess-1798");
    let t = desk
        .h
        .app
        .windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane))
        .and_then(Pane::as_terminal_mut)
        .unwrap();
    t.agent_session_id = Some("sess-1798".into());
    desk.h.app.close_pane_by_id(pane);
    desk.h.run_frames(1);
    sessions
}

fn resumed_session(h: &HostHarness, pane: PaneId) -> Option<String> {
    h.app
        .terminal_incarnation(pane)
        .unwrap()
        .agent_session_id
        .clone()
}

#[test]
fn a_person_opening_an_agent_over_an_editor_is_not_sealed() {
    let mut desk = desk();
    let pane = open_from_palette(&mut desk, Enter::Person).expect("opened");
    assert_desktop_opened(&desk.h, pane, desk.editor);
    let h = &desk.h;
    let window = |id| h.app.find_pane_in_any_window(id).map(|(win, _)| win);
    assert_eq!(
        window(pane),
        window(desk.editor),
        "it opens beside the editor"
    );
}

#[test]
fn a_person_resuming_an_agent_over_an_editor_is_not_sealed() {
    let mut desk = desk();
    let first = open_from_palette(&mut desk, Enter::Person).expect("opened");
    let _sessions = close_resumable(&mut desk, first);
    let resumed = open_from_palette(&mut desk, Enter::Person).expect("resumed");
    assert_eq!(
        resumed_session(&desk.h, resumed).as_deref(),
        Some("sess-1798")
    );
    assert_desktop_opened(&desk.h, resumed, desk.editor);
}

#[test]
fn an_agent_opened_by_injected_pane_input_stays_sealed() {
    let mut desk = desk();
    let pane = open_from_palette(&mut desk, Enter::PaneKey).expect("opened");
    assert_sealed_under(&desk.h, pane, desk.editor);
    // What it opens from its own shell is sealed too.
    let request = desk.fx.start();
    let reply = agent_spawn_reply(&request);
    desk.h.inject_from_pane(pane, request);
    desk.h.run_frames(2);
    let child = read_json_response(&reply)["pane_id"]
        .as_u64()
        .expect("child");
    assert_sealed_under(&desk.h, child, pane);
}

#[test]
fn an_agent_resumed_by_injected_pane_input_stays_sealed() {
    let mut desk = desk();
    // The record itself is unrestricted: only the input decides.
    let _sessions = seed_pi_session(&desk.fx.home.path().join("pi-sessions"), "sess-1798");
    let cwd = desk.h.workspace_root().canonicalize().unwrap();
    desk.h
        .app
        .fleet_history
        .borrow_mut()
        .push(researcher_history_record(&cwd, "sess-1798", "pi"));
    let pane = open_from_palette(&mut desk, Enter::PaneKey).expect("resumed");
    assert_eq!(resumed_session(&desk.h, pane).as_deref(), Some("sess-1798"));
    assert_sealed_under(&desk.h, pane, desk.editor);
}

/// `host key` reaches no pane, so none supplies authority: not the focused
/// one, and not a desktop terminal.
#[test]
fn an_agent_opened_by_host_key_is_refused() {
    let mut desk = desk();
    let terminal = desk.h.add_focused_terminal();
    for focused in [desk.editor, terminal] {
        desk.editor = focused;
        let log = crate::testing::test_log::capture();
        assert_eq!(open_from_palette(&mut desk, Enter::HostKey), None);
        assert!(log
            .lines()
            .into_iter()
            .any(|line| line.contains("refused origin=injected_input")));
    }
}

/// A saved command's `agent open` step acts for the input that ran it.
#[test]
fn a_saved_command_opens_an_agent_for_who_ran_it() {
    for person in [true, false] {
        let mut desk = desk();
        let (h, editor) = (&mut desk.h, desk.editor);
        h.write_saved_command_fixture(
            "open-researcher",
            toml::Table::from_iter([(
                "steps".into(),
                vec![format!(
                    "agent open researcher --cwd '{}'",
                    desk.fx.proj_dir.display()
                )]
                .into(),
            )]),
        );
        let before = panes(h);
        let origin = if person {
            InputOrigin::Human
        } else {
            InputOrigin::Synthetic(Some(editor))
        };
        let ctx = h.app.ctx.clone();
        h.app.dispatch_input_action(
            crate::host::keys::Action::RunUserCommand("open-researcher".into(), None),
            &ctx,
            origin,
        );
        h.run_frames(3);
        assert_eq!(pane_total(h), before.len() + 1, "person={person}");
        let opened = panes(h)
            .into_iter()
            .find(|id| !before.contains(id))
            .unwrap();
        if person {
            assert_desktop_opened(h, opened, editor);
        } else {
            assert_sealed_under(h, opened, editor);
        }
    }
}

/// An agent-spawned child keeps its parent: grant ceiling, lineage and chip.
#[test]
fn an_agent_spawned_child_keeps_its_parent() {
    let mut desk = desk();
    let parent = desk.h.add_focused_terminal();
    let request = desk.fx.start();
    let reply = agent_spawn_reply(&request);
    desk.h.inject_from_pane(parent, request);
    desk.h.run_frames(2);
    let child = read_json_response(&reply)["pane_id"]
        .as_u64()
        .expect("child");
    let grant = grant(&desk.h, child);
    assert_eq!(
        grant.provenance,
        Provenance::VerifiedPane { pane_id: parent }
    );
    assert_eq!(grant.parent, Some(parent));
    assert!(desk.h.app.child_agent_strips().contains_key(&parent));
}
