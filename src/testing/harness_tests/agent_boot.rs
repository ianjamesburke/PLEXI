use super::*;
use plexi_protocol::{AgentState, HostRequest};

/// Spawn a terminal with `--agent` semantics and return its response file.
fn spawn_agent_pane(
    h: &mut HostHarness,
    dir: &std::path::Path,
    agent_cmd: &str,
    boot_timeout_secs: Option<f64>,
) -> String {
    HostHarness::write_agent_entry(dir, "agent", agent_cmd);
    let response = crate::testing::reply::expect("agent-spawn");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "terminal".to_string(),
        layout: Some("split_h".to_string()),
        args: vec![],
        from_pane_id: None,
        request_id: None,
        response_file: Some(response.clone()),
        ephemeral: false,
        cwd: Some(dir.to_string_lossy().into_owned()),
        no_focus: false,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: Some("agent".to_string()),
        agent: Some("agent".to_string()),
        boot_timeout_secs,
        worktree: None,
        result_schema: None,
    });
    response
}

/// The id of the terminal the spawn just created. The spawn response is
/// deliberately withheld, so tests cannot read the id back from it.
fn spawned_terminal(h: &HostHarness) -> u64 {
    h.app
        .windows
        .iter()
        .flat_map(|win| win.panes.iter())
        .find(|(_, pane)| pane.as_terminal().is_some())
        .map(|(id, _)| *id)
        .expect("spawn must have created a terminal pane")
}

fn report_agent(h: &mut HostHarness, pane_id: u64, state: AgentState) {
    h.inject_ipc(HostRequest::SetAgentState {
        pane_id,
        state,
        agent: "claude-code".to_string(),
        detail: None,
        session_id: None,
        event: None,
        blocked_reason: None,
        hook: None,
    });
}

fn ask_from_pane(h: &mut HostHarness, pane_id: u64) -> serde_json::Value {
    let response_file = crate::testing::reply::expect("agent-ask");
    h.inject_from_pane(
        pane_id,
        HostRequest::AgentAsk {
            pane_id,
            question: "Which branch?".into(),
            response_file: response_file.clone(),
        },
    );
    h.hidden_frame();
    crate::testing::reply::json(&response_file)
}

#[test]
fn agent_ask_accepts_host_launched_alias_before_any_state_report() {
    let mut h = HostHarness::new();
    let root = h.workspace_root();
    h.add_test_pane();
    let _response = spawn_agent_pane(&mut h, &root, "sleep 30", None);
    h.hidden_frame();
    let pane_id = spawned_terminal(&h);

    let reply = ask_from_pane(&mut h, pane_id);
    assert_eq!(reply["ok"], true, "{reply}");
}

#[test]
#[ignore = "requires-pty"]
fn agent_ask_accepts_host_observed_harnesses() {
    for (program, harness) in [("claude", "claude-code"), ("codex", "codex"), ("pi", "pi")] {
        let mut h = HostHarness::new();
        let pane_id = h.add_focused_terminal();
        let executable = h.workspace_root().join(program);
        std::fs::copy("/bin/sleep", &executable).unwrap();
        let command = crate::host::shell::shell_quote(&executable.to_string_lossy());
        write_to_terminal(&mut h, pane_id, &format!("{command} 30\n"));
        tick_until(&mut h, pane_id, harness, |t| {
            t.observed_agent
                .as_ref()
                .is_some_and(|a| a.agent == harness)
        });

        let reply = ask_from_pane(&mut h, pane_id);
        assert_eq!(reply["ok"], true, "{harness}: {reply}");
    }
}

/// The core contract: a pane id on stdout means "ready for a brief". The
/// host must therefore withhold the spawn reply through every state that
/// is not the agent reporting itself idle.
#[test]
fn agent_spawn_defers_reply_until_agent_reports_idle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let response = spawn_agent_pane(&mut h, tmp.path(), "true", Some(120.0));
    h.run_frames(1);
    assert!(
        !crate::testing::reply::answered(&response),
        "the spawn must not answer before the agent has booted"
    );

    let pane_id = spawned_terminal(&h);
    report_agent(&mut h, pane_id, AgentState::Working);
    h.run_frames(1);
    assert!(
        !crate::testing::reply::answered(&response),
        "a working report is not a boot signal"
    );

    report_agent(&mut h, pane_id, AgentState::Idle);
    h.run_frames(1);
    assert_eq!(
        crate::testing::reply::json(&response)["pane_id"].as_u64(),
        Some(pane_id),
        "the idle report must release the spawn reply with the real pane id"
    );
}

/// The report arrives over IPC, which `App::logic` drains — so an occluded
/// host, which never runs `App::ui`, must still complete the boot.
#[test]
fn agent_spawn_completes_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let response = spawn_agent_pane(&mut h, tmp.path(), "true", Some(120.0));
    h.run_hidden_frames(1);
    let pane_id = spawned_terminal(&h);

    report_agent(&mut h, pane_id, AgentState::Idle);
    h.run_hidden_frames(1);

    assert_eq!(
        crate::testing::reply::json(&response)["pane_id"].as_u64(),
        Some(pane_id),
        "agent boots must be registered and completed from App::logic"
    );
}

/// A boot timeout leaves a live pane behind, so the reply has to name it:
/// the caller's only way to clean up is the id it never got on stdout.
#[test]
fn agent_spawn_boot_timeout_reports_pane_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let response = spawn_agent_pane(&mut h, tmp.path(), "sleep 30", Some(0.05));
    h.run_hidden_frames(1);
    let pane_id = spawned_terminal(&h);

    for _ in 0..40 {
        if crate::testing::reply::answered(&response) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_hidden_frames(1);
    }

    let reply = crate::testing::reply::json(&response);
    assert_eq!(reply["ok"].as_bool(), Some(false));
    assert_eq!(reply["timeout"].as_bool(), Some(true));
    assert_eq!(reply["pane_id"].as_u64(), Some(pane_id));
    assert!(
        reply["error"].as_str().expect("error").contains("sleep 30"),
        "the reason must name what failed to boot: {reply}"
    );
}

/// A pane that closes can never report, so waiting out the full boot
/// window would strand the caller for nothing.
#[test]
fn agent_spawn_errors_when_pane_closes_before_boot() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    // A long boot window: only the close, not the deadline, can end this.
    let response = spawn_agent_pane(&mut h, tmp.path(), "sleep 30", Some(600.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    h.inject_ipc(HostRequest::ClosePane {
        pane_id,
        response_file: None,
    });
    h.run_frames(1);

    let reply = crate::testing::reply::json(&response);
    assert_eq!(reply["ok"].as_bool(), Some(false));
    assert_eq!(
        reply["timeout"].as_bool(),
        Some(false),
        "a vanished pane is not a timeout — the caller has nothing to close"
    );
    assert_eq!(reply["pane_id"].as_u64(), Some(pane_id));
    assert!(
        reply["error"].as_str().expect("error").contains("closed"),
        "unexpected error: {reply}"
    );
}

/// The alias reaches the pane's shell as typed input, which is what makes
/// the agent start at all. Proven through the PTY, not through host state.
#[test]
fn agent_spawn_types_the_alias_into_the_pane() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let _response = spawn_agent_pane(&mut h, tmp.path(), "echo plexi-boot-marker", Some(600.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    let mut captured = String::new();
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.run_frames(1);
        let capture = crate::testing::reply::expect("agent-capture");
        h.inject_ipc(HostRequest::CapturePane {
            pane_id,
            lines: 50,
            response_file: capture.clone(),
            full_output: false,
            from_cursor: None,
        });
        h.run_frames(1);
        captured = crate::testing::reply::json(&capture).to_string();
        if captured.contains("plexi-boot-marker") {
            break;
        }
    }
    assert!(
        captured.contains("plexi-boot-marker"),
        "the alias must be written to the new pane's PTY; captured: {captured}"
    );
}

/// An agent is a terminal affordance. Asking for one on a view pane is a
/// caller mistake and must fail loudly rather than spawn a silent plugin.
#[test]
fn agent_spawn_rejected_for_non_terminal_target() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);

    let response = crate::testing::reply::expect("agent-app-spawn");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "text-editor".to_string(),
        layout: Some("split_h".to_string()),
        args: vec![],
        from_pane_id: None,
        request_id: None,
        response_file: Some(response.clone()),
        ephemeral: false,
        cwd: Some(tmp.path().to_string_lossy().into_owned()),
        no_focus: false,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: None,
        agent: Some("deep".to_string()),
        boot_timeout_secs: None,
        worktree: None,
        result_schema: None,
    });
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::json(&response)["error"].as_str(),
        Some("agent is only supported for terminal spawns")
    );
}

/// Send `pane new --agent <entry>` the way the CLI does.
fn spawn_entry(h: &mut HostHarness, dir: &std::path::Path, entry: &str) -> String {
    let response = crate::testing::reply::expect("agent-entry-spawn");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "terminal".to_string(),
        layout: Some("split_h".to_string()),
        args: vec![],
        from_pane_id: None,
        request_id: None,
        response_file: Some(response.clone()),
        ephemeral: false,
        cwd: Some(dir.to_string_lossy().into_owned()),
        no_focus: false,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: None,
        agent: Some(entry.to_string()),
        boot_timeout_secs: Some(600.0),
        worktree: None,
        result_schema: None,
    });
    h.run_frames(2);
    response
}

/// Stint 2124: `pane new --agent` and the Assistant read one
/// `[agents.<name>]` table. A Pi entry launches `pi` on its target, a
/// command entry its command, no name means `default`, and an unknown
/// name is refused naming the entries.
#[test]
fn agent_entries_resolve_the_same_for_pane_new_and_the_assistant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    let config = crate::config::workspace_config_path(tmp.path());
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"vendor/quick\"\nthinking = \"low\"\n\n\
             [agents.deep]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"vendor/deep\"\nthinking = \"high\"\n\n\
             [agents.sleeper]\ncommand = \"sleep 30\"\n",
    )
    .unwrap();
    let typed = |h: &HostHarness| -> Vec<String> {
        h.app
            .pending_agent_boots
            .iter()
            .map(|boot| boot.agent_cmd.clone())
            .collect()
    };

    // A bare `--agent` sends "default" (cli::args); the Assistant with no
    // `/model` and no persona entry runs `default` too.
    let profile = tempfile::tempdir().expect("profile");
    let assistant =
        crate::assistant::AssistantView::new_pi(tmp.path().to_path_buf(), profile.path(), 1);
    let target = assistant.session_pi_target().expect("default Pi entry");
    assert_eq!(target.model, "vendor/quick");
    spawn_entry(&mut h, tmp.path(), "default");
    assert_eq!(
        typed(&h),
        ["pi --provider openrouter --model vendor/quick --thinking low"]
    );

    spawn_entry(&mut h, tmp.path(), "deep");
    spawn_entry(&mut h, tmp.path(), "sleeper");
    assert_eq!(
        typed(&h)[1..],
        [
            "pi --provider openrouter --model vendor/deep --thinking high".to_string(),
            "sleep 30".to_string()
        ]
    );

    let refused = spawn_entry(&mut h, tmp.path(), "c-large");
    let error = crate::testing::reply::json(&refused)["error"]
        .as_str()
        .expect("refused")
        .to_string();
    assert!(error.contains("no [agents.c-large] entry"), "{error}");
    assert!(
        error.contains(
            "configured entries: deep, default, sleeper. Add this to it:\n[agents.c-large]\n"
        ),
        "{error}"
    );
    assert_eq!(typed(&h).len(), 3, "a refused entry launches nothing");
}

// -- host-observed boot detection ---------------------------------------
//
// Codex v0.145.0 defers its `session_start` hook until the first user
// prompt submission, so a freshly booted Codex never self-reports. The
// shared detector therefore also recognizes a known agent binary in the
// PTY foreground and derives idle from the output settle. These tests
// reproduce the real Homebrew distribution shape — a payload binary
// reached through a `codex` symlink — because macOS names a process
// exec'd through a symlink after the RESOLVED target, and a fake that
// guarantees the name match cannot catch identity bugs (PR #2510 round 2).

/// A quiescent stand-in for a booted agent TUI sitting at its prompt,
/// shaped like the Homebrew cask: `codex` is a symlink to a payload
/// binary named `codex-aarch64-apple-darwin` (a copy of `sleep`), and the
/// pane execs the symlink path.
fn fake_idle_codex(dir: &std::path::Path) -> String {
    let payload = dir.join("codex-aarch64-apple-darwin");
    std::fs::copy("/bin/sleep", &payload).expect("copy sleep");
    let link = dir.join("codex");
    std::os::unix::fs::symlink(&payload, &link).expect("symlink codex");
    format!("{} 60", link.display())
}

fn persistent_agent_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "plexi-{label}-{}-{:x}",
        std::process::id(),
        crate::platform::clock::now_nanos() & 0xffff_ffff
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn interpreter_script_alias(dir: &std::path::Path, alias: &str) -> String {
    let script = dir.join("cli.py");
    std::fs::write(
        &script,
        "#!/usr/bin/env python3\nimport time\ntime.sleep(60)\n",
    )
    .expect("write script");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    let link = dir.join(alias);
    std::os::unix::fs::symlink(&script, &link).expect("symlink");
    link.to_string_lossy().into_owned()
}

fn unmapped_interpreter_agent(dir: &std::path::Path) -> String {
    let worker = dir.join("worker.py");
    std::fs::write(&worker, "import time\ntime.sleep(60)\n").expect("write worker");
    let launcher = dir.join("pi");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec /usr/bin/env python3 '{}'\n",
            worker.display()
        ),
    )
    .expect("write launcher");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&launcher).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&launcher, perms).unwrap();
    launcher.to_string_lossy().into_owned()
}

fn pane_info(h: &mut HostHarness, pane_id: u64) -> serde_json::Value {
    let response = crate::testing::reply::expect("agent-info");
    h.inject_ipc(HostRequest::GetPaneInfo {
        pane_id,
        response_file: response.clone(),
    });
    h.run_frames(1);
    crate::testing::reply::json(&response)
}

/// Pump visible or hidden frames until the response file exists, waiting
/// generously — the observed path needs real seconds: shell boot, the
/// typed command, a full settle window, and a 1 Hz detector tick.
fn pump_until_response(h: &mut HostHarness, response: &str, hidden: bool) {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
    while !crate::testing::reply::answered(response) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if hidden {
            h.run_hidden_frames(1);
        } else {
            h.run_frames(1);
        }
    }
}

/// The tester's exact failure: a booted Codex never fires a hook, so the
/// spawn must complete from the host-observed detector alone.
#[test]
#[ignore = "requires-pty"]
fn pane_lifecycle_hook_silent_boot_publishes_while_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();
    let cmd = fake_idle_codex(tmp.path());
    let response = spawn_agent_pane(&mut h, tmp.path(), &cmd, Some(120.0));
    h.hidden_frame();
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, true);
    assert_eq!(crate::testing::reply::json(&response)["pane_id"], pane_id);
    h.run_hidden_frames(2);
    let timeline = crate::host::plugin_timeline::global();
    let timeline = timeline.lock().unwrap();
    let facts: Vec<_> = timeline
        .events()
        .iter()
        .filter(|event| event.plugin_id == "plexi.host.panes" && event.pane_id == pane_id)
        .map(|event| event.payload.as_ref().unwrap())
        .collect();
    let boot: Vec<_> = facts
        .iter()
        .filter(|event| event["kind"] == "agent_booted")
        .collect();
    assert_eq!(
        boot.len(),
        1,
        "observation and waiter must not double-publish readiness"
    );
    assert_eq!(boot[0]["provenance"]["source"], "host_observation");
    assert!(boot[0]["provenance"]["raw_event"].is_null());
    assert!(facts.iter().any(|event| event["kind"] == "agent_idle"));
}

#[test]
fn agent_spawn_completes_from_observed_codex_boot() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let cmd = fake_idle_codex(tmp.path());
    let response = spawn_agent_pane(&mut h, tmp.path(), &cmd, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    pump_until_response(&mut h, &response, false);
    assert_eq!(
        crate::testing::reply::json(&response)["pane_id"].as_u64(),
        Some(pane_id),
        "a settled foreground agent binary must complete the boot without any hook report"
    );

    // The same detector feeds `pane list`/`pane state`: the pane must
    // report the observed agent, not `agent: null`.
    let info = pane_info(&mut h, pane_id);
    assert_eq!(
        info["agent"]["agent"].as_str(),
        Some("codex"),
        "observed identity must surface on the pane info: {info}"
    );
    assert_eq!(
        info["agent"]["state"].as_str(),
        Some("idle"),
        "a settled agent must read idle: {info}"
    );
}

#[test]
fn agent_spawn_completes_from_interpreter_script_identity() {
    let dir = persistent_agent_dir("interpreter-agent");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();

    let command = interpreter_script_alias(&dir, "pi");
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    pump_until_response(&mut h, &response, false);
    let reply = crate::testing::reply::json(&response);
    assert_eq!(
        reply["pane_id"].as_u64(),
        Some(pane_id),
        "interpreter script argv must feed the shared detector: {reply}"
    );
    let info = pane_info(&mut h, pane_id);
    assert_eq!(info["agent"]["agent"].as_str(), Some("pi"));
    assert_eq!(info["agent"]["state"].as_str(), Some("idle"));
}

/// A fake `pi` that boots, then repaints its status line every `period`
/// seconds, like a TUI on a timer. `changing` makes each repaint differ;
/// `report_idle` first tells the terminal "idle" over OSC 7501, as pi does.
fn repainting_pi(dir: &std::path::Path, changing: bool, period: f64, report_idle: bool) -> String {
    let script = dir.join("cli.py");
    let osc = if report_idle {
        "sys.stdout.write('\\x1b]7501;state=idle:app=pi\\x1b\\\\')\n"
    } else {
        ""
    };
    let line = if changing {
        "'\\r[pi] ready  tick %d' % i"
    } else {
        "'\\r[pi] ready  model: test'"
    };
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/env python3\nimport sys, time\n{osc}\
                 sys.stdout.write('pi banner\\r\\n')\nsys.stdout.flush()\n\
                 for i in range(300):\n    sys.stdout.write({line})\n    \
                 sys.stdout.flush()\n    time.sleep({period})\n"
        ),
    )
    .expect("write script");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    let link = dir.join("pi");
    std::os::unix::fs::symlink(&script, &link).expect("symlink");
    link.to_string_lossy().into_owned()
}

fn terminal_ref(h: &HostHarness, pane_id: u64) -> &crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter()
        .find_map(|win| win.panes.get(&pane_id))
        .and_then(|pane| pane.as_terminal())
        .expect("terminal pane")
}

/// Pump frames until `repaints` more PTY outputs have been drained.
fn pump_repaints(h: &mut HostHarness, pane_id: u64, repaints: usize) {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
    let mut seen = 0;
    let mut last = terminal_ref(h, pane_id).last_pty_output_at;
    while seen < repaints {
        assert!(
            std::time::Instant::now() < deadline,
            "only {seen} of {repaints} repaints arrived"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.run_frames(1);
        let now = terminal_ref(h, pane_id).last_pty_output_at;
        if now != last {
            seen += 1;
            last = now;
        }
    }
}

/// Lifecycle summaries for one pane of this harness. The timeline is
/// process-global and parallel harnesses reuse pane ids, so the filter
/// also pins this harness's own context id (unique per harness).
fn lifecycle_kinds(h: &HostHarness, pane_id: u64) -> Vec<String> {
    let context_id = h
        .app
        .windows
        .iter()
        .find(|win| win.panes.contains_key(&pane_id))
        .map(|win| win.context_id)
        .expect("pane's window");
    let timeline = crate::host::plugin_timeline::global();
    let timeline = timeline.lock().unwrap();
    timeline
        .events()
        .iter()
        .filter(|event| {
            event.pane_id == pane_id
                && event.owner_context_id == context_id
                && event.event == crate::host::pane_lifecycle::STREAM
        })
        .map(|event| event.summary.clone())
        .collect()
}

/// An idle agent that rewrites the same status line on a timer is not
/// working: identical repaints must not count as agent activity.
#[test]
fn identical_status_line_repaints_keep_an_idle_agent_idle() {
    let dir = persistent_agent_dir("repaint-same");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = repainting_pi(&dir, false, 0.2, false);
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, false);
    assert!(
        crate::testing::reply::answered(&response),
        "an idle agent repainting the same status line never settled to Idle"
    );
    pump_repaints(&mut h, pane_id, 2);
    let settled = terminal_ref(&h, pane_id).last_agent_activity_at;
    pump_repaints(&mut h, pane_id, 6);
    let t = terminal_ref(&h, pane_id);
    assert_eq!(
        t.last_agent_activity_at, settled,
        "six identical repaints must not count as agent activity"
    );
    let observed = t.observed_agent.as_ref().map(|a| a.state.clone());
    assert_eq!(observed, Some(AgentState::Idle));
}

/// The repaint check must not hide real work: changing text is activity.
/// A guard, not a red test: it passes with or without the fix.
#[test]
fn changing_status_line_still_counts_as_activity() {
    let dir = persistent_agent_dir("repaint-changing");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = repainting_pi(&dir, true, 0.2, false);
    let _response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_repaints(&mut h, pane_id, 3);
    let before = terminal_ref(&h, pane_id).last_agent_activity_at;
    pump_repaints(&mut h, pane_id, 2);
    let after = terminal_ref(&h, pane_id).last_agent_activity_at;
    assert!(
        after > before,
        "changing output must advance agent activity"
    );
}

/// When the agent reports its own state (OSC 7501), the host's guess is
/// not what the pane shows: a guessed flip must not publish a lifecycle
/// event or mark the workspace for saving.
#[test]
fn observed_flip_under_a_reported_state_publishes_nothing() {
    let dir = persistent_agent_dir("repaint-7501");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = repainting_pi(&dir, true, 3.0, true);
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, false);
    assert!(
        crate::testing::reply::answered(&response),
        "spawn never completed"
    );
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
    while terminal_ref(&h, pane_id).reported_7501.is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "no OSC 7501 report arrived"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.run_frames(1);
    }
    let wait_observed = |h: &mut HostHarness, state: AgentState| {
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
        while terminal_ref(h, pane_id)
            .observed_agent
            .as_ref()
            .is_none_or(|a| a.state != state)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "observed never reached {state:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.run_frames(1);
        }
    };
    wait_observed(&mut h, AgentState::Idle);
    let events_before = lifecycle_kinds(&h, pane_id);
    h.app.workspace_dirty = false;
    wait_observed(&mut h, AgentState::Working);
    assert_eq!(
        terminal_ref(&h, pane_id).effective_agent_state().0,
        AgentState::Idle,
        "the reported idle outranks the host's guess"
    );
    assert_eq!(
        lifecycle_kinds(&h, pane_id),
        events_before,
        "a guessed flip the pane does not show must not publish a lifecycle event"
    );
    assert!(
        !h.app.workspace_dirty,
        "a guessed flip the pane does not show must not mark the workspace dirty"
    );
}

/// A fake `pi` that reports Working over OSC 7501, then clears its report
/// and sits silent: the host's own (Idle) observation is what remains.
fn reporting_then_clearing_pi(dir: &std::path::Path) -> String {
    let script = dir.join("cli.py");
    std::fs::write(
        &script,
        "#!/usr/bin/env python3\nimport sys, time\n\
             sys.stdout.write('\\x1b]7501;state=working:app=pi\\x1b\\\\pi banner\\r\\n')\n\
             sys.stdout.flush()\ntime.sleep(3)\n\
             sys.stdout.write('\\x1b]7501;state=clear\\x1b\\\\')\nsys.stdout.flush()\n\
             time.sleep(60)\n",
    )
    .expect("write script");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    let link = dir.join("pi");
    std::os::unix::fs::symlink(&script, &link).expect("symlink");
    link.to_string_lossy().into_owned()
}

/// When a 7501 report clears, the state the pane shows falls back to the
/// host's observation, and subscribers must hear that, not keep the old
/// reported state until the observation next changes.
#[test]
fn cleared_report_publishes_the_state_now_shown() {
    let dir = persistent_agent_dir("report-clear");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = reporting_then_clearing_pi(&dir);
    let _response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    let wait = |h: &mut HostHarness, what: &str, done: &dyn Fn(&HostHarness) -> bool| {
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
        while !done(h) {
            assert!(std::time::Instant::now() < deadline, "never saw {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.run_frames(1);
        }
    };
    wait(&mut h, "the Working report", &|h| {
        terminal_ref(h, pane_id)
            .reported_7501
            .as_ref()
            .is_some_and(|a| a.state == AgentState::Working)
    });
    wait(&mut h, "the report clear", &|h| {
        terminal_ref(h, pane_id).reported_7501.is_none()
    });
    assert_eq!(
        terminal_ref(&h, pane_id).effective_agent_state().0,
        AgentState::Idle,
        "with the report gone the pane shows the host's Idle observation"
    );
    assert_eq!(
        lifecycle_kinds(&h, pane_id).last().map(String::as_str),
        Some(format!("pane {pane_id}: agent_idle").as_str()),
        "the clear must publish the state now shown: {:?}",
        lifecycle_kinds(&h, pane_id)
    );
}

fn pi_state(pane_id: u64, state: AgentState) -> plexi_protocol::PaneAgentState {
    plexi_protocol::PaneAgentState {
        pane_id,
        state,
        agent: "pi".to_string(),
        detail: None,
        session_id: None,
    }
}

/// Run exactly one detector tick and return the lifecycle kinds it added.
fn one_tick(h: &mut HostHarness, pane_id: u64) -> Vec<String> {
    let before = lifecycle_kinds(h, pane_id).len();
    h.app.last_notify_poll = std::time::Instant::now() - std::time::Duration::from_secs(2);
    h.run_frames(1);
    h.app.last_notify_poll = std::time::Instant::now();
    lifecycle_kinds(h, pane_id)[before..].to_vec()
}

fn terminal_mut(h: &mut HostHarness, pane_id: u64) -> &mut crate::host::pane::TerminalPane {
    h.app
        .windows
        .iter_mut()
        .find_map(|win| win.panes.get_mut(&pane_id))
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal pane")
}

/// A report that clears in the same tick the observation changes is one
/// change to what the pane shows: one event, with the new state.
#[test]
fn report_clear_and_observed_change_in_one_tick_publish_once() {
    let dir = persistent_agent_dir("clear-and-change");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = interpreter_script_alias(&dir, "pi");
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, false);
    h.app.last_notify_poll = std::time::Instant::now();
    let t = terminal_mut(&mut h, pane_id);
    t.set_observed_agent(Some(pi_state(pane_id, AgentState::Working)));
    t.set_reported_7501(Some(pi_state(pane_id, AgentState::Working)));
    t.last_agent_activity_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
    let added = one_tick(&mut h, pane_id);
    let states: Vec<&String> = added
        .iter()
        .filter(|kind| kind.ends_with("agent_idle") || kind.ends_with("agent_working"))
        .collect();
    assert_eq!(
        states,
        [&format!("pane {pane_id}: agent_idle")],
        "one tick, one change shown: {added:?}"
    );
}

/// A report that clears in the same tick its agent leaves must not
/// publish the agent's stale state, least of all a boot.
#[test]
fn report_clear_and_agent_exit_in_one_tick_publish_no_idle_or_boot() {
    let mut h = HostHarness::new();
    let pane_id = h.add_focused_terminal();
    h.app.last_notify_poll = std::time::Instant::now();
    let t = terminal_mut(&mut h, pane_id);
    t.set_observed_agent(Some(pi_state(pane_id, AgentState::Idle)));
    t.set_reported_7501(Some(pi_state(pane_id, AgentState::Working)));
    let added = one_tick(&mut h, pane_id);
    assert!(
        !added
            .iter()
            .any(|kind| kind.ends_with("agent_idle") || kind.ends_with("agent_booted")),
        "the departed agent's stale state was published: {added:?}"
    );
}

#[test]
fn agent_spawn_fails_fast_for_unmapped_interpreter_script() {
    let dir = persistent_agent_dir("interpreter-unsupported");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();

    let command = unmapped_interpreter_agent(&dir);
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    pump_until_response(&mut h, &response, false);
    let reply = crate::testing::reply::json(&response);
    assert_eq!(reply["ok"].as_bool(), Some(false));
    assert_eq!(reply["timeout"].as_bool(), Some(false));
    assert_eq!(reply["unsupported_interpreter"].as_bool(), Some(true));
    assert_eq!(reply["pane_id"].as_u64(), Some(pane_id));
    assert!(
        reply["error"].as_str().expect("error").contains(&command),
        "fail-fast reason must name requested agent command: {reply}"
    );
}

/// The observed path lives in `App::logic` end to end (activity tick,
/// boot service) — an occluded host must still complete the boot.
#[test]
fn agent_spawn_observed_boot_completes_while_window_hidden() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let cmd = fake_idle_codex(tmp.path());
    let response = spawn_agent_pane(&mut h, tmp.path(), &cmd, Some(120.0));
    h.run_hidden_frames(1);
    let pane_id = spawned_terminal(&h);

    pump_until_response(&mut h, &response, true);
    assert_eq!(
        crate::testing::reply::json(&response)["pane_id"].as_u64(),
        Some(pane_id),
        "the observed boot path must not depend on App::ui running"
    );
}

/// A foreground agent that is still streaming output is booting or busy,
/// never idle — the settle window is what separates the two. A fake codex
/// that redraws continuously must ride out the whole boot window.
#[test]
fn agent_spawn_streaming_agent_is_not_reported_idle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let fake = tmp.path().join("codex");
    // Any shell that takes `-c` will do, and the point is the name on
    // disk, not the interpreter. `/bin/sh` is the one path present on
    // both macOS and Linux — `/bin/zsh` does not exist on a stock
    // Debian, which is why this copy, not the assertion, was the
    // failure there.
    std::fs::copy("/bin/sh", &fake).expect("copy /bin/sh");
    let cmd = format!(
        "{} -c 'while :; do echo streaming-banner; sleep 0.05; done'",
        fake.display()
    );
    let response = spawn_agent_pane(&mut h, tmp.path(), &cmd, Some(4.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);

    pump_until_response(&mut h, &response, false);
    let reply = crate::testing::reply::json(&response);
    assert_eq!(
        reply["timeout"].as_bool(),
        Some(true),
        "a continuously streaming agent must never satisfy the boot predicate: {reply}"
    );

    h.inject_ipc(HostRequest::ClosePane {
        pane_id,
        response_file: None,
    });
    h.run_frames(1);
}

/// Hook Working is authoritative even while the observed process settles.
#[test]
fn hook_report_overrides_observed_agent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    h.app.set_context_root(tmp.path().to_path_buf(), None);
    h.add_test_pane();

    let cmd = fake_idle_codex(tmp.path());
    let response = spawn_agent_pane(&mut h, tmp.path(), &cmd, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, false);

    report_agent(&mut h, pane_id, AgentState::Working);
    h.run_frames(1);
    let info = pane_info(&mut h, pane_id);
    assert_eq!(info["agent"]["agent"].as_str(), Some("claude-code"));
    assert_eq!(info["agent"]["state"].as_str(), Some("working"));

    // Ride past the next detector ticks: the settled fake codex is still
    // in the foreground, but a hook Working must not flap to observed idle.
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.run_frames(1);
    }
    let info = pane_info(&mut h, pane_id);
    assert_eq!(
        info["agent"]["agent"].as_str(),
        Some("claude-code"),
        "a hook report must permanently supersede the observed agent: {info}"
    );
    assert_eq!(info["agent"]["state"].as_str(), Some("working"));
}

#[test]
fn stale_hook_idle_yields_to_observed_working_and_settles_back() {
    let dir = persistent_agent_dir("stale-hook");
    let mut h = HostHarness::new();
    h.app.set_context_root(dir.clone(), None);
    h.add_test_pane();
    let command = fake_idle_codex(&dir);
    let response = spawn_agent_pane(&mut h, &dir, &command, Some(120.0));
    h.run_frames(1);
    let pane_id = spawned_terminal(&h);
    pump_until_response(&mut h, &response, false);

    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal");
    terminal.agent = Some(plexi_protocol::PaneAgentState {
        pane_id,
        state: AgentState::Idle,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    });
    terminal.agent_reported_at =
        Some(std::time::Instant::now() - crate::host::pane::HOOK_AGENT_FRESHNESS);
    terminal.observed_agent = Some(plexi_protocol::PaneAgentState {
        pane_id,
        state: AgentState::Working,
        agent: "codex".to_string(),
        detail: None,
        session_id: None,
    });

    let info = pane_info(&mut h, pane_id);
    assert_eq!(info["agent"]["state"].as_str(), Some("working"));

    h.app.windows[0]
        .panes
        .get_mut(&pane_id)
        .and_then(|pane| pane.as_terminal_mut())
        .expect("terminal")
        .observed_agent
        .as_mut()
        .expect("observed")
        .state = AgentState::Idle;
    let info = pane_info(&mut h, pane_id);
    assert_eq!(info["agent"]["state"].as_str(), Some("idle"));
}
