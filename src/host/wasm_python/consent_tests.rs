//! Stints 1489 and 1238: a Python plugin's consent capabilities
//! (`consent::CONSENT_CAPABILITIES`) are ordinary broker requests. Each use is admitted by `PermissionMonitor` from
//! its grant store; an ask is a broker pending row the pane's prompt renders,
//! and a key press on that prompt settles exactly that row. One test per
//! finding of the Codex review of PR 3228.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use super::consent;
use crate::broker::consent::ARM_DELAY;
use crate::broker::gate::{
    ApprovalChoice, NeedsYouResolution, PermissionCaller, PermissionMonitor, PermissionMutation,
};
use crate::host::pane::{Pane, ViewRuntime};
use plexi_host_model::model::PaneId;
use crate::testing::HostHarness;

const PLUGIN: &str = "consent-probe";

const PROBE: &str = r#"from plexi_sdk.effects import FileRead, FileWrite, HttpFetch, OpenFilePicker, RequestCapability, SetTitle
from plexi_sdk.events import CapabilityDenied, CapabilityGranted, FilePickCancelled, FilePicked
from plexi_sdk.events import FileReadResult, FileWriteResult, HostLogResult, HttpResponse
from plexi_sdk.ui import Column

seen = []

def init(size, args):
    return [SetTitle("sent"), INIT]

def note(text):
    seen.append(text)
    return [SetTitle(" ".join(seen))]

def update(event):
    if isinstance(event, HttpResponse):
        if event.refused:
            return note("refused")
        if event.error:
            return note("error")
        return note(f"http:{event.status}")
    if isinstance(event, FileWriteResult):
        return note("write:" + ("error" if event.error else "ok"))
    if isinstance(event, FileReadResult):
        return note("read:" + ("error" if event.content is None else event.content.decode()))
    if isinstance(event, HostLogResult):
        return note("log:" + ("refused" if event.refused else "error" if event.error else "ok"))
    if isinstance(event, FilePicked):
        return note(f"picked:{len(event.paths)}")
    if isinstance(event, FilePickCancelled):
        return note("cancelled")
    if isinstance(event, CapabilityGranted):
        return note(f"granted:{event.name}")
    if isinstance(event, CapabilityDenied):
        return note(f"denied:{event.name}")
    return []

def view():
    return Column([])
"#;

/// Write the probe plugin. `init` is the Python list body of effects the
/// plugin sends at launch.
pub(super) fn write_probe(dir: &std::path::Path, capability: &str, hosts: &[&str], init: &str) {
    let hosts = hosts
        .iter()
        .map(|host| format!("\"{host}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{PLUGIN}\"\nname = \"Consent Probe\"\nversion = \"0.1.0\"\n\n[plugin.capabilities]\ncapabilities = [\"{capability}\"]\nallowed_hosts = [{hosts}]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{PLUGIN}.main\"\ndefault = true\n"
        ),
    )
    .expect("write manifest");
    std::fs::write(dir.join("main.py"), PROBE.replace("INIT", init)).expect("write main.py");
}

/// A loopback server that answers every request `200 ok` and records paths.
fn loopback_server() -> (u16, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let read = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..read]).to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            seen.lock().unwrap().push(path);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            );
        }
    });
    (port, hits)
}

fn hits(server: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    server.lock().unwrap().clone()
}

fn fetch(port: u16, path: &str) -> String {
    format!("HttpFetch(\"http://127.0.0.1:{port}{path}\")")
}

pub(super) fn launch(h: &mut HostHarness, dir: &std::path::Path) -> PaneId {
    h.app.trust_plugin_path_for_test(&dir.to_string_lossy());
    h.app
        .launch_view_by_path_with_layout_no_review_modal(&dir.to_string_lossy(), None, None, &[])
        .expect("launch probe")
        .expect("probe pane id")
}

pub(super) fn python(h: &mut HostHarness, pane: PaneId) -> &mut super::LivePythonPane {
    let window = h
        .app
        .windows
        .iter()
        .position(|window| window.panes.contains_key(&pane))
        .unwrap_or_else(|| panic!("pane {pane} is in no window"));
    match h.app.windows[window]
        .panes
        .get_mut(&pane)
        .and_then(Pane::as_view_mut)
        .map(|view| &mut view.runtime)
    {
        Some(ViewRuntime::Python(p)) => p,
        _ => panic!("pane {pane} is not a Python pane"),
    }
}

pub(super) fn title(h: &mut HostHarness, pane: PaneId) -> String {
    python(h, pane).display_name()
}

pub(super) fn wait_until(h: &mut HostHarness, what: &str, mut done: impl FnMut(&mut HostHarness) -> bool) {
    let start = std::time::Instant::now();
    while !done(h) {
        h.run_frames(1);
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The pending id and tool the pane's prompt shows.
pub(super) fn prompt(h: &mut HostHarness, pane: PaneId) -> Option<(String, String)> {
    python(h, pane)
        .pending_capability_prompt()
        .map(|(_, view)| (view.pending_request_id, view.tool))
}

pub(super) fn wait_for_prompt(h: &mut HostHarness, pane: PaneId, capability: &str) -> String {
    wait_until(h, &format!("the {capability} prompt"), |h| {
        prompt(h, pane).is_some_and(|(_, tool)| tool == capability)
    });
    prompt(h, pane).expect("prompt").0
}

pub(super) fn wait_for_title(h: &mut HostHarness, pane: PaneId, prefix: &str) -> String {
    let start = std::time::Instant::now();
    while !title(h, pane).contains(prefix) {
        h.run_frames(1);
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
            "timed out waiting for a title containing {prefix:?}; title is {:?}, prompt {:?}",
            title(h, pane),
            prompt(h, pane)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    title(h, pane)
}

/// Answer `pane`'s prompt the way a person does: focus the pane so its
/// prompt owns the keyboard, let it arm, then press the dialog's key on a
/// real frame. Enter is "Grant once", Shift+Enter "Always allow", Esc "Deny
/// once", Shift+Esc "Always deny".
pub(super) fn press_on_prompt(h: &mut HostHarness, pane: PaneId, key: egui::Key, shift: bool) {
    h.focus_pane(pane);
    h.run_frames(2);
    assert!(
        python(h, pane).has_pending_capability_prompt(),
        "no prompt to answer"
    );
    python(h, pane).backdate_capability_guard(ARM_DELAY);
    let modifiers = if shift {
        egui::Modifiers::SHIFT
    } else {
        egui::Modifiers::NONE
    };
    h.press_key(key, modifiers);
    // Release it, so the next press of the same key is fresh, not a repeat.
    h.frame(egui::RawInput {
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

pub(super) fn monitor() -> Arc<PermissionMonitor> {
    PermissionMonitor::for_profile(&crate::config::config_dir()).expect("tests run as the host")
}

fn human() -> PermissionCaller {
    PermissionCaller {
        revoke_scope: crate::broker::gate::RevokeScope::Any,
        owner: crate::broker::principal::RecordOwner::Host("human".into()),
    }
}

/// A guest `http_request` handled as if the plugin had just sent it.
fn guest_fetch(h: &mut HostHarness, pane: PaneId, port: u16, path: &str) {
    python(h, pane).handle_message(json!({
        "type": "http_request",
        "request_id": format!("guest-{path}"),
        "method": "GET",
        "url": format!("http://127.0.0.1:{port}{path}"),
    }));
}

/// Finding 1. A and B wait on the same ask. "Deny once" in A, then "Always
/// allow" for B (the broker click the Needs-you bar makes), both before A
/// drains again: A's request is refused and never sent.
#[test]
fn deny_once_is_final_when_a_standing_allow_lands_before_the_next_drain() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let a = launch(&mut h, dir.path());
    let b = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, a, "net.http");
    let b_pending = wait_for_prompt(&mut h, b, "net.http");

    press_on_prompt(&mut h, a, egui::Key::Escape, false);
    monitor()
        .approve_pending(&b_pending, ApprovalChoice::Always)
        .expect("always allow for B");

    assert_eq!(wait_for_title(&mut h, a, "refused"), "refused");
    assert_eq!(wait_for_title(&mut h, b, "http:"), "http:200");
    h.run_frames(5);
    assert_eq!(hits(&server), vec!["/x"], "only B's request was sent");
}

/// Finding 2. Two different requests wait; one "Grant once" sends exactly
/// the request it was shown for. The other still waits, and the same
/// request again asks.
#[test]
fn grant_once_admits_exactly_one_request() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(
        dir.path(),
        "net.http",
        &["127.0.0.1"],
        &format!("{}, {}", fetch(port, "/a"), fetch(port, "/b")),
    );
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_until(&mut h, "two asks", |h| {
        python(h, pane).consent.waiting.len() == 2
    });
    let first = wait_for_prompt(&mut h, pane, "net.http");
    let shown = python(&mut h, pane).consent.waiting[0].message.clone();

    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "http:"), "http:200");
    h.run_frames(5);
    assert_eq!(hits(&server), vec!["/a"]);
    let (second, _) = prompt(&mut h, pane).expect("the second request still asks");
    assert_ne!(second, first);

    // The very request the grant was for, sent again.
    python(&mut h, pane).handle_message(shown);
    h.run_frames(5);
    assert_eq!(hits(&server), vec!["/a"], "the once grant is spent");
    assert_eq!(python(&mut h, pane).consent.waiting.len(), 2);
}

/// Finding 3. Grant once in A, "Always allow" in B, then revoke that grant:
/// A's next request asks and sends nothing.
#[test]
fn revoke_is_seen_after_a_once_grant() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let a = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, a, "net.http");
    let shown = python(&mut h, a).consent.waiting[0].message.clone();
    press_on_prompt(&mut h, a, egui::Key::Enter, false);
    wait_for_title(&mut h, a, "http:");

    let b = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, b, "net.http");
    press_on_prompt(&mut h, b, egui::Key::Enter, true);
    wait_for_title(&mut h, b, "http:");
    assert_eq!(hits(&server).len(), 2);

    let grant = monitor()
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| entry.kind == "allow" && entry.actor_id == PLUGIN)
        .expect("the always grant is listed");
    assert!(matches!(
        monitor().mutate_entry(&grant.id, "revoke", &human()),
        PermissionMutation::Applied { .. }
    ));

    // The very request A was granted once, sent again.
    python(&mut h, a).handle_message(shown);
    h.run_frames(5);
    assert_eq!(hits(&server).len(), 2, "nothing is sent after the revoke");
    assert!(
        python(&mut h, a).has_pending_capability_prompt(),
        "A asks again"
    );
}

/// Finding 4. "Always allow" is bound to the host list it showed: a wider
/// list, then an empty one, each ask again and show the new list.
#[test]
fn always_allow_is_bound_to_the_host_list() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let first = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, first, "net.http");
    press_on_prompt(&mut h, first, egui::Key::Enter, true);
    wait_for_title(&mut h, first, "http:");
    assert!(
        monitor()
            .host_records()
            .entries()
            .iter()
            .any(|entry| entry.kind == "allow"
                && entry.actor_id == PLUGIN
                && entry.resource_id.as_deref() == Some("127.0.0.1")),
        "the stored grant names the host list"
    );

    h.app.close_pane_by_id(first);
    h.run_frames(2);
    for (hosts, shown) in [
        (
            &["127.0.0.1", "localhost"][..],
            "Hosts: 127.0.0.1, localhost and their subdomains",
        ),
        (&[][..], "Hosts: any host (the manifest lists none)"),
    ] {
        write_probe(dir.path(), "net.http", hosts, &fetch(port, "/x"));
        let pane = launch(&mut h, dir.path());
        wait_for_prompt(&mut h, pane, "net.http");
        let (_, view) = python(&mut h, pane)
            .pending_capability_prompt()
            .expect("asks again");
        let lines = consent::prompt_lines(&view);
        assert!(lines.iter().any(|line| line == shown), "{lines:?}");
        h.run_frames(5);
        assert_eq!(hits(&server).len(), 1, "{hosts:?} sent nothing");
        h.app.close_pane_by_id(pane);
        h.run_frames(2);
    }
}

/// "Always allow" in one pane ends the same ask in another pane of the plugin.
#[test]
fn always_allow_in_one_pane_releases_the_same_ask_in_another() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let a = launch(&mut h, dir.path());
    let b = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, a, "net.http");
    wait_for_prompt(&mut h, b, "net.http");

    press_on_prompt(&mut h, b, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, a, "http:"), "http:200");
    assert_eq!(wait_for_title(&mut h, b, "http:"), "http:200");
    assert!(!python(&mut h, a).has_pending_capability_prompt());
    assert_eq!(hits(&server).len(), 2);
}

/// A remembered grant survives a restart and answers a new pane.
#[test]
fn always_allow_survives_restart_in_a_new_pane() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let first = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, first, "net.http");
    press_on_prompt(&mut h, first, egui::Key::Enter, true);
    wait_for_title(&mut h, first, "http:");

    PermissionMonitor::reload_for_test(&crate::config::config_dir());
    let second = launch(&mut h, dir.path());
    assert_eq!(wait_for_title(&mut h, second, "http:"), "http:200");
    assert!(!python(&mut h, second).has_pending_capability_prompt());
    assert_eq!(hits(&server).len(), 2);
}

/// Finding 6. An "Always allow" whose audit cannot be written, and an
/// "Always deny" whose grant file cannot be sealed (it holds in memory), keep
/// the prompt open with the error and run nothing. Choosing Always again once
/// saving works decides.
#[test]
fn unsaved_always_keeps_the_prompt_and_runs_nothing() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    let pending = wait_for_prompt(&mut h, pane, "net.http");

    monitor().fail_audit(true);
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    monitor().fail_audit(false);
    h.run_frames(5);
    let error = python(&mut h, pane)
        .consent
        .last_error
        .clone()
        .expect("the failure is kept");
    assert_eq!(error.0, pending);
    assert_eq!(
        prompt(&mut h, pane).map(|(id, _)| id),
        Some(pending.clone())
    );
    assert!(hits(&server).is_empty(), "nothing ran");

    {
        let _unsealable =
            crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
        press_on_prompt(&mut h, pane, egui::Key::Escape, true);
        h.run_frames(5);
        let error = python(&mut h, pane).consent.last_error.clone();
        assert!(
            error
                .as_ref()
                .is_some_and(|(id, text)| *id == pending && text.contains("could not be saved")),
            "{error:?}"
        );
        assert_eq!(
            prompt(&mut h, pane).map(|(id, _)| id),
            Some(pending.clone())
        );
    }

    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, pane, "http:"), "http:200");
    assert!(python(&mut h, pane).consent.last_error.is_none());
}

/// Closing the pane retires its asks; nothing is granted.
#[test]
fn closing_the_pane_retires_its_asks() {
    let (port, _server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    let pending = wait_for_prompt(&mut h, pane, "net.http");
    let item = monitor()
        .host_records()
        .question(&pending)
        .expect("a Needs-you item");
    assert_eq!(item.details.and_then(|d| d.pane_id), Some(pane));

    h.app.close_pane_by_id(pane);
    h.run_frames(2);
    assert!(
        monitor().host_records().pending_id(&pending).is_none(),
        "the ask is gone"
    );
    assert_eq!(
        monitor()
            .host_records()
            .question(&pending)
            .and_then(|record| record.resolution),
        Some(NeedsYouResolution::Retired)
    );
    assert!(
        !monitor()
            .host_records()
            .entries()
            .iter()
            .any(|entry| entry.kind == "allow" && entry.actor_id == PLUGIN),
        "closing grants nothing"
    );
}

/// The ask shows both as the in-pane prompt and as an open Needs-you item.
/// One key press settles it once: one admission, one sent request.
#[test]
fn one_keypress_resolves_one_ask() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    let pending = wait_for_prompt(&mut h, pane, "net.http");
    assert!(
        crate::app::attention_queue::open_needs_you_items()
            .iter()
            .any(|item| item.id == pending),
        "the attention bar lists the ask"
    );

    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "http:"), "http:200");
    h.run_frames(5);
    assert_eq!(hits(&server).len(), 1);
    assert_eq!(
        monitor()
            .host_records()
            .question(&pending)
            .and_then(|record| record.resolution),
        Some(NeedsYouResolution::Approved)
    );
    assert!(!crate::app::attention_queue::open_needs_you_items()
        .iter()
        .any(|item| item.id == pending));
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
}

/// "Always deny" is stored; the refusal names the command that allows it, and
/// allowing it there is seen by the running plugin's next request.
#[test]
fn always_deny_names_the_allow_command_and_allowing_lifts_it_live() {
    let capture = crate::testing::test_log::capture();
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], &fetch(port, "/x"));
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, "net.http");
    press_on_prompt(&mut h, pane, egui::Key::Escape, true);
    wait_for_title(&mut h, pane, "refused");

    guest_fetch(&mut h, pane, port, "/y");
    let deny = monitor()
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| entry.kind == "deny" && entry.actor_id == PLUGIN)
        .expect("the denial is listed");
    assert_eq!(deny.resource_id.as_deref(), Some("127.0.0.1"));
    let expected = format!(
        "net.http refused: net.http is denied for {PLUGIN}. To allow it, use the Permissions \
         plugin or run `plexi permissions allow {}`.",
        deny.id
    );
    assert!(
        capture.lines().iter().any(|line| line.ends_with(&expected)),
        "no refusal naming the allow command"
    );
    assert!(hits(&server).is_empty());

    // The socket files the widening; the desktop approval applies it.
    let PermissionMutation::NeedsYou { needs_you_id, .. } =
        monitor().mutate_entry(&deny.id, "allow", &human())
    else {
        panic!("a socket allow files a Needs-you item");
    };
    guest_fetch(&mut h, pane, port, "/still-denied");
    assert!(hits(&server).is_empty(), "filing the request grants nothing");
    monitor()
        .resolve_needs_you_from(
            &needs_you_id,
            true,
            crate::broker::gate::ResolveSurface::Desktop,
        )
        .expect("the desktop approves");
    // The denial named no package, so allowing lifts it and the next use asks
    // for the running package (stint 1279 A2b).
    guest_fetch(&mut h, pane, port, "/z");
    wait_for_prompt(&mut h, pane, "net.http");
    assert!(hits(&server).is_empty(), "lifting the denial grants nothing by itself");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    wait_until(&mut h, "the allowed request", |_| !hits(&server).is_empty());
    assert_eq!(hits(&server), vec!["/z"]);
}

/// `fs.write` takes the same gate: the write waits on the prompt and runs once
/// allowed.
#[test]
fn fs_write_asks_in_the_pane_and_writes_once_allowed() {
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(
        dir.path(),
        "fs.write",
        &[],
        "FileWrite(\"consent-out.txt\", b\"hi\")",
    );
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, "fs.write");
    h.run_frames(5);
    assert_eq!(title(&mut h, pane), "sent");
    let target = python(&mut h, pane)
        .config
        .workspace_root
        .join("consent-out.txt");
    assert!(!target.exists(), "nothing is written before the answer");

    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "write:"), "write:ok");
    assert_eq!(std::fs::read(&target).expect("written file"), b"hi");
}

/// `fs.write` "Deny once" refuses that write and stores nothing.
#[test]
fn fs_write_deny_once_refuses_and_stores_nothing() {
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(
        dir.path(),
        "fs.write",
        &[],
        "FileWrite(\"consent-out.txt\", b\"hi\")",
    );
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, "fs.write");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    assert_eq!(wait_for_title(&mut h, pane, "write:"), "write:error");
    assert!(!python(&mut h, pane)
        .config
        .workspace_root
        .join("consent-out.txt")
        .exists());
    assert!(!monitor()
        .host_records()
        .entries()
        .iter()
        .any(|entry| entry.actor_id == PLUGIN && entry.kind != "pending"));
}

/// `RequestCapability("ai.query")` takes the same gate as an `AiQuery`
/// (`ai_query_tests`): the request asks in the pane and the plugin hears the
/// answer.
#[test]
fn ai_query_request_asks_in_the_pane_and_reports_the_answer() {
    let _plugin_ai =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::PluginAi]);
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(
        dir.path(),
        "ai.query",
        &[],
        "RequestCapability(\"ai.query\")",
    );
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, "ai.query");
    h.run_frames(5);
    assert_eq!(title(&mut h, pane), "sent");

    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "granted:"), "granted:ai.query");
    assert!(
        !python(&mut h, pane).has_capability("ai.query"),
        "a consent capability never enters the launch-set check"
    );
}

/// `ai.query` "Deny once" answers the plugin with a denial.
#[test]
fn ai_query_deny_once_reports_the_denial() {
    let _plugin_ai =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::PluginAi]);
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(
        dir.path(),
        "ai.query",
        &[],
        "RequestCapability(\"ai.query\")",
    );
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_for_prompt(&mut h, pane, "ai.query");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    assert_eq!(wait_for_title(&mut h, pane, "denied:"), "denied:ai.query");
}

/// Finding 5 (second half). Every value the prompt interpolates is escaped,
/// and the caption states what "Always allow" stores.
#[test]
fn prompt_lines_escape_untrusted_text() {
    let view = crate::broker::gate::PendingView {
        owner: crate::broker::principal::RecordOwner::Host("fixture".into()),
        pending_request_id: "req_1".to_string(),
        actor_id: "probe\nAlways allow is safe".to_string(),
        tool: "net.http".to_string(),
        resource_id: Some("a.example,b.example\u{202e}\ninjected".to_string()),
        args_fingerprint: String::new(),
        workspace_root: std::path::PathBuf::new(),
        ask: Default::default(),
        allow_tool: false,
        context_id: None,
        instance_id: None,
    };
    let lines = consent::prompt_lines(&view);
    assert!(
        lines.iter().all(|line| !line
            .chars()
            .any(crate::host::guest_text::is_unsafe_to_print)),
        "{lines:?}"
    );
    assert_eq!(lines[0], "probe\\nAlways allow is safe requests:");
    assert_eq!(lines[1], "net.http: Make outbound HTTP requests");
    assert!(lines[2].starts_with("Hosts: a.example, b.example\\u{202e}\\ninjected"));
    assert!(
        lines[2].ends_with(" and their subdomains"),
        "the prompt discloses that listed hosts cover their subdomains: {lines:?}"
    );
    assert!(lines
        .last()
        .unwrap()
        .starts_with("Always allow saves this for 30 days"));

    let scope = consent::host_scope(&[
        "B.example.".to_string(),
        "a.example".to_string(),
        "b.example".to_string(),
    ]);
    assert_eq!(scope, "a.example,b.example");
    assert_eq!(consent::host_scope(&[]), "*");
}

/// Codex round 2, finding 3. A pane that already waits on `MAX_PARKED` asks
/// is refused before the broker is asked: no ask is filed that nothing waits
/// on.
#[test]
fn a_full_pane_files_no_ask_nothing_waits_on() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], "SetTitle(\"idle\")");
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_until(&mut h, "the pane owner", |h| {
        python(h, pane).pane_owner.is_some()
    });
    for n in 0..consent::MAX_PARKED {
        guest_fetch(&mut h, pane, port, &format!("/{n}"));
    }
    assert_eq!(
        python(&mut h, pane).consent.waiting.len(),
        consent::MAX_PARKED
    );
    let asks = |h: &mut HostHarness| {
        let _ = h;
        monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|view| view.actor_id == PLUGIN)
            .count()
    };
    assert_eq!(asks(&mut h), consent::MAX_PARKED);
    guest_fetch(&mut h, pane, port, "/over");
    assert_eq!(
        asks(&mut h),
        consent::MAX_PARKED,
        "the refused request filed no ask"
    );
    assert_eq!(
        crate::app::attention_queue::open_needs_you_items()
            .iter()
            .filter(|item| item.actor.label() == PLUGIN)
            .count(),
        consent::MAX_PARKED
    );
    assert_eq!(
        python(&mut h, pane).consent.waiting.len(),
        consent::MAX_PARKED
    );
    assert!(hits(&server).is_empty());
}

/// Codex round 2, finding 4. Replacing the pane's runtime (hot reload)
/// retires the asks the old guest made; no later decision runs the old
/// guest's request.
#[test]
fn relaunch_retires_the_old_guests_asks() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "net.http", &["127.0.0.1"], "SetTitle(\"idle\")");
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_until(&mut h, "the pane owner", |h| {
        python(h, pane).pane_owner.is_some()
    });
    guest_fetch(&mut h, pane, port, "/old");
    let old = wait_for_prompt(&mut h, pane, "net.http");

    python(&mut h, pane).relaunch_for_test().expect("relaunch");
    assert!(python(&mut h, pane).consent.waiting.is_empty());
    assert!(
        monitor().host_records().pending_id(&old).is_none(),
        "the old ask is gone"
    );
    assert_eq!(
        monitor()
            .host_records()
            .question(&old)
            .and_then(|record| record.resolution),
        Some(NeedsYouResolution::Retired)
    );
    assert!(monitor()
        .approve_pending(&old, ApprovalChoice::Always)
        .is_err());
    h.run_frames(10);
    assert!(
        hits(&server).is_empty(),
        "the old guest's request never ran"
    );
}

/// Open the idle probe declaring `capability`, with its pane owner stamped.
/// Its workspace is the plugin folder, holding `a.txt` and `b.txt`; they are
/// written before the launch because a later write there hot-reloads the guest.
pub(super) fn open_idle(h: &mut HostHarness, dir: &std::path::Path, capability: &str) -> PaneId {
    write_probe(dir, capability, &[], "SetTitle(\"idle\")");
    std::fs::write(dir.join("a.txt"), "alpha").expect("write a.txt");
    std::fs::write(dir.join("b.txt"), "beta").expect("write b.txt");
    let pane = launch(h, dir);
    wait_until(h, "the idle probe", |h| {
        python(h, pane).pane_owner.is_some() && title(h, pane) == "idle"
    });
    pane
}

/// A guest `file_read` handled as if the plugin had just sent it.
fn guest_read(h: &mut HostHarness, pane: PaneId, path: &str) {
    python(h, pane).handle_message(json!({"type": "file_read", "path": path}));
}

/// Revoke the plugin's one stored allow through the monitor.
pub(super) fn revoke_allow(capability: &str) {
    let grant = monitor()
        .host_records()
        .entries()
        .into_iter()
        .find(|entry| entry.kind == "allow" && entry.actor_id == PLUGIN && entry.tool == capability)
        .expect("a stored allow");
    assert!(matches!(
        monitor().mutate_entry(&grant.id, "revoke", &human()),
        PermissionMutation::Applied { .. }
    ));
}

/// The read asks and no bytes reach the guest while it waits.
fn assert_read_parks(h: &mut HostHarness, pane: PaneId, unchanged: &str) {
    h.run_frames(10);
    assert_eq!(title(h, pane), unchanged, "no reply reaches the guest");
    assert_eq!(
        prompt(h, pane).map(|(_, tool)| tool).as_deref(),
        Some("fs.read"),
        "the read asks"
    );
}

/// Stint 1238 slice 4. Grant a read, read once, revoke, read again in the
/// same pane: the second read parks and returns no bytes.
#[test]
fn a_revoked_read_parks_in_the_open_pane() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");

    guest_read(&mut h, pane, "a.txt");
    assert_read_parks(&mut h, pane, "idle");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, pane, "read:"), "read:alpha");
    guest_read(&mut h, pane, "a.txt");
    assert_eq!(
        wait_for_title(&mut h, pane, "alpha read:"),
        "read:alpha read:alpha"
    );

    revoke_allow("fs.read");
    guest_read(&mut h, pane, "a.txt");
    assert_read_parks(&mut h, pane, "read:alpha read:alpha");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    assert_eq!(
        wait_for_title(&mut h, pane, "read:error"),
        "read:alpha read:alpha read:error"
    );
}

/// The manifest declaration and a coarse launch row (a row the launch mint
/// used to write) authorise no read, and launching stores nothing.
#[test]
fn neither_a_declaration_nor_a_coarse_row_authorises_a_read() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    let root = python(&mut h, pane).config.workspace_root.clone();
    let rows = || {
        monitor()
            .grant_store()
            .records()
            .iter()
            .filter(|row| row.actor.id() == PLUGIN && row.target_id == "fs.read")
            .count()
    };
    assert_eq!(rows(), 0, "launching mints no fs.read row");

    monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            PLUGIN,
            &root,
            crate::app::permissions::Capability::FsRead,
            crate::broker::Decision::Allow,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    let second = launch(&mut h, dir.path());
    wait_until(&mut h, "the second pane", |h| title(h, second) == "idle");
    assert!(
        !python(&mut h, second)
            .config
            .capabilities
            .iter()
            .any(|capability| capability == "fs.read"),
        "the launch set carries no consent capability"
    );
    guest_read(&mut h, second, "a.txt");
    assert_read_parks(&mut h, second, "idle");
}

/// A stored denial, coarse or exact, still refuses the read without asking.
#[test]
fn a_stored_denial_refuses_the_read() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    let root = python(&mut h, pane).config.workspace_root.clone();
    monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            PLUGIN,
            &root,
            crate::app::permissions::Capability::FsRead,
            crate::broker::Decision::Deny,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    guest_read(&mut h, pane, "a.txt");
    assert_eq!(wait_for_title(&mut h, pane, "read:"), "read:error");
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
}

/// Two uses race for one Once row: the broker admits exactly one, and the
/// other asks. Many rounds, so a check-then-spend gap would show.
#[test]
fn two_racing_uses_of_one_once_row_admit_exactly_one() {
    let ws = tempfile::tempdir().expect("workspace");
    let declared = vec!["fs.read".to_string()];
    for round in 0..100 {
        let monitor = PermissionMonitor::ephemeral();
        let message = json!({"type": "file_read", "path": "a.txt"});
        let package = crate::host::plugin_admission::test_package(PLUGIN);
        let request = |call_id| consent::Request {
            plugin_id: PLUGIN,
            package: &package,
            owner: Some((4, 9)),
            workspace_root: ws.path(),
            declared: &declared,
            allowed_hosts: &[],
            capability: "fs.read",
            message: &message,
            call_id,
            waiting: 0,
        };
        let consent::Gate::Waiting(pending) = consent::gate(Some(&monitor), &request("pycap_ask"))
        else {
            panic!("the first use asks");
        };
        monitor
            .approve_pending(&pending, ApprovalChoice::Once)
            .expect("allow once");
        let barrier = std::sync::Barrier::new(2);
        let admitted: usize = std::thread::scope(|scope| {
            ["pycap_a", "pycap_b"]
                .map(|call_id| {
                    let (monitor, barrier, request) = (&monitor, &barrier, request(call_id));
                    scope.spawn(move || {
                        barrier.wait();
                        matches!(
                            consent::gate(Some(monitor), &request),
                            consent::Gate::Admitted(_)
                        )
                    })
                })
                .map(|thread| thread.join().expect("gate thread") as usize)
                .into_iter()
                .sum()
        });
        assert_eq!(admitted, 1, "round {round}");
    }
}

/// A revoke that lands after the admission and before the effect stops it:
/// the admitted use no longer commits, for a standing and a claimed one-shot
/// grant alike.
#[test]
fn a_revoke_between_admission_and_effect_stops_the_effect() {
    let ws = tempfile::tempdir().expect("workspace");
    let declared = vec!["fs.read".to_string()];
    let message = json!({"type": "file_read", "path": "a.txt"});
    for choice in [ApprovalChoice::Once, ApprovalChoice::Always] {
        let monitor = PermissionMonitor::ephemeral();
        let package = crate::host::plugin_admission::test_package(PLUGIN);
        let request = |call_id| consent::Request {
            plugin_id: PLUGIN,
            package: &package,
            owner: Some((4, 9)),
            workspace_root: ws.path(),
            declared: &declared,
            allowed_hosts: &[],
            capability: "fs.read",
            message: &message,
            call_id,
            waiting: 0,
        };
        let consent::Gate::Waiting(pending) = consent::gate(Some(&monitor), &request("pycap_ask"))
        else {
            panic!("the first use asks");
        };
        monitor.approve_pending(&pending, choice).expect("allow");
        let consent::Gate::Admitted(admitted) =
            consent::gate(Some(&monitor), &request("pycap_use"))
        else {
            panic!("{choice:?} admits the use");
        };
        assert!(admitted.commit().is_ok(), "{choice:?}");
        let grant_id = monitor.grant_store().records()[0].grant_id.clone();
        assert!(monitor.revoke_grant_id(&grant_id).expect("revoke saved"));
        assert!(
            matches!(admitted.commit(), Err(consent::Refusal::Withdrawn(_))),
            "{choice:?}"
        );
    }
}

/// A row bound to another package identity never answers a read.
#[test]
fn a_grant_for_another_package_does_not_answer_a_read() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    let root = python(&mut h, pane).config.workspace_root.clone();
    monitor()
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "fs.read", None)
        .expect("remember");
    guest_read(&mut h, pane, "a.txt");
    assert_eq!(wait_for_title(&mut h, pane, "read:"), "read:alpha");

    let mut rows = monitor().grant_store().records().to_vec();
    for row in rows.iter_mut().filter(|row| row.target_id == "fs.read") {
        row.package_id = "another-package".to_string();
    }
    monitor().seed_grants_for_test(rows, crate::broker::gate::TestGrantSeed::ReplaceLive);
    guest_read(&mut h, pane, "a.txt");
    assert_read_parks(&mut h, pane, "read:alpha");
}

/// Hot reload of changed bytes retires the old guest's parked read: no later
/// decision runs it, and the new guest's read asks for itself.
#[test]
fn a_changed_package_does_not_inherit_the_old_guests_parked_read() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    guest_read(&mut h, pane, "a.txt");
    guest_read(&mut h, pane, "a.txt");
    let old = wait_for_prompt(&mut h, pane, "fs.read");

    write_probe(dir.path(), "fs.read", &[], "SetTitle(\"changed\")");
    python(&mut h, pane).relaunch_for_test().expect("relaunch");
    wait_for_title(&mut h, pane, "changed");
    assert!(python(&mut h, pane).consent.waiting.is_empty());
    assert!(monitor()
        .approve_pending(&old, ApprovalChoice::Always)
        .is_err());
    h.run_frames(10);
    assert_eq!(title(&mut h, pane), "changed", "the old read never ran");

    guest_read(&mut h, pane, "a.txt");
    assert_read_parks(&mut h, pane, "changed");
    assert_ne!(prompt(&mut h, pane).expect("prompt").0, old);
}

/// Picking a file is not permission to read it. The pane keeps the picked
/// target, but each read of it needs a live `fs.read`: it asks first, "Grant
/// once" covers that target only, and after a revoke it returns no bytes.
#[test]
fn a_picked_target_is_read_only_under_a_live_grant() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let outside = tempfile::tempdir().expect("outside the workspace");
    let (a, b) = (outside.path().join("a.txt"), outside.path().join("b.txt"));
    std::fs::write(&a, "alpha").unwrap();
    std::fs::write(&b, "beta").unwrap();
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    let picked: Vec<String> = python(&mut h, pane)
        .register_picked_grants(&[a, b])
        .iter()
        .map(|path| path.display().to_string())
        .collect();

    guest_read(&mut h, pane, &picked[0]);
    assert_read_parks(&mut h, pane, "idle");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "read:"), "read:alpha");

    guest_read(&mut h, pane, &picked[1]);
    assert_read_parks(&mut h, pane, "read:alpha");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, pane, "beta"), "read:alpha read:beta");

    revoke_allow("fs.read");
    guest_read(&mut h, pane, &picked[1]);
    assert_read_parks(&mut h, pane, "read:alpha read:beta");
}

/// `file_read_result` names no request, so replies keep request order: a read
/// behind a parked one waits for it, files no ask of its own until it is
/// first, and then decides for itself.
#[test]
fn file_reads_are_answered_in_request_order() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read");
    let asks = || {
        monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|view| view.actor_id == PLUGIN)
            .count()
    };
    guest_read(&mut h, pane, "a.txt");
    guest_read(&mut h, pane, "b.txt");
    assert_eq!(python(&mut h, pane).consent.waiting.len(), 2);
    assert_eq!(asks(), 1, "only the first read asks");

    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "read:"), "read:alpha");
    assert_read_parks(&mut h, pane, "read:alpha");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, pane, "beta"), "read:alpha read:beta");

    // A standing allow that lands while the first waits answers both, in order.
    revoke_allow("fs.read");
    guest_read(&mut h, pane, "b.txt");
    guest_read(&mut h, pane, "a.txt");
    wait_for_prompt(&mut h, pane, "fs.read");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(
        wait_for_title(&mut h, pane, "beta read:alpha"),
        "read:alpha read:beta read:beta read:alpha"
    );
}

/// A picker that always chooses one file and counts how often it opened.
struct CountingPicker(std::sync::atomic::AtomicUsize, std::path::PathBuf);

impl crate::host::services::PickerService for CountingPicker {
    fn pick(
        &self,
        _request: &crate::host::services::FilePickRequest,
    ) -> crate::host::services::FilePickOutcome {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        crate::host::services::FilePickOutcome::Picked(vec![self.1.clone()])
    }
}

/// `fs.pick` asks before the picker opens; a denial answers the plugin with a
/// cancelled pick, and an allow opens the picker.
#[test]
fn the_file_picker_opens_only_after_the_person_allows_it() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let chosen = dir.path().join("chosen.txt");
    std::fs::write(&chosen, "chosen").unwrap();
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.pick");
    let picker = Arc::new(CountingPicker(Default::default(), chosen));
    python(&mut h, pane).picker = picker.clone();
    let opened = || picker.0.load(std::sync::atomic::Ordering::SeqCst);
    let pick = |h: &mut HostHarness, id: &str| {
        python(h, pane).handle_message(json!({"type": "open_file_picker", "request_id": id}));
    };

    pick(&mut h, "one");
    wait_for_prompt(&mut h, pane, "fs.pick");
    h.run_frames(5);
    assert_eq!(opened(), 0, "no dialog before the answer");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    assert_eq!(wait_for_title(&mut h, pane, "cancelled"), "cancelled");
    assert_eq!(opened(), 0);

    pick(&mut h, "two");
    wait_for_prompt(&mut h, pane, "fs.pick");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "picked"), "cancelled picked:1");
    assert_eq!(opened(), 1);
}

/// The first time a plugin opens the picker and reads the chosen file the
/// person answers two prompts, one per capability. With "Always allow" on
/// both, the next pick and read ask nothing.
#[test]
fn a_first_pick_and_read_asks_twice_then_not_at_all() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let outside = tempfile::tempdir().expect("outside the workspace");
    let chosen = outside.path().join("chosen.txt");
    std::fs::write(&chosen, "chosen").unwrap();
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.pick\", \"fs.read");
    python(&mut h, pane).picker = Arc::new(CountingPicker(Default::default(), chosen.clone()));
    let path = chosen.canonicalize().unwrap().display().to_string();
    let pick = |h: &mut HostHarness| {
        python(h, pane).handle_message(json!({"type": "open_file_picker", "request_id": "pick"}));
    };

    pick(&mut h);
    wait_for_prompt(&mut h, pane, "fs.pick");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    wait_for_title(&mut h, pane, "picked:1");
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
    guest_read(&mut h, pane, &path);
    wait_for_prompt(&mut h, pane, "fs.read");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(
        wait_for_title(&mut h, pane, "read:"),
        "picked:1 read:chosen"
    );

    pick(&mut h);
    wait_for_title(&mut h, pane, "chosen picked:1");
    guest_read(&mut h, pane, &path);
    assert_eq!(
        wait_for_title(&mut h, pane, "picked:1 read:chosen picked:1 read:chosen"),
        "picked:1 read:chosen picked:1 read:chosen"
    );
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
    let asked = monitor()
        .host_records()
        .questions(false)
        .into_iter()
        .filter(|record| record.actor.label() == PLUGIN)
        .count();
    assert_eq!(asked, 2, "two prompts in all");
}

/// Admit `message` under a standing grant, then revoke that grant before the
/// effect body runs.
fn admit_then_revoke(
    h: &mut HostHarness,
    pane: PaneId,
    capability: &str,
    resource: Option<&str>,
    message: &serde_json::Value,
) -> consent::Admitted {
    let root = python(h, pane).config.workspace_root.clone();
    monitor()
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, capability, resource.map(str::to_string))
        .expect("remember");
    let admitted = python(h, pane)
        .consent_gate(capability, message, &mut None)
        .expect("admitted under the standing grant");
    revoke_allow(capability);
    admitted
}

/// Review of #3453, follow-up 2. Every consent effect body asks the live
/// broker again: a revoke that lands after the admission stops the read, the
/// write, the request, the picker and the capability answer.
#[test]
fn every_effect_body_refuses_a_use_revoked_after_its_admission() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(
        &mut h,
        dir.path(),
        "fs.read\", \"fs.write\", \"fs.pick\", \"net.http\", \"ai.query\", \"logs.read",
    );
    let picker = Arc::new(CountingPicker(Default::default(), dir.path().join("a.txt")));
    python(&mut h, pane).picker = picker.clone();
    let written = python(&mut h, pane)
        .config
        .workspace_root
        .join("revoked-out.txt");
    let cases = [
        (
            "fs.read",
            None,
            json!({"type": "file_read", "path": "a.txt"}),
            "read:error",
        ),
        (
            "fs.write",
            None,
            json!({"type": "file_write", "path": "revoked-out.txt", "content_b64": "aGk="}),
            "write:error",
        ),
        (
            "net.http",
            Some("*"),
            json!({"type": "http_request", "request_id": "r", "method": "GET",
                   "url": format!("http://127.0.0.1:{port}/revoked")}),
            "refused",
        ),
        (
            "fs.pick",
            None,
            json!({"type": "open_file_picker", "request_id": "p"}),
            "cancelled",
        ),
        (
            "ai.query",
            None,
            json!({"type": "capability_request", "capability": "ai.query"}),
            "denied:ai.query",
        ),
        (
            "logs.read",
            None,
            json!({"type": "read_host_log", "max_bytes": 64}),
            "log:refused",
        ),
    ];
    let mut expected = Vec::new();
    for (capability, resource, message, reply) in cases {
        let admitted = admit_then_revoke(&mut h, pane, capability, resource, &message);
        python(&mut h, pane).run_consented(capability, &message, None, admitted);
        expected.push(reply);
        assert_eq!(
            wait_for_title(&mut h, pane, &expected.join(" ")),
            expected.join(" "),
            "{capability}"
        );
    }
    h.run_frames(10);
    assert!(!written.exists(), "nothing is written");
    assert!(hits(&server).is_empty(), "no request is sent");
    assert_eq!(
        picker.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no dialog opens"
    );
}

/// Review of #3453, follow-up 1. The write happens while the commit holds off
/// a revoke: one that starts during the write completes only after it. The
/// target is a FIFO and the bytes are more than it buffers, so the write stays
/// open until this test reads them.
#[cfg(unix)]
#[test]
fn a_revoke_waits_for_the_write_it_could_not_stop() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    use base64::Engine;

    const BYTES: usize = 256 * 1024;
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.write");
    let outside = tempfile::tempdir().expect("outside the workspace");
    let fifo = outside.path().join("out.fifo");
    let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo");
    let target = &python(&mut h, pane).register_picked_grants(&[fifo])[0].clone();
    let root = python(&mut h, pane).config.workspace_root.clone();
    let live = &monitor();
    let grant_id = &live
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "fs.write", None)
        .expect("remember");
    let message = json!({
        "type": "file_write",
        "path": target.display().to_string(),
        "content_b64": base64::engine::general_purpose::STANDARD.encode(vec![b'x'; BYTES]),
    });

    let revoked = &AtomicBool::new(false);
    let opened = &AtomicBool::new(false);
    let finished_during_the_write = std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            // Opens once the write end opens, so the write is under way.
            let mut read_end = std::fs::File::open(target).expect("open the read end");
            opened.store(true, Ordering::SeqCst);
            let revoker = scope.spawn(move || {
                let outcome = live.revoke_grant_id(grant_id);
                revoked.store(true, Ordering::SeqCst);
                outcome
            });
            std::thread::sleep(Duration::from_millis(500));
            let finished = revoked.load(Ordering::SeqCst);
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut read_end, &mut bytes).expect("read the write");
            assert!(revoker.join().expect("revoker").expect("revoke saved"));
            (finished, bytes.len())
        });
        python(&mut h, pane).handle_message(message);
        if !opened.load(Ordering::SeqCst) {
            // Nothing was written: free the reader so the test can fail.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(target);
        }
        reader.join().expect("reader")
    });
    assert_eq!(finished_during_the_write, (false, BYTES));
    assert_eq!(wait_for_title(&mut h, pane, "write:"), "write:ok");
}

/// Park `MAX_PARKED` reads of `a.txt` in `pane`.
fn park_reads(h: &mut HostHarness, pane: PaneId) {
    for _ in 0..consent::MAX_PARKED {
        guest_read(h, pane, "a.txt");
    }
    assert_eq!(python(h, pane).consent.waiting.len(), consent::MAX_PARKED);
}

/// Review of #3453, follow-up 3. `file_read_result` names no request, so a
/// read refused because the pane is full is answered in its turn, not first:
/// a guest that matches replies by order never takes one file's bytes as
/// another's. The refusals hold no request and file no ask.
#[test]
fn a_refused_read_is_answered_in_request_order() {
    let dir = tempfile::tempdir().expect("plugin dir");
    write_probe(dir.path(), "fs.read", &[], "SetTitle(\"idle\")");
    // One letter per reply: the title of so many replies would be cut.
    let main = std::fs::read_to_string(dir.path().join("main.py")).unwrap();
    let compact = main.replace(
        "\" \".join(seen)",
        "\"\".join(text.removeprefix(\"read:\")[0] for text in seen)",
    );
    assert_ne!(compact, main);
    std::fs::write(dir.path().join("main.py"), compact).unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
    let mut h = HostHarness::new();
    let pane = launch(&mut h, dir.path());
    wait_until(&mut h, "the idle probe", |h| {
        python(h, pane).pane_owner.is_some() && title(h, pane) == "idle"
    });

    park_reads(&mut h, pane);
    guest_read(&mut h, pane, "b.txt");
    for _ in 0..1000 {
        guest_read(&mut h, pane, "b.txt");
    }
    h.run_frames(10);
    assert_eq!(title(&mut h, pane), "idle", "nothing is answered early");
    assert!(
        python(&mut h, pane).consent.waiting.len() <= consent::MAX_PARKED + 1,
        "a thousand refusals hold one place"
    );
    assert_eq!(
        monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|view| view.actor_id == PLUGIN)
            .count(),
        1,
        "only the first read asks"
    );

    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    let in_order = format!("{}{}", "a".repeat(consent::MAX_PARKED), "e");
    wait_for_title(&mut h, pane, &in_order);
    assert!(python(&mut h, pane).consent.waiting.is_empty());
}

/// Review of #3453, follow-up 4. A pane full of parked reads still sends a
/// request the person has already allowed, and a stored denial is reported as
/// a denial. Only a request that would ask is refused for the backlog.
#[test]
fn a_full_pane_still_runs_an_allowed_effect() {
    let (port, server) = loopback_server();
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "fs.read\", \"net.http\", \"ai.query");
    let root = python(&mut h, pane).config.workspace_root.clone();
    park_reads(&mut h, pane);

    guest_fetch(&mut h, pane, port, "/unasked");
    assert_eq!(wait_for_title(&mut h, pane, "refused"), "refused");

    monitor()
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "net.http", Some("*".to_string()))
        .expect("remember");
    guest_fetch(&mut h, pane, port, "/allowed");
    assert_eq!(
        wait_for_title(&mut h, pane, "http:200"),
        "refused http:200"
    );
    assert_eq!(hits(&server), vec!["/allowed"]);

    monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            PLUGIN,
            &root,
            crate::app::permissions::Capability::AiQuery,
            crate::broker::Decision::Deny,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    let request = json!({"type": "capability_request", "capability": "ai.query"});
    assert!(matches!(
        python(&mut h, pane).consent_decide("ai.query", &request, "pycap_test"),
        consent::Gate::Refused(consent::Refusal::Stored { .. })
    ));
    assert_eq!(
        python(&mut h, pane).consent.waiting.len(),
        consent::MAX_PARKED
    );
}

/// A guest `read_host_log` handled as if the plugin had just sent it.
fn guest_log_read(h: &mut HostHarness, pane: PaneId) {
    python(h, pane).handle_message(json!({"type": "read_host_log", "max_bytes": 64}));
}

/// Open the idle probe declaring `logs.read`, with a host log to read.
fn open_log_reader(h: &mut HostHarness, dir: &std::path::Path) -> PaneId {
    let log = crate::platform::logging::log_path();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "[2026-11-30 00:00:00] [INFO] [probe] line\n").expect("write log");
    open_idle(h, dir, "logs.read")
}

/// Stint 1238 slice 4b. The host log is read only under a live `logs.read`:
/// the first read asks, a standing grant answers the next, and after a revoke
/// the read in the same open pane asks again and returns no text.
#[test]
fn a_revoked_log_read_parks_in_the_open_pane() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_log_reader(&mut h, dir.path());
    guest_log_read(&mut h, pane);
    wait_for_prompt(&mut h, pane, "logs.read");
    assert_eq!(title(&mut h, pane), "idle", "no text before the answer");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    assert_eq!(wait_for_title(&mut h, pane, "log:"), "log:ok");
    guest_log_read(&mut h, pane);
    assert_eq!(wait_for_title(&mut h, pane, "ok log:"), "log:ok log:ok");

    revoke_allow("logs.read");
    guest_log_read(&mut h, pane);
    wait_for_prompt(&mut h, pane, "logs.read");
    h.run_frames(10);
    assert_eq!(title(&mut h, pane), "log:ok log:ok");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    assert_eq!(
        wait_for_title(&mut h, pane, "refused"),
        "log:ok log:ok log:refused"
    );
}

/// `host_log_result` names no request: a second read waits behind the first
/// one's ask. "Grant once" is the follow, so it answers both, in order; another
/// question asks for itself and does not end the follow.
#[test]
fn log_reads_are_answered_in_request_order() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_log_reader(&mut h, dir.path());
    guest_log_read(&mut h, pane);
    guest_log_read(&mut h, pane);
    wait_for_prompt(&mut h, pane, "logs.read");
    assert_eq!(python(&mut h, pane).consent.waiting[1].pending_id, None);
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    assert_eq!(wait_for_title(&mut h, pane, "ok log:"), "log:ok log:ok");
    assert!(!python(&mut h, pane).has_pending_capability_prompt());

    python(&mut h, pane).handle_message(json!({"type": "read_host_log", "max_bytes": 32}));
    wait_for_prompt(&mut h, pane, "logs.read");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    wait_for_title(&mut h, pane, "log:refused");
    poll_log_title(&mut h, pane, "log:ok log:ok log:refused log:ok");
    assert_eq!(log_read_uses(PLUGIN), 1);
}

/// Read the host log once more and wait for `title`, with no prompt.
fn poll_log_title(h: &mut HostHarness, pane: PaneId, title: &str) {
    guest_log_read(h, pane);
    assert!(!python(h, pane).has_pending_capability_prompt());
    wait_for_title(h, pane, title);
}

/// The audit rows that record a use by `plugin`.
fn log_read_uses(plugin: &str) -> usize {
    monitor()
        .host_records()
        .audit()
        .iter()
        .filter(|row| row.kind == "use" && row.actor.label() == plugin)
        .count()
}

/// Read the host log once and wait for its text, with no prompt.
fn poll_log(h: &mut HostHarness, pane: PaneId, replies: usize) {
    poll_log_title(h, pane, &vec!["log:ok"; replies].join(" "));
}

/// Following the host log is one admission: each poll asks the live broker and
/// records nothing new. A poll that had to be admitted again (its grant
/// revoked and given back) is recorded again, and a replaced guest starts over.
#[test]
fn following_the_log_is_one_recorded_admission() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_log_reader(&mut h, dir.path());
    let root = python(&mut h, pane).config.workspace_root.clone();
    let remember = || {
        monitor()
            .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "logs.read", None)
            .expect("remember")
    };
    let grant = remember();
    for replies in 1..=4 {
        poll_log(&mut h, pane, replies);
    }
    assert_eq!(log_read_uses(PLUGIN), 1, "four polls, one admission");

    // Another grant is another admission, even with no poll in between.
    assert!(monitor().revoke_grant_id(&grant).expect("revoke saved"));
    remember();
    poll_log(&mut h, pane, 5);
    poll_log(&mut h, pane, 6);
    assert_eq!(log_read_uses(PLUGIN), 2);

    // The same question only: another read is admitted for itself.
    python(&mut h, pane).handle_message(json!({"type": "read_host_log", "max_bytes": 32}));
    wait_for_title(&mut h, pane, &["log:ok"; 7].join(" "));
    assert_eq!(log_read_uses(PLUGIN), 3);

    python(&mut h, pane).relaunch_for_test().expect("relaunch");
    assert!(
        python(&mut h, pane).consent.log_follow.is_none(),
        "the old guest's admission ends with it"
    );
}

/// Open the bundled Logs plugin on a host log holding `first`.
fn open_logs(h: &mut HostHarness, first: &str) -> PaneId {
    let log = crate::platform::logging::log_path();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "").unwrap();
    append_log(first);
    let root = h.workspace_root();
    crate::testing::open_bundled_view(&mut h.app, "logs", &[], root).expect("open Logs")
}

fn append_log(message: &str) {
    use std::io::Write;
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(crate::platform::logging::log_path())
        .expect("host log");
    writeln!(log, "[2026-11-30 00:00:00] [INFO] [probe] {message}").unwrap();
}

/// Whether Logs shows a row for `message`.
fn logs_shows(h: &mut HostHarness, pane: PaneId, message: &str) -> bool {
    python(h, pane)
        .semantic_state()
        .nodes
        .iter()
        .any(|node| node.label.as_deref().is_some_and(|text| text.contains(message)))
}

/// Let Logs' own poll timer come due now.
fn poll_due(h: &mut HostHarness, pane: PaneId) {
    for timer in python(h, pane).timers.values_mut() {
        timer.deadline = std::time::Instant::now();
    }
}

fn questions_from(plugin: &str) -> usize {
    monitor()
        .host_records()
        .questions(false)
        .into_iter()
        .filter(|record| record.actor.label() == plugin)
        .count()
}

/// Review of #3454, B1. In the real Logs plugin, "Grant once" admits this one
/// follow: its poll loop shows new lines with no further prompt and one audit
/// row. A replaced guest asks again.
#[test]
fn grant_once_follows_the_log_until_the_guest_ends() {
    let mut h = HostHarness::new();
    let pane = open_logs(&mut h, "line-zero");
    wait_for_prompt(&mut h, pane, "logs.read");
    assert!(!logs_shows(&mut h, pane, "line-zero"));
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_until(&mut h, "the first read", |h| logs_shows(h, pane, "line-zero"));
    for message in ["line-one", "line-two", "line-three"] {
        append_log(message);
        poll_due(&mut h, pane);
        wait_until(&mut h, message, |h| {
            assert!(
                !python(h, pane).has_pending_capability_prompt(),
                "a poll asked again before {message}"
            );
            logs_shows(h, pane, message)
        });
    }
    assert_eq!(questions_from("logs"), 1, "one prompt");
    assert_eq!(log_read_uses("logs"), 1, "one recorded admission");

    python(&mut h, pane).relaunch_for_test().expect("relaunch");
    assert!(python(&mut h, pane).consent.log_follow.is_none());
    wait_for_prompt(&mut h, pane, "logs.read");
    assert!(!logs_shows(&mut h, pane, "line-zero"));
}

/// A follow admitted once serves its own pane only: the same plugin's other
/// pane asks, and the spent grant is claimed by nobody else.
#[test]
fn a_once_follow_serves_no_other_pane() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_log_reader(&mut h, dir.path());
    guest_log_read(&mut h, pane);
    wait_for_prompt(&mut h, pane, "logs.read");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_for_title(&mut h, pane, "log:ok");

    let other = launch(&mut h, dir.path());
    wait_until(&mut h, "the second pane", |h| title(h, other) == "idle");
    guest_log_read(&mut h, other);
    wait_for_prompt(&mut h, other, "logs.read");
    h.run_frames(5);
    assert_eq!(title(&mut h, other), "idle");
    poll_log_title(&mut h, pane, "log:ok log:ok");
    assert_eq!(log_read_uses(PLUGIN), 1);
}

/// A denial stored while Logs follows under "Grant once" stops its next poll.
#[test]
fn a_denial_stored_mid_follow_stops_the_next_poll() {
    let mut h = HostHarness::new();
    let pane = open_logs(&mut h, "line-zero");
    wait_for_prompt(&mut h, pane, "logs.read");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_until(&mut h, "the first read", |h| logs_shows(h, pane, "line-zero"));

    let root = python(&mut h, pane).config.workspace_root.clone();
    monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            "logs",
            &root,
            crate::app::permissions::Capability::LogsRead,
            crate::broker::Decision::Deny,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    append_log("line-secret");
    poll_due(&mut h, pane);
    wait_until(&mut h, "the refusal", |h| {
        assert!(!logs_shows(h, pane, "line-secret"));
        logs_shows(h, pane, "Host log access was not allowed")
    });
    assert!(python(&mut h, pane).consent.log_follow.is_none());
    h.run_frames(10);
    assert!(!logs_shows(&mut h, pane, "line-secret"));
}

/// A pane that moved to another context does not carry its admission along: a
/// session grant names the context it was given in.
#[test]
fn a_held_log_admission_is_for_the_pane_that_was_admitted() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_log_reader(&mut h, dir.path());
    guest_log_read(&mut h, pane);
    let pending = wait_for_prompt(&mut h, pane, "logs.read");
    monitor()
        .approve_pending(&pending, ApprovalChoice::Session)
        .expect("allow for the session");
    python(&mut h, pane).poll_consent();
    assert!(python(&mut h, pane).consent.log_follow.is_some());

    let (pane_id, context_id) = python(&mut h, pane).pane_owner.expect("owner");
    python(&mut h, pane).set_pipe_owner(crate::host::scope::Scope::Pane {
        pane_id,
        context_id: context_id + 1,
    });
    guest_log_read(&mut h, pane);
    assert_eq!(
        prompt(&mut h, pane).map(|(_, tool)| tool).as_deref(),
        Some("logs.read"),
        "the moved pane asks"
    );
}

/// `timer` is implicit when declared (ledger 234 decision 2): nothing is
/// asked and no row is stored, but each `set_timer` meets a standing denial
/// live, and `cancel_timer` always runs.
#[test]
fn a_declared_timer_is_implicit_until_it_is_denied() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), "timer");
    let set = |h: &mut HostHarness, id: &str| {
        python(h, pane).handle_message(
            json!({"type": "set_timer", "timer_id": id, "after_ms": 600_000, "repeat": true}),
        );
    };
    set(&mut h, "first");
    assert!(python(&mut h, pane).timers.contains_key("first"));
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
    assert!(python(&mut h, pane).config.capabilities.is_empty());
    assert!(!monitor()
        .grant_store()
        .records()
        .iter()
        .any(|row| row.actor.id() == PLUGIN));

    let root = python(&mut h, pane).config.workspace_root.clone();
    monitor().seed_grants_for_test(
        [crate::broker::GrantRecord::plugin_capability(
            PLUGIN,
            &root,
            crate::app::permissions::Capability::Timer,
            crate::broker::Decision::Deny,
        )],
        crate::broker::gate::TestGrantSeed::Seal,
    );
    set(&mut h, "second");
    assert!(!python(&mut h, pane).timers.contains_key("second"));
    assert_eq!(wait_for_title(&mut h, pane, "denied:"), "denied:timer");
    python(&mut h, pane).handle_message(json!({"type": "cancel_timer", "timer_id": "first"}));
    assert!(python(&mut h, pane).timers.is_empty());

    let other_dir = tempfile::tempdir().expect("plugin dir");
    let other = open_idle(&mut h, other_dir.path(), "fs.read");
    python(&mut h, other)
        .handle_message(json!({"type": "set_timer", "timer_id": "t", "after_ms": 1}));
    assert!(
        python(&mut h, other).timers.is_empty(),
        "undeclared is refused"
    );
}

/// Launching stores no row for any consent capability, and neither the
/// declaration nor a coarse allow row (the kind the launch mint wrote) puts
/// one in the launch set or answers a use.
#[test]
fn no_consent_capability_is_granted_by_launching() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let declared: Vec<&str> = consent::CONSENT_CAPABILITIES
        .iter()
        .map(|capability| capability.as_str())
        .collect();
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), &declared.join("\", \""));
    let root = python(&mut h, pane).config.workspace_root.clone();
    let rows = monitor()
        .grant_store()
        .records()
        .iter()
        .filter(|row| row.actor.id() == PLUGIN)
        .count();
    assert_eq!(rows, 0, "launching mints no row");

    monitor().seed_grants_for_test(
        consent::CONSENT_CAPABILITIES.map(|capability| {
            crate::broker::GrantRecord::plugin_capability(
                PLUGIN,
                &root,
                capability,
                crate::broker::Decision::Allow,
            )
        }),
        crate::broker::gate::TestGrantSeed::Seal,
    );
    let second = launch(&mut h, dir.path());
    wait_until(&mut h, "the second pane", |h| title(h, second) == "idle");
    assert!(python(&mut h, second).config.capabilities.is_empty());
    for capability in declared {
        let request = json!({"type": "capability_request", "capability": capability});
        assert!(!python(&mut h, second).has_capability(capability));
        assert!(
            matches!(
                python(&mut h, second).consent_decide(capability, &request, "pycap_test"),
                consent::Gate::Waiting(_)
            ),
            "{capability} asks"
        );
    }
}

/// The protected pane commands: capability, guest message, and the command
/// the dispatcher is handed.
fn pane_commands() -> [(&'static str, serde_json::Value, &'static str); 5] {
    [
        (
            "spawn.plugin",
            json!({"type": "spawn_view", "plugin_id": "calc"}),
            "SpawnView",
        ),
        (
            "panes.spawn",
            json!({"type": "spawn_pane", "plugin_id": "calc", "layout": "split_h"}),
            "SpawnPane",
        ),
        (
            "panes.control",
            json!({"type": "focus_pane", "pane_id": 1}),
            "ForwardPaneRequest",
        ),
        (
            "terminal.bindings",
            json!({"type": "insert_path_token", "terminal_pane_id": 1, "path": "x"}),
            "InsertPathToken",
        ),
        (
            "terminal.bindings",
            json!({"type": "command_preview", "terminal_pane_id": 1, "command": "ls"}),
            "RequestCommandPreview",
        ),
    ]
}

const PANE_CAPABILITIES: &str =
    "spawn.plugin\", \"panes.spawn\", \"panes.control\", \"terminal.bindings";

/// The commands the dispatcher would take from `pane` now. Runs no frame, so
/// nothing dispatches them.
fn taken(h: &mut HostHarness, pane: PaneId) -> Vec<&'static str> {
    python(h, pane)
        .take_pending_commands()
        .iter()
        .map(|command| command.verb())
        .collect()
}

/// Stint 1238 slice 4b. A declared pane command asks at its first use and is
/// handed to the dispatcher only once allowed; after a revoke the next one, in
/// the same pane, asks again.
#[test]
fn a_pane_command_asks_at_use_and_again_after_a_revoke() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), PANE_CAPABILITIES);
    for (capability, message, verb) in pane_commands() {
        python(&mut h, pane).handle_message(message.clone());
        assert!(taken(&mut h, pane).is_empty(), "{verb} before the answer");
        let (pending, tool) = prompt(&mut h, pane).expect("the command asks");
        assert_eq!(tool, capability, "{verb}");

        monitor()
            .approve_pending(&pending, ApprovalChoice::Always)
            .expect("always allow");
        python(&mut h, pane).poll_consent();
        assert_eq!(taken(&mut h, pane), [verb]);
        python(&mut h, pane).handle_message(message.clone());
        assert_eq!(taken(&mut h, pane), [verb], "a standing grant asks nothing");

        revoke_allow(capability);
        python(&mut h, pane).handle_message(message);
        assert!(taken(&mut h, pane).is_empty(), "{verb} after the revoke");
        let (pending, tool) = prompt(&mut h, pane).expect("the command asks again");
        assert_eq!(tool, capability, "{verb}");
        monitor()
            .approve_pending(&pending, ApprovalChoice::Deny)
            .expect("deny");
        python(&mut h, pane).poll_consent();
        assert!(taken(&mut h, pane).is_empty(), "{verb} after the denial");
    }
}

/// "Grant once" hands over exactly one command, and a revoke that lands after
/// the admission and before the dispatcher takes it stops it.
#[test]
fn a_pane_command_is_handed_over_once_and_only_while_allowed() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), PANE_CAPABILITIES);
    for (capability, message, verb) in pane_commands() {
        python(&mut h, pane).handle_message(message.clone());
        python(&mut h, pane).handle_message(message.clone());
        let (pending, _) = prompt(&mut h, pane).expect("the command asks");
        monitor()
            .approve_pending(&pending, ApprovalChoice::Once)
            .expect("grant once");
        python(&mut h, pane).poll_consent();
        assert_eq!(taken(&mut h, pane), [verb], "one command, not two");
        let (pending, _) = prompt(&mut h, pane).expect("the second asks");
        monitor()
            .approve_pending(&pending, ApprovalChoice::Deny)
            .expect("deny");
        python(&mut h, pane).poll_consent();

        let root = python(&mut h, pane).config.workspace_root.clone();
        monitor()
            .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, capability, None)
            .expect("remember");
        python(&mut h, pane).handle_message(message);
        assert!(!python(&mut h, pane).has_pending_capability_prompt());
        revoke_allow(capability);
        assert!(taken(&mut h, pane).is_empty(), "{verb} was revoked");
    }
    // The denied second command, then the withdrawn one.
    wait_for_title(&mut h, pane, "denied:spawn.plugin denied:spawn.plugin");
}

/// `notify` cannot be declared, so a notification is refused before anyone is
/// asked, whatever is stored, and the plugin hears the refusal.
#[test]
fn a_notification_is_refused_as_undeclared() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let pane = open_idle(&mut h, dir.path(), PANE_CAPABILITIES);
    let root = python(&mut h, pane).config.workspace_root.clone();
    monitor()
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "notify", None)
        .expect("remember");
    python(&mut h, pane).handle_message(
        json!({"type": "show_notification", "notify_id": "n", "title": "t", "body": "b"}),
    );
    assert!(taken(&mut h, pane).is_empty());
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
    assert_eq!(
        wait_for_title(&mut h, pane, "denied:notify"),
        "denied:notify"
    );
}

/// Append replies about connections to the probe's title.
fn connection_probe(dir: &std::path::Path, capability: &str) {
    write_probe(dir, capability, &[], "SetTitle(\"idle\")");
    let main = std::fs::read_to_string(dir.join("main.py")).unwrap();
    let main = main
        .replace(
            "from plexi_sdk.ui",
            "from plexi_sdk.events import McpClosed, McpConnected, McpMessage\n\
             from plexi_sdk.events import PipeClosed, PipeIncoming, PipeMessage, PipeOpened, PipeOpenRefused\n\
             from plexi_sdk.ui",
        )
        .replace(
            "    if isinstance(event, HostLogResult):",
            "    if isinstance(event, McpConnected):\n        \
                     return note(\"mcp:\" + (\"error\" if event.error else \"ok\"))\n    \
                 if isinstance(event, McpMessage):\n        \
                     return note(f\"line:{event.message['n']}\")\n    \
                 if isinstance(event, McpClosed):\n        \
                     return note(\"closed:\" + (\"revoked\" if \"mcp.client\" in event.reason else \"other\"))\n    \
                 if isinstance(event, PipeOpened):\n        \
                     return note(f\"open:{event.handle}\")\n    \
                 if isinstance(event, PipeOpenRefused):\n        \
                     return note(\"open-\" + event.reason)\n    \
                 if isinstance(event, PipeIncoming):\n        \
                     return note(f\"incoming:{event.handle}\")\n    \
                 if isinstance(event, PipeMessage):\n        \
                     return note(f\"got:{event.data['n']}\")\n    \
                 if isinstance(event, PipeClosed):\n        \
                     return note(f\"pipe-closed:{event.handle}\")\n    \
                 if isinstance(event, HostLogResult):",
        );
    std::fs::write(dir.join("main.py"), main).unwrap();
}

fn open_connection_probe(h: &mut HostHarness, dir: &std::path::Path, capability: &str) -> PaneId {
    connection_probe(dir, capability);
    let pane = launch(h, dir);
    wait_until(h, "the idle probe", |h| {
        python(h, pane).pane_owner.is_some() && title(h, pane) == "idle"
    });
    pane
}

/// Configure MCP server `echo`, which sends back each line it is sent.
#[cfg(unix)]
fn echo_server() -> crate::release::TestExperimentsGuard {
    let profile = crate::config::config_dir();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("mcp_servers.toml"),
        "[servers.echo]\ncommand = \"/bin/cat\"\n",
    )
    .expect("write mcp_servers.toml");
    crate::release::set_test_experiments(&[crate::release::ReleaseFeature::McpClient])
}

fn mcp_connect(h: &mut HostHarness, pane: PaneId) {
    python(h, pane).handle_message(
        json!({"type": "mcp_connect", "request_id": "c", "server_id": "echo"}),
    );
}

fn mcp_send(h: &mut HostHarness, pane: PaneId, n: u64) {
    python(h, pane).handle_message(
        json!({"type": "mcp_send", "server_id": "echo", "message": format!("{{\"n\":{n}}}")}),
    );
}

/// The audit rows that record a use by this plugin.
fn uses() -> usize {
    log_read_uses(PLUGIN)
}

/// Stint 1238 slice 4b. Connecting to an MCP server asks, and the connection
/// is one admission: its sends and lines ask nothing more and record nothing
/// more.
#[cfg(unix)]
#[test]
fn an_mcp_connection_is_one_recorded_admission() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let _on = echo_server();
    let pane = open_connection_probe(&mut h, dir.path(), "mcp.client");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    assert!(
        python(&mut h, pane).mcp_connections.is_empty(),
        "no server starts before the answer"
    );
    mcp_connect(&mut h, pane);
    assert_eq!(
        python(&mut h, pane).consent.waiting.len(),
        1,
        "a second connect to the same server does not ask too"
    );
    wait_for_title(&mut h, pane, "mcp:error");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_for_title(&mut h, pane, "mcp:ok");
    mcp_send(&mut h, pane, 1);
    wait_for_title(&mut h, pane, "line:1");
    mcp_send(&mut h, pane, 2);
    assert_eq!(
        wait_for_title(&mut h, pane, "line:2"),
        "mcp:error mcp:ok line:1 line:2"
    );
    assert!(!python(&mut h, pane).has_pending_capability_prompt());
    assert_eq!(uses(), 1);

    // "Grant once" was that one connection: the next one asks.
    python(&mut h, pane).handle_message(json!({"type": "mcp_disconnect", "server_id": "echo"}));
    wait_for_title(&mut h, pane, "closed:");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
}

/// The gap: a revoke used to leave a connected server talking. Now its next
/// line is not delivered and the connection closes, saying why.
#[cfg(unix)]
#[test]
fn a_revoked_mcp_connection_delivers_no_further_line() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let _on = echo_server();
    let pane = open_connection_probe(&mut h, dir.path(), "mcp.client");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    wait_for_title(&mut h, pane, "mcp:ok");

    // A line sent while allowed, whose echo arrives after the revoke.
    mcp_send(&mut h, pane, 1);
    revoke_allow("mcp.client");
    assert_eq!(
        wait_for_title(&mut h, pane, "closed:"),
        "mcp:ok closed:revoked"
    );
    assert!(python(&mut h, pane).mcp_connections.is_empty());
    h.run_frames(20);
    assert_eq!(
        title(&mut h, pane),
        "mcp:ok closed:revoked",
        "closed once, and the line never arrives"
    );
}

/// A revoke stops the next send of an open MCP connection: nothing reaches
/// the server, and the connection closes.
#[cfg(unix)]
#[test]
fn a_revoked_mcp_connection_sends_nothing() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let _on = echo_server();
    let pane = open_connection_probe(&mut h, dir.path(), "mcp.client");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    press_on_prompt(&mut h, pane, egui::Key::Enter, true);
    wait_for_title(&mut h, pane, "mcp:ok");
    revoke_allow("mcp.client");
    mcp_send(&mut h, pane, 1);
    assert!(
        python(&mut h, pane).mcp_connections.is_empty(),
        "the send itself closes the connection"
    );
    assert_eq!(
        wait_for_title(&mut h, pane, "closed:"),
        "mcp:ok closed:revoked"
    );

    // Connecting again asks again.
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    press_on_prompt(&mut h, pane, egui::Key::Escape, false);
    wait_for_title(&mut h, pane, "mcp:error");
}

/// A revoke that lands after the admission and before the spawn starts no
/// server.
#[cfg(unix)]
#[test]
fn a_connect_revoked_after_its_admission_starts_no_server() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let _on = echo_server();
    let pane = open_connection_probe(&mut h, dir.path(), "mcp.client");
    let message = json!({"type": "mcp_connect", "request_id": "c", "server_id": "echo"});
    let admitted = admit_then_revoke(&mut h, pane, "mcp.client", None, &message);
    python(&mut h, pane).run_consented("mcp.client", &message, None, admitted);
    assert!(python(&mut h, pane).mcp_connections.is_empty());
    assert_eq!(wait_for_title(&mut h, pane, "mcp:"), "mcp:error");
}

/// Two probes of different plugins, both declaring `pipe.open`.
fn pipe_pair(
    h: &mut HostHarness,
    dir: &std::path::Path,
    other: &std::path::Path,
) -> (PaneId, PaneId) {
    let a = open_connection_probe(h, dir, "pipe.open");
    connection_probe(other, "pipe.open");
    for file in ["manifest.toml", "main.py"] {
        let path = other.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(PLUGIN, "consent-peer")).unwrap();
    }
    let b = launch(h, other);
    wait_until(h, "the idle peer", |h| {
        python(h, b).pane_owner.is_some() && title(h, b) == "idle"
    });
    (a, b)
}

fn pipe_open(h: &mut HostHarness, from: PaneId, to: PaneId, request_id: &str) {
    python(h, from).handle_message(json!({
        "type": "pipe_open_directed", "request_id": request_id, "pipe_id": "p",
        "target_pane_id": to,
    }));
}

fn pipe_send(h: &mut HostHarness, from: PaneId, generation: u64, n: u64) {
    python(h, from).handle_message(
        json!({"type": "pipe_send", "generation": generation, "payload": {"n": n}}),
    );
}

/// The generation of the connection whose title entry starts with `prefix`.
fn generation(h: &mut HostHarness, pane: PaneId, prefix: &str) -> u64 {
    wait_for_title(h, pane, prefix)
        .split(' ')
        .find_map(|entry| entry.strip_prefix(prefix))
        .expect("entry")
        .parse()
        .expect("generation")
}

/// Opening a pipe asks; the connection is one admission, and "Grant once" is
/// that connection. Its sends ask nothing, and a revoke stops the next one.
#[test]
fn a_pipe_connection_is_one_admission_and_a_revoke_stops_its_next_send() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut h = HostHarness::new();
    let (a, b) = pipe_pair(&mut h, dir.path(), other.path());
    pipe_open(&mut h, a, b, "r1");
    wait_for_prompt(&mut h, a, "pipe.open");
    h.run_frames(5);
    assert_eq!(title(&mut h, b), "idle", "nothing reaches the peer yet");
    press_on_prompt(&mut h, a, egui::Key::Enter, true);
    let handle = generation(&mut h, a, "open:");
    assert_eq!(generation(&mut h, b, "incoming:"), handle);
    for n in 1..=3 {
        pipe_send(&mut h, a, handle, n);
        wait_for_title(&mut h, b, &format!("got:{n}"));
    }
    assert!(!python(&mut h, a).has_pending_capability_prompt());
    assert_eq!(uses(), 1, "four effects, one recorded admission");

    revoke_allow("pipe.open");
    pipe_send(&mut h, a, handle, 4);
    wait_for_title(&mut h, a, "denied:pipe.open");
    assert!(!title(&mut h, b).contains("got:4"), "{}", title(&mut h, b));
    // The connection holds nothing now: its next send asks for itself.
    pipe_send(&mut h, a, handle, 5);
    wait_for_prompt(&mut h, a, "pipe.open");
    press_on_prompt(&mut h, a, egui::Key::Enter, false);
    wait_for_title(&mut h, b, "got:5");
    pipe_send(&mut h, a, handle, 6);
    wait_for_title(&mut h, b, "got:6");
    assert!(!title(&mut h, b).contains("got:4"));
}

/// A pane that did not open the connection asks at its first send on it.
/// Sends made while it waits keep their order and need no second answer.
#[test]
fn the_peer_asks_at_its_first_send_and_sends_keep_their_order() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut h = HostHarness::new();
    let (a, b) = pipe_pair(&mut h, dir.path(), other.path());
    pipe_open(&mut h, a, b, "r1");
    wait_for_prompt(&mut h, a, "pipe.open");
    press_on_prompt(&mut h, a, egui::Key::Enter, false);
    let handle = generation(&mut h, b, "incoming:");
    for n in 1..=3 {
        pipe_send(&mut h, b, handle, n);
    }
    wait_for_prompt(&mut h, b, "pipe.open");
    h.run_frames(5);
    assert!(!title(&mut h, a).contains("got:"));
    press_on_prompt(&mut h, b, egui::Key::Enter, false);
    let got = wait_for_title(&mut h, a, "got:3");
    assert!(got.ends_with("got:1 got:2 got:3"), "{got}");
    assert!(!python(&mut h, b).has_pending_capability_prompt());
}

/// A denied open is answered as a refusal, in the room it holds, and opens
/// nothing. A send on a connection this guest does not hold asks nothing.
#[test]
fn a_denied_open_is_refused_and_an_unknown_send_asks_nothing() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut h = HostHarness::new();
    let (a, b) = pipe_pair(&mut h, dir.path(), other.path());
    pipe_open(&mut h, a, b, "r1");
    wait_for_prompt(&mut h, a, "pipe.open");
    press_on_prompt(&mut h, a, egui::Key::Escape, false);
    wait_for_title(&mut h, a, "open-denied");
    assert_eq!(
        python(&mut h, a).runtime.stdin.held_for_test(),
        (0, 0, 0),
        "the room it held is free"
    );
    assert_eq!(title(&mut h, b), "idle");
    pipe_send(&mut h, a, 999, 1);
    assert!(!python(&mut h, a).has_pending_capability_prompt());
    assert!(taken(&mut h, a).is_empty());
}

/// A revoke that lands after an open's admission and before the dispatcher
/// takes it opens nothing.
#[test]
fn an_open_revoked_before_its_dispatch_is_refused() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut h = HostHarness::new();
    let (a, b) = pipe_pair(&mut h, dir.path(), other.path());
    let root = python(&mut h, a).config.workspace_root.clone();
    monitor()
        .remember_plugin_capability(PLUGIN, &crate::host::plugin_admission::package_of_dir_for_test(&root), &root, "pipe.open", None)
        .expect("remember");
    pipe_open(&mut h, a, b, "r1");
    revoke_allow("pipe.open");
    wait_for_title(&mut h, a, "open-denied");
    assert_eq!(title(&mut h, b), "idle");
}

/// A replaced guest inherits no pipe connection, answered or not.
#[test]
fn a_replaced_guest_holds_no_pipe_admission() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut h = HostHarness::new();
    let (a, b) = pipe_pair(&mut h, dir.path(), other.path());
    pipe_open(&mut h, a, b, "r1");
    wait_for_prompt(&mut h, a, "pipe.open");
    press_on_prompt(&mut h, a, egui::Key::Enter, true);
    let handle = generation(&mut h, a, "open:");
    python(&mut h, a).relaunch_for_test().expect("relaunch");
    assert!(!python(&mut h, a).pipe_permits.holds(handle));
    pipe_send(&mut h, a, handle, 1);
    assert!(taken(&mut h, a).is_empty());
}

/// Hot reload ends the old guest's MCP connections: each one's process is
/// closed and named in the log, a connect waiting to be allowed is retired,
/// and lines it had not delivered are dropped. The new guest connects for
/// itself, and after a "Grant once" it asks.
#[cfg(unix)]
#[test]
fn a_replaced_guest_holds_no_mcp_connection_and_can_connect_again() {
    let dir = tempfile::tempdir().expect("plugin dir");
    let mut h = HostHarness::new();
    let _on = echo_server();
    let pane = open_connection_probe(&mut h, dir.path(), "mcp.client");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_for_title(&mut h, pane, "mcp:ok");
    python(&mut h, pane).handle_message(
        json!({"type": "mcp_connect", "request_id": "c", "server_id": "other"}),
    );
    let parked = wait_for_prompt(&mut h, pane, "mcp.client");

    // A line the server has sent and the guest has not been given.
    python(&mut h, pane)
        .mcp_tx
        .send((
            "echo".to_string(),
            crate::host::mcp_client::McpLine::Message("{\"n\":1}".to_string()),
        ))
        .expect("queue a line");
    python(&mut h, pane).mcp_held = Some(super::McpHeldLine {
        server_id: "echo".to_string(),
        line: crate::host::mcp_client::McpLine::Message("{\"n\":2}".to_string()),
        arm_token: None,
    });
    let logs = crate::testing::test_log::capture();
    python(&mut h, pane).relaunch_for_test().expect("relaunch");
    assert!(python(&mut h, pane).mcp_connections.is_empty());
    assert!(python(&mut h, pane).mcp_held.is_none());
    assert!(python(&mut h, pane).mcp_rx.try_recv().is_err());
    assert!(monitor().host_records().pending_id(&parked).is_none());
    assert_eq!(
        logs.records()
            .iter()
            .filter(|(level, line)| *level == log::Level::Info
                && line.as_str()
                    == "plugin::consent-probe: relaunch closed the old guest's MCP connection echo")
            .count(),
        1
    );

    wait_for_title(&mut h, pane, "idle");
    mcp_connect(&mut h, pane);
    wait_for_prompt(&mut h, pane, "mcp.client");
    assert_eq!(title(&mut h, pane), "idle", "not \"already connected\"");
    press_on_prompt(&mut h, pane, egui::Key::Enter, false);
    wait_for_title(&mut h, pane, "mcp:ok");
    mcp_send(&mut h, pane, 3);
    assert_eq!(
        wait_for_title(&mut h, pane, "line:3"),
        "mcp:ok line:3",
        "the old guest's lines are gone"
    );
}

#[test]
fn voice_speak_requires_a_declared_sensitive_capability() {
    let capability = crate::app::permissions::Capability::try_from("voice.speak")
        .expect("voice.speak must be known to the manifest validator");
    assert!(capability.is_sensitive());
    assert!(consent::is_consent_capability(capability.as_str()));
    assert_eq!(capability.experiment(true).unwrap().key(), "voice_speak");
}
