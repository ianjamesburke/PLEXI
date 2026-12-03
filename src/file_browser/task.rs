//! The Explorer's one worker primitive: previews, folder listings and file
//! operations all run on a thread it starts and are applied when host logic
//! drains it (`View::service_external`), never on the UI thread.

use crate::app::ui_mailbox::UiWake;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

/// One in-flight job of one kind. The latest request wins: a request made
/// while a job runs waits for it, and that job's answer is then dropped as
/// stale. Callers that must never drop an answer (file operations) refuse a
/// new request until the running one is drained.
pub(super) struct BackgroundTask<R, T> {
    /// Names the worker thread and the wake source.
    name: &'static str,
    run: fn(R) -> Result<T, String>,
    requested: Option<R>,
    loading: Option<Receiver<Result<T, String>>>,
    /// Kept from the first drain, so a request made outside host logic (a
    /// key, a click) starts its worker at once instead of on the next pass.
    wake: Option<Arc<dyn UiWake>>,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
    /// In tests: requests wait unstarted, to show the state before an answer.
    #[cfg(test)]
    pub(super) held: bool,
}

impl<R: Send + 'static, T: Send + 'static> BackgroundTask<R, T> {
    pub(super) fn new(name: &'static str, run: fn(R) -> Result<T, String>) -> Self {
        Self {
            name,
            run,
            requested: None,
            loading: None,
            wake: None,
            #[cfg(test)]
            worker: None,
            #[cfg(test)]
            held: false,
        }
    }

    /// Ask for `request` to run. Starts at once when nothing is running and
    /// the task has been drained before; otherwise the next drain starts it.
    pub(super) fn request(&mut self, request: R) {
        self.requested = Some(request);
        if self.loading.is_none() {
            if let Some(wake) = self.wake.clone() {
                self.start(&wake);
            }
        }
    }

    /// Drain: the finished job's answer, unless a newer request replaced it
    /// (that request then starts). `None` while the job still runs.
    pub(super) fn service(&mut self, wake: &Arc<dyn UiWake>) -> Option<Result<T, String>> {
        if self.wake.is_none() {
            self.wake = Some(Arc::clone(wake));
        }
        if let Some(loading) = &self.loading {
            let result = match loading.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    let message =
                        format!("The Explorer {} worker exited without an answer", self.name);
                    log::warn!("file_browser: {message}");
                    Err(message)
                }
            };
            self.loading = None;
            if self.requested.is_none() {
                return Some(result);
            }
            log::debug!("file_browser: dropped a stale {} answer", self.name);
        }
        self.start(wake);
        None
    }

    /// Start the requested job. A thread that cannot start answers with the
    /// error, drained like any other answer.
    fn start(&mut self, wake: &Arc<dyn UiWake>) {
        #[cfg(test)]
        if self.held {
            return;
        }
        let Some(request) = self.requested.take() else {
            return;
        };
        let (done, loading) = mpsc::channel();
        let wake = Arc::clone(wake);
        let (name, run) = (self.name, self.run);
        let worker = std::thread::Builder::new()
            .name(format!("plexi-explorer-{name}"))
            .spawn(move || {
                // `run` logs its own failures, with the inputs that failed.
                let result = run(request);
                if done.send(result).is_ok() {
                    wake.wake(name);
                } else {
                    log::info!("file_browser: {name} finished after its Explorer closed");
                }
            });
        match worker {
            Ok(_handle) => {
                #[cfg(test)]
                {
                    self.worker = Some(_handle);
                }
                self.loading = Some(loading);
            }
            Err(error) => {
                log::warn!("file_browser: could not start the {name} worker: {error}");
                let (failed, answer) = mpsc::channel();
                // The receiver is held just below, so this send cannot fail.
                let _ = failed.send(Err(format!("Could not start the {name} worker: {error}")));
                self.loading = Some(answer);
            }
        }
    }

    /// Block until the running job has answered (it stays undrained), so a
    /// test drains deterministically. False when nothing runs.
    #[cfg(test)]
    pub(super) fn wait(&mut self) -> bool {
        let Some(loading) = self.loading.take() else {
            return false;
        };
        let timeout = crate::testing::load_aware_timeout(std::time::Duration::from_secs(20));
        let result = loading
            .recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("the {} worker did not answer: {error}", self.name));
        let (done, loading) = mpsc::channel();
        done.send(result).expect("requeue the answer");
        self.loading = Some(loading);
        true
    }

    /// Nothing requested and nothing running.
    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        self.requested.is_none() && self.loading.is_none()
    }

    /// The thread of the job started last.
    #[cfg(test)]
    pub(super) fn take_worker_for_test(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.worker.take()
    }
}
