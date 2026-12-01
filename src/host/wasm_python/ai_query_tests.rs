//! Stint 1450: a Python plugin's `AiQuery` takes the `ai.query` consent gate
//! (stint 1489: asked in the pane, or answered from the broker's grant store)
//! and, once admitted, reaches the shared broker path with its config, spend
//! and ledger gates. All of it needs the `plugin_ai` experiment. Every test runs a real CPython guest in a real host; none
//! calls a provider. The only stand-ins are Plexi's own `AiBroker` and
//! `AiBackend` traits.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use serde_json::json;

use super::consent_tests::{
    launch, monitor, press_on_prompt, prompt, python, title, wait_for_prompt, wait_for_title,
};
use crate::config::{AiConfig, ResolvedModelMode, ResolvedModelModes};
use crate::plexi_ai::backend::{AiBackend, AiBackendError, AiBackendRequest, StreamEvent};
use crate::plexi_ai::broker::{
    AiBroker, AiBrokerRequest, AiBrokerResponse, LiveAiBroker, ModelMode,
};
use crate::plexi_ai::spend::Caller;
use crate::testing::HostHarness;
use plexi_host_model::model::PaneId;

const PLUGIN: &str = "ai-probe";
const FAST_MODEL: &str = "test/fast-model";
const SLOW_MODEL: &str = "test/slow-model";

/// A plugin that sends `AiQuery("q1", <mode>, ...)` with the message `<text>`
/// when the host delivers the UI action `ask:<mode>:<text>`, asks for the
/// capability on `request`, and shows each answer in its title.
fn write_ai_plugin(dir: &std::path::Path, declares_ai_query: bool) {
    let capabilities = if declares_ai_query {
        "\"ai.query\""
    } else {
        ""
    };
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "schema_version = 2\n\n[plugin]\nid = \"{PLUGIN}\"\nname = \"AI probe\"\nversion = \"0.1.0\"\n\n\
             [plugin.capabilities]\ncapabilities = [{capabilities}]\n\n\
             [runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n\
             [[contributes.views]]\nid = \"{PLUGIN}.main\"\ndefault = true\n"
        ),
    )
    .expect("write manifest");
    std::fs::write(
        dir.join("main.py"),
        "from plexi_sdk.effects import AiMessage, AiQuery, RequestCapability, SetTitle\n\
         from plexi_sdk.events import AiResponse, CapabilityDenied, CapabilityGranted, UiAction\n\
         from plexi_sdk.ui import Column\n\n\
         def init(size, args):\n\
         \x20   return [SetTitle(\"ready\")]\n\n\
         def update(event):\n\
         \x20   if isinstance(event, UiAction) and event.handler_id.startswith(\"ask:\"):\n\
         \x20       _, mode, text = event.handler_id.split(\":\", 2)\n\
         \x20       return [AiQuery(\"q1\", mode, \"be brief\", [AiMessage(\"user\", text)])]\n\
         \x20   if isinstance(event, UiAction) and event.handler_id == \"crash\":\n\
         \x20       raise RuntimeError(\"crash\")\n\
         \x20   if isinstance(event, UiAction) and event.handler_id == \"request\":\n\
         \x20       return [RequestCapability(\"ai.query\")]\n\
         \x20   if isinstance(event, (CapabilityGranted, CapabilityDenied)):\n\
         \x20       return [SetTitle(type(event).__name__)]\n\
         \x20   if isinstance(event, AiResponse):\n\
         \x20       shown = f\"ai|{event.request_id}|{event.content}|{event.error}\"\n\
         \x20       return [SetTitle(shown.replace(\"\\n\", \"<nl>\"))]\n\
         \x20   return []\n\n\
         def view():\n\
         \x20   return Column([])\n",
    )
    .expect("write main.py");
}

/// A host with the probe running and `broker` as its AI broker.
struct Probe {
    h: HostHarness,
    pane: PaneId,
    _experiments: crate::release::TestExperimentsGuard,
    _dir: tempfile::TempDir,
}

fn plugin_ai_on() -> crate::release::TestExperimentsGuard {
    crate::release::set_test_experiments(&[crate::release::ReleaseFeature::PluginAi])
}

impl Probe {
    fn launch(declares_ai_query: bool, broker: Arc<dyn AiBroker>) -> Self {
        Self::launch_with(declares_ai_query, broker, plugin_ai_on())
    }

    fn launch_with(
        declares_ai_query: bool,
        broker: Arc<dyn AiBroker>,
        experiments: crate::release::TestExperimentsGuard,
    ) -> Self {
        let dir = tempfile::tempdir().expect("plugin dir");
        write_ai_plugin(dir.path(), declares_ai_query);
        let mut h = HostHarness::new();
        let pane = launch(&mut h, dir.path());
        wait_for_title(&mut h, pane, "ready");
        python(&mut h, pane).set_ai_broker(broker);
        Self {
            h,
            pane,
            _experiments: experiments,
            _dir: dir,
        }
    }

    /// "Always allow" for this plugin's `ai.query`, as the prompt stores it.
    fn grant_always(&mut self) -> String {
        grant_always_in(&mut self.h, self.pane)
    }

    /// The plugin sends its `AiQuery` in `mode`.
    fn ask(&mut self, mode: &str) {
        ask_in(&mut self.h, self.pane, mode, "hi");
    }

    /// Pump until the `AiResponse` reaches the guest; `(content, error)`.
    fn reply(&mut self) -> (String, String) {
        reply_in(&mut self.h, self.pane)
    }

    fn ask_and_reply(&mut self, mode: &str) -> (String, String) {
        self.ask(mode);
        let reply = self.reply();
        python(&mut self.h, self.pane).title = Some("ready".to_string());
        reply
    }
}

fn grant_always_in(h: &mut HostHarness, pane: PaneId) -> String {
    let workspace = python(h, pane).config.workspace_root.clone();
    monitor()
        .remember_plugin_capability(PLUGIN, &workspace, "ai.query", None)
        .expect("store the ai.query grant")
}

/// The plugin in `pane` sends its `AiQuery` carrying `text`.
fn ask_in(h: &mut HostHarness, pane: PaneId, mode: &str, text: &str) {
    python(h, pane)
        .send_to_runtime(&json!({"type": "ui_action", "handler_id": format!("ask:{mode}:{text}")}));
}

fn reply_in(h: &mut HostHarness, pane: PaneId) -> (String, String) {
    let shown = wait_for_title(h, pane, "ai|");
    let parts: Vec<&str> = shown
        .strip_prefix("ai|")
        .expect("ai| title")
        .splitn(3, '|')
        .collect();
    assert_eq!(parts[0], "q1", "the response names the request");
    (parts[1].to_string(), parts[2].to_string())
}

/// Records every request; answers with a fixed reply.
#[derive(Default)]
struct RecordingBroker {
    seen: Mutex<Vec<(String, ModelMode)>>,
    callers: Mutex<Vec<(Caller, usize, bool)>>,
}

impl AiBroker for RecordingBroker {
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        self.callers.lock().unwrap().push((
            request.caller,
            request.tools.len() + request.open_panes.len(),
            request.tool_dispatcher.is_some() || request.workspace_root.is_some(),
        ));
        self.seen
            .lock()
            .unwrap()
            .push((request.plugin_id, request.model_mode));
        AiBrokerResponse::ok("recorded".to_string(), 1, 1)
    }
}

/// Stand-in for the provider behind the live broker: counts calls and
/// streams Plexi's own `StreamEvent`s with a reported cost, so the ledger
/// row is complete without a price lookup.
#[derive(Default)]
struct CountingBackend {
    calls: AtomicUsize,
    /// When set, a call waits here before it streams.
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    /// When set, the ledger is made read-only while the call runs.
    lock_ledger: std::sync::atomic::AtomicBool,
}

impl AiBackend for CountingBackend {
    fn name(&self) -> &str {
        "openrouter"
    }

    fn stream_to_channel(
        &self,
        _request: AiBackendRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(), AiBackendError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.recv().expect("test releases the call");
        }
        if self.lock_ledger.load(Ordering::SeqCst) {
            set_ledger_mode(0o444);
        }
        let _ = tx.send(StreamEvent::Text("summary".to_string()));
        let _ = tx.send(StreamEvent::Done {
            input_tokens: Some(11),
            output_tokens: Some(4),
            cost_usd: Some(0.001),
            generation_id: None,
        });
        Ok(())
    }
}

fn modes() -> ResolvedModelModes {
    let mode = |model: &str| ResolvedModelMode {
        provider: "openrouter".to_string(),
        model: model.to_string(),
        thinking: "off".to_string(),
    };
    ResolvedModelModes {
        fast: mode(FAST_MODEL),
        slow: mode(SLOW_MODEL),
    }
}

fn live_broker(ai: Option<AiConfig>) -> (Arc<CountingBackend>, Arc<dyn AiBroker>) {
    let backend = Arc::new(CountingBackend::default());
    let broker = LiveAiBroker::with_test_backend(ai, modes(), backend.clone());
    (backend, Arc::new(broker))
}

fn set_ledger_mode(mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let path = crate::plexi_ai::ledger::ledger_path();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod ledger");
}

fn ledger_rows() -> Vec<serde_json::Value> {
    std::fs::read_to_string(crate::plexi_ai::ledger::ledger_path())
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("ledger row is JSON"))
        .collect()
}

/// No grant: the query asks in the pane and reaches nothing. "Deny once"
/// answers it with an `AiResponse.error` naming `ai.query`; the broker is
/// never called.
#[test]
fn python_ai_query_without_a_grant_asks_and_deny_refuses_before_the_broker() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.ask("fast");
    wait_for_prompt(&mut probe.h, probe.pane, "ai.query");
    probe.h.run_frames(5);
    assert_eq!(
        title(&mut probe.h, probe.pane),
        "ready",
        "nothing answered yet"
    );
    assert!(
        broker.seen.lock().unwrap().is_empty(),
        "no broker call while asking"
    );

    press_on_prompt(&mut probe.h, probe.pane, egui::Key::Escape, false);
    let (content, error) = probe.reply();
    assert_eq!(content, "None");
    assert!(
        error.contains("ai.query") && error.contains("denied"),
        "the refusal names the capability: {error}"
    );
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// No grant: "Grant once" sends exactly the request it was shown for to the
/// broker, in the mode the plugin chose.
#[test]
fn python_ai_query_grant_once_reaches_the_broker() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.ask("slow");
    wait_for_prompt(&mut probe.h, probe.pane, "ai.query");
    press_on_prompt(&mut probe.h, probe.pane, egui::Key::Enter, false);
    assert_eq!(probe.reply(), ("recorded".to_string(), "None".to_string()));
    assert_eq!(
        *broker.seen.lock().unwrap(),
        vec![(PLUGIN.to_string(), ModelMode::Slow)]
    );
    assert_eq!(
        *broker.callers.lock().unwrap(),
        vec![(Caller::Plugin, 0, false)],
        "charged as a plugin, with no tools and no host context"
    );
}

/// A manifest without `ai.query` is refused without asking: only the author
/// can fix it.
#[test]
fn python_ai_query_undeclared_is_refused_without_asking() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(false, broker.clone());
    probe.ask("fast");
    let (_, error) = probe.reply();
    assert_eq!(error, "missing capability ai.query");
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "nobody is asked"
    );
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// An unknown mode is refused before anyone is asked, naming the accepted
/// values.
#[test]
fn python_ai_query_unknown_mode_is_refused_naming_accepted_values() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.ask("medium");
    let (_, error) = probe.reply();
    assert!(
        error.contains("\"medium\"") && error.contains("accepted values: fast, slow"),
        "{error}"
    );
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "nobody is asked"
    );
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// Granted, with no `[ai]` config: the broker's `ai_config_missing` error.
#[test]
fn python_ai_query_without_ai_config_returns_ai_config_missing() {
    let (backend, broker) = live_broker(None);
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();
    let (content, error) = probe.ask_and_reply("fast");
    assert_eq!(content, "None");
    assert!(error.starts_with("ai_config_missing"), "{error}");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0, "no provider call");
}

/// Granted, over the per-plugin daily cap: refused naming the cap, with no
/// provider call and no ledger row.
#[test]
fn python_ai_query_over_the_per_plugin_cap_is_refused_without_a_provider_call() {
    let (backend, broker) = live_broker(Some(AiConfig {
        per_plugin_daily_usd: Some(0.0),
        ..AiConfig::default()
    }));
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();
    let (content, error) = probe.ask_and_reply("fast");
    assert_eq!(content, "None");
    assert!(
        error.contains("budget_exceeded")
            && error.contains("per-plugin daily AI budget exceeded")
            && error.contains(PLUGIN),
        "the refusal names the cap: {error}"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0, "no provider call");
    assert!(
        ledger_rows().is_empty(),
        "a refused call writes no ledger row"
    );
}

/// Granted: the reply reaches the plugin, `fast` and `slow` resolve to their
/// configured models, and each call's ledger row names the plugin.
#[test]
fn python_ai_query_reply_reaches_the_plugin_and_the_ledger_names_it_per_mode() {
    let (backend, broker) = live_broker(Some(AiConfig::default()));
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();
    for (mode, model) in [("fast", FAST_MODEL), ("slow", SLOW_MODEL)] {
        let (content, error) = probe.ask_and_reply(mode);
        assert_eq!(content, "summary", "{mode}: reply delivered");
        assert_eq!(error, "None", "{mode}");
        let rows = ledger_rows();
        let row = rows.last().expect("a ledger row per call");
        assert_eq!(row["plugin_id"], PLUGIN, "{mode}: attributed to the plugin");
        assert_eq!(
            row["model"], model,
            "{mode} resolves to its configured model"
        );
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    assert_eq!(ledger_rows().len(), 2);
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "a stored grant answers without asking"
    );
}

fn pump_until(h: &mut HostHarness, what: &str, mut done: impl FnMut(&mut HostHarness) -> bool) {
    let start = std::time::Instant::now();
    while !done(h) {
        h.run_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Answers its first call only once the test releases it (`"stale"`), and
/// every later call at once (`"fresh"`).
struct GatedBroker {
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    entered: Mutex<mpsc::Sender<()>>,
}

impl AiBroker for GatedBroker {
    fn dispatch(
        &self,
        _request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        let gate = self.gate.lock().unwrap().take();
        let Some(release) = gate else {
            return AiBrokerResponse::ok("fresh".to_string(), 1, 1);
        };
        self.entered.lock().unwrap().send(()).expect("test listens");
        release.recv().expect("test releases the call");
        AiBrokerResponse::ok("stale".to_string(), 1, 1)
    }
}

/// A call the old guest made and the provider answers after a hot reload is
/// dropped: the replacement guest, which reuses the same request id, never
/// sees it. Its own next call is answered.
#[test]
fn python_ai_query_reply_for_a_relaunched_guest_is_dropped() {
    let (release, gate) = mpsc::channel();
    let (entered_tx, entered) = mpsc::channel();
    let broker = Arc::new(GatedBroker {
        gate: Mutex::new(Some(gate)),
        entered: Mutex::new(entered_tx),
    });
    let mut probe = Probe::launch(true, broker.clone());
    probe.grant_always();
    probe.ask("fast");
    pump_until(
        &mut probe.h,
        "the old guest's call to reach the broker",
        |_| entered.try_recv().is_ok(),
    );

    python(&mut probe.h, probe.pane).title = Some("reloading".to_string());
    python(&mut probe.h, probe.pane)
        .relaunch_for_test()
        .expect("relaunch the guest");
    wait_for_title(&mut probe.h, probe.pane, "ready");

    let (_, error) = probe.ask_and_reply("fast");
    assert!(
        error.starts_with("ai_busy: "),
        "a relaunch does not free the old call's place: {error}"
    );

    release.send(()).expect("release the old call");
    // The worker owns a clone of the broker until it has delivered.
    pump_until(&mut probe.h, "the old call to finish", |_| {
        Arc::strong_count(&broker) == 2
    });
    probe.h.run_frames(10);
    assert_eq!(
        title(&mut probe.h, probe.pane),
        "ready",
        "the old guest's reply never reaches the new guest"
    );

    assert_eq!(
        probe.ask_and_reply("fast"),
        ("fresh".to_string(), "None".to_string()),
        "the new guest's own call is answered"
    );
}

/// A malformed request is refused with a bounded category and a host call
/// id in the trace; nothing the plugin wrote reaches the log.
#[test]
fn python_ai_query_malformed_request_traces_no_plugin_content() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    let logs = crate::testing::test_log::capture();
    python(&mut probe.h, probe.pane).handle_ai_query(&json!({
        "type": "ai_query",
        "request_id": "q1",
        "mode": "fast",
        "system": "SECRET-SYSTEM",
        "messages": [{"role": "user", "content": 7, "note": "SECRET-PROMPT"}],
    }));
    let lines = logs.lines();
    assert!(
        lines.iter().all(|line| !line.contains("SECRET")),
        "plugin content reached the log: {lines:#?}"
    );
    let trace: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("ai.query: "))
        .collect();
    assert_eq!(trace.len(), 1, "{lines:#?}");
    assert!(
        trace[0].starts_with(&format!("ai.query: plugin={PLUGIN} call="))
            && trace[0].ends_with(" mode=fast outcome=refused category=invalid_request"),
        "{}",
        trace[0]
    );
    let (_, error) = probe.reply();
    assert_eq!(error, "ai.query: messages[0] needs string role and content");
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// The experiment off: a stored grant and a declared capability reach
/// nothing. The plugin hears which experiment and how to turn it on, nobody is
/// asked, and the capability itself is not offered.
#[test]
fn python_ai_query_with_the_experiment_off_reaches_nothing() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch_with(
        true,
        broker.clone(),
        crate::release::set_test_experiments(&[]),
    );
    let logs = crate::testing::test_log::capture();
    let (content, error) = probe.ask_and_reply("fast");
    assert_eq!(content, "None");
    assert!(
        error.contains("plugin_ai is an experiment")
            && error.contains("experiments enable plugin_ai"),
        "{error}"
    );
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "nobody is asked"
    );
    assert_eq!(
        logs.lines()
            .iter()
            .filter(|line| line.contains("mode=fast outcome=refused category=experiment_off"))
            .count(),
        1
    );
    drop(logs);

    probe.grant_always();
    let (_, error) = probe.ask_and_reply("fast");
    assert!(error.contains("plugin_ai is an experiment"), "{error}");

    python(&mut probe.h, probe.pane)
        .send_to_runtime(&json!({"type": "ui_action", "handler_id": "request"}));
    assert_eq!(
        wait_for_title(&mut probe.h, probe.pane, "Capability"),
        "CapabilityDenied"
    );
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "nobody is asked"
    );
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
    assert_eq!(python(&mut probe.h, probe.pane).ai_inflight, 0);
}

/// A request that was admitted is refused if the experiment is off by the
/// time it runs: no path past the gate reaches the broker.
#[test]
fn python_ai_query_admitted_before_the_experiment_went_off_does_not_run() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.ask("fast");
    wait_for_prompt(&mut probe.h, probe.pane, "ai.query");
    let _off = crate::release::set_test_experiments(&[]);
    press_on_prompt(&mut probe.h, probe.pane, egui::Key::Enter, false);
    let (_, error) = probe.reply();
    assert!(error.contains("plugin_ai is an experiment"), "{error}");
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// A grant withdrawn between its admission and the call stops the call.
#[test]
fn python_ai_query_revoked_after_its_admission_does_not_run() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    let message = json!({
        "type": "ai_query", "request_id": "q1", "mode": "fast", "system": "", "messages": [],
    });
    let grant_id = probe.grant_always();
    let admitted = python(&mut probe.h, probe.pane)
        .consent_gate("ai.query", &message, &mut None)
        .expect("admitted under the standing grant");
    assert!(monitor().revoke_grant_id(&grant_id).expect("revoke saved"));
    python(&mut probe.h, probe.pane).run_consented("ai.query", &message, None, admitted);
    let (content, error) = probe.reply();
    assert_eq!(content, "None");
    assert!(error.contains("ai.query was refused"), "{error}");
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}

/// Each refusal of the spend guard reaches the plugin as its own error. The
/// one-call rule is per plugin id, so a second call is refused while the first
/// one runs, and the first one still answers.
#[test]
fn python_ai_query_spend_refusals_reach_the_plugin() {
    let (backend, broker) = live_broker(Some(AiConfig::default()));
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();

    let (release, gate) = mpsc::channel();
    *backend.gate.lock().unwrap() = Some(gate);
    probe.ask("fast");
    pump_until(&mut probe.h, "the first call to reach the provider", |_| {
        backend.calls.load(Ordering::SeqCst) == 1
    });
    // The same pane is refused before a thread starts, another pane of the
    // plugin by the broker.
    let (dir, second) = second_pane(&mut probe);
    for pane in [probe.pane, second] {
        ask_in(&mut probe.h, pane, "fast", "hi");
        let (content, error) = reply_in(&mut probe.h, pane);
        assert_eq!(content, "None");
        assert!(
            error.starts_with("ai_busy: ") && error.contains("already has an AI call running"),
            "{error}"
        );
        assert_eq!(
            error.contains("its cost is not known yet"),
            pane == second,
            "who refused: {error}"
        );
    }
    drop(dir);
    python(&mut probe.h, probe.pane).title = Some("ready".to_string());
    release.send(()).expect("release the first call");
    assert_eq!(probe.reply(), ("summary".to_string(), "None".to_string()));
    python(&mut probe.h, probe.pane).title = Some("ready".to_string());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    let ledger = crate::plexi_ai::ledger::ledger_path();
    let rows = std::fs::read_to_string(&ledger).expect("ledger");
    std::fs::write(&ledger, format!("{rows}{{\"ts\":\"20")).expect("damage the ledger");
    let (_, error) = probe.ask_and_reply("fast");
    assert!(
        error.starts_with("ledger_unavailable: ") && error.contains("damaged"),
        "{error}"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1, "no provider call");
    std::fs::write(&ledger, rows).expect("repair the ledger");

    backend.lock_ledger.store(true, Ordering::SeqCst);
    for paid in ["the paid call", "the next call"] {
        let (content, error) = probe.ask_and_reply("fast");
        assert_eq!(content, "None", "{paid}");
        assert!(error.starts_with("accounting_failed: "), "{paid}: {error}");
        assert_eq!(backend.calls.load(Ordering::SeqCst), 2, "{paid}");
    }
    set_ledger_mode(0o644);
}

/// Answers with the message it was sent, after `release` lets it go.
struct EchoBroker {
    holds: Mutex<std::collections::HashMap<String, mpsc::Receiver<()>>>,
}

impl AiBroker for EchoBroker {
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        let text = request.messages[0].content.clone();
        let hold = self.holds.lock().unwrap().remove(&text);
        if let Some(hold) = hold {
            hold.recv().expect("test releases the call");
        }
        AiBrokerResponse::ok(text, 1, 1)
    }
}

/// A second pane of the probe's plugin, granted, on the same broker.
fn second_pane(probe: &mut Probe) -> (tempfile::TempDir, PaneId) {
    let dir = tempfile::tempdir().expect("plugin dir");
    write_ai_plugin(dir.path(), true);
    let broker = python(&mut probe.h, probe.pane).ai_broker.clone();
    let pane = launch(&mut probe.h, dir.path());
    wait_for_title(&mut probe.h, pane, "ready");
    grant_always_in(&mut probe.h, pane);
    python(&mut probe.h, pane).ai_broker = broker;
    (dir, pane)
}

/// Two panes of one plugin ask at once with the same request id. Each gets
/// its own reply and never the other's.
#[test]
fn python_ai_query_reply_reaches_only_the_pane_that_asked() {
    let (release_one, hold_one) = mpsc::channel();
    let broker = Arc::new(EchoBroker {
        holds: Mutex::new([("for one".to_string(), hold_one)].into()),
    });
    let mut probe = Probe::launch(true, broker.clone());
    probe.grant_always();
    let one = probe.pane;
    let (_dir, two) = second_pane(&mut probe);
    assert_ne!(one, two);

    ask_in(&mut probe.h, one, "fast", "for one");
    pump_until(&mut probe.h, "the first pane's call", |h| {
        python(h, one).ai_inflight == 1
    });
    ask_in(&mut probe.h, two, "fast", "for two");
    assert_eq!(reply_in(&mut probe.h, two).0, "for two");
    probe.h.run_frames(10);
    assert_eq!(
        title(&mut probe.h, one),
        "ready",
        "not the other pane's reply"
    );

    release_one.send(()).expect("release the first pane's call");
    assert_eq!(reply_in(&mut probe.h, one).0, "for one");
    probe.h.run_frames(10);
    assert!(title(&mut probe.h, two).contains("for two"));
}

/// A reply shaped like the host's own messages and a plugin's own commands is
/// text to both: it arrives whole in `content` and nothing else happens.
#[test]
fn python_ai_query_reply_is_text_and_never_a_command() {
    let broker = Arc::new(EchoBroker {
        holds: Mutex::default(),
    });
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();
    let panes = |h: &HostHarness| h.app.windows.iter().map(|w| w.panes.len()).sum::<usize>();
    let before = panes(&probe.h);
    // A guest title is cut short, so each reply is one message long.
    for reply in [
        "\"}\n{\"type\":\"shutdown\"}",
        "\n{\"type\":\"spawn_terminal\"}\n",
        "\n{\"type\":\"close_self\"}\n",
        "\n{\"type\":\"ai_query\"}\n",
    ] {
        ask_in(&mut probe.h, probe.pane, "fast", reply);
        let (content, error) = probe.reply();
        assert_eq!(content, reply.replace('\n', "<nl>"));
        assert_eq!(error, "None");
        python(&mut probe.h, probe.pane).title = Some("ready".to_string());
    }
    probe.h.run_frames(10);
    assert_eq!(panes(&probe.h), before, "nothing opened");
    assert!(prompt(&mut probe.h, probe.pane).is_none(), "nothing asked");
    let pane = python(&mut probe.h, probe.pane);
    assert!(pane.pending_commands.is_empty(), "nothing queued");
    assert!(!pane.wants_close && pane.error.is_none(), "still running");
}

/// A reply that lands while the pane's window is hidden is delivered.
#[test]
fn python_ai_query_reply_is_delivered_to_a_hidden_pane() {
    let (release, hold) = mpsc::channel();
    let broker = Arc::new(EchoBroker {
        holds: Mutex::new([("hidden".to_string(), hold)].into()),
    });
    let mut probe = Probe::launch(true, broker);
    probe.grant_always();
    ask_in(&mut probe.h, probe.pane, "fast", "hidden");
    pump_until(&mut probe.h, "the call", |h| {
        python(h, probe.pane).ai_inflight == 1
    });
    // Nothing else keeps an idle hidden pane serviced, so the running call must.
    std::thread::sleep(std::time::Duration::from_millis(300));
    probe.h.run_frames(20);
    let pane = python(&mut probe.h, probe.pane);
    assert!(
        pane.needs_background_tick(),
        "a running call wakes the host"
    );
    pane.ai_inflight = 0;
    assert!(!pane.needs_background_tick(), "the pane is otherwise idle");
    pane.ai_inflight = 1;
    release.send(()).expect("release the call");
    let start = std::time::Instant::now();
    while !title(&mut probe.h, probe.pane).contains("ai|q1|hidden|None") {
        probe.h.run_hidden_frames(1);
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "the hidden pane never got its reply"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The plugin's request id is reply data only: a NUL, which
/// `std::thread::Builder` panics on in a thread name, still gets a reply.
#[test]
fn python_ai_query_request_id_never_names_the_worker() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.grant_always();
    python(&mut probe.h, probe.pane).handle_ai_query(&json!({
        "type": "ai_query", "request_id": "q\u{0}1", "mode": "fast", "system": "", "messages": [],
    }));
    let shown = wait_for_title(&mut probe.h, probe.pane, "ai|");
    assert!(shown.contains("recorded"), "{shown:?}");
}

/// Config is read at each call: adding `[ai]` after the pane opened moves the
/// answer past `ai_config_missing` without reopening it.
#[test]
fn python_ai_query_reads_the_config_at_each_call() {
    let mut probe = Probe::launch(true, Arc::new(RecordingBroker::default()));
    probe.grant_always();
    python(&mut probe.h, probe.pane).ai_broker = None;
    let config = crate::config::config_dir().join("config.toml");
    // A cap of zero refuses before any key lookup or request.
    for (text, expected) in [
        ("", "ai_config_missing"),
        ("[ai]\nglobal_daily_usd = 0.0\n", "budget_exceeded"),
    ] {
        std::fs::write(&config, text).expect("write config");
        let (content, error) = probe.ask_and_reply("fast");
        assert_eq!(content, "None");
        assert!(error.starts_with(expected), "{text:?}: {error}");
    }
}

/// Counts dispatches, each held until the test ends.
struct HeldBroker {
    started: AtomicUsize,
    hold: Mutex<mpsc::Receiver<()>>,
}

impl AiBroker for HeldBroker {
    fn dispatch(
        &self,
        _request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        self.started.fetch_add(1, Ordering::SeqCst);
        let _ = self.hold.lock().unwrap().recv();
        AiBrokerResponse::ok("done".to_string(), 1, 1)
    }
}

/// A plugin that keeps asking has one worker. The others are refused before
/// anyone is asked, and an ask approved while a call runs starts none.
#[test]
fn python_ai_query_loop_never_starts_a_second_worker() {
    let (release, hold) = mpsc::channel();
    let broker = Arc::new(HeldBroker {
        started: AtomicUsize::new(0),
        hold: Mutex::new(hold),
    });
    let mut probe = Probe::launch(true, broker.clone());
    // Parked first, so it is approved while another call runs.
    let parked = json!({
        "type": "ai_query", "request_id": "parked", "mode": "fast", "system": "", "messages": [],
    });
    probe.grant_always();
    let admitted = python(&mut probe.h, probe.pane)
        .consent_gate("ai.query", &parked, &mut None)
        .expect("admitted under the standing grant");
    for n in 0..50 {
        python(&mut probe.h, probe.pane).handle_ai_query(&json!({
            "type": "ai_query", "request_id": format!("r{n}"), "mode": "fast",
            "system": "", "messages": [],
        }));
    }
    python(&mut probe.h, probe.pane).run_consented("ai.query", &parked, None, admitted);
    assert_eq!(python(&mut probe.h, probe.pane).ai_inflight, 1);
    pump_until(&mut probe.h, "the one call to start", |_| {
        broker.started.load(Ordering::SeqCst) == 1
    });
    probe.h.run_frames(20);
    let shown = wait_for_title(&mut probe.h, probe.pane, "ai|parked|");
    assert!(shown.contains("ai_busy: "), "{shown}");
    assert_eq!(broker.started.load(Ordering::SeqCst), 1);
    assert!(
        prompt(&mut probe.h, probe.pane).is_none(),
        "nobody is asked"
    );

    release.send(()).expect("release the call");
    wait_for_title(&mut probe.h, probe.pane, "ai|r0|done|None");
    assert_eq!(python(&mut probe.h, probe.pane).ai_inflight, 0);
}

/// A plugin that keeps asking with the experiment off logs one info line.
#[test]
fn python_ai_query_repeated_refusals_log_once() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch_with(true, broker, crate::release::set_test_experiments(&[]));
    let logs = crate::testing::test_log::capture();
    for _ in 0..50 {
        let pane = python(&mut probe.h, probe.pane);
        pane.handle_ai_query(&json!({"type": "ai_query", "request_id": "q1", "mode": "fast"}));
        pane.handle_capability_request(
            &json!({"type": "capability_request", "capability": "ai.query"}),
        );
    }
    let lines: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|line| line.contains("ai.query") || line.contains("release_gate"))
        .collect();
    assert_eq!(lines.len(), 2, "{lines:#?}");

    // An undeclared plugin hears about its manifest, not the experiment.
    let mut probe = Probe::launch_with(
        false,
        Arc::new(RecordingBroker::default()),
        crate::release::set_test_experiments(&[]),
    );
    let (_, error) = probe.ask_and_reply("fast");
    assert_eq!(error, "missing capability ai.query");
}

/// A plugin's mode is echoed short, whatever its size.
#[test]
fn python_ai_query_unknown_mode_echo_is_bounded() {
    let error = ModelMode::parse(&"\u{202e}".repeat(1_000_000)).expect_err("unknown mode");
    assert!(error.len() < 1024, "{} bytes", error.len());
    assert!(error.contains("accepted values: fast, slow"), "{error}");
}

struct PanickingBroker;

impl AiBroker for PanickingBroker {
    fn dispatch(
        &self,
        _request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> AiBrokerResponse {
        panic!("broker bug");
    }
}

/// A worker that panics still answers, and the plugin can ask again.
#[test]
fn python_ai_query_worker_panic_still_answers() {
    let mut probe = Probe::launch(true, Arc::new(PanickingBroker));
    probe.grant_always();
    for _ in 0..2 {
        let (content, error) = probe.ask_and_reply("fast");
        assert_eq!(content, "None");
        assert!(error.starts_with("ai_call_failed: "), "{error}");
        assert_eq!(python(&mut probe.h, probe.pane).ai_inflight, 0);
    }
}

/// A request approved after its guest failed or exited is not paid for:
/// nothing is left to read the answer.
#[test]
fn python_ai_query_for_a_dead_guest_does_not_run() {
    let broker = Arc::new(RecordingBroker::default());
    let mut probe = Probe::launch(true, broker.clone());
    probe.grant_always();
    let message = json!({
        "type": "ai_query", "request_id": "q1", "mode": "fast", "system": "", "messages": [],
    });
    let admit = |probe: &mut Probe| {
        python(&mut probe.h, probe.pane)
            .consent_gate("ai.query", &message, &mut None)
            .expect("admitted under the standing grant")
    };
    python(&mut probe.h, probe.pane)
        .send_to_runtime(&json!({"type": "ui_action", "handler_id": "crash"}));
    pump_until(&mut probe.h, "the guest to fail and exit", |h| {
        let pane = python(h, probe.pane);
        pane.error.is_some() && pane.runtime.is_finished()
    });
    for errored in [true, false] {
        let admitted = admit(&mut probe);
        let pane = python(&mut probe.h, probe.pane);
        if !errored {
            pane.error = None;
        }
        pane.run_consented("ai.query", &message, None, admitted);
        assert_eq!(pane.ai_inflight, 0, "errored={errored}");
    }
    assert!(broker.seen.lock().unwrap().is_empty(), "no broker call");
}
