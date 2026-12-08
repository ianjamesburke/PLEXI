//! `pane list` and Needs you tell the truth about an agent (stint 1890).
//!
//! Every state report goes through the real hook mapping. Pi's payloads are
//! the bodies `pi_extension_script` writes; Claude Code's are the recorded
//! `claude-question-permission-request.json` with the event and tool changed.
use crate::app::attention_queue::QueueCategory;
use crate::broker::gate::{NeedsYouKind, PermissionMonitor};
use crate::testing::HostHarness;
use plexi_protocol::{AgentState, HostRequest};
use serde_json::{json, Value};

const ASK: &str = "No task received yet. What plugin should I build?";

#[derive(Clone, Copy, Debug)]
enum Reporter {
    Pi,
    /// The `@plexi/pi` package: `agent report`, named only for a turn start.
    PiPackage,
    Claude,
}

#[derive(Clone, Copy, Debug)]
enum Moment {
    TurnStart,
    ToolStart,
    ToolEnd,
    TurnEnd,
}

impl Reporter {
    fn harness(self) -> &'static str {
        match self {
            Self::Pi | Self::PiPackage => "pi",
            Self::Claude => "claude",
        }
    }

    fn payload(self, moment: Moment, command: &str) -> Option<Value> {
        let tool = matches!(moment, Moment::ToolStart | Moment::ToolEnd);
        match self {
            Self::PiPackage => None,
            Self::Pi => {
                let event = match moment {
                    Moment::TurnStart => "before_agent_start",
                    Moment::ToolStart => "tool_call",
                    Moment::ToolEnd => "tool_result",
                    Moment::TurnEnd => "agent_end",
                };
                let mut body = json!({"hook_event_name": event, "session_id": "pi-session"});
                if tool {
                    body["tool_name"] = json!("bash");
                    body["tool_input"] = json!({"command": command});
                    body["tool_use_id"] = json!("call_1");
                }
                Some(body)
            }
            Self::Claude => {
                let mut body: Value = serde_json::from_str(include_str!(
                    "../../../tests/fixtures/claude-question-permission-request.json"
                ))
                .unwrap();
                let fields = body.as_object_mut().unwrap();
                fields.remove("tool_name");
                fields.remove("tool_input");
                body["hook_event_name"] = json!(match moment {
                    Moment::TurnStart => "UserPromptSubmit",
                    Moment::ToolStart => "PreToolUse",
                    Moment::ToolEnd => "PostToolUse",
                    Moment::TurnEnd => "Stop",
                });
                if tool {
                    body["tool_name"] = json!("Bash");
                    body["tool_input"] = json!({"command": command});
                    body["tool_use_id"] = json!("toolu_015sfZe7qQJm5a7UZnFvtnHY");
                }
                Some(body)
            }
        }
    }

    fn report(self, h: &mut HostHarness, pane_id: u64, moment: Moment, command: &str) {
        let (state, detail, session_id, event, hook) = match self.payload(moment, command) {
            Some(body) => {
                let report = crate::cli::agent::map_hook_payload(&body).unwrap();
                (
                    serde_json::from_value(json!(report.state)).unwrap(),
                    report.detail,
                    report.session_id,
                    Some(report.event),
                    Some(report.hook),
                )
            }
            None => {
                let sid = Some("pi-session".to_string());
                match moment {
                    Moment::TurnStart => (
                        AgentState::Working,
                        None,
                        sid,
                        Some("before_agent_start".to_string()),
                        None,
                    ),
                    Moment::ToolStart => {
                        (AgentState::Working, Some("bash".into()), sid, None, None)
                    }
                    Moment::ToolEnd => (AgentState::Working, None, sid, None, None),
                    Moment::TurnEnd => (AgentState::Idle, None, sid, None, None),
                }
            }
        };
        h.inject_from_pane(
            pane_id,
            HostRequest::SetAgentState {
                pane_id,
                state,
                agent: match self {
                    Self::Claude => "claude-code".into(),
                    _ => "pi".into(),
                },
                detail,
                session_id,
                event,
                blocked_reason: None,
                hook,
            },
        );
        h.hidden_frame();
    }
}

/// An agent started from `parent`, the way `plexi agent start` records it.
fn agent_started_from(h: &mut HostHarness, reporter: Reporter, parent: u64) -> u64 {
    let (pane, _) = h
        .app
        .spawn_agent_worker_pane(
            "builder",
            reporter.harness(),
            "sleep 30",
            "",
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
    let terminal = terminal(h, pane);
    terminal.parent_pane_id = Some(parent);
    terminal.spawned_by = Some(format!("pane:{parent}"));
    pane
}

fn terminal(h: &mut HostHarness, pane: u64) -> &mut crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter_mut()
        .find_map(|win| win.panes.get_mut(&pane))
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap()
}

/// What the program says about itself over OSC 7501, read on the host's 1 Hz
/// activity tick.
fn osc(h: &mut HostHarness, pane: u64, state: &str) {
    let report = format!("state={state}:id=builder:app=plexi-agent");
    let report = crate::program_status::parse_report(report.as_bytes()).unwrap();
    terminal(h, pane)
        .program_status
        .lock()
        .unwrap()
        .apply(report);
    h.app.last_notify_poll = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.run_frames(1);
    let seen = terminal(h, pane).reported_7501.as_ref().unwrap();
    assert_eq!(seen.state.as_str(), state, "the tick read the report");
}

fn reply(h: &mut HostHarness, name: &str, request: impl FnOnce(String) -> HostRequest) -> Value {
    let token = crate::testing::reply::expect(name);
    h.inject_ipc(request(token.clone()));
    h.hidden_frame();
    crate::testing::reply::json(&token)
}

fn ask(h: &mut HostHarness, pane_id: u64) -> Value {
    let path = crate::testing::reply::expect("ask");
    h.inject_from_pane(
        pane_id,
        HostRequest::AgentAsk {
            pane_id,
            question: ASK.into(),
            response_file: path.clone(),
        },
    );
    h.hidden_frame();
    serde_json::from_str(&crate::testing::reply::text(&path)).unwrap()
}

fn done(h: &mut HostHarness, pane_id: u64) {
    let path = crate::testing::reply::expect("done");
    h.inject_from_pane(
        pane_id,
        HostRequest::AgentDone {
            pane_id,
            result: None,
            summary: Some("finished".into()),
            response_file: path,
        },
    );
    h.hidden_frame();
}

/// The state `pane list`, `pane info` and `agent status` print for `pane`,
/// and the verdict of `pane status`.
fn listed(h: &mut HostHarness, pane: u64) -> String {
    let list = reply(h, "list", |response_file| HostRequest::ListPanes {
        response_file,
        context_id: None,
    });
    let of = |rows: &Value, id: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row[id] == pane)
            .cloned()
            .unwrap_or_else(|| panic!("{rows}"))
    };
    let state = of(&list, "id")["agent"]["state"].clone();
    let info = reply(h, "info", |response_file| HostRequest::GetPaneInfo {
        pane_id: pane,
        response_file,
    });
    assert_eq!(info["agent"]["state"], state, "{info}");
    let states = reply(h, "states", |response_file| HostRequest::GetAgentStates {
        response_file,
    });
    assert_eq!(of(&states, "pane_id")["state"], state, "{states}");
    state.as_str().unwrap().to_string()
}

fn verdict(h: &mut HostHarness, pane_id: u64) -> Value {
    reply(h, "status", |response_file| HostRequest::PaneStatus {
        pane_id,
        response_file,
    })["verdict"]
        .clone()
}

fn open_questions(h: &HostHarness) -> Vec<String> {
    PermissionMonitor::for_profile(h.profile_dir())
        .unwrap()
        .host_records()
        .open()
        .into_iter()
        .filter(|row| row.kind == NeedsYouKind::Question)
        .map(|row| row.id)
        .collect()
}

fn in_needs_you(h: &mut HostHarness, id: &str) -> bool {
    h.app.sync_attention_queue();
    h.app
        .attention_queue
        .items
        .iter()
        .any(|bar| bar.id == id && bar.category == QueueCategory::Ask)
}

/// The live run: the person started the agent from a shell, it asked inside
/// its turn, and its own reports kept saying working.
fn an_agent_waiting_on_the_person_reads_waiting_until_answered(reporter: Reporter) {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, reporter, shell);
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    osc(&mut h, pane, "working");
    reporter.report(&mut h, pane, Moment::ToolStart, "plexi agent ask");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?}");

    let asked = ask(&mut h, pane);
    assert_eq!(asked["ok"], true, "{asked}");
    let questions = open_questions(&h);
    assert_eq!(questions.len(), 1, "{reporter:?}: the person is asked");
    for moment in [
        Moment::ToolEnd,
        Moment::ToolStart,
        Moment::ToolEnd,
        Moment::TurnEnd,
    ] {
        assert_eq!(
            listed(&mut h, pane),
            "needs_you",
            "{reporter:?} before {moment:?}"
        );
        reporter.report(&mut h, pane, moment, "plexi pane message recv");
    }
    osc(&mut h, pane, "idle");
    assert_eq!(listed(&mut h, pane), "needs_you", "{reporter:?}");
    assert_eq!(verdict(&mut h, pane), "blocked", "{reporter:?}");
    assert!(in_needs_you(&mut h, &questions[0]), "{reporter:?}");

    // The person answers in the pane.
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    osc(&mut h, pane, "working");
    assert!(open_questions(&h).is_empty(), "{reporter:?}");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?}");
    assert_eq!(verdict(&mut h, pane), "working", "{reporter:?}");
}

#[test]
fn waiting_reads_waiting_pi() {
    an_agent_waiting_on_the_person_reads_waiting_until_answered(Reporter::Pi);
}

#[test]
fn waiting_reads_waiting_pi_package() {
    an_agent_waiting_on_the_person_reads_waiting_until_answered(Reporter::PiPackage);
}

#[test]
fn waiting_reads_waiting_claude() {
    an_agent_waiting_on_the_person_reads_waiting_until_answered(Reporter::Claude);
}

fn ask_with_choices(h: &mut HostHarness, pane: u64) -> String {
    let response_file = crate::testing::reply::expect("ask-with-choices");
    h.inject_from_pane(
        pane,
        HostRequest::NeedsYouApi {
            op: "ask".into(),
            payload: json!({"summary": ASK, "choices": ["Notes", "Explorer"]}),
            response_file: response_file.clone(),
        },
    );
    h.hidden_frame();
    let asked = crate::testing::reply::json(&response_file);
    assert_eq!(asked["ok"], true, "{asked}");
    let id = asked["id"].as_str().unwrap().to_owned();
    assert!(in_needs_you(h, &id));
    assert_eq!(listed(h, pane), "needs_you");
    id
}

fn assert_withdrawn_on_exit(h: &mut HostHarness, id: &str) {
    use crate::broker::gate::{ContinuationState, NeedsYouResolution};

    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let records = monitor.host_records();
    assert_eq!(
        records.question(id).unwrap().resolution,
        Some(NeedsYouResolution::Denied),
        "agent exit should withdraw {id}"
    );
    let run = records.run(id).unwrap();
    assert_eq!(run.state, ContinuationState::Canceled);
    assert_eq!(run.run_outcome.as_deref(), Some("canceled"));
    assert!(records
        .audit()
        .iter()
        .any(|fact| { fact.operation_id == id && fact.decision == "withdrawn:agent_exited" }));
    assert!(!in_needs_you(h, id));
}

fn report_state(h: &mut HostHarness, pane: u64, state: AgentState, event: Option<&str>) {
    h.inject_from_pane(
        pane,
        HostRequest::SetAgentState {
            pane_id: pane,
            state,
            agent: "pi".into(),
            detail: None,
            session_id: None,
            event: event.map(str::to_owned),
            blocked_reason: None,
            hook: None,
        },
    );
    h.hidden_frame();
}

#[test]
fn agent_exit_harness_report_withdraws_attention() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    report_state(&mut h, pane, AgentState::Blocked, None);
    let blocked = PermissionMonitor::for_profile(h.profile_dir())
        .unwrap()
        .host_records()
        .open()
        .into_iter()
        .find(|row| row.kind == NeedsYouKind::BlockedRun)
        .unwrap();
    let question = ask_with_choices(&mut h, pane);

    report_state(&mut h, pane, AgentState::Failed, Some("HarnessExit"));

    assert_withdrawn_on_exit(&mut h, &question);
    assert_withdrawn_on_exit(&mut h, &blocked.id);
    assert_eq!(listed(&mut h, pane), "failed");
}

#[test]
fn agent_exit_unreported_state_withdraws_attention() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    Reporter::Pi.report(&mut h, pane, Moment::TurnStart, "");
    let question = ask_with_choices(&mut h, pane);

    report_state(&mut h, pane, AgentState::ExitedUnreported, None);

    assert_withdrawn_on_exit(&mut h, &question);
    assert_eq!(listed(&mut h, pane), "exited_unreported");
}

fn wait_for_pty(what: &str, mut ready: impl FnMut() -> bool) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write_pty(h: &mut HostHarness, pane: u64, bytes: impl Into<Vec<u8>>) {
    h.terminal_backend(pane)
        .process_command(egui_term::BackendCommand::Write(bytes.into()));
}

#[test]
#[ignore = "requires-pty"]
fn agent_exit_observed_with_a_background_job_withdraws_attention() {
    let _shell = crate::host::shell::set_test_shell_override("/bin/sh");
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let shell_pid = h.shell_pid(pane);
    // Use a disposable foreground process with Pi's name and no hooks.
    let pi = h.workspace_root().join("pi");
    std::fs::copy("/bin/sleep", &pi).unwrap();
    write_pty(
        &mut h,
        pane,
        format!("set -m; /bin/sleep 30 & '{}' 30\n", pi.display()),
    );
    wait_for_pty("Pi in the foreground", || {
        h.app.tick_terminal_activity();
        terminal(&mut h, pane)
            .observed_agent
            .as_ref()
            .is_some_and(|agent| agent.agent == "pi")
    });
    let agent_pid = h.terminal_backend(pane).foreground_pid().unwrap();
    Reporter::PiPackage.report(&mut h, pane, Moment::TurnStart, "");
    let question = ask_with_choices(&mut h, pane);
    Reporter::PiPackage.report(&mut h, pane, Moment::TurnEnd, "");
    assert!(in_needs_you(&mut h, &question));
    assert_eq!(listed(&mut h, pane), "needs_you");

    write_pty(&mut h, pane, [0x1a]); // Ctrl+Z suspends the agent.
    wait_for_pty("the shell after suspension", || {
        h.terminal_backend(pane).foreground_pid() == Some(shell_pid as i32)
    });
    h.app.tick_terminal_activity();
    assert!(in_needs_you(&mut h, &question));
    assert_eq!(listed(&mut h, pane), "needs_you");

    write_pty(&mut h, pane, b"fg\n".as_slice());
    wait_for_pty("Pi back in the foreground", || {
        h.terminal_backend(pane).foreground_pid() == Some(agent_pid)
    });
    write_pty(&mut h, pane, [0x03]); // Ctrl+C exits the agent.
    wait_for_pty(
        "the shell after Pi exits, with only the background job",
        || {
            h.terminal_backend(pane).foreground_pid() == Some(shell_pid as i32)
                && matches!(crate::host::shell::pid_child_count(shell_pid), Ok(1))
        },
    );
    h.app.tick_terminal_activity();

    assert_withdrawn_on_exit(&mut h, &question);
    assert!(h.app.windows[0].panes[&pane].effective_agent().is_none());
    write_pty(&mut h, pane, b"kill %1\n".as_slice());
}

#[test]
#[ignore = "requires-pty"]
fn agent_exit_pty_event_withdraws_attention_from_retained_pane() {
    let _shell = crate::host::shell::set_test_shell_override("/bin/sh");
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let shell_pid = h.shell_pid(pane);
    // The agent replaces the shell in the same process and exits on EOF.
    let pi = h.workspace_root().join("pi");
    std::fs::copy("/bin/cat", &pi).unwrap();
    write_pty(&mut h, pane, format!("exec '{}'\n", pi.display()));
    wait_for_pty("the shell PID to become Pi", || {
        matches!(
            crate::host::shell::get_pid_agent_probe(shell_pid),
            crate::host::shell::AgentProcessProbe::Known("pi")
        )
    });
    Reporter::PiPackage.report(&mut h, pane, Moment::TurnStart, "");
    let question = ask_with_choices(&mut h, pane);
    Reporter::PiPackage.report(&mut h, pane, Moment::TurnEnd, "");

    write_pty(&mut h, pane, [0x04]); // Ctrl+D sends EOF.
    wait_for_pty("the retained pane's PTY exit", || {
        h.app.drain_pty_events();
        terminal(&mut h, pane).exited
    });

    assert_withdrawn_on_exit(&mut h, &question);
    assert_eq!(listed(&mut h, pane), "idle");
}

/// The shell that started the agent answers with `plexi agent message`.
fn a_message_from_the_starting_shell_answers_the_question(reporter: Reporter) {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, reporter, shell);
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    ask(&mut h, pane);
    assert_eq!(open_questions(&h).len(), 1, "{reporter:?}");
    let path = crate::testing::reply::expect("message");
    h.inject_from_pane(
        shell,
        HostRequest::AgentMessage {
            pane_id: pane,
            text: "a pomodoro timer".into(),
            call_credential: None,
            wait: false,
            response_file: path.clone(),
        },
    );
    h.hidden_frame();
    let sent = crate::testing::reply::read_to_string(&path).unwrap();
    assert!(sent.contains("\"ok\":true"), "{sent}");
    assert!(open_questions(&h).is_empty(), "{reporter:?}");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?}");
}

#[test]
fn shell_message_answers_pi() {
    a_message_from_the_starting_shell_answers_the_question(Reporter::Pi);
}

#[test]
fn shell_message_answers_pi_package() {
    a_message_from_the_starting_shell_answers_the_question(Reporter::PiPackage);
}

#[test]
fn shell_message_answers_claude() {
    a_message_from_the_starting_shell_answers_the_question(Reporter::Claude);
}

/// A child of an agent asks that agent, not the person.
fn a_child_of_an_agent_still_asks_its_parent_agent(reporter: Reporter) {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let lead = agent_started_from(&mut h, reporter, shell);
    let pane = agent_started_from(&mut h, reporter, lead);
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    let asked = ask(&mut h, pane);
    assert_eq!(asked["ok"], true, "{asked}");
    assert!(open_questions(&h).is_empty(), "{reporter:?}");
    assert_eq!(listed(&mut h, pane), "blocked", "{reporter:?}");
}

#[test]
fn child_asks_parent_agent_pi() {
    a_child_of_an_agent_still_asks_its_parent_agent(Reporter::Pi);
}

#[test]
fn child_asks_parent_agent_pi_package() {
    a_child_of_an_agent_still_asks_its_parent_agent(Reporter::PiPackage);
}

#[test]
fn child_asks_parent_agent_claude() {
    a_child_of_an_agent_still_asks_its_parent_agent(Reporter::Claude);
}

/// Claude's own AskUserQuestion, with a sibling tool finishing under it.
#[test]
fn a_claude_question_reads_waiting_through_a_sibling_tools_report() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    let origin = h.origin_from_pane(pane);
    let permission: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/claude-question-permission-request.json"
    ))
    .unwrap();
    let mut pre = permission.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    pre["tool_use_id"] = json!("toolu_015sfZe7qQJm5a7UZnFvtnHY");
    Reporter::Claude.report(&mut h, pane, Moment::TurnStart, "");
    for payload in [&pre, &permission] {
        let path = crate::testing::reply::expect("claude-hook");
        h.app
            .handle_needs_you_api("claude_hook", payload, &origin, &path);
    }
    Reporter::Claude.report(&mut h, pane, Moment::ToolEnd, "ls");
    let questions = open_questions(&h);
    assert_eq!(questions.len(), 1);
    assert_eq!(listed(&mut h, pane), "needs_you");
    assert!(in_needs_you(&mut h, &questions[0]));
}

/// One Claude hook, from the main agent or the subagent `agent_id`.
fn claude(h: &mut HostHarness, pane_id: u64, event: &str, agent_id: Option<&str>, command: &str) {
    let mut body = Reporter::Claude.payload(Moment::TurnEnd, "").unwrap();
    body["hook_event_name"] = json!(event);
    let input = json!({"command": command});
    match event {
        "PermissionRequest" => {
            body["tool_name"] = json!("Bash");
            body["tool_input"] = input;
        }
        "PreToolUse" | "PostToolUse" => {
            body["tool_name"] = json!("Bash");
            body["tool_input"] = input;
            body["tool_use_id"] = json!("toolu_01ABC123");
        }
        "PostToolBatch" => {
            body["tool_calls"] = json!([{
                "tool_name": "Bash", "tool_input": input,
                "tool_use_id": "toolu_01ABC123", "tool_response": "",
            }]);
        }
        _ => {}
    }
    if let Some(agent_id) = agent_id {
        body["agent_id"] = json!(agent_id);
        body["agent_type"] = json!("Explore");
    }
    let report = crate::cli::agent::map_hook_payload(&body).unwrap();
    h.inject_from_pane(
        pane_id,
        HostRequest::SetAgentState {
            pane_id,
            state: serde_json::from_value(json!(report.state)).unwrap(),
            agent: "claude-code".into(),
            detail: report.detail,
            session_id: report.session_id,
            event: Some(report.event),
            blocked_reason: None,
            hook: Some(report.hook),
        },
    );
    h.hidden_frame();
}

fn open_prompts(h: &HostHarness) -> Vec<String> {
    PermissionMonitor::for_profile(h.profile_dir())
        .unwrap()
        .host_records()
        .open()
        .into_iter()
        .filter(|row| row.kind == NeedsYouKind::BlockedRun)
        .map(|row| row.id)
        .collect()
}

/// A Claude started from a shell, showing `rm notes.txt`.
fn prompting_claude(h: &mut HostHarness, agent_id: Option<&str>) -> (u64, String) {
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(h, Reporter::Claude, shell);
    claude(h, pane, "UserPromptSubmit", None, "");
    claude(h, pane, "PreToolUse", agent_id, "rm notes.txt");
    claude(h, pane, "PermissionRequest", agent_id, "rm notes.txt");
    let open = open_prompts(h);
    assert_eq!(open.len(), 1, "{open:?}");
    (pane, open[0].clone())
}

fn assert_prompt_open(h: &mut HostHarness, pane: u64, id: &str, after: &str) {
    assert_eq!(open_prompts(h), [id], "{after}");
    // The report itself is held: an idle one would type child results into
    // the prompt.
    let reported = terminal(h, pane).agent.as_ref().unwrap().state.clone();
    assert_eq!(reported, AgentState::Blocked, "{after}");
    assert_eq!(listed(h, pane), "needs_you", "{after}");
    assert!(in_needs_you(h, id), "{after}");
}

#[test]
fn a_claude_prompt_outlives_subagent_and_sibling_reports() {
    let mut h = HostHarness::new();
    let (pane, id) = prompting_claude(&mut h, None);
    for (event, agent_id, command) in [
        ("PreToolUse", Some("a1"), "rm notes.txt"),
        ("PostToolUse", Some("a1"), "rm notes.txt"),
        ("PostToolBatch", Some("a1"), "cat x"),
        ("SubagentStop", Some("a1"), ""),
        ("PreToolUse", None, "ls"),
        ("PostToolUse", None, "ls"),
    ] {
        claude(&mut h, pane, event, agent_id, command);
        assert_prompt_open(
            &mut h,
            pane,
            &id,
            &format!("{event} {agent_id:?} {command}"),
        );
    }
    // Approved: the tool the prompt named ran.
    claude(&mut h, pane, "PostToolUse", None, "rm notes.txt");
    assert!(open_prompts(&h).is_empty());
    assert_eq!(listed(&mut h, pane), "working");
}

#[test]
fn a_claude_prompt_ends_with_its_batch_turn_or_session() {
    for (event, after) in [
        ("PostToolBatch", "working"),
        ("Stop", "idle"),
        ("StopFailure", "idle"),
        ("UserPromptSubmit", "working"),
        ("SessionEnd", "idle"),
    ] {
        let mut h = HostHarness::new();
        let (pane, _) = prompting_claude(&mut h, None);
        claude(&mut h, pane, event, None, "ls");
        assert!(open_prompts(&h).is_empty(), "{event}");
        assert_eq!(listed(&mut h, pane), after, "{event}");
    }
}

#[test]
fn a_subagents_prompt_outlives_the_main_agents_turn() {
    for end in ["PostToolUse", "PostToolBatch", "SubagentStop"] {
        let mut h = HostHarness::new();
        let (pane, id) = prompting_claude(&mut h, Some("a1"));
        for (event, agent_id, command) in [
            ("PostToolUse", None, "rm notes.txt"),
            ("PostToolBatch", None, "rm notes.txt"),
            ("Stop", None, ""),
            ("SubagentStop", Some("b2"), ""),
        ] {
            claude(&mut h, pane, event, agent_id, command);
            assert_prompt_open(&mut h, pane, &id, &format!("{end}: {event} {agent_id:?}"));
        }
        claude(&mut h, pane, end, Some("a1"), "rm notes.txt");
        assert!(open_prompts(&h).is_empty(), "{end}");
        assert_eq!(listed(&mut h, pane), "working", "{end}");
    }
}

/// Claude takes no typed prompt while a permission dialog has focus, so the
/// main agent's next prompt proves a stopped subagent's dialog is gone.
#[test]
fn a_main_prompt_ends_a_stopped_subagents_permission_prompt() {
    let mut h = HostHarness::new();
    let (pane, id) = prompting_claude(&mut h, Some("a1"));
    assert_prompt_open(&mut h, pane, &id, "before the new prompt");
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    assert!(open_prompts(&h).is_empty());
    assert!(!in_needs_you(&mut h, &id));
    assert_eq!(listed(&mut h, pane), "working");
}

/// A child of an agent files no row for the person. Its prompt still holds,
/// even against what the harness says over OSC 7501.
#[test]
fn a_childs_claude_prompt_reads_blocked_until_it_ends() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let lead = agent_started_from(&mut h, Reporter::Claude, shell);
    let pane = agent_started_from(&mut h, Reporter::Claude, lead);
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    claude(&mut h, pane, "PermissionRequest", None, "rm notes.txt");
    osc(&mut h, pane, "working");
    claude(&mut h, pane, "PostToolUse", Some("a1"), "ls");
    assert!(open_prompts(&h).is_empty());
    assert_eq!(listed(&mut h, pane), "blocked");
    assert_eq!(verdict(&mut h, pane), "blocked");
    claude(&mut h, pane, "PostToolUse", None, "rm notes.txt");
    assert_eq!(listed(&mut h, pane), "working");
}

/// A background subagent speaks for itself, not for a completed agent.
#[test]
fn a_subagents_report_does_not_reopen_a_completed_claude() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    done(&mut h, pane);
    claude(&mut h, pane, "Stop", None, "");
    for event in ["PreToolUse", "PostToolUse", "PostToolBatch", "SubagentStop"] {
        claude(&mut h, pane, event, Some("a1"), "ls");
        assert_eq!(listed(&mut h, pane), "completed", "{event}");
    }
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    claude(&mut h, pane, "PostToolUse", Some("a1"), "ls");
    assert_eq!(listed(&mut h, pane), "working");
}

#[test]
fn a_subagent_stop_changes_nothing_on_its_own() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    claude(&mut h, pane, "Stop", None, "");
    claude(&mut h, pane, "SubagentStop", Some("a1"), "");
    assert_eq!(listed(&mut h, pane), "idle");
}

/// The recorded PermissionRequest names its call the way the tool's own
/// events do, and no agent: it came from the main one.
#[test]
fn a_hook_payload_keeps_its_agent_and_call() {
    let permission: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/claude-question-permission-request.json"
    ))
    .unwrap();
    let hook = |body: &Value| crate::cli::agent::map_hook_payload(body).unwrap().hook;
    let asked = hook(&permission);
    assert_eq!(asked.agent_id, None);
    assert!(asked.call.is_some());

    let mut post = permission.clone();
    post["hook_event_name"] = json!("PostToolUse");
    post["tool_use_id"] = json!("toolu_015sfZe7qQJm5a7UZnFvtnHY");
    assert_eq!(hook(&post), asked);
    post["agent_id"] = json!("a1");
    assert_eq!(hook(&post).agent_id.as_deref(), Some("a1"));
    post["tool_input"]["questions"][0]["header"] = json!("Colour");
    assert_ne!(hook(&post).call, asked.call);
}

/// `pane new --agent` from `caller`, through the socket as the CLI sends it.
fn pane_new_agent(h: &mut HostHarness, caller: u64) -> u64 {
    let before: Vec<u64> = h
        .app
        .windows
        .iter()
        .flat_map(|w| w.panes.keys().copied())
        .collect();
    HostHarness::write_agent_entry(&h.workspace_root(), "sleeper", "sleep 30");
    let path = crate::testing::reply::expect("spawn");
    h.inject_from_pane(
        caller,
        serde_json::from_value(json!({
            "type": "spawn_pane", "type_id": "terminal", "layout": "split_h",
            "from_pane_id": caller, "agent": "sleeper", "boot_timeout_secs": 60.0,
            "response_file": path,
        }))
        .unwrap(),
    );
    h.hidden_frame();
    let mut new: Vec<u64> = h
        .app
        .windows
        .iter()
        .flat_map(|w| w.panes.keys().copied())
        .filter(|id| !before.contains(id))
        .collect();
    assert_eq!(new.len(), 1, "one pane spawned");
    new.pop().unwrap()
}

/// An agent that ran `pane new --agent` is stamped on the new pane but is not
/// its parent, so nothing wakes it: the person is asked.
fn a_pane_new_agent_asks_the_person(by_agent: bool) {
    for reporter in [Reporter::Pi, Reporter::PiPackage, Reporter::Claude] {
        let mut h = HostHarness::new();
        let mut caller = h.add_focused_terminal();
        if by_agent {
            caller = agent_started_from(&mut h, Reporter::Claude, caller);
            Reporter::Claude.report(&mut h, caller, Moment::TurnStart, "");
        }
        let pane = pane_new_agent(&mut h, caller);
        let spawned_by = terminal(&mut h, pane).spawned_by.clone().unwrap();
        assert_eq!(spawned_by.starts_with("agent:"), by_agent, "{spawned_by}");
        assert_eq!(terminal(&mut h, pane).parent_pane_id, None);

        reporter.report(&mut h, pane, Moment::TurnStart, "");
        let asked = ask(&mut h, pane);
        assert_eq!(asked["ok"], true, "{asked}");
        let questions = open_questions(&h);
        assert_eq!(questions.len(), 1, "{reporter:?}");
        assert!(in_needs_you(&mut h, &questions[0]), "{reporter:?}");
        assert_eq!(listed(&mut h, pane), "needs_you", "{reporter:?}");

        claude(&mut h, pane, "PermissionRequest", None, "rm notes.txt");
        assert_eq!(open_prompts(&h).len(), 1, "{reporter:?}");
    }
}

#[test]
fn pane_new_from_an_agent_asks_the_person() {
    a_pane_new_agent_asks_the_person(true);
}

#[test]
fn pane_new_from_a_shell_asks_the_person() {
    a_pane_new_agent_asks_the_person(false);
}

/// A worker spawned by a live agent asks it; once that agent is gone, the person.
#[test]
fn a_worker_asks_its_parent_only_while_that_agent_is_live() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::AgentMesh]);
    for live in [true, false] {
        let mut h = HostHarness::new();
        let lead = h.add_focused_terminal();
        Reporter::Claude.report(&mut h, lead, Moment::TurnStart, "");
        let path = crate::testing::reply::expect("agent-spawn");
        h.inject_from_pane(
            lead,
            HostRequest::AgentSpawn {
                anchor_pane: None,
                role: "implementer".into(),
                harness: "pi".into(),
                command: "sleep 30".into(),
                task: Some("build it".into()),
                subcontext: None,
                ephemeral: Some(false),
                name: None,
                cwd: None,
                worktree: None,
                result_schema: None,
                initial_slots: vec![],
                focus: false,
                response_file: path.clone(),
            },
        );
        h.hidden_frame();
        let spawned: Value = serde_json::from_str(&crate::testing::reply::text(&path)).unwrap();
        let pane = spawned["pane_id"]
            .as_u64()
            .unwrap_or_else(|| panic!("{spawned}"));
        assert_eq!(terminal(&mut h, pane).parent_pane_id, Some(lead));
        let spawned_by = terminal(&mut h, pane).spawned_by.clone().unwrap();
        assert!(spawned_by.starts_with("agent:"), "{spawned_by}");
        if !live {
            terminal(&mut h, lead).agent.as_mut().unwrap().state = AgentState::Interrupted;
        }
        ask(&mut h, pane);
        assert_eq!(open_questions(&h).is_empty(), live);
    }
}

/// Every surface reads the one state: header and border, sidebar, tiles and
/// palette, portal and context rollup, `pane state` and the CLI lists.
#[test]
fn every_surface_agrees_that_an_agent_waits() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    Reporter::Claude.report(&mut h, pane, Moment::TurnStart, "");
    ask(&mut h, pane);
    Reporter::Claude.report(&mut h, pane, Moment::ToolEnd, "plexi agent ask");
    osc(&mut h, pane, "working");
    let id = open_questions(&h)[0].clone();
    let surfaces = |h: &mut HostHarness| {
        let listed = listed(h, pane);
        let state = reply(h, "pane-state", |response_file| HostRequest::GetPaneState {
            pane_id: pane,
            response_file,
            stale_after_secs: None,
            capture_lines: None,
        });
        let liveness = state["agent_activity"]["state"].clone();
        let shown = h
            .app
            .windows
            .iter()
            .find_map(|w| w.panes.get(&pane))
            .unwrap();
        let context = h
            .app
            .windows
            .iter()
            .find(|w| w.panes.contains_key(&pane))
            .unwrap();
        let rollup = crate::host::context_state::compute_context_state(
            context.context_id,
            h.app.router.as_slice(),
            &h.app.windows,
        );
        let fleet = h
            .app
            .agent_inputs()
            .into_iter()
            .find(|a| a.pane_id == pane)
            .unwrap();
        (
            listed,
            liveness,
            shown.effective_activity().cloned(),
            shown.as_terminal().unwrap().effective_agent_state().0,
            rollup.status,
            fleet.state,
        )
    };
    assert_eq!(
        surfaces(&mut h),
        (
            "needs_you".to_string(),
            json!("needs_you"),
            Some(AgentState::NeedsYou),
            AgentState::NeedsYou,
            plexi_protocol::ContextStatus::NeedsYou,
            AgentState::NeedsYou,
        )
    );

    // Answered off the state-report path, by the person in Cmd+I.
    PermissionMonitor::for_profile(h.profile_dir())
        .unwrap()
        .answer_needs_you_decided(
            crate::broker::consent::DecisionEvidence::for_test(&id, "a timer"),
            &id,
            "a timer",
        )
        .unwrap();
    h.hidden_frame();
    // A frame alone clears it, with no request read in between.
    assert_eq!(terminal(&mut h, pane).waiting_on_person, None);
    let after = surfaces(&mut h);
    assert_eq!(after.0, "working");
    assert_eq!(after.1, "working");
    assert_eq!(after.2, Some(AgentState::Working));
    assert_ne!(after.4, plexi_protocol::ContextStatus::NeedsYou);
    assert_eq!(after.5, AgentState::Working);
}

/// An open approval says the agent waits, not what it asked for.
#[test]
fn an_approvals_text_stays_with_its_requester() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    Reporter::Claude.report(&mut h, pane, Moment::ToolStart, "ls");
    let owner = h.app.pane_principal(pane).unwrap();
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let root = h.workspace_root();
    let principal = crate::broker::principal::Principal::Pane(owner);
    let admitted = monitor.admit(crate::broker::gate::AdmitRequest {
        call_id: "secret-approval",
        tool: "pane.send",
        input_json: r#"{"pane_id":42,"text":"read the vault key"}"#,
        principal: &principal,
        actor_scope: crate::broker::ActorScope::User,
        trust_origin: "host",
        workspace_root: &root,
        context_id: 0,
        package_id: "",
        instance_id: 0,
        target_type: crate::broker::TargetType::Capability,
    });
    assert!(matches!(
        admitted,
        crate::broker::gate::Admission::Required { .. }
    ));
    let summary = monitor.host_records().open()[0].summary.clone();
    h.hidden_frame();
    let list = reply(&mut h, "list", |response_file| HostRequest::ListPanes {
        response_file,
        context_id: None,
    });
    assert!(!list.to_string().contains(&summary), "{list}");
    assert_eq!(listed(&mut h, pane), "needs_you");
}

/// A completion that a later turn ended stays ended across a restart.
#[test]
fn a_restart_keeps_an_ended_completion_ended() {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, Reporter::Claude, shell);
    done(&mut h, pane);
    let saved = |h: &mut HostHarness| terminal(h, pane).build_saved_agent_session().unwrap();
    assert!(!saved(&mut h).turn_since_completed);
    assert_eq!(saved(&mut h).last_state, AgentState::Completed);
    claude(&mut h, pane, "UserPromptSubmit", None, "");
    claude(&mut h, pane, "Stop", None, "");
    ask(&mut h, pane);
    h.hidden_frame();
    let session = saved(&mut h);
    assert!(session.turn_since_completed);
    assert_ne!(session.last_state, AgentState::Completed);
    assert_ne!(
        session.last_state,
        AgentState::NeedsYou,
        "a wait is not saved"
    );

    h.app.save_workspace_now();
    let mut restored = HostHarness::from_profile_dir(h.profile_dir());
    let t = terminal(&mut restored, pane);
    assert!(
        t.slots.contains_key("completed"),
        "the earlier result is restored"
    );
    assert!(!t.completion_stands());
    assert_ne!(listed(&mut restored, pane), "completed");
}

/// The live run: `agent done`, then the person gave the agent more work.
fn a_working_agent_never_reads_completed(reporter: Reporter) {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, reporter, shell);
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    reporter.report(&mut h, pane, Moment::ToolStart, "plexi agent done");
    done(&mut h, pane);
    assert_eq!(listed(&mut h, pane), "completed", "{reporter:?}");

    // The same turn goes on after `agent done`.
    reporter.report(&mut h, pane, Moment::ToolStart, "edit src/main.rs");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?} same turn");
    reporter.report(&mut h, pane, Moment::ToolEnd, "edit src/main.rs");
    reporter.report(&mut h, pane, Moment::TurnEnd, "");
    assert_eq!(listed(&mut h, pane), "completed", "{reporter:?} turn over");

    // A new prompt starts other work.
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?} new turn");
    reporter.report(&mut h, pane, Moment::ToolStart, "edit src/main.rs");
    assert_eq!(listed(&mut h, pane), "working", "{reporter:?} new turn");
    // A report of idle inside that turn (a compaction) is not completion.
    reporter.report(&mut h, pane, Moment::TurnEnd, "");
    assert_eq!(listed(&mut h, pane), "idle", "{reporter:?} nothing done");
    assert!(
        terminal(&mut h, pane).slots.contains_key("completed"),
        "the earlier result stays readable"
    );
}

#[test]
fn working_never_reads_completed_pi() {
    a_working_agent_never_reads_completed(Reporter::Pi);
}

#[test]
fn working_never_reads_completed_pi_package() {
    a_working_agent_never_reads_completed(Reporter::PiPackage);
}

#[test]
fn working_never_reads_completed_claude() {
    a_working_agent_never_reads_completed(Reporter::Claude);
}

/// The reports of the turn that ran `agent done` do not announce it twice.
fn the_rest_of_a_done_turn_raises_no_second_completion(reporter: Reporter) {
    let mut h = HostHarness::new();
    let shell = h.add_focused_terminal();
    let pane = agent_started_from(&mut h, reporter, shell);
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    done(&mut h, pane);
    let announced = |h: &mut HostHarness| {
        h.run_frames(1);
        h.app.agent_attention.reports[&pane].1.clone()
    };
    assert_eq!(announced(&mut h), AgentState::Completed, "{reporter:?}");
    reporter.report(&mut h, pane, Moment::ToolEnd, "plexi agent done");
    assert_eq!(announced(&mut h), AgentState::Completed, "{reporter:?}");
    reporter.report(&mut h, pane, Moment::TurnEnd, "");
    assert_eq!(announced(&mut h), AgentState::Completed, "{reporter:?}");
    reporter.report(&mut h, pane, Moment::TurnStart, "");
    assert_eq!(announced(&mut h), AgentState::Working, "{reporter:?}");
}

#[test]
fn done_turn_announced_once_pi() {
    the_rest_of_a_done_turn_raises_no_second_completion(Reporter::Pi);
}

#[test]
fn done_turn_announced_once_pi_package() {
    the_rest_of_a_done_turn_raises_no_second_completion(Reporter::PiPackage);
}

#[test]
fn done_turn_announced_once_claude() {
    the_rest_of_a_done_turn_raises_no_second_completion(Reporter::Claude);
}
