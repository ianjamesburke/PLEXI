//! Resumable runner for a saved command's host steps.
//!
//! In-process verbs run on the logic thread. A worker waits for shell and
//! Plexi children so a slow command never holds `App::logic`
//! (stint 1625); the run parks until the worker reports the exit code, which
//! `drain_user_command_runs` picks up in logic. A host verb that answers
//! later (an approval, a confirmation) parks the run the same way until its
//! reply arrives. Steps still run strictly in order and stop at the first
//! failure, exactly as `cli::run_steps_with` does. Every finished run goes
//! through `finish_user_command_run`, the one place a failure is logged and
//! shown.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use super::command_palette::PendingUserCommand;
use crate::app::PlexiApp;
use crate::cli::{ParsedStep, StepRunReport};

/// How a finished step ended: its exit code, why in one sentence when it
/// failed, and what a successful child process printed. Every step returns one;
/// a failure is never discarded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StepExit {
    pub(crate) code: i32,
    pub(crate) reason: Option<String>,
    /// The end of the step's stdout, escaped (`printed_output`); `None` when
    /// it printed nothing but whitespace.
    pub(crate) output: Option<String>,
}

impl StepExit {
    pub(crate) fn ok() -> Self {
        Self {
            code: 0,
            reason: None,
            output: None,
        }
    }

    fn printed(output: Option<String>) -> Self {
        Self {
            output,
            ..Self::ok()
        }
    }

    pub(crate) fn failed(code: i32, reason: impl Into<String>) -> Self {
        debug_assert_ne!(code, 0, "a failed step exits non-zero");
        Self {
            code,
            reason: Some(reason.into()),
            output: None,
        }
    }
}

/// A step that ended in failure, with why.
pub(crate) fn step_failed(code: i32, reason: impl Into<String>) -> HostStepOutcome {
    HostStepOutcome::Exited(StepExit::failed(code, reason))
}

/// What a host step did when the logic thread started it.
pub(crate) enum HostStepOutcome {
    /// The step finished.
    Exited(StepExit),
    /// The step is still running: the run parks until it ends.
    Running(ParkedStep),
    /// The step opened a pane whose `--on-load` steps run next; their result
    /// is this step's exit code.
    Nested {
        steps: Vec<String>,
        pane: Option<u64>,
    },
}

/// A step the run waits on.
pub(crate) enum ParkedStep {
    Process(ProcessStep),
    Reply(ReplyStep),
}

/// A host verb whose answer has not arrived yet.
pub(crate) struct ReplyStep {
    reply: crate::rpc::InProcessReply,
    verb: &'static str,
    /// The `--on-load` steps of a `pane new` step, run once it answers.
    on_load: Vec<String>,
}

impl ReplyStep {
    pub(crate) fn new(
        reply: crate::rpc::InProcessReply,
        verb: &'static str,
        on_load: Vec<String>,
    ) -> Self {
        Self {
            reply,
            verb,
            on_load,
        }
    }

    pub(crate) fn take(&self) -> Option<Vec<u8>> {
        self.reply.take()
    }

    pub(crate) fn verb(&self) -> &'static str {
        self.verb
    }

    pub(crate) fn into_on_load(self) -> Vec<String> {
        self.on_load
    }
}

/// A child process in flight on its worker thread.
pub(crate) struct ProcessStep {
    exit: mpsc::Receiver<StepExit>,
    started: std::time::Instant,
}

pub(crate) enum StepProgram<'a> {
    Shell(&'a str),
    Plexi(&'a [String]),
}

/// Start a helper and wait for it on a worker thread. The
/// step is the user's own command and runs off `App::logic`, so it has no
/// wall-clock limit (`Deadline::HostSession`): a long build or server step
/// runs until it exits. It belongs to the host session instead: it is
/// registered as a pane process group and carries the host's session
/// marker, so quitting the host kills it and everything it started, as it
/// does pane processes. The worker sends the exit code and wakes the host;
/// a launch failure, a kill or a step that could not be stopped is logged
/// and reported as a non-zero exit. The step gets the same channel identity
/// a pane shell has (`PLEXI_CHANNEL`, `PLEXI_CONFIG_DIR`, the pane `PATH`),
/// so a bare `plexi` in it reaches this host's channel. The last
/// `OUTPUT_TAIL` bytes of its stderr name why it failed, and the last
/// `OUTPUT_TAIL` bytes of its stdout are what the finished toast shows.
pub(crate) fn spawn_process_step(
    process: StepProgram<'_>,
    cwd: Option<&Path>,
    pane_id: Option<u64>,
    wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
) -> HostStepOutcome {
    spawn_marked_step(
        process,
        cwd,
        pane_id,
        crate::host::process_cleanup::session_marker(),
        crate::host::process_cleanup::PaneProcessGroup::record,
        wake,
    )
}

/// How much of a child step's stderr (its failure reason) and stdout (what
/// the finished toast shows) is kept.
const OUTPUT_TAIL: usize = 4096;

fn spawn_marked_step(
    process: StepProgram<'_>,
    cwd: Option<&Path>,
    pane_id: Option<u64>,
    marker: &str,
    register: impl FnOnce(u32) -> crate::host::process_cleanup::PaneProcessGroup,
    wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
) -> HostStepOutcome {
    let mut helper = match process {
        StepProgram::Shell(script) => {
            let mut helper = crate::host::env::helper("sh");
            helper.arg("-c").arg(script);
            helper
        }
        StepProgram::Plexi(args) => {
            #[cfg(not(test))]
            let exe = match std::env::current_exe() {
                Ok(path) => path,
                Err(error) => {
                    log::error!("user_command: cannot locate Plexi executable: {error}");
                    return step_failed(1, format!("cannot locate Plexi executable: {error}"));
                }
            };
            // The unit-test binary runs libtest, not the CLI.
            #[cfg(test)]
            let exe = crate::config::config_dir().join("step-cli");
            let mut helper = crate::host::env::helper(exe);
            if let Some(profile) = crate::config::explicit_profile() {
                helper.args(["--profile", profile]);
            }
            helper
                .args(args)
                .env("PLEXI_SOCKET", crate::platform::ipc::endpoint());
            helper
        }
    };
    helper
        .env(crate::host::process_cleanup::SESSION_ENV, marker)
        .env("PLEXI_CONFIG_DIR", crate::config::config_dir())
        // Output size must not fail the step; only the tails are read.
        .stdout(plexi_distribution::bounded::OutputPolicy::Tail { keep: OUTPUT_TAIL })
        .stderr(plexi_distribution::bounded::OutputPolicy::Tail { keep: OUTPUT_TAIL });
    if let Some(channel) = crate::config::build_channel() {
        helper.env("PLEXI_CHANNEL", channel);
    }
    if let Some(path) = crate::host::shell::augmented_pane_path() {
        helper.env("PATH", path);
    }
    if let Some(root) = cwd {
        helper.current_dir(root);
    }
    if let Some(pid) = pane_id {
        helper.env("PLEXI_PANE_ID", pid.to_string());
    }
    let started = match helper.start("user command child step") {
        Ok(started) => started,
        Err(e) => {
            log::error!("user_command: child step failed error={e}");
            return HostStepOutcome::Exited(StepExit::failed(
                1,
                format!("the child step did not start: {e}"),
            ));
        }
    };
    let pid = started.id();
    log::info!("user_command: child step started pid={pid}");
    // Held until the step ends; quit cleanup stops every registered group.
    let registration = register(pid);
    let (tx, exit) = mpsc::channel();
    // A thread that fails to start drops `started`, which stops the step.
    let spawned = std::thread::Builder::new()
        .name("user-command-step".to_string())
        .spawn(move || {
            let waited = started.wait_for(plexi_distribution::bounded::Deadline::HostSession);
            drop(registration);
            let exit = match waited {
                Ok(exited) => {
                    let stderr = String::from_utf8_lossy(&exited.output.stderr);
                    match exited.status.code() {
                        Some(0) => {
                            let output = printed_output(&exited.output.stdout);
                            log::info!(
                                "user_command: child step exited pid={pid} code=0 output_bytes={}",
                                exited.output.stdout.len()
                            );
                            StepExit::printed(output)
                        }
                        Some(code) => {
                            log::info!("user_command: child step exited pid={pid} code={code}");
                            StepExit::failed(code, process_failure_reason(&stderr, code))
                        }
                        None => {
                            #[cfg(unix)]
                            let signal =
                                std::os::unix::process::ExitStatusExt::signal(&exited.status);
                            #[cfg(not(unix))]
                            let signal: Option<i32> = None;
                            log::info!(
                                "user_command: child step killed pid={pid} signal={signal:?}"
                            );
                            StepExit::failed(
                                1,
                                format!(
                                    "the child step was killed by signal {}",
                                    signal.unwrap_or(0)
                                ),
                            )
                        }
                    }
                }
                Err(e) => {
                    log::error!("user_command: child step failed pid={pid} error={e}");
                    StepExit::failed(1, format!("the child step failed: {e}"))
                }
            };
            // The receiver is gone only when the host dropped the run; the
            // exit code then has no reader.
            let _ = tx.send(exit);
            wake.wake("user_command_step");
        });
    match spawned {
        Ok(_) => HostStepOutcome::Running(ParkedStep::Process(ProcessStep {
            exit,
            started: std::time::Instant::now(),
        })),
        Err(e) => {
            log::error!("user_command: could not start child step thread error={e}");
            HostStepOutcome::Exited(StepExit::failed(
                1,
                format!("the child step did not start: {e}"),
            ))
        }
    }
}

/// A failed child step's reason: the last line it wrote to stderr, or its
/// exit code when it wrote nothing.
fn process_failure_reason(stderr: &str, code: i32) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || format!("it exited {code} with no error output"),
            str::to_string,
        )
}

/// What a step printed, safe for a host surface: escape sequences (colour,
/// titles) removed by the terminal's own parser, lossy UTF-8, every other
/// control character but the line break escaped, trailing blank space
/// dropped. `None` when nothing but whitespace was printed.
fn printed_output(stdout: &[u8]) -> Option<String> {
    /// The printed text, with the C0 controls a terminal would execute
    /// kept as characters so `escape_untrusted` escapes them.
    #[derive(Default)]
    struct Plain(String);
    impl vte::Perform for Plain {
        fn print(&mut self, c: char) {
            self.0.push(c);
        }
        fn execute(&mut self, byte: u8) {
            self.0.push(char::from(byte));
        }
    }
    // A full tail was probably cut from longer output, maybe inside an
    // escape sequence the parser would read as text: start at its first
    // complete line when text follows it, else keep the bounded suffix.
    let stdout = match stdout.iter().position(|&byte| byte == b'\n') {
        Some(at)
            if stdout.len() >= OUTPUT_TAIL
                && stdout[at + 1..]
                    .iter()
                    .any(|byte| !byte.is_ascii_whitespace()) =>
        {
            &stdout[at + 1..]
        }
        _ => stdout,
    };
    let mut plain = Plain::default();
    vte::Parser::new().advance(&mut plain, stdout);
    let text = plain.0.replace("\r\n", "\n");
    let text = crate::host::guest_text::escape_untrusted(text.trim_end(), true);
    (!text.trim().is_empty()).then_some(text)
}

/// What happens when a frame's steps all exit 0.
enum AfterFrame {
    Finish,
    /// Run these `on_load` steps for the run's pane as the main steps left it.
    OnLoad(Vec<String>),
    /// The frame belongs to a parent step; its result is that step's code.
    ParentStep,
}

/// One step list being walked in order.
struct StepFrame {
    steps: Vec<String>,
    /// Index of the step in progress, or the next to start.
    next: usize,
    /// Rendered text of the step in progress.
    current: Option<String>,
    /// The pane the frame's steps act for unless a step names another.
    pane: Option<u64>,
    /// The command's main steps: they act for the invoking pane throughout,
    /// as under `plexi run` and `PLEXI_PANE_ID`. Every `on_load` frame
    /// follows the focus its own steps move.
    anchored: bool,
    /// One of this frame's steps, or of a frame nested in it, moved focus.
    moved_focus: bool,
    after: AfterFrame,
}

enum Next {
    Start(String, ParsedStep),
    Finished(StepRunReport),
}

/// Ids of runs started by this host, so two runs of one command stay apart.
static NEXT_RUN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A saved command whose steps are being run by the host.
pub(crate) struct UserCommandRun {
    /// This run's id: its toast's key.
    id: u64,
    command: PendingUserCommand,
    ws_root: Option<PathBuf>,
    frames: Vec<StepFrame>,
    parked: Option<ParkedStep>,
    /// The output of the last step that printed anything.
    last_output: Option<String>,
    /// The pane the run's `on_load` steps act for: the one it was started
    /// on, then wherever a step of its own last moved focus. Carried here,
    /// never read from focus when a step resumes, so a run acts for its own
    /// pane wherever the person moved focus meanwhile.
    pane: Option<u64>,
}

impl UserCommandRun {
    /// Run `steps` against `pane`, then `on_load` against the run's pane
    /// once they all succeed.
    pub(crate) fn new(
        command: PendingUserCommand,
        ws_root: Option<PathBuf>,
        steps: Vec<String>,
        pane: Option<u64>,
        on_load: Vec<String>,
    ) -> Self {
        let after = if on_load.is_empty() {
            AfterFrame::Finish
        } else {
            AfterFrame::OnLoad(on_load)
        };
        Self {
            id: NEXT_RUN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            command,
            ws_root,
            frames: vec![StepFrame {
                steps,
                next: 0,
                current: None,
                pane,
                anchored: true,
                moved_focus: false,
                after,
            }],
            parked: None,
            last_output: None,
            pane,
        }
    }

    /// Record the in-progress step's exit code (if any) and find the next
    /// step to start, or the command's final report.
    fn advance(&mut self, mut exit: Option<StepExit>) -> Next {
        loop {
            let Some(frame) = self.frames.last_mut() else {
                return Next::Finished(crate::cli::completed_steps_report(0));
            };
            if let Some(step) = exit.take() {
                let rendered = frame.current.take().unwrap_or_default();
                if step.code != 0 {
                    let report = crate::cli::failed_step_report(
                        frame.next + 1,
                        frame.steps.len(),
                        rendered,
                        step.code,
                        step.reason,
                    );
                    match self.end_frame(report) {
                        Ok(done) => return Next::Finished(done),
                        Err(parent) => exit = Some(parent),
                    }
                    continue;
                }
                frame.next += 1;
            }
            let total = frame.steps.len();
            if frame.next == total {
                let report = crate::cli::completed_steps_report(total);
                let (finished, moved_focus) = self.frames.pop().map_or((None, false), |frame| {
                    (Some(frame.after), frame.moved_focus)
                });
                match finished {
                    Some(AfterFrame::OnLoad(steps)) => self.frames.push(StepFrame {
                        steps,
                        next: 0,
                        current: None,
                        pane: self.pane,
                        anchored: false,
                        moved_focus: false,
                        after: AfterFrame::Finish,
                    }),
                    Some(AfterFrame::ParentStep) => {
                        // When the nested steps moved focus, an enclosing
                        // `on_load` frame resumes where they left it; main
                        // steps stay anchored.
                        if moved_focus {
                            let pane = self.pane;
                            if let Some(parent) = self.frames.last_mut() {
                                parent.moved_focus = true;
                                if !parent.anchored {
                                    parent.pane = pane;
                                }
                            }
                        }
                        exit = Some(StepExit::ok());
                    }
                    Some(AfterFrame::Finish) | None => return Next::Finished(report),
                }
                continue;
            }
            let (rendered, parsed) = crate::cli::prepare_step(
                &frame.steps[frame.next],
                frame.next + 1,
                total,
                &self.command.args,
            );
            frame.current = Some(rendered.clone());
            return Next::Start(rendered, parsed);
        }
    }

    /// Drop the failed top frame. Returns the command's final report, or
    /// the parent step's failure when the frame was that step's `--on-load`.
    fn end_frame(&mut self, report: StepRunReport) -> Result<StepRunReport, StepExit> {
        match self.frames.pop().map(|frame| frame.after) {
            Some(AfterFrame::ParentStep) => Err(StepExit::failed(
                report.exit_code,
                report
                    .error_message
                    .unwrap_or_else(|| "an on-load step failed".to_string()),
            )),
            // A failed main step skips `on_load`.
            Some(AfterFrame::Finish | AfterFrame::OnLoad(_)) | None => {
                self.frames.clear();
                Ok(report)
            }
        }
    }

    /// A step moved focus to `pane`: the run's `on_load` steps act for it
    /// from now on, and so does the frame it is in unless that frame is the
    /// command's main steps.
    fn act_for(&mut self, pane: Option<u64>) {
        self.pane = pane;
        if let Some(frame) = self.frames.last_mut() {
            frame.moved_focus = true;
            if !frame.anchored {
                frame.pane = pane;
            }
        }
    }

    fn top_pane(&self) -> Option<u64> {
        self.frames.last().and_then(|frame| frame.pane)
    }

    /// The step the run waits on, for its progress toast.
    fn progress(&self) -> crate::ui::command_toast::CommandRunning {
        let (step, command) = self.frames.last().map_or_else(Default::default, |frame| {
            (
                format!("{}/{}", frame.next + 1, frame.steps.len()),
                frame.current.clone().unwrap_or_default(),
            )
        });
        crate::ui::command_toast::CommandRunning {
            run: self.id,
            name: self.command.name.clone(),
            step,
            command,
        }
    }
}

impl PlexiApp {
    /// Start a saved command's steps. Steps up to the first child step run
    /// now; the rest resume from `drain_user_command_runs`.
    pub(crate) fn start_user_command_run(&mut self, run: UserCommandRun) {
        log::info!(
            "user_command: run started name={} run={} steps={} in_flight={}",
            run.command.name,
            run.id,
            run.frames.first().map_or(0, |frame| frame.steps.len()),
            self.user_command_runs.len()
        );
        if let Some(parked) = self.advance_user_command_run(run, None) {
            self.user_command_runs.push(parked);
        }
    }

    /// Every run waiting on a step, for the progress toast.
    pub(crate) fn running_user_commands(&self) -> Vec<crate::ui::command_toast::CommandRunning> {
        self.user_command_runs
            .iter()
            .map(UserCommandRun::progress)
            .collect()
    }

    /// Resume every run whose parked step has ended. Called from `App::logic`.
    pub(crate) fn drain_user_command_runs(&mut self) {
        for mut run in std::mem::take(&mut self.user_command_runs) {
            let outcome = match run.parked.take() {
                Some(ParkedStep::Process(child)) => {
                    let step = match child.exit.try_recv() {
                        Err(mpsc::TryRecvError::Empty) => {
                            run.parked = Some(ParkedStep::Process(child));
                            self.user_command_runs.push(run);
                            continue;
                        }
                        Ok(step) => step,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            log::error!(
                                "user_command: child step worker ended without an exit code name={}",
                                run.command.name
                            );
                            StepExit::failed(1, "the child step ended without an exit code")
                        }
                    };
                    log::info!(
                        "user_command: child step exited name={} code={} elapsed_ms={}",
                        run.command.name,
                        step.code,
                        child.started.elapsed().as_millis()
                    );
                    HostStepOutcome::Exited(step)
                }
                Some(ParkedStep::Reply(reply)) => match reply.take() {
                    None => {
                        run.parked = Some(ParkedStep::Reply(reply));
                        self.user_command_runs.push(run);
                        continue;
                    }
                    Some(answer) => {
                        log::info!(
                            "user_command: host answered name={} verb={}",
                            run.command.name,
                            reply.verb()
                        );
                        let (outcome, named) =
                            self.reply_step_outcome(&run.command, reply, &answer);
                        // The answer arrives passes after the step was sent
                        // (an agent's boot, a checkout), so focus now is not
                        // the step's alone: follow only the pane the answer
                        // names, when it holds focus.
                        if named.is_some() && named == self.focused_pane_id() {
                            run.act_for(named);
                        }
                        outcome
                    }
                },
                // A parked run always waits on a step; finish it as failed.
                None => step_failed(1, "the run stopped without a step to wait on"),
            };
            if let Some(parked) = self.advance_user_command_run(run, Some(outcome)) {
                self.user_command_runs.push(parked);
            }
        }
    }

    /// Apply `outcome` (the step in progress), then run steps until one parks
    /// (returns the run) or the command finishes (returns `None`).
    fn advance_user_command_run(
        &mut self,
        mut run: UserCommandRun,
        mut outcome: Option<HostStepOutcome>,
    ) -> Option<UserCommandRun> {
        loop {
            let exit = match outcome.take() {
                None => None,
                Some(HostStepOutcome::Exited(step)) => {
                    if step.output.is_some() {
                        run.last_output.clone_from(&step.output);
                    }
                    Some(step)
                }
                Some(HostStepOutcome::Running(parked)) => {
                    run.parked = Some(parked);
                    let progress = run.progress();
                    log::info!(
                        "user_command: progress toast running name={:?} step={}",
                        progress.name,
                        progress.step
                    );
                    self.ctx.request_repaint();
                    return Some(run);
                }
                Some(HostStepOutcome::Nested { steps, pane }) => {
                    run.frames.push(StepFrame {
                        steps,
                        next: 0,
                        current: None,
                        pane,
                        anchored: false,
                        moved_focus: false,
                        after: AfterFrame::ParentStep,
                    });
                    None
                }
            };
            let (rendered, parsed) = match run.advance(exit) {
                Next::Start(rendered, parsed) => (rendered, parsed),
                Next::Finished(report) => {
                    self.finish_user_command_run(
                        run.id,
                        &run.command.name,
                        &report,
                        run.last_output,
                    );
                    self.mark_workspace_dirty();
                    return None;
                }
            };
            // A host step changes focus inside this pass, before it returns.
            // When the step moved focus, the run follows to wherever it
            // landed, whatever the step was; anyone else's focus changes,
            // made between passes, are never sampled.
            let focus_before = self.focused_pane_id();
            outcome = Some(self.execute_host_step(
                &run.command,
                &rendered,
                &parsed,
                run.ws_root.as_deref(),
                run.top_pane(),
            ));
            let focus_after = self.focused_pane_id();
            if focus_after != focus_before {
                log::info!(
                    "user_command: step moved focus name={} run={} pane={focus_after:?}",
                    run.command.name,
                    run.id
                );
                run.act_for(focus_after);
            }
        }
    }

    /// The one sink for a finished palette-launched run, and the only place
    /// its toast ends: a success raises the finished toast; a failure, at
    /// any step, writes one `error` record and raises one failure toast and
    /// one attention entry, whatever the command. `output` is what the last
    /// step that printed anything printed; a success shows it.
    pub(crate) fn finish_user_command_run(
        &mut self,
        run: u64,
        name: &str,
        report: &StepRunReport,
        output: Option<String>,
    ) {
        if report.exit_code == 0 {
            log::info!(
                "user_command: run finished name={name} exit=0 completed={}/{} output_chars={}",
                report.completed_steps,
                report.total_steps,
                output.as_deref().map_or(0, |text| text.chars().count())
            );
            self.command_toasts
                .record_finished(crate::ui::command_toast::CommandFinished {
                    run,
                    name: name.to_string(),
                    summary: crate::ui::text::format_count_plural(
                        report.total_steps,
                        "step",
                        "steps",
                    ),
                    output,
                });
            self.ctx.request_repaint();
            return;
        }
        let step = report
            .failed_step_index
            .map_or_else(|| "?".to_string(), |index| index.to_string());
        let rendered = report.failed_step.as_deref().unwrap_or("");
        let reason = report
            .reason
            .as_deref()
            .unwrap_or("the step gave no reason");
        log::error!(
            "user_command: run failed name={name:?} step={step}/{} rendered={rendered:?} exit={} reason={reason:?}",
            report.total_steps,
            report.exit_code
        );
        let failure = crate::ui::command_toast::CommandFailure {
            run,
            name: name.to_string(),
            step: format!("{step}/{}", report.total_steps),
            command: rendered.to_string(),
            exit: report.exit_code,
            reason: reason.to_string(),
        };
        self.notify_command_refused(name, &format!("Step {} failed: {reason}", failure.step));
        self.command_toasts.record_failure(failure);
        self.ctx.request_repaint();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host::process_cleanup::PaneProcessGroup;
    use std::time::{Duration, Instant};

    fn recv(outcome: HostStepOutcome, within: Duration) -> Option<i32> {
        let HostStepOutcome::Running(ParkedStep::Process(step)) = outcome else {
            panic!("the shell step did not start");
        };
        step.exit.recv_timeout(within).ok().map(|exit| exit.code)
    }

    fn wake() -> std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> {
        std::sync::Arc::new(crate::app::ui_mailbox::RecordingWake::new())
    }

    /// Stint 1626: host quit cleanup finds a running shell step by the host's
    /// session marker and kills it with what it started; the step then
    /// reports failure instead of running on after the host.
    #[test]
    fn host_quit_cleanup_kills_a_running_shell_step() {
        let dir = tempfile::tempdir().unwrap();
        let (step_pid, sleeper) = (dir.path().join("step"), dir.path().join("sleeper"));
        let marker = uuid::Uuid::new_v4().to_string();
        let script = format!(
            "echo $$ > '{}'; sleep 600 & echo $! > '{}'; wait",
            step_pid.display(),
            sleeper.display()
        );
        let outcome = spawn_marked_step(
            StepProgram::Shell(&script),
            None,
            None,
            &marker,
            |pid| PaneProcessGroup::record_for(pid, &marker),
            wake(),
        );
        let read_pid = |path: &Path| -> i32 {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(path) {
                    if let Ok(pid) = text.trim().parse() {
                        return pid;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "{} never written",
                    path.display()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let (step_pid, sleeper) = (read_pid(&step_pid), read_pid(&sleeper));
        crate::host::process_cleanup::stop_pane_processes_for_marker(
            &marker,
            Duration::from_millis(200),
        );
        let code = recv(outcome, Duration::from_secs(10));
        // SAFETY: kill(pid, 0) only probes; SIGKILL cleans up test processes.
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
        let gone_by = Instant::now() + Duration::from_secs(3);
        while (alive(step_pid) || alive(sleeper)) && Instant::now() < gone_by {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survivors: Vec<i32> = [step_pid, sleeper]
            .into_iter()
            .filter(|&p| alive(p))
            .collect();
        for &pid in &survivors {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(survivors.is_empty(), "outlived host quit: {survivors:?}");
        assert!(matches!(code, Some(c) if c != 0), "step reported {code:?}");
    }

    /// Stint 1973: what a step printed is untrusted text: a terminal escape,
    /// a bell or a carriage return reaches no host surface raw, and the
    /// toast row's last line holds no control character at all. Colour and
    /// other escape sequences are removed, so coloured output reads as its
    /// plain text.
    #[test]
    fn printed_output_escapes_control_characters_and_drops_blank_output() {
        let output = printed_output(b"\x1b[31mred\x1b[0m\r\nlast\x07 line\x1b]0;title\x07\r\n\n")
            .expect("printed");
        assert_eq!(output, "red\nlast\\u{7} line");
        let finished = crate::ui::command_toast::CommandFinished {
            run: 1,
            name: "c".into(),
            summary: "1 step".into(),
            output: Some(output),
        };
        let line = finished.last_line().expect("a last line");
        assert_eq!(line, "last\\u{7} line");
        assert!(!line
            .chars()
            .any(crate::host::guest_text::is_unsafe_to_print));
        assert_eq!(printed_output(b" \n\t\n"), None);
        // A tail cut inside a long title starts at its first complete line.
        let mut cut = b"title text cut mid-OSC\x07\n".to_vec();
        cut.resize(OUTPUT_TAIL - 5, b'x');
        cut.extend_from_slice(b"\ndone");
        let shown = printed_output(&cut).expect("printed");
        assert!(!shown.contains("title"), "{shown:?}");
        assert!(shown.ends_with("\ndone"));
        assert_eq!(printed_output(b""), None);
    }

    /// Review 3 of PR 3495: one line longer than the kept tail, with no
    /// newline or only a trailing one, still shows its bounded suffix.
    #[test]
    fn printed_output_keeps_a_single_long_line_cut_to_the_tail() {
        let line = vec![b'y'; OUTPUT_TAIL];
        assert_eq!(
            printed_output(&line).map(|text| text.len()),
            Some(OUTPUT_TAIL)
        );
        let mut ended = vec![b'y'; OUTPUT_TAIL - 1];
        ended.push(b'\n');
        assert_eq!(
            printed_output(&ended).map(|text| text.len()),
            Some(OUTPUT_TAIL - 1)
        );
    }

    /// A step's exit code, its working directory and pane id reach the run.
    #[test]
    fn a_shell_step_reports_its_exit_code_in_its_cwd() {
        let marker = uuid::Uuid::new_v4().to_string();
        let dir = tempfile::tempdir().unwrap();
        let script = "test \"$PLEXI_PANE_ID\" = 7 && test -f here && exit 3";
        std::fs::write(dir.path().join("here"), "").unwrap();
        let outcome = spawn_marked_step(
            StepProgram::Shell(script),
            Some(dir.path()),
            Some(7),
            &marker,
            |pid| PaneProcessGroup::record_for(pid, &marker),
            wake(),
        );
        assert_eq!(recv(outcome, Duration::from_secs(10)), Some(3));
    }
}
