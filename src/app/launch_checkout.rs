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

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

use super::agent_tools::AgentCallFollowUp;
use super::launch_plan::{LaunchPlan, LaunchRefused};
use super::launch_spec::PaneLaunchSpec;
use super::PlexiApp;
use crate::host::worktree::ManagedWorktree;
use plexi_host_model::model::PaneId;

/// Who hears how a launch ended, once.
pub(crate) enum LaunchReply {
    /// A terminal `spawn_pane`, answered through its spec and resolved
    /// `--agent` launch.
    Terminal(
        Box<PaneLaunchSpec>,
        Option<crate::app::launch_spec::AgentBootSpec>,
    ),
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
    /// The directory the checkout is prepared from, for the quit record.
    anchor: std::path::PathBuf,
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
        let (hold, finished) = (probes::take_hold(), probes::take_finished());
        let worker_branch = branch.clone();
        let worker_anchor = anchor.clone();
        let worker = std::thread::Builder::new()
            .name("plexi-launch-checkout".to_string())
            .spawn(move || {
                #[cfg(test)]
                if let Some(hold) = hold {
                    // A dropped sender releases the hold too.
                    let _ = hold.recv();
                }
                let result = prepare(&worker_anchor, &worker_branch);
                #[cfg(test)]
                let observed = finished.map(|watch| (watch, result.clone()));
                if let Err(mpsc::SendError(Ok(wt))) = done.send(result) {
                    // The host dropped the launch because it is quitting.
                    // Quit never deletes: the checkout stays on disk.
                    log::info!(
                        "launch_plan: checkout '{worker_branch}' prepared after its launch was dropped; retained at {}",
                        wt.path.display()
                    );
                }
                wake.wake("launch_checkout");
                #[cfg(test)]
                if let Some((watch, result)) = observed {
                    let _ = watch.send(result);
                }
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
                    anchor,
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
    /// exits (stint 1960): each waiting caller hears one refusal now. Quit
    /// stays bounded and never deletes, so this never waits on a worker and
    /// never reclaims: a checkout already prepared, or still being prepared,
    /// stays on disk as the person's own git checkout, with one record
    /// naming its branch and where it is.
    pub(crate) fn settle_launches_for_exit(&mut self) {
        for pending in std::mem::take(&mut self.pending_launches) {
            let branch = pending.branch;
            let worktree = match pending.prepared.try_recv() {
                Ok(Ok(wt)) => {
                    log::info!(
                        "launch_plan: quit retains checkout '{branch}' at {}",
                        wt.path.display()
                    );
                    Some(crate::host::worktree::WorktreeCloseReport {
                        action: "retained".to_string(),
                        branch: branch.clone(),
                        path: wt.path,
                        reason: Some("Plexi quit before its pane opened".to_string()),
                    })
                }
                Ok(Err(error)) => {
                    log::info!(
                        "launch_plan: checkout '{branch}' not prepared before quit: {error}"
                    );
                    None
                }
                Err(TryRecvError::Empty) => {
                    log::info!(
                        "launch_plan: quit retains checkout '{branch}' still being prepared from {}",
                        pending.anchor.display()
                    );
                    None
                }
                Err(TryRecvError::Disconnected) => {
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
            LaunchReply::Terminal(spec, agent) => {
                self.answer_terminal_launch(&spec, agent.as_ref(), launched)
            }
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

    use super::ManagedWorktree;

    thread_local! {
        static HOLD: RefCell<Option<mpsc::Receiver<()>>> = const { RefCell::new(None) };
        static FINISHED: RefCell<Option<mpsc::Sender<Result<ManagedWorktree, String>>>> =
            const { RefCell::new(None) };
    }

    /// Receive the next checkout worker's result after it answers the host
    /// or retains the checkout on quit. Only watches workers started on this thread.
    pub(crate) fn watch_next_preparation() -> mpsc::Receiver<Result<ManagedWorktree, String>> {
        let (finished, watch) = mpsc::channel();
        FINISHED.with(|slot| *slot.borrow_mut() = Some(finished));
        watch
    }

    pub(super) fn take_finished() -> Option<mpsc::Sender<Result<ManagedWorktree, String>>> {
        FINISHED.with(|slot| slot.borrow_mut().take())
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
