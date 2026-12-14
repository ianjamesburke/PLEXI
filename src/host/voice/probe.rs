//! A silent sink. Exercise the production worker and cancellation loop without audio.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[derive(Default)]
pub(super) struct Recording {
    spoken: Mutex<Vec<String>>,
    hold: AtomicBool,
    fail: AtomicBool,
    cancelled: AtomicUsize,
}

pub(crate) struct Probe(Arc<Service>);

pub(crate) fn probe() -> Probe {
    Probe(service())
}

impl Probe {
    pub(crate) fn hold(&self, value: bool) {
        self.0.recording.hold.store(value, Ordering::Release);
    }

    pub(crate) fn fail_next(&self) {
        self.0.recording.fail.store(true, Ordering::Release);
    }

    pub(crate) fn sentences(&self) -> Vec<String> {
        self.0.recording.spoken.lock().unwrap().clone()
    }

    pub(crate) fn cancelled(&self) -> usize {
        self.0.recording.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn wait_idle(&self) {
        wait(|| !self.0.state().running);
    }

    pub(crate) fn wait_started(&self, count: usize) {
        wait(|| self.sentences().len() >= count);
    }
}

fn wait(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !ready() {
        assert!(Instant::now() < deadline, "speech worker timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl Recording {
    pub(super) fn write(&self, sentence: &str) -> std::io::Result<()> {
        self.spoken.lock().unwrap().push(sentence.into());
        if self.fail.swap(false, Ordering::AcqRel) {
            return Err(std::io::Error::other("test failure"));
        }
        Ok(())
    }

    pub(super) fn done(&self) -> std::io::Result<bool> {
        Ok(!self.hold.load(Ordering::Acquire))
    }

    pub(super) fn stop(&self) {
        self.cancelled.fetch_add(1, Ordering::Relaxed);
    }
}
