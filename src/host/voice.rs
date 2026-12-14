//! One system voice per host. Only the worker owns the child. The host thread
//! enqueues bounded plain text or invalidates tickets, including pending turns.
use super::wasm_python::VoiceAdmission;
use crate::release::{feature_enabled, ReleaseFeature};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

#[cfg(test)]
mod probe;
#[cfg(test)]
pub(crate) use probe::probe;
#[cfg(test)]
mod tests;

const MAX_BYTES: usize = 8192;
const MAX_PENDING: usize = 8;
const POLL: Duration = Duration::from_millis(25);

pub(crate) fn enabled() -> bool {
    feature_enabled(ReleaseFeature::VoiceSpeak)
}

pub(crate) fn valid_text(text: &str) -> bool {
    text.len() <= MAX_BYTES && !text.trim().is_empty()
}

// Every runtime has a fresh owner, even when a pane id is reused. No owner
// identifiers cross the guest or command socket boundary.
#[derive(Default)]
pub(crate) struct Owner(Arc<AtomicU64>);

impl Owner {
    pub(crate) fn ticket(&self) -> Ticket {
        let service = service();
        Ticket {
            owner: self.0.clone(),
            generation: self.0.load(Ordering::Acquire),
            epoch: service.epoch.load(Ordering::Acquire),
            assistant_epoch: service.assistant_epoch.load(Ordering::Acquire),
        }
    }

    pub(crate) fn stop(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
        if Arc::strong_count(&self.0) > 1 {
            service()
                .state()
                .queue
                .retain(|job| !Arc::ptr_eq(&job.ticket.owner, &self.0));
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Issued before a wait, consumed at most once by the matching completion.
pub(crate) struct Ticket {
    owner: Arc<AtomicU64>,
    generation: u64,
    epoch: u64,
    assistant_epoch: u64,
}

impl Ticket {
    fn live(&self, service: &Service) -> bool {
        self.owner.load(Ordering::Acquire) == self.generation
            && service.epoch.load(Ordering::Acquire) == self.epoch
    }

    fn live_for(&self, service: &Service, permit: Option<&VoiceAdmission>) -> bool {
        self.live(service)
            && (permit.is_some()
                || self.assistant_epoch == service.assistant_epoch.load(Ordering::Acquire))
    }

    pub(crate) fn current(&self) -> bool {
        self.live(&service()) && enabled()
    }

    pub(crate) fn assistant(self, text: &str) -> Result<(), &'static str> {
        if !feature_enabled(ReleaseFeature::Assistant) {
            return Err("assistant disabled");
        }
        self.submit(text, None)
    }

    pub(crate) fn plugin(self, text: &str, permit: VoiceAdmission) -> Result<(), &'static str> {
        if permit.capability() != crate::app::permissions::Capability::VoiceSpeak.as_str() {
            return Err("wrong capability");
        }
        self.submit(text, Some(permit))
    }

    fn submit(self, text: &str, permit: Option<VoiceAdmission>) -> Result<(), &'static str> {
        if !valid_text(text) {
            return Err("invalid length");
        }
        if !self.current() {
            return Err("cancelled");
        }
        let service = service();
        let mut state = service.state();
        if state.shutdown || !self.live_for(&service, permit.as_ref()) {
            return Err("stopped");
        }
        if state.queue.len() >= MAX_PENDING {
            return Err("queue full");
        }
        if !state.running {
            let worker = service.clone();
            std::thread::Builder::new()
                .name("voice-speak".into())
                .spawn(move || worker.run())
                .map_err(|error| {
                    log::error!("voice_speak: worker launch failed: {error}");
                    "worker unavailable"
                })?;
            state.running = true;
        }
        log::info!(
            "voice_speak: queued source={} bytes={}",
            if permit.is_some() {
                "plugin"
            } else {
                "assistant"
            },
            text.len()
        );
        state.queue.push_back(Job {
            ticket: self,
            text: text.into(),
            permit,
        });
        Ok(())
    }
}

struct Job {
    ticket: Ticket,
    text: String,
    permit: Option<VoiceAdmission>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    running: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Service {
    epoch: AtomicU64,
    assistant_epoch: AtomicU64,
    state: Mutex<State>,
    idle: Condvar,
    #[cfg(test)]
    recording: probe::Recording,
}

#[cfg(not(test))]
fn service() -> Arc<Service> {
    static HOST: std::sync::OnceLock<Arc<Service>> = std::sync::OnceLock::new();
    HOST.get_or_init(Arc::default).clone()
}

#[cfg(test)]
fn service() -> Arc<Service> {
    thread_local! {
        static HARNESS: Arc<Service> = Arc::default();
    }
    HARNESS.with(Arc::clone)
}

/// Invalidate even turns still waiting on tools. Plugin jobs hold an
/// independent broker admission and keep their place in the queue.
pub(crate) fn stop_assistant() {
    let service = service();
    let mut state = service.state();
    service.assistant_epoch.fetch_add(1, Ordering::AcqRel);
    state.queue.retain(|job| job.permit.is_some());
    log::info!("voice_speak: stopped Assistant speech");
}

pub(crate) fn stop_all() {
    let service = service();
    let mut state = service.state();
    service.epoch.fetch_add(1, Ordering::AcqRel);
    state.queue.clear();
    log::info!("voice_speak: stop all");
}

/// Called only at final teardown, before the host's _exit skips destructors.
pub(crate) fn shutdown() {
    let service = service();
    service.state().shutdown = true;
    stop_all();
    let (_state, timeout) = service
        .idle
        .wait_timeout_while(service.state(), Duration::from_secs(1), |state| {
            state.running
        })
        .unwrap_or_else(|error| error.into_inner());
    if timeout.timed_out() {
        log::error!("voice_speak: worker did not stop before exit deadline");
    }
}

impl Service {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self) {
        loop {
            let job = {
                let mut state = self.state();
                let Some(job) = state.queue.pop_front() else {
                    state.running = false;
                    self.idle.notify_all();
                    return;
                };
                job
            };
            let plain: String = job
                .text
                .chars()
                .map(|ch| match ch {
                    // Strip speech synthesizer commands and markup before splitting.
                    '[' | ']' | '<' | '>' => ' ',
                    c if c.is_control() && c != '\n' => ' ',
                    c => c,
                })
                .collect();
            for sentence in plain.unicode_sentences() {
                if !self.play(&job, sentence.trim()) {
                    break;
                }
            }
        }
    }

    fn play(&self, job: &Job, sentence: &str) -> bool {
        // A revocation can invalidate queued work while another job is
        // speaking. Discard it before starting another helper.
        if job.guard(self).is_err() {
            return false;
        }
        #[cfg(not(test))]
        let mut output = match SystemVoice::open() {
            Ok(output) => output,
            Err(error) => {
                log::error!("voice_speak: could not start system voice: {error}");
                return false;
            }
        };
        #[cfg(test)]
        let output = &self.recording;
        // Start the helper with no content, then commit the exact grant at
        // the transfer. Never hold the broker lock while awaiting playback.
        let sent = {
            let Ok(_guard) = job.guard(self) else {
                output.stop();
                return false;
            };
            output.write(sentence)
        };
        if let Err(error) = sent {
            log::warn!("voice_speak: input failed: {error}");
            output.stop();
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if job.guard(self).is_err() || Instant::now() >= deadline {
                log::info!("voice_speak: playback cancelled, expired or revoked");
                output.stop();
                return false;
            }
            match output.done() {
                Ok(true) => return true,
                Ok(false) => std::thread::sleep(POLL),
                Err(error) => {
                    log::warn!("voice_speak: playback failed: {error}");
                    output.stop();
                    return false;
                }
            }
        }
    }
}

impl Job {
    fn guard(&self, service: &Service) -> Result<Option<MutexGuard<'_, ()>>, ()> {
        // Harness experiment overrides live on the test's host thread.
        #[cfg(not(test))]
        if !enabled() || (self.permit.is_none() && !feature_enabled(ReleaseFeature::Assistant)) {
            return Err(());
        }
        let permit = self
            .permit
            .as_ref()
            .map(VoiceAdmission::commit)
            .transpose()
            .map_err(|_| ())?;
        self.ticket
            .live_for(service, self.permit.as_ref())
            .then_some(permit)
            .ok_or(())
    }
}

#[cfg(not(test))]
struct SystemVoice(std::process::Child);

#[cfg(not(test))]
impl SystemVoice {
    fn open() -> std::io::Result<Self> {
        use std::process::Stdio;
        crate::host::env::command("/usr/bin/say")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Self)
    }

    fn write(&mut self, text: &str) -> std::io::Result<()> {
        use std::io::Write;
        self.0
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("missing speech pipe"))?
            .write_all(text.as_bytes())
    }

    fn done(&mut self) -> std::io::Result<bool> {
        match self.0.try_wait()? {
            Some(status) if !status.success() => Err(std::io::Error::other(status.to_string())),
            status => Ok(status.is_some()),
        }
    }

    fn stop(&mut self) {
        if let Err(error) = self.0.kill() {
            log::warn!("voice_speak: failed to stop system voice: {error}");
        }
        if let Err(error) = self.0.wait() {
            log::warn!("voice_speak: failed to reap system voice: {error}");
        }
    }
}
