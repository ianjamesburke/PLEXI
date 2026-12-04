//! Stint 2034: a plugin's first open is one consent card covering its whole
//! declared list, and the open it interrupted continues on Allow.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::broker::gate::{ApprovalChoice, CardAdmission, PermissionMonitor};
use crate::host::cli_ops::fixture;
use crate::host::pane::{Pane, ViewRuntime};
use crate::release::ReleaseFeature;

use super::HostHarness;

pub(crate) const ID: &str = "consent-fixture";

/// Version, list, show, list again (a refresh), then one change.
const MAIN_PY: &str = r#"import json
from plexi_sdk.effects import CliOperation, SetTitle
from plexi_sdk.events import CliOperationResult
from plexi_sdk.ui import Column, Text

PLAN = [
    {"id": "r1", "op": "stint.version"},
    {"id": "r2", "op": "stint.list"},
    {"id": "r3", "op": "stint.show", "values": {"id": "7"}},
    {"id": "r4", "op": "stint.list"},
    {"id": "r5", "op": "stint.set_priority", "values": {"id": "7"}},
]


def _send(step):
    return CliOperation(
        request_id=step["id"], operation_id=step["op"], values=step.get("values", {})
    )


def init(size, args):
    return [SetTitle("consent:start"), _send(PLAN.pop(0))]


def update(event):
    if isinstance(event, CliOperationResult):
        state = "ok" if event.ok else "fail:" + str(event.error_code)
        out = [SetTitle("consent:" + state + ":" + event.request_id)]
        if event.ok and PLAN:
            out.append(_send(PLAN.pop(0)))
        return out
    return []


def view():
    return Column([Text("consent fixture")])
"#;

fn operation(id: &str, program: &str, argv: &str, mode: &str, slot: bool) -> String {
    let slot = if slot {
        format!("[cli_operation.slots.id]\ntype = \"string\"\nmax_len = 8\n")
    } else {
        String::new()
    };
    format!(
        "[[cli_operation]]\nid = \"{id}\"\nexecutable = \"{program}\"\nargv = {argv}\ntimeout_ms = 10000\n\
         [cli_operation.output]\nformat = \"json\"\nmax_bytes = 4096\n\
         [cli_operation.authority]\nmode = \"{mode}\"\n{slot}\n"
    )
}

/// Three read operations and one that changes things, run by a program of
/// its own so its bytes can change alone. `extra` adds a fifth, read;
/// without `mutate` the plugin only reads.
pub(crate) fn manifest(extra: bool, mutate: bool) -> String {
    let mut text = String::from("schema_version = 2\n\n");
    text.push_str(&operation(
        "stint.version",
        "fixturecli",
        r#"["version"]"#,
        "read",
        false,
    ));
    text.push_str(&operation(
        "stint.list",
        "fixturecli",
        r#"["echo", "list"]"#,
        "read",
        false,
    ));
    text.push_str(&operation(
        "stint.show",
        "fixturecli",
        r#"["echo", "show", "{id}"]"#,
        "read",
        true,
    ));
    if mutate {
        text.push_str(&operation(
            "stint.set_priority",
            "fixturecli2",
            r#"["echo", "prio", "{id}"]"#,
            "mutate",
            true,
        ));
    }
    if extra {
        text.push_str(&operation(
            "stint.extra",
            "fixturecli",
            r#"["echo", "extra"]"#,
            "read",
            false,
        ));
    }
    text.push_str(&format!(
        "[plugin]\nid = \"{ID}\"\nname = \"Consent Fixture\"\nversion = \"0.1.0\"\n\
         description = \"one card fixture\"\n\n\
         [plugin.capabilities]\ncapabilities = [\"cli.operations\", \"timer\"]\n\n\
         [runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n\
         [[contributes.views]]\nid = \"{ID}.main\"\ndefault = true\n"
    ));
    text
}

pub(crate) struct Rig {
    _root: tempfile::TempDir,
    pub(crate) plugin_dir: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) bin: PathBuf,
    _search: crate::host::cli_ops::TestSearchDirsGuard,
    _experiments: crate::release::TestExperimentsGuard,
    pub(crate) h: HostHarness,
}

impl Rig {
    /// The fixture installed in the profile, not yet allowed.
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let bin = fixture::install("a", &root.path().join("bin/fixturecli"));
        fixture::install("a", &root.path().join("bin/fixturecli2"));
        let search =
            crate::host::cli_ops::set_test_search_dirs(vec![bin.parent().unwrap().to_path_buf()]);
        let experiments = crate::release::set_test_experiments(&[ReleaseFeature::CliOperations]);
        let mut h = HostHarness::new();
        let plugins = h.profile_dir().join("plugins");
        let plugin_dir = plugins.join(ID);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), manifest(false, true)).unwrap();
        std::fs::write(plugin_dir.join("main.py"), MAIN_PY).unwrap();
        std::fs::write(
            plugin_dir.join(crate::app::package::INSTALL_COMPLETE_MARKER),
            "",
        )
        .unwrap();
        h.app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
        Self {
            _root: root,
            plugin_dir,
            workspace,
            bin,
            _search: search,
            _experiments: experiments,
            h,
        }
    }

    pub(crate) fn monitor() -> std::sync::Arc<PermissionMonitor> {
        PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap()
    }

    /// Every ask waiting for the fixture.
    pub(crate) fn asks() -> Vec<crate::broker::gate::PendingView> {
        Self::monitor()
            .host_records()
            .pending()
            .into_iter()
            .filter(|row| row.actor_id == ID)
            .collect()
    }

    pub(crate) fn fixture_panes(&self) -> Vec<u64> {
        self.h
            .app
            .windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .filter(|(_, pane)| pane.as_view().is_some_and(|v| v.manifest_id == ID))
            .map(|(id, _)| *id)
            .collect()
    }

    pub(crate) fn title(&self, pane: u64) -> Option<String> {
        self.h
            .app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane))
            .and_then(Pane::as_view)
            .and_then(|p| match &p.runtime {
                ViewRuntime::Python(py) => Some(py.display_name()),
                _ => None,
            })
    }

    /// Open the fixture from the palette, as Cmd+P and Enter do.
    pub(crate) fn open_from_palette(&mut self) {
        let invocation = self.h.app.palette_invocation();
        self.h.app.run_registered_app(
            ID,
            crate::app::registry::RegistrySource::Global,
            &invocation,
        );
    }

    /// Open the fixture as `plexi view open consent-fixture` does.
    pub(crate) fn open_from_cli(&mut self) -> String {
        let reply = crate::testing::reply::expect("spawn-pane-response");
        let request: plexi_protocol::HostRequest = serde_json::from_value(serde_json::json!({
            "type": "spawn_pane",
            "type_id": ID,
            "args": [],
            "cwd": self.workspace.to_string_lossy(),
            "response_file": reply,
        }))
        .unwrap();
        self.h.inject_ipc(request);
        self.h.run_frames(1);
        reply
    }

    /// Frames until `done` holds.
    pub(crate) fn until(&mut self, what: &str, mut done: impl FnMut(&mut Rig) -> bool) {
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

    pub(crate) fn launches(&self) -> Vec<String> {
        let mut all = Vec::new();
        for dir in [&self.workspace, &self.plugin_dir] {
            all.extend(fixture::launches(dir));
        }
        if let Some(home) = dirs::home_dir() {
            all.extend(fixture::launches(&home));
        }
        all
    }
}

/// The headline count (stint 2034): first open, a refresh and the first
/// change ask once in all. Every ask is answered with the longest remembered
/// choice it offers, so nothing re-asks for want of a remembered answer.
#[test]
fn one_ask_covers_first_open_a_refresh_and_the_first_change() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    let mut asks = 0;
    let mut opens = 1;
    let mut idle_frames = 0;
    rig.until("the change to run", |rig| {
        for ask in Rig::asks() {
            asks += 1;
            idle_frames = 0;
            Rig::monitor()
                .approve_pending(&ask.pending_request_id, ApprovalChoice::ThirtyDays)
                .unwrap_or_else(|e| panic!("approve {}: {e}", ask.tool));
        }
        let panes = rig.fixture_panes();
        idle_frames += 1;
        if panes.is_empty() && asks > 0 && Rig::asks().is_empty() && idle_frames > 10 {
            // An Allow that does not continue the open: the person opens again.
            opens += 1;
            idle_frames = 0;
            rig.open_from_palette();
        }
        panes
            .first()
            .and_then(|pane| rig.title(*pane))
            .is_some_and(|title| title == "consent:ok:r5")
    });
    assert_eq!(asks, 1, "one card for the whole declared list");
    assert_eq!(opens, 1, "the open continued on Allow");
}

/// Palette open of a plugin that still needs consent: the card comes up, the
/// open waits, and Allow opens the view with no second open.
#[test]
fn palette_open_waits_on_the_card_and_allow_opens_the_view() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    assert!(
        rig.fixture_panes().is_empty(),
        "nothing starts before the decision"
    );
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one card: {asks:?}");
    assert!(
        rig.h.app.attention_queue.transient_hint.is_none(),
        "the expected first step is not reported as a failure"
    );
    Rig::monitor()
        .approve_pending(&asks[0].pending_request_id, ApprovalChoice::ThirtyDays)
        .unwrap();
    rig.until("the view to open", |rig| !rig.fixture_panes().is_empty());
    assert_eq!(rig.fixture_panes().len(), 1);
}

/// Deny from the palette: no pane, and one plain message.
#[test]
fn palette_deny_opens_nothing_and_says_so_once() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one card: {asks:?}");
    Rig::monitor()
        .approve_pending(&asks[0].pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    rig.h.run_frames(3);
    assert!(rig.fixture_panes().is_empty());
    assert!(Rig::asks().is_empty(), "the card is gone");
    let hint = rig
        .h
        .app
        .attention_queue
        .transient_hint
        .as_ref()
        .map(|(text, _)| text.clone())
        .expect("one message");
    assert!(!hint.starts_with("error"), "{hint}");
    assert!(
        hint.contains("Consent Fixture") || hint.contains(ID),
        "{hint}"
    );
}

/// `view open` of the fixture holds its reply until the decision: the pane id
/// after Allow.
#[test]
fn cli_view_open_blocks_until_allow_and_replies_the_pane_id() {
    let mut rig = Rig::new();
    let reply = rig.open_from_cli();
    rig.h.run_frames(3);
    assert!(
        !crate::testing::reply::answered(&reply),
        "no reply before the decision"
    );
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one card: {asks:?}");
    Rig::monitor()
        .approve_pending(&asks[0].pending_request_id, ApprovalChoice::ThirtyDays)
        .unwrap();
    rig.until("the reply", |_| crate::testing::reply::answered(&reply));
    let response = crate::testing::reply::json(&reply);
    let pane = response["pane_id"].as_u64().expect("a pane id");
    assert_eq!(rig.fixture_panes(), vec![pane], "{response}");
}

/// The real client boundary: over a socket reply stream, a `view open` parked
/// on the card is told so, and the client's deadline no longer ends it. The
/// person answers well after the deadline; the client still gets the pane.
#[test]
fn cli_view_open_over_a_socket_waits_past_its_deadline_for_allow() {
    use std::os::unix::net::UnixStream;
    let mut rig = Rig::new();
    let token = format!("spawn-pane-response-{}", uuid::Uuid::new_v4());
    let (host, client) = UnixStream::pair().unwrap();
    assert!(crate::rpc::ReplyRegistry::register(&token, host));
    crate::rpc::register_client_stream(&token, client);
    let deadline = Duration::from_millis(300);
    let waiter = {
        let token = token.clone();
        std::thread::spawn(move || {
            let mut told = 0;
            let reply =
                crate::rpc::poll_string_awaiting_person(&token, Some(deadline), &mut || told += 1);
            (reply, told)
        })
    };
    let request: plexi_protocol::HostRequest = serde_json::from_value(serde_json::json!({
        "type": "spawn_pane",
        "type_id": ID,
        "args": [],
        "cwd": rig.workspace.to_string_lossy(),
        "response_file": token,
    }))
    .unwrap();
    // As the CLI sends it: over the socket, from this live process.
    let peer = crate::broker::caller::PeerWitness::for_live_pids(&[std::process::id()]);
    rig.h.inject_socket(request, Some(peer));
    rig.h.run_frames(3);
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one card: {asks:?}");
    // Three deadlines pass with the card undecided; the open stays parked.
    let parked_until = Instant::now() + deadline * 3;
    while Instant::now() < parked_until {
        rig.h.run_frames(1);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !waiter.is_finished(),
        "the client gave up while the card was open"
    );
    assert_eq!(Rig::asks().len(), 1, "the card is still open");
    Rig::monitor()
        .approve_pending(&asks[0].pending_request_id, ApprovalChoice::ThirtyDays)
        .unwrap();
    rig.until("the client's reply", |_| waiter.is_finished());
    let (reply, told) = waiter.join().unwrap();
    let response: serde_json::Value = serde_json::from_str(&reply.unwrap()).unwrap();
    let pane = response["pane_id"].as_u64().expect("a pane id");
    assert_eq!(rig.fixture_panes(), vec![pane], "{response}");
    assert_eq!(
        told, 1,
        "the client was told once that it waits on a person"
    );
}

/// `view open` then Deny: an error reply naming the decision, no pane.
#[test]
fn cli_view_open_deny_replies_an_error_and_opens_nothing() {
    let mut rig = Rig::new();
    let reply = rig.open_from_cli();
    rig.h.run_frames(3);
    assert!(!crate::testing::reply::answered(&reply));
    let asks = Rig::asks();
    assert_eq!(asks.len(), 1, "one card: {asks:?}");
    Rig::monitor()
        .approve_pending(&asks[0].pending_request_id, ApprovalChoice::Deny)
        .unwrap();
    rig.until("the reply", |_| crate::testing::reply::answered(&reply));
    let response = crate::testing::reply::json(&reply);
    let error = response["error"].as_str().expect("an error");
    assert!(error.contains("denied"), "{error}");
    assert!(rig.fixture_panes().is_empty());
}

impl Rig {
    /// File (or read) the fixture's card as an open from the profile does.
    pub(crate) fn card(&self, load: bool) -> CardAdmission {
        let plugins = crate::platform::path::canonical_or_self(self.plugin_dir.parent().unwrap());
        crate::host::plugin_consent::admit(
            &Rig::monitor(),
            &crate::host::plugin_consent::Subject {
                plugin_id: ID,
                plugin_dir: &self.plugin_dir,
                workspace: &self.workspace,
                load: load.then_some(plugins.as_path()),
                pane: 0,
                waiter: crate::broker::gate::CardWaiter::Held("test-rig".into()),
            },
            &crate::host::cli_ops::search_dirs(),
        )
        .unwrap()
    }

    pub(crate) fn waiting(&self, load: bool) -> (String, String) {
        let CardAdmission::Waiting { pending_request_id } = self.card(load) else {
            panic!("the card waits")
        };
        let summary = Rig::asks()
            .into_iter()
            .find(|ask| ask.pending_request_id == pending_request_id)
            .expect("the card is listed")
            .input_summary;
        (pending_request_id, summary)
    }

    /// The fixture's stored allow rows.
    pub(crate) fn rows() -> Vec<crate::broker::GrantRecord> {
        Rig::monitor()
            .grant_store()
            .records()
            .iter()
            .filter(|row| row.actor.id() == ID && row.decision == crate::broker::Decision::Allow)
            .cloned()
            .collect()
    }

    /// The card line containing `needle`.
    fn line_with<'a>(summary: &'a str, needle: &str) -> &'a str {
        summary
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle}: {summary}"))
    }

    /// The fixture's own lines on a card, by operation id.
    fn line<'a>(summary: &'a str, op: &str) -> &'a str {
        summary
            .lines()
            .find(|line| line.contains(&format!("{op}  ")))
            .unwrap_or_else(|| panic!("no line for {op}: {summary}"))
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// One test per choice: what each stores, and that each re-asks after one
/// program's bytes change with one card marking only that operation.
#[test]
fn each_choice_stores_its_lifetime_and_a_program_change_marks_only_its_operation() {
    for choice in [
        ApprovalChoice::Session,
        ApprovalChoice::ThirtyDays,
        ApprovalChoice::Forever,
    ] {
        let rig = Rig::new();
        let (card, summary) = rig.waiting(true);
        assert!(
            summary.contains("Allowing also lets Plexi load it"),
            "{summary}"
        );
        Rig::monitor().approve_pending(&card, choice).unwrap();
        let rows = Rig::rows();
        assert_eq!(rows.len(), 5, "{choice:?}: the load and four operations");
        let grant = &rows[0].grant_id;
        assert!(rows.iter().all(|row| &row.grant_id == grant), "one grant");
        for row in &rows {
            match choice {
                ApprovalChoice::Session => {
                    assert!(row.session_id.is_some() && row.expires_at.is_none())
                }
                ApprovalChoice::ThirtyDays => {
                    let expires = row.expires_at.expect("30 days stores an expiry");
                    let want = now() + crate::broker::gate::ALWAYS_TTL_SECS;
                    assert!((expires - want).abs() < 60, "{expires} vs {want}");
                }
                _ => assert_eq!(row.expires_at, None, "always stores none"),
            }
        }
        assert_eq!(rig.card(true), CardAdmission::Granted, "{choice:?}");

        fixture::install("b", &rig.bin.with_file_name("fixturecli2"));
        let (again, summary) = rig.waiting(true);
        assert_eq!(Rig::asks().len(), 1, "one card");
        assert!(
            Rig::line(&summary, "stint.set_priority")
                .trim_start()
                .starts_with("(changed) "),
            "{summary}"
        );
        for op in ["stint.version", "stint.list", "stint.show"] {
            assert!(
                Rig::line(&summary, op)
                    .trim_start()
                    .starts_with("(allowed before, unchanged) "),
                "{op}: {summary}"
            );
        }
        assert!(
            summary.contains("Asked again: stint.set_priority changed."),
            "{summary}"
        );
        Rig::monitor().approve_pending(&again, choice).unwrap();
        // The card says Allow re-grants every line it shows (review F12).
        assert!(
            summary.contains("Allowing grants every line below for the time you choose."),
            "{summary}"
        );
        assert_eq!(
            Rig::rows().len(),
            5,
            "{choice:?}: the whole list, re-granted"
        );
        assert!(
            Rig::rows()
                .iter()
                .all(|row| row.grant_id == Rig::rows()[0].grant_id),
            "{choice:?}: one batch"
        );
        assert_eq!(rig.card(true), CardAdmission::Granted);
    }
}

/// An update that adds one operation raises one card: the new one marked
/// new, the others allowed before and unchanged.
#[test]
fn an_update_that_adds_one_operation_raises_one_card_marking_it_new() {
    let rig = Rig::new();
    let (card, _) = rig.waiting(true);
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(true, true)).unwrap();
    let (again, summary) = rig.waiting(true);
    assert_eq!(Rig::asks().len(), 1, "one card, not one per operation");
    assert!(
        Rig::line(&summary, "stint.extra")
            .trim_start()
            .starts_with("(new) "),
        "{summary}"
    );
    for op in [
        "stint.version",
        "stint.list",
        "stint.show",
        "stint.set_priority",
    ] {
        assert!(
            Rig::line(&summary, op)
                .trim_start()
                .starts_with("(allowed before, unchanged) "),
            "{op}: {summary}"
        );
    }
    Rig::monitor()
        .approve_pending(&again, ApprovalChoice::ThirtyDays)
        .unwrap();
    assert_eq!(rig.card(true), CardAdmission::Granted);
}

/// `text` also declaring fs.read and net.http for one host.
pub(crate) fn with_sensitive_access(text: &str) -> String {
    text.replace(
        r#"capabilities = ["cli.operations", "timer"]"#,
        "capabilities = [\"cli.operations\", \"timer\", \"fs.read\", \"net.http\"]\n\
         allowed_hosts = [\"api.example.com\"]",
    )
}

/// Declared sensitive capabilities are on the card, listed first, and granted
/// in its one batch: a later use from any pane of the plugin asks nothing.
#[test]
fn the_card_grants_declared_sensitive_capabilities_in_its_one_batch() {
    let rig = Rig::new();
    let declared = with_sensitive_access(&manifest(false, true));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), declared).unwrap();
    let (card, summary) = rig.waiting(true);
    let headings: Vec<&str> = summary
        .split("\n\n")
        .map(|section| section.lines().next().unwrap())
        .collect();
    assert_eq!(
        headings[1..],
        [
            "Capabilities",
            "Reads",
            "Changes things",
            "Programs",
            "Each program runs with your account's full authority. Plexi does not confine it."
        ],
        "{summary}"
    );
    assert!(headings[0].starts_with("\"Consent Fixture\""), "{summary}");
    let workspace = crate::platform::path::canonical_or_self(&rig.workspace);
    assert_eq!(
        summary.matches(&workspace.display().to_string()).count(),
        1,
        "the workspace is named once: {summary}"
    );
    let program = rig.bin.display().to_string();
    assert_eq!(
        summary.matches(&format!("{program}\n")).count() + usize::from(summary.ends_with(&program)),
        1,
        "each program's path once: {summary}"
    );
    assert!(
        Rig::line(&summary, "stint.show")
            .ends_with(r#"stint.show  fixturecli "echo" "show" "{id}""#),
        "{summary}"
    );
    assert!(summary.contains("\nfs.read: "), "{summary}");
    assert!(
        summary.contains("\nnet.http: ")
            && summary.contains("(api.example.com and their subdomains)"),
        "{summary}"
    );
    assert!(
        summary.contains("Also declares: cli.operations, timer"),
        "{summary}"
    );
    assert!(!summary.contains("Asks when used"), "{summary}");
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    let rows = Rig::rows();
    assert_eq!(rows.len(), 7, "load, four operations, two capabilities");
    assert!(
        rows.iter().all(|row| row.grant_id == rows[0].grant_id),
        "one batch"
    );
    for (capability, message) in [
        (
            "fs.read",
            serde_json::json!({"type": "fs_read", "path": "notes.txt"}),
        ),
        (
            "net.http",
            serde_json::json!({"type": "http_request", "url": "https://api.example.com/x"}),
        ),
    ] {
        let declared: Vec<String> = ["fs.read", "net.http"].map(String::from).to_vec();
        let hosts = vec!["api.example.com".to_string()];
        let workspace = crate::platform::path::canonical_or_self(&rig.workspace);
        let request = crate::host::wasm_python::consent::Request {
            plugin_id: ID,
            owner: Some((77, 3)),
            workspace_root: &workspace,
            declared: &declared,
            allowed_hosts: &hosts,
            capability,
            message: &message,
            call_id: "pycap_test",
            waiting: 0,
        };
        let admission =
            crate::host::wasm_python::consent::admit_request(&Rig::monitor(), &request, 77, 3);
        let crate::broker::gate::Admission::Proceed { grant_id, .. } = admission else {
            panic!("{capability} was not admitted: {:?}", Rig::asks());
        };
        assert_eq!(grant_id, rows[0].grant_id, "{capability} rests on the card");
    }
    assert!(Rig::asks().is_empty(), "no per-use ask");
}

/// "This run" lasts while a pane of the plugin is open: a refresh keeps it,
/// closing the last pane ends it and the next open asks again.
#[test]
fn this_run_ends_with_the_instance() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    let card = Rig::asks()[0].pending_request_id.clone();
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::Session)
        .unwrap();
    rig.until("the change to run", |rig| {
        rig.fixture_panes()
            .first()
            .and_then(|pane| rig.title(*pane))
            .is_some_and(|title| title == "consent:ok:r5")
    });
    assert!(Rig::asks().is_empty(), "the run needed no other ask");
    assert_eq!(Rig::rows().len(), 5);
    let pane = rig.fixture_panes()[0];
    rig.h.app.close_pane_by_id(pane);
    rig.h.run_frames(3);
    assert!(
        Rig::rows().is_empty(),
        "the run's grant ended with its pane"
    );
    rig.open_from_palette();
    rig.h.run_frames(2);
    assert_eq!(Rig::asks().len(), 1, "the next open asks again");
}

/// Audit order: before the grant is recorded the plugin never starts and no
/// operation runs; every grant row precedes the first use.
#[test]
fn nothing_starts_or_runs_before_the_grant_is_recorded() {
    let mut rig = Rig::new();
    let starts = crate::host::plugin_admission::guest_starts_for_test();
    rig.open_from_palette();
    rig.h.run_frames(5);
    assert_eq!(
        crate::host::plugin_admission::guest_starts_for_test(),
        starts
    );
    assert!(rig.fixture_panes().is_empty());
    assert!(rig.launches().is_empty());
    let card = Rig::asks()[0].pending_request_id.clone();
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    rig.until("the change to run", |rig| {
        rig.fixture_panes()
            .first()
            .and_then(|pane| rig.title(*pane))
            .is_some_and(|title| title == "consent:ok:r5")
    });
    let audit: Vec<_> = Rig::monitor()
        .host_records()
        .audit()
        .into_iter()
        .filter(|fact| fact.actor.label() == ID)
        .collect();
    let last_grant = audit.iter().rposition(|fact| fact.kind == "grant").unwrap();
    let first_use = audit
        .iter()
        .position(|fact| !matches!(fact.kind.as_str(), "ask" | "grant" | "commit"))
        .unwrap();
    assert_eq!(
        audit.iter().filter(|fact| fact.kind == "grant").count(),
        1,
        "one sealed fact for the batch"
    );
    assert!(last_grant < first_use, "{audit:?}");
}

/// The caller's pane closing retires the card with no grant, and a later
/// click mints nothing. The click that lands after a disconnect but before
/// any sweep is `f4_a_click_after_the_caller_left_but_before_the_sweep_grants_nothing`.
#[test]
fn ending_the_caller_retires_the_card_and_a_late_click_mints_nothing() {
    let rig = Rig::new();
    let CardAdmission::Waiting { pending_request_id } = crate::host::plugin_consent::admit(
        &Rig::monitor(),
        &crate::host::plugin_consent::Subject {
            plugin_id: ID,
            plugin_dir: &rig.plugin_dir,
            workspace: &rig.workspace,
            load: None,
            pane: 42,
            waiter: crate::broker::gate::CardWaiter::Call {
                pane: 42,
                request: "r1".into(),
            },
        },
        &crate::host::cli_ops::search_dirs(),
    )
    .unwrap() else {
        panic!("waits")
    };
    Rig::monitor().retire_requester_approvals(&[], &[42], None);
    assert!(Rig::asks().is_empty(), "the card is gone");
    assert!(Rig::monitor()
        .approve_pending(&pending_request_id, ApprovalChoice::Forever)
        .is_err());
    assert!(Rig::rows().is_empty(), "no grant");
}

/// The card the palette raises, rendered for review: a read-only plugin and
/// one that also changes things, in a dark and a light theme. The overlay
/// offers 30 days (the default), this run, always and deny.
#[test]
fn screenshot_the_consent_card() {
    for (kind, mutate, sensitive) in [
        ("read-only", false, false),
        ("changes", true, false),
        ("sensitive", true, true),
    ] {
        for theme in ["plexi-dusk", "plexi-dawn"] {
            let mut rig = Rig::new();
            let mut text = manifest(false, mutate);
            if sensitive {
                text = with_sensitive_access(&text);
            }
            std::fs::write(rig.plugin_dir.join("manifest.toml"), text).unwrap();
            {
                let app = &mut rig.h.app;
                let cfg = crate::ui::theme::preset_colors(theme).unwrap();
                app.colors = crate::ui::theme::Colors::from_config(&cfg);
                app.theme = crate::ui::theme::terminal_theme(
                    &cfg,
                    crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
                );
                crate::ui::theme::setup_style(&app.ctx, &app.colors);
            }
            rig.open_from_palette();
            rig.h.run_frames(4);
            let overlay = rig
                .h
                .app
                .attention_queue
                .decision_overlay
                .as_ref()
                .expect("the palette open raises the card");
            let keys: Vec<&str> = overlay.options.iter().map(|o| o.key.as_str()).collect();
            assert_eq!(
                keys,
                ["allow_30_days", "allow_session", "allow_forever", "deny"]
            );
            assert_eq!(overlay.selected_idx, 0, "Enter allows for 30 days");
            assert_eq!(overlay.options[0].label, "Allow for 30 days");
            assert!(rig.fixture_panes().is_empty());
            let path = std::env::temp_dir().join(format!("plexi-2034-card-{kind}-{theme}.png"));
            rig.h.render_png(&path).expect("render the card");
            eprintln!("SCREENSHOT {}", path.display());
        }
    }
}

/// `permissions list` shows the card's grant as one row with its expiry, and
/// revoking that row revokes the whole card.
#[test]
fn the_card_is_one_row_in_the_permissions_list_and_revokes_as_one() {
    let rig = Rig::new();
    let (card, _) = rig.waiting(true);
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    let rows: Vec<_> = Rig::monitor()
        .host_records()
        .entries()
        .into_iter()
        .filter(|entry| entry.actor_id == ID && entry.kind == "allow")
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].tool, crate::broker::gate::PLUGIN_CONSENT_TOOL);
    assert!(rows[0].expires_at.is_some());
    assert!(
        rows[0].summary.contains("(5 permissions)"),
        "{}",
        rows[0].summary
    );
    assert!(Rig::monitor().revoke_grant_id(&rows[0].id).unwrap());
    assert!(Rig::rows().is_empty(), "every line went with it");
    assert!(matches!(rig.card(true), CardAdmission::Waiting { .. }));
}

/// The host raises the card without the person opening it, so it keeps the
/// arm delay: a key already on its way when it appears cannot answer it.
#[test]
fn a_key_in_flight_when_the_card_appears_cannot_answer_it() {
    let mut rig = Rig::new();
    rig.open_from_palette();
    rig.h.run_frames(2);
    assert!(
        rig.h.app.attention_queue.decision_overlay.is_some(),
        "the open raised the card"
    );
    rig.h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    rig.h.run_frames(3);
    assert_eq!(Rig::asks().len(), 1, "the card still waits");
    assert!(Rig::rows().is_empty(), "no grant");
    assert!(rig.fixture_panes().is_empty(), "nothing opened");
    assert_eq!(
        rig.h.app.decision_overlay_error_for_test().as_deref(),
        Some("Wait a moment, then press again."),
        "the early press was seen and refused, not lost"
    );
    // Once armed, a deliberate press of the same choice (option 1, 30 days)
    // allows it and the open continues.
    rig.h.app.arm_decision_overlay_for_test();
    rig.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    rig.until("the view to open", |rig| !rig.fixture_panes().is_empty());
    assert!(!Rig::rows().is_empty());
}

/// Esc on the raised card only closes the overlay: the ask stays in Needs
/// you, Cmd+I and Enter bring back the same card, the open stays pending and
/// nothing is granted or denied. A CLI `view open` keeps waiting.
#[test]
fn esc_closes_the_card_and_the_open_keeps_waiting() {
    let mut rig = Rig::new();
    let reply = rig.open_from_cli();
    rig.h.run_frames(2);
    let ask = rig
        .h
        .app
        .attention_queue
        .decision_overlay
        .as_ref()
        .expect("the open raised the card")
        .ask_id
        .clone();
    rig.h.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    rig.h.run_frames(3);
    assert!(rig.h.app.attention_queue.decision_overlay.is_none());
    assert_eq!(Rig::asks().len(), 1, "the card still waits");
    assert!(
        rig.h
            .app
            .attention_queue
            .items
            .iter()
            .any(|bar| bar.id == ask),
        "it stays in Needs you"
    );
    assert!(Rig::rows().is_empty(), "nothing granted");
    assert!(rig.fixture_panes().is_empty());
    assert!(
        !crate::testing::reply::answered(&reply),
        "the CLI keeps waiting"
    );
    assert_eq!(rig.h.app.parked_plugin_opens.len(), 1, "the open is held");

    rig.h.press_key(egui::Key::I, egui::Modifiers::COMMAND);
    rig.h.run_frames(1);
    rig.h.press_key(egui::Key::Enter, egui::Modifiers::NONE);
    rig.h.run_frames(2);
    let overlay = rig
        .h
        .app
        .attention_queue
        .decision_overlay
        .as_ref()
        .expect("Cmd+I and Enter reopen it");
    assert_eq!(overlay.ask_id, ask, "the same card");
    rig.h.press_key(egui::Key::Num1, egui::Modifiers::NONE);
    rig.until("the reply", |_| crate::testing::reply::answered(&reply));
    let response = crate::testing::reply::json(&reply);
    assert!(response["pane_id"].as_u64().is_some(), "{response}");
}

/// A plugin that only reads shows no "Changes things" section.
#[test]
fn a_read_only_card_has_no_changes_section() {
    let rig = Rig::new();
    std::fs::write(rig.plugin_dir.join("manifest.toml"), manifest(false, false)).unwrap();
    let (_, summary) = rig.waiting(true);
    assert!(summary.contains("\n\nReads\n"), "{summary}");
    assert!(!summary.contains("Changes things"), "{summary}");
}

/// A card that returns because the plugin's files changed marks its
/// capability lines like its operations: allowed before and unchanged, not
/// asked for the first time. A changed host list marks net.http changed.
#[test]
fn a_returning_card_marks_capability_lines() {
    let rig = Rig::new();
    let declared = with_sensitive_access(&manifest(false, true));
    std::fs::write(rig.plugin_dir.join("manifest.toml"), &declared).unwrap();
    let (card, _) = rig.waiting(true);
    Rig::monitor()
        .approve_pending(&card, ApprovalChoice::ThirtyDays)
        .unwrap();
    std::fs::write(
        rig.plugin_dir.join("main.py"),
        format!("{MAIN_PY}\n# edited\n"),
    )
    .unwrap();
    let (again, summary) = rig.waiting(true);
    assert!(
        summary.contains("Asked again: the plugin's files changed."),
        "{summary}"
    );
    for needle in [
        "fs.read: ",
        "net.http: ",
        "stint.list  ",
        "stint.set_priority  ",
    ] {
        assert!(
            Rig::line_with(&summary, needle)
                .trim_start()
                .starts_with("(allowed before, unchanged) "),
            "{needle}: {summary}"
        );
    }
    Rig::monitor()
        .approve_pending(&again, ApprovalChoice::ThirtyDays)
        .unwrap();

    std::fs::write(
        rig.plugin_dir.join("manifest.toml"),
        declared.replace("api.example.com", "api.other.com"),
    )
    .unwrap();
    let (_, summary) = rig.waiting(true);
    assert!(
        Rig::line_with(&summary, "net.http: ")
            .trim_start()
            .starts_with("(changed) "),
        "{summary}"
    );
    assert!(
        Rig::line_with(&summary, "fs.read: ")
            .trim_start()
            .starts_with("(allowed before, unchanged) "),
        "{summary}"
    );
    assert!(
        summary.contains("Asked again: net.http changed."),
        "{summary}"
    );
}

/// A tall card never pushes its choices or hints off screen: the body
/// scrolls inside the card at 800x600 and at 1280x800.
#[test]
fn a_tall_card_keeps_its_choices_and_hints_on_screen() {
    for (w, h) in [(800.0_f32, 600.0_f32), (1280.0, 800.0)] {
        let mut rig = Rig::new();
        std::fs::write(
            rig.plugin_dir.join("manifest.toml"),
            with_sensitive_access(&manifest(true, true)),
        )
        .unwrap();
        rig.open_from_palette();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        for _ in 0..6 {
            rig.h.frame(egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            });
        }
        let app = &rig.h.app;
        assert!(app.attention_queue.decision_overlay.is_some(), "{w}x{h}");
        assert_eq!(app.approval_buttons.len(), 4, "{w}x{h}: four choices");
        for button in &app.approval_buttons {
            let [_, top, _, bottom] = button.bounds;
            assert!(
                top >= 0.0 && bottom <= h,
                "{w}x{h}: {} at {top}..{bottom}",
                button.label
            );
        }
        let warning: egui::Rect = app
            .ctx
            .data(|d| d.get_temp(egui::Id::new("decision_overlay_pinned_rect")))
            .expect("the authority warning is pinned");
        let first_choice = app.approval_buttons[0].bounds[1];
        assert!(
            warning.min.y >= 0.0 && warning.max.y <= first_choice,
            "{w}x{h}: the warning {warning:?} shows above the choices at {first_choice}"
        );
        let (content, viewport, card, _): (egui::Vec2, egui::Vec2, egui::Vec2, egui::Id) = app
            .ctx
            .data(|d| d.get_temp(egui::Id::new("decision_overlay_scroll_metrics")))
            .expect("overlay metrics");
        assert!(
            content.y <= viewport.y + 0.5,
            "{w}x{h}: the card itself does not scroll ({} > {}), so the question and hints show",
            content.y,
            viewport.y
        );
        assert!(card.y <= h, "{w}x{h}: card {} fits", card.y);
        let (body, body_view, floating): (f32, f32, bool) = app
            .ctx
            .data(|d| d.get_temp(egui::Id::new("decision_overlay_body_metrics")))
            .expect("body metrics");
        assert!(
            !floating,
            "{w}x{h}: the body's bar is solid, not hover-only"
        );
        if (w, h) == (800.0, 600.0) {
            assert!(
                body > body_view,
                "{w}x{h}: the body overflows and scrolls ({body} vs {body_view})"
            );
        }
        let path = std::env::temp_dir().join(format!("plexi-2034-card-sensitive-{w}x{h}.png"));
        rig.h.render_png(&path).expect("render");
        eprintln!("SCREENSHOT {}", path.display());
    }
}
