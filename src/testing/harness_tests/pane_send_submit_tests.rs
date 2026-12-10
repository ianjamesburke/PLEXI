use super::*;
use std::time::{Duration, Instant};

/// How long a test will wait for a submit to resolve. Comfortably above the
/// host's own ceiling (settle + two confirm windows) so a failure here means
/// the host never answered, not that the test was impatient.
fn resolve_timeout() -> Duration {
    crate::testing::load_aware_timeout(Duration::from_secs(25))
}

fn last_pty_output_at(h: &HostHarness, pane: PaneId) -> Option<Instant> {
    h.app.windows[0]
        .panes
        .get(&pane)
        .and_then(Pane::as_terminal)
        .and_then(|term| term.last_pty_output_at)
}

fn tail(h: &mut HostHarness, pane: PaneId) -> Vec<String> {
    h.terminal_backend(pane).capture_lines(40)
}

/// Pump frames until the pane stops producing, so a submit's settle window
/// measures the text we typed rather than the shell still printing its
/// prompt. Bails once the pane has produced nothing at all for a while —
/// a shell that never wrote anything is already as settled as it gets.
pub(super) fn settle_terminal(h: &mut HostHarness, pane: PaneId) {
    let started = Instant::now();
    while started.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(10)) {
        h.run_frames(1);
        match last_pty_output_at(h, pane) {
            Some(at) if at.elapsed() >= Duration::from_millis(600) => return,
            None if started.elapsed() >= Duration::from_secs(2) => return,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("pane {pane} never stopped producing PTY output");
}

/// Pump frames until the pane's tail contains `needle`.
fn wait_for_output(h: &mut HostHarness, pane: PaneId, needle: &str) {
    let started = Instant::now();
    while started.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(10)) {
        h.run_frames(1);
        if tail(h, pane).iter().any(|line| line.contains(needle)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "pane {pane} never printed {needle:?}; tail was {:?}",
        tail(h, pane)
    );
}

/// Pump frames until the host writes `path`. Frames are the clock: nothing
/// the host owes is answered outside a pass, so a fixed sleep would only
/// make this slower without making it more reliable. `hidden` runs
/// logic-only passes, the ones an occluded host is limited to.
fn resolve(h: &mut HostHarness, path: &str, hidden: bool) -> serde_json::Value {
    let started = Instant::now();
    let timeout = resolve_timeout();
    while started.elapsed() < timeout {
        if hidden {
            h.run_hidden_frames(1);
        } else {
            h.run_frames(1);
        }
        if crate::testing::reply::answered(path) {
            return crate::testing::reply::json(path);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("submit at {path} was never answered within {timeout:?}");
}

pub(super) fn submit(h: &HostHarness, pane: PaneId, text: &str, response_file: Option<String>) {
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        paste: false,
        pane_id: pane,
        text: text.to_string(),
        submit: true,
        response_file,
        operation_id: None,
    });
}

fn type_only(h: &HostHarness, pane: PaneId, text: &str, response_file: Option<String>) {
    h.inject_ipc(HostRequest::SendToPane {
        generated_operation_id: false,
        paste: false,
        pane_id: pane,
        text: text.to_string(),
        submit: false,
        response_file,
        operation_id: None,
    });
}

/// Start a `cat > /dev/null` consumer without login-shell startup, prompt
/// hooks or completion plugins, with the PTY's own echo on or off. Typing
/// `cat > /dev/null` into a real shell and waiting for its echo plus a
/// quiet interval does not prove the command ran: the PTY echoes queued
/// input while shell startup is still blocked. Late startup output after
/// Enter then legitimately satisfies the host's screen-change confirmation.
fn consumer_terminal(h: &mut HostHarness, dir: &std::path::Path, echo: bool) -> PaneId {
    use std::os::unix::fs::PermissionsExt as _;

    let script = dir.join("consumer.sh");
    let stty = if echo { "echo" } else { "-echo" };
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -e\nstty {stty}\nprintf 'consumer-ready\\n'\nexec cat > /dev/null\n"
        ),
    )
    .expect("write consumer");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make consumer executable");
    let _shell = crate::host::shell::set_test_shell_override(script.to_string_lossy());
    let pane = h.add_focused_terminal();
    // This marker is emitted by the fixture only after stty succeeds; no
    // typed command can echo it before the consumer is ready.
    wait_for_output(h, pane, "consumer-ready");
    settle_terminal(h, pane);
    pane
}

/// The happy path end to end: the command runs, the host confirms it, and
/// exactly one Enter reaches the PTY. The byte-level assertion is the point
/// — a second Enter on a shell pane is a blank command, but on an agent TUI
/// it is a second turn.
#[test]
fn pane_send_submit_confirms_real_shell_command() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    h.terminal_backend(term).enable_input_tap();
    let response = crate::testing::reply::expect("submit-confirm");
    submit(&h, term, "echo submit-proof", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert_eq!(reply["ok"].as_bool(), Some(true), "reply was {reply}");
    assert_eq!(
        reply["retried"].as_bool(),
        Some(false),
        "a shell that submits on the first Enter must not report a retry: {reply}"
    );

    let written = h.terminal_backend(term).take_input_tap();
    assert_eq!(
        written,
        b"echo submit-proof\r",
        "the text must be followed by exactly one Enter, got {:?}",
        String::from_utf8_lossy(&written)
    );
    wait_for_output(&mut h, term, "submit-proof");
}

/// The collapsed-paste heal, bounded. A pane whose tail keeps showing the
/// hint gets exactly one extra Enter — never a second retry, never a loop —
/// and then reports the submission unconfirmed with what it observed.
#[test]
fn pane_send_submit_retries_exactly_once_on_collapsed_paste_hint() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    // Park the hint on screen for good. This is what an agent TUI holding a
    // collapsed paste looks like to the host: the marker never leaves the
    // tail no matter how many enters arrive.
    type_only(&h, term, "echo paste again to expand\n", None);
    wait_for_output(&mut h, term, "paste again to expand");
    settle_terminal(&mut h, term);

    h.terminal_backend(term).enable_input_tap();
    let response = crate::testing::reply::expect("submit-collapsed");
    submit(&h, term, "echo second", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert!(
        reply["ok"].as_bool().is_none(),
        "a tail that never loses the collapsed-paste hint must not confirm: {reply}"
    );
    assert_eq!(
        reply["retried"].as_bool(),
        Some(true),
        "the one retry must be reported: {reply}"
    );
    assert!(
        !reply["input_line"]
            .as_array()
            .expect("unconfirmed reply must carry input_line")
            .is_empty(),
        "the caller needs the observed input line to branch on: {reply}"
    );

    let written = h.terminal_backend(term).take_input_tap();
    let enters = written.iter().filter(|byte| **byte == b'\r').count();
    assert_eq!(
        enters,
        2,
        "the submit plus exactly one retry is two enters, never three; got {:?}",
        String::from_utf8_lossy(&written)
    );
    assert_eq!(written, b"echo second\r\r");
}

/// A pane that shows nothing at all after Enter is the unconfirmed case,
/// and the caller is told what the input line actually held. `stty -echo`
/// plus a foreground `cat` gives a pane that swallows both the text and the
/// Enter without redrawing, which is precisely "typed but not submitted".
#[test]
fn pane_send_submit_unconfirmed_reports_observed_input_line() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let term = consumer_terminal(&mut h, tmp.path(), false);
    // The same read the host confirms against, so the assertion below is
    // about the host's own view rather than a parallel reimplementation.
    let before = h.app.pane_tail(term);

    let response = crate::testing::reply::expect("submit-unconfirmed");
    submit(&h, term, "never-submitted", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert!(
        reply["ok"].as_bool().is_none(),
        "an unchanged tail must not confirm: {reply}"
    );
    assert_eq!(
        reply["retried"].as_bool(),
        Some(false),
        "the retry is scoped to the collapsed-paste hint, which never appeared: {reply}"
    );
    let observed: Vec<String> = reply["input_line"]
        .as_array()
        .expect("unconfirmed reply must carry input_line")
        .iter()
        .map(|line| {
            line.as_str()
                .expect("input_line entries are strings")
                .to_string()
        })
        .collect();
    assert!(
        !observed.is_empty() && before.ends_with(observed.as_slice()),
        "input_line must be the pane's own observed tail; observed={observed:?} tail={before:?}"
    );
}

/// `--submit` is a terminal-pane verb. An view pane has no input line to
/// confirm, so it is refused with a typed error rather than silently
/// degrading to a plain text injection.
#[test]
fn pane_send_submit_rejects_view_pane() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();

    let response = crate::testing::reply::expect("submit-app-pane");
    submit(&h, pane, "hello", Some(response.clone()));
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::json(&response)["error"].as_str(),
        Some(
            format!("pane {pane} is a view pane; --submit only applies to terminal panes").as_str()
        )
    );
    assert!(h.app.pending_submits.is_empty());
}

/// Two submits racing on one input line interleave their enters, so the
/// second is refused before it types anything.
#[test]
fn pane_send_submit_rejects_second_inflight_submit() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    let first = crate::testing::reply::expect("submit-first");
    let second = crate::testing::reply::expect("submit-second");
    // Injected back to back so both drain in one pass, with the first still
    // parked when the second is handled.
    submit(&h, term, "echo first", Some(first));
    submit(&h, term, "echo second", Some(second.clone()));
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::json(&second)["error"].as_str(),
        Some(format!("pane {term} already has a `pane send --submit` in flight").as_str()),
        "a second submit must be refused, not queued"
    );
    assert_eq!(h.app.pending_submits.len(), 1);
}

/// The occluded-host guard. `App::ui` never runs while the window is hidden,
/// so a submit serviced from there would type the text and then never press
/// Enter — the caller blocking until its own timeout with the prompt sitting
/// unsent in the pane.
#[test]
fn pane_send_submit_completes_while_window_hidden() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    let response = crate::testing::reply::expect("submit-hidden");
    submit(&h, term, "echo hidden-proof", Some(response.clone()));

    let reply = resolve(&mut h, &response, true);
    assert_eq!(
        reply["ok"].as_bool(),
        Some(true),
        "submits must settle, submit and confirm on logic-only passes: {reply}"
    );
}

/// The settle window is measured from the moment the text was typed, not
/// only from the pane's last output. A pane that has sat idle is already
/// "quiet" the instant the text lands, so a settle that looks at output
/// age alone presses Enter on the same pass, before the pane has echoed a
/// single typed character. An agent TUI reads text and Enter arriving
/// together as one paste burst and keeps the Enter as a newline: the brief
/// sits in the input box, unsent, while the caller is told it submitted.
#[test]
fn pane_send_submit_never_presses_enter_before_the_quiet_window_since_typing() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    // Leaves the pane quiet for longer than the host's quiet window, which
    // is exactly the state a waiting agent pane is in when it is briefed.
    settle_terminal(&mut h, term);

    h.terminal_backend(term).enable_input_tap();
    let response = crate::testing::reply::expect("submit-settle-since-typed");
    let typed_at = Instant::now();
    submit(&h, term, "echo settle-proof", Some(response.clone()));
    h.run_frames(2);
    let early = h.terminal_backend(term).take_input_tap();
    let elapsed = typed_at.elapsed();
    // The host's quiet window is 350ms. An Enter is only legitimate once
    // that much time has passed since the text was typed; `typed_at` was
    // taken before the host saw the request, so this bound is exact rather
    // than load-sensitive.
    assert!(
        !early.contains(&b'\r') || elapsed >= Duration::from_millis(350),
        "Enter reached the PTY {elapsed:?} after the text was typed, before the pane could \
             have been observed quiet since typing; wrote {:?}",
        String::from_utf8_lossy(&early)
    );

    let reply = resolve(&mut h, &response, false);
    assert_eq!(reply["ok"].as_bool(), Some(true), "reply was {reply}");
    assert_eq!(
        reply["evidence"].as_str(),
        Some("screen_changed"),
        "a shell pane has no agent report; the ack must say what it was confirmed by: {reply}"
    );
    assert!(
        reply["agent_state"].is_null(),
        "a plain shell has no agent state to report: {reply}"
    );
    let mut written = early;
    written.extend(h.terminal_backend(term).take_input_tap());
    assert_eq!(
        written,
        b"echo settle-proof\r",
        "the text must still be followed by exactly one Enter, got {:?}",
        String::from_utf8_lossy(&written)
    );
}

/// The unsubmitted-input negative control. The pane echoes what is typed
/// but shows nothing new when Enter arrives (`cat` discarding its input),
/// so the only screen change in the whole exchange is the echo of the
/// typed text itself. That echo is the text arriving, not the text being
/// accepted, and must never be reported as a confirmed submission.
#[test]
fn pane_send_submit_does_not_confirm_on_the_echo_of_its_own_text() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    let term = consumer_terminal(&mut h, tmp.path(), true);

    let response = crate::testing::reply::expect("submit-echo-only");
    submit(&h, term, "typed-not-accepted", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert!(
        reply["ok"].as_bool().is_none(),
        "the echo of the typed text must not confirm a submission: {reply}"
    );
    assert!(
        reply["input_line"]
            .as_array()
            .expect("unconfirmed reply must carry input_line")
            .iter()
            .any(|line| line
                .as_str()
                .is_some_and(|line| line.contains("typed-not-accepted"))),
        "the caller must be shown the text still sitting where it was typed: {reply}"
    );
}

/// Submitted is not working, and working is not done. When the target is
/// an agent pane the ack carries the agent's own reported state at the
/// moment of confirmation, so a caller can tell "the Enter was accepted"
/// from "the agent has started a turn" without reading the screen.
#[test]
fn pane_send_submit_ack_reports_agent_state_separately_from_submission() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);
    h.app.windows[0]
        .panes
        .get_mut(&term)
        .expect("terminal pane")
        .set_agent(Some(plexi_protocol::PaneAgentState {
            pane_id: term,
            state: plexi_protocol::AgentState::Idle,
            agent: "codex".to_string(),
            detail: None,
            session_id: None,
        }));

    let response = crate::testing::reply::expect("submit-agent-state");
    submit(&h, term, "echo agent-ack-proof", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert_eq!(reply["ok"].as_bool(), Some(true), "reply was {reply}");
    assert_eq!(
        reply["evidence"].as_str(),
        Some("screen_changed"),
        "an agent that never reported a new turn was confirmed by the screen only: {reply}"
    );
    assert_eq!(
        reply["agent_state"].as_str(),
        Some("idle"),
        "the ack must not imply the agent started working: {reply}"
    );
}

/// The default verb is unchanged: no Enter, no waiting, an answer on the
/// same pass.
#[test]
fn pane_send_without_submit_unchanged() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    h.terminal_backend(term).enable_input_tap();
    let response = crate::testing::reply::expect("send-plain");
    type_only(&h, term, "echo plain", Some(response.clone()));
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::json(&response)["ok"].as_bool(),
        Some(true)
    );
    assert!(
        h.app.pending_submits.is_empty(),
        "a plain send must never park a reply"
    );
    assert_eq!(
        h.terminal_backend(term).take_input_tap(),
        b"echo plain",
        "a plain send must type the text and nothing else"
    );
}

/// Regression for stint 0654: `pane command <id> "<cmd>" --enter` used to
/// write `<cmd>\n` as one raw blob with `submit=false`, so it raced the
/// shell's own line-editor/completion machinery — observed live as an
/// ambiguous-prefix alias opening a completion menu (`cm` -> `cm cmp
/// cmpdylib cmuwmtopbm`) instead of running. `--enter` now issues the
/// exact same `SendToPane { submit: true }` request as `pane send
/// --submit`, so the shell only sees Enter once settled, and the outcome
/// is asserted on the pane's rendered tail rather than the write
/// returning `Ok`.
#[test]
fn pane_command_enter_runs_ambiguous_prefix_alias_instead_of_completing() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    settle_terminal(&mut h, term);

    // The exact ambiguous-prefix shape from the live failure: one alias
    // plus several longer names sharing its prefix. Kept as short
    // individual lines — a long setup line wraps across terminal
    // columns, which corrupts the tail-scoping below.
    // Keep the execution marker out of the echoed alias definition so
    // wait_for_output cannot mistake setup text for the alias running.
    type_only(&h, term, "alias cm='echo cm-''ran'\n", None);
    type_only(&h, term, "alias cmp='echo cmp-ran'\n", None);
    type_only(&h, term, "cmpdylib() { :; }\n", None);
    type_only(&h, term, "cmuwmtopbm() { :; }\n", None);
    settle_terminal(&mut h, term);

    let response = crate::testing::reply::expect("pane-command-enter");
    // `pane command <id> "cm" --enter` now maps 1:1 onto this request —
    // see the `PaneCmd::Command` arm in `src/main.rs`.
    submit(&h, term, "cm", Some(response.clone()));

    let reply = resolve(&mut h, &response, false);
    assert_eq!(
        reply["ok"].as_bool(),
        Some(true),
        "the host must confirm the alias was submitted: {reply}"
    );

    wait_for_output(&mut h, term, "cm-ran");
    let observed = tail(&mut h, term);
    // Scope the check to what the shell produced *after* the `cm`
    // invocation echoed back — the setup line above legitimately
    // mentions `cmpdylib`/`cmuwmtopbm` by name and must not trip this.
    // Match the invocation line by its ending rather than a whole-line
    // prompt string: the prompt rendering differs between the local
    // harness (`› cm`) and CI's shell (`host:dir runner$ cm`), and a
    // literal match silently falling back to the full scrollback on a
    // miss is how a broken locator becomes a false failure.
    let anchor = observed
        .iter()
        .rposition(|line| {
            let trimmed = line.trim_end();
            trimmed != "cm-ran" && trimmed.ends_with("cm")
        })
        .unwrap_or_else(|| {
            panic!("could not locate the `cm` invocation line in the pane tail: {observed:?}")
        });
    let after_invocation = &observed[anchor + 1..];
    assert!(
        !after_invocation
            .iter()
            .any(|line| line.contains("cmpdylib") || line.contains("cmuwmtopbm")),
        "the alias must run directly, never open a completion menu listing the ambiguous \
             candidates: {observed:?}"
    );
}

/// Regression for stint 0654's actual defect statement: "`pane command`
/// today always exits 0 whether or not anything ran." The pre-fix
/// `PaneCmd::Command { enter: true }` arm sent exactly this request —
/// `SendToPane { submit: false }` with a manually appended `\n` — which
/// answers `ok: true` the instant the bytes are queued for the PTY, with
/// no signal about what the shell did with them. `--enter` now sends
/// `submit: true` instead, and
/// `pane_send_submit_unconfirmed_reports_observed_input_line` above
/// proves that shape actually catches a swallowed command in this exact
/// scenario.
#[test]
fn pane_command_enter_old_shape_never_detects_a_swallowed_command() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut h = HostHarness::new();
    // A shell state where nothing typed from here on ever reaches the
    // tail — the same setup `pane_send_submit_unconfirmed_reports_observed_input_line`
    // uses to prove the new shape reports this as unconfirmed.
    let term = consumer_terminal(&mut h, tmp.path(), false);

    let response = crate::testing::reply::expect("pane-command-old-shape");
    type_only(&h, term, "never-ran\n", Some(response.clone()));
    h.run_frames(1);

    assert_eq!(
        crate::testing::reply::json(&response)["ok"].as_bool(),
        Some(true),
        "the pre-fix shape (`submit: false` plus a manually appended newline) reports \
             success the instant the write is queued, even though the command was silently \
             swallowed — this blindness is exactly why the reported failure was invisible \
             to the caller"
    );
}
