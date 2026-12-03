//! A launch's checkout is prepared off the logic pass (stint 1960).
//!
//! `wtp add` takes seconds, and the logic pass is what repaints the window
//! and answers every other request. A plan that needs a checkout therefore
//! parks here while a worker prepares it; the logic pass that drains the
//! worker commits the plan through `commit_launch`, which revalidates the
//! caller, authority and destination against the host as it is then, and
//! reclaims or retains the checkout on refusal. The caller is answered from
//! that pass, so a `spawn_pane` or `agent call` sees the same reply it always
//! did, only without the host stalling while it waits.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use super::agent_tools::AgentCallFollowUp;
use super::launch_plan::{LaunchPlan, LaunchRefused};
use super::launch_spec::PaneLaunchSpec;
use super::PlexiApp;
use crate::host::worktree::ManagedWorktree;
use plexi_host_model::model::PaneId;

/// Who hears how a launch ended, once.
pub(crate) enum LaunchReply {
    /// A terminal `spawn_pane`, answered through its spec.
    Terminal(Box<PaneLaunchSpec>),
    /// An `agent call`, whose reply depends on the pane it got.
    AgentCall(AgentCallFollowUp),
    /// A test that reads the result directly.
    #[cfg(test)]
    Capture(std::rc::Rc<std::cell::RefCell<Option<Result<PaneId, LaunchRefused>>>>),
}

/// A plan waiting for the worker preparing its checkout.
pub(crate) struct PendingLaunch {
    plan: LaunchPlan,
    reply: LaunchReply,
    branch: String,
    prepared: Receiver<Result<ManagedWorktree, String>>,
    started: Instant,
}

impl PlexiApp {
    /// Start preparing `plan`'s checkout on a worker and park the plan until
    /// it answers. A worker that cannot start refuses the launch.
    pub(super) fn prepare_launch_checkout(&mut self, plan: LaunchPlan, reply: LaunchReply) {
        let Some((branch, anchor)) = plan
            .checkout()
            .map(|(branch, anchor)| (branch.to_string(), anchor.to_path_buf()))
        else {
            let launched = self.commit_launch(&plan, None);
            self.answer_launch(reply, launched);
            return;
        };
        let (done, prepared) = mpsc::channel();
        let wake = std::sync::Arc::clone(&self.ui_wake);
        #[cfg(test)]
        let hold = probes::take_hold();
        let worker_branch = branch.clone();
        let worker = std::thread::Builder::new()
            .name("plexi-launch-checkout".to_string())
            .spawn(move || {
                #[cfg(test)]
                if let Some(hold) = hold {
                    // A dropped sender releases the hold too.
                    let _ = hold.recv();
                }
                let result = prepare(&anchor, &worker_branch);
                if let Err(mpsc::SendError(Ok(wt))) = done.send(result) {
                    // The host dropped the launch (it is quitting): the
                    // checkout belongs to no pane, so it is disposed of here.
                    let report = crate::host::worktree::reclaim_or_retain_worktree(&wt);
                    log::info!(
                        "launch_plan: checkout '{worker_branch}' prepared after its launch was dropped; {report:?}"
                    );
                }
                wake.wake("launch_checkout");
            });
        let started = Instant::now();
        match worker {
            Ok(_) => {
                log::info!(
                    "launch_plan: preparing checkout '{branch}' off the logic pass in_flight={}",
                    self.pending_launches.len() + 1
                );
                self.pending_launches.push(PendingLaunch {
                    plan,
                    reply,
                    branch,
                    prepared,
                    started,
                });
            }
            Err(error) => {
                log::error!(
                    "launch_plan: could not start the checkout worker for '{branch}': {error}"
                );
                self.answer_launch(
                    reply,
                    Err(LaunchRefused {
                        error: format!("could not start preparing checkout '{branch}': {error}"),
                        worktree: None,
                    }),
                );
            }
        }
    }

    /// Commit every launch whose checkout worker has answered. Called from
    /// `App::logic`.
    pub(crate) fn drain_launch_preparations(&mut self) {
        if self.pending_launches.is_empty() {
            return;
        }
        for pending in std::mem::take(&mut self.pending_launches) {
            let prepared = match pending.prepared.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.pending_launches.push(pending);
                    continue;
                }
                Ok(prepared) => prepared,
                Err(TryRecvError::Disconnected) => {
                    log::error!(
                        "launch_plan: checkout worker for '{}' ended without an answer",
                        pending.branch
                    );
                    Err(format!(
                        "preparing checkout '{}' ended without an answer",
                        pending.branch
                    ))
                }
            };
            let elapsed_ms = pending.started.elapsed().as_millis();
            let launched = match prepared {
                Ok(wt) => {
                    log::info!(
                        "launch_plan: checkout '{}' prepared elapsed_ms={elapsed_ms}",
                        pending.branch
                    );
                    self.commit_launch(&pending.plan, Some(wt))
                }
                Err(error) => {
                    log::info!(
                        "launch_plan: checkout '{}' not prepared elapsed_ms={elapsed_ms}: {error}",
                        pending.branch
                    );
                    Err(LaunchRefused {
                        error,
                        worktree: None,
                    })
                }
            };
            self.answer_launch(pending.reply, launched);
        }
    }

    /// Settle every launch still waiting on its checkout before the host
    /// exits (stint 1960). Waits at most `wait` in all for the workers: a
    /// checkout prepared by then is reclaimed or retained by the rule a
    /// refused commit uses, and one still preparing is left to its worker,
    /// which disposes of it if it finishes before the process ends. Every
    /// waiting caller hears one refusal.
    pub(crate) fn settle_launches_for_exit(&mut self, wait: Duration) {
        if self.pending_launches.is_empty() {
            return;
        }
        log::info!(
            "launch_plan: quit settles {} launch(es) waiting on a checkout, wait_ms={}",
            self.pending_launches.len(),
            wait.as_millis()
        );
        let deadline = Instant::now() + wait;
        for pending in std::mem::take(&mut self.pending_launches) {
            let branch = pending.branch;
            let left = deadline.saturating_duration_since(Instant::now());
            let worktree = match pending.prepared.recv_timeout(left) {
                Ok(Ok(wt)) => {
                    let report = crate::host::worktree::reclaim_or_retain_worktree(&wt);
                    log::info!("launch_plan: quit disposed of checkout '{branch}': {report:?}");
                    Some(report)
                }
                Ok(Err(error)) => {
                    log::info!(
                        "launch_plan: checkout '{branch}' not prepared before quit: {error}"
                    );
                    None
                }
                Err(RecvTimeoutError::Timeout) => {
                    log::warn!(
                        "launch_plan: checkout '{branch}' still preparing at quit after {}ms; its worker disposes of it only if it finishes before the host exits",
                        wait.as_millis()
                    );
                    None
                }
                Err(RecvTimeoutError::Disconnected) => {
                    log::error!(
                        "launch_plan: checkout worker for '{branch}' ended without an answer at quit"
                    );
                    None
                }
            };
            self.answer_launch(
                pending.reply,
                Err(LaunchRefused {
                    error: format!("Plexi quit before the pane for checkout '{branch}' opened"),
                    worktree,
                }),
            );
        }
    }

    pub(super) fn answer_launch(
        &mut self,
        reply: LaunchReply,
        launched: Result<PaneId, LaunchRefused>,
    ) {
        match reply {
            LaunchReply::Terminal(spec) => self.answer_terminal_launch(&spec, launched),
            LaunchReply::AgentCall(follow_up) => self.finish_agent_tool_call(follow_up, launched),
            #[cfg(test)]
            LaunchReply::Capture(slot) => *slot.borrow_mut() = Some(launched),
        }
    }

    /// Apply `plan` and drain until it has committed or refused.
    #[cfg(test)]
    pub(crate) fn apply_launch_and_wait(
        &mut self,
        plan: LaunchPlan,
    ) -> Result<PaneId, LaunchRefused> {
        let slot = std::rc::Rc::default();
        self.apply_launch(plan, LaunchReply::Capture(std::rc::Rc::clone(&slot)));
        let limit = crate::testing::load_aware_timeout(std::time::Duration::from_secs(60));
        let start = Instant::now();
        loop {
            if let Some(launched) = slot.borrow_mut().take() {
                return launched;
            }
            assert!(start.elapsed() < limit, "launch unanswered after {limit:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.drain_launch_preparations();
        }
    }
}

/// The worker's job: create the checkout, logging what failed.
fn prepare(anchor: &std::path::Path, branch: &str) -> Result<ManagedWorktree, String> {
    crate::host::worktree::create_worktree(anchor, branch).inspect_err(|error| {
        log::info!(
            "launch_plan: checkout '{branch}' at '{}' failed: {error}",
            anchor.display()
        );
    })
}

/// Paths only the tests need.
#[cfg(test)]
pub(crate) mod probes {
    use std::cell::RefCell;
    use std::sync::mpsc;

    thread_local! {
        static HOLD: RefCell<Option<mpsc::Receiver<()>>> = const { RefCell::new(None) };
    }

    /// Hold the next checkout this thread starts preparing until the
    /// returned sender sends or drops.
    pub(crate) fn hold_next_preparation() -> mpsc::Sender<()> {
        let (release, hold) = mpsc::channel();
        HOLD.with(|slot| *slot.borrow_mut() = Some(hold));
        release
    }

    pub(super) fn take_hold() -> Option<mpsc::Receiver<()>> {
        HOLD.with(|slot| slot.borrow_mut().take())
    }
}
