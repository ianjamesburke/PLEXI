//! Channel-neutral usage history for palette rows: one file,
//! `palette-usage.json` in `shared_dir()`, read and written only here, off
//! the UI thread, debounced, merged into the file under a lock and replaced
//! atomically (`docs/palette-picker.md`, Files).

use plexi_host_model::picker::UsageEntry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const USAGE_FILE: &str = "palette-usage.json";
pub(crate) const USAGE_FORGET_AFTER: Duration = Duration::from_secs(90 * 24 * 60 * 60);
pub(crate) const USAGE_WRITE_DEBOUNCE: Duration = Duration::from_millis(500);

const USAGE_VERSION: u64 = 1;

pub(crate) fn usage_path() -> PathBuf {
    crate::config::shared_dir().join(USAGE_FILE)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageBook {
    entries: BTreeMap<String, UsageEntry>,
}

#[derive(Serialize, Deserialize)]
struct UsageFile<T> {
    version: u64,
    #[serde(default)]
    entries: T,
}

impl UsageBook {
    pub(crate) fn record(&mut self, key: &str, now: SystemTime) {
        let last_pick = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let entry = self.entries.entry(key.to_owned()).or_insert(UsageEntry {
            count: 0,
            last_pick,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_pick = last_pick;
    }

    pub(crate) fn get(&self, key: &str) -> Option<UsageEntry> {
        self.entries.get(key).copied()
    }

    pub(crate) fn prune(&mut self, now: SystemTime) {
        let cutoff = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(USAGE_FORGET_AFTER);
        self.entries
            .retain(|_, entry| Duration::from_secs(entry.last_pick) >= cutoff);
    }

    pub(crate) fn to_json(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&UsageFile {
            version: USAGE_VERSION,
            entries: &self.entries,
        })
        .map_err(|err| format!("serialize palette usage: {err}"))
    }

    pub(crate) fn from_json(bytes: &[u8]) -> Result<Self, String> {
        // Check the version before decoding the version-specific entry format.
        let file: UsageFile<serde_json::Value> =
            serde_json::from_slice(bytes).map_err(|err| format!("parse palette usage: {err}"))?;
        if file.version != USAGE_VERSION {
            return Err(format!(
                "unsupported palette usage version {}",
                file.version
            ));
        }
        let entries = serde_json::from_value(file.entries)
            .map_err(|err| format!("parse palette usage entries: {err}"))?;
        Ok(Self { entries })
    }
}

pub(crate) fn load_usage(path: &Path) -> Result<UsageBook, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(UsageBook::default()),
        Err(err) => return Err(format!("read palette usage at {}: {err}", path.display())),
    };
    let mut book =
        UsageBook::from_json(&bytes).map_err(|err| format!("{}: {err}", path.display()))?;
    book.prune(SystemTime::now());
    Ok(book)
}

#[derive(Clone, Copy)]
enum UsageChange {
    Pick(SystemTime),
    Reset,
}

impl UsageChange {
    fn apply(self, book: &mut UsageBook, key: &str) {
        match self {
            Self::Pick(at) => book.record(key, at),
            Self::Reset => {
                book.entries.remove(key);
            }
        }
    }
}

enum WriterMessage {
    Change(String, UsageChange),
    /// Save everything queued before this now, then answer with the outcome.
    Flush(Sender<Result<(), String>>),
}

type LoadedUsage = Receiver<Result<UsageBook, String>>;

/// Owns the file for this process: one thread reads it once, then merges
/// each batch of changes into whatever the file holds by then.
struct UsageWriter {
    sender: Option<Sender<WriterMessage>>,
    worker: Option<JoinHandle<()>>,
}

impl UsageWriter {
    fn spawn(path: PathBuf, debounce: Duration) -> Result<(Self, LoadedUsage), String> {
        let (sender, messages) = mpsc::channel();
        let (loaded_tx, loaded) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("plexi-palette-usage".to_owned())
            .spawn(move || {
                let book = load_usage(&path);
                let readable = book.is_ok();
                // The receiver is gone only when the app is shutting down.
                if loaded_tx.send(book).is_err() {
                    log::debug!("palette usage: loaded after its owner closed");
                }
                if readable {
                    run_writer(&path, debounce, messages);
                }
            })
            .map_err(|err| format!("spawn palette usage writer: {err}"))?;
        let writer = Self {
            sender: Some(sender),
            worker: Some(worker),
        };
        Ok((writer, loaded))
    }

    fn submit(&self, key: &str, change: UsageChange) {
        let Some(sender) = &self.sender else {
            return;
        };
        if sender
            .send(WriterMessage::Change(key.to_owned(), change))
            .is_err()
        {
            log::warn!("palette usage: writer thread is gone; the ranking change is not saved");
        }
    }

    fn flush(&self, deadline: Duration) -> Result<(), String> {
        let (done_tx, done) = mpsc::channel();
        self.sender
            .as_ref()
            .and_then(|sender| sender.send(WriterMessage::Flush(done_tx)).ok())
            .ok_or_else(|| "writer thread is gone".to_owned())?;
        done.recv_timeout(deadline).map_err(|err| {
            format!(
                "writer did not confirm within {}ms: {err}",
                deadline.as_millis()
            )
        })?
    }
}

/// The palette's usage history as the UI thread holds it. Loading and
/// writing run on the writer's thread, which also saves changes made before
/// the file loads; those are replayed here in order, so a reset also forgets
/// any previously saved picks.
#[derive(Default)]
pub(crate) struct PaletteUsage {
    book: UsageBook,
    early: Vec<(String, UsageChange)>,
    loading: Option<LoadedUsage>,
    writer: Option<UsageWriter>,
    started: bool,
}

impl PaletteUsage {
    /// Start loading `path` in the background, once.
    pub(crate) fn start(&mut self, path: PathBuf) {
        if self.started {
            return;
        }
        self.started = true;
        self.start_with(path, USAGE_WRITE_DEBOUNCE);
    }

    fn start_with(&mut self, path: PathBuf, debounce: Duration) {
        match UsageWriter::spawn(path, debounce) {
            Ok((writer, loading)) => {
                self.writer = Some(writer);
                self.loading = Some(loading);
            }
            Err(err) => log::warn!("palette usage: {err}; picks are not saved"),
        }
    }

    /// Install the loaded file, if it has arrived. Serviced from `App::logic`.
    pub(crate) fn poll(&mut self) {
        let Some(receiver) = &self.loading else {
            return;
        };
        let loaded = match receiver.try_recv() {
            Ok(loaded) => loaded,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("palette usage loader exited without an answer".to_owned())
            }
        };
        self.loading = None;
        match loaded {
            Ok(book) => {
                log::info!("palette usage: loaded {} row(s)", book.entries.len());
                self.book = book;
                for (key, change) in std::mem::take(&mut self.early) {
                    change.apply(&mut self.book, &key);
                }
            }
            Err(err) => {
                // Writing would replace the file this could not read.
                log::warn!("palette usage: {err}; ranking starts empty and is not saved");
                self.writer = None;
                self.early.clear();
            }
        }
    }

    /// Count one pick of `key` and save it in the background.
    pub(crate) fn record(&mut self, key: &str) {
        self.update(key, UsageChange::Pick(SystemTime::now()));
    }

    /// Forget one row's ranking history.
    pub(crate) fn reset(&mut self, key: &str) {
        log::info!("palette usage: requested a ranking reset for one file row");
        self.update(key, UsageChange::Reset);
    }

    fn update(&mut self, key: &str, change: UsageChange) {
        change.apply(&mut self.book, key);
        if self.loading.is_some() {
            self.early.push((key.to_owned(), change));
        }
        if let Some(writer) = &self.writer {
            writer.submit(key, change);
        }
    }

    /// Save every change made so far without waiting out the debounce. The
    /// quit calls this, because `_exit` does not wait for the writer thread.
    pub(crate) fn flush(&self, deadline: Duration) -> Result<(), String> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let start = Instant::now();
        writer.flush(deadline)?;
        log::info!(
            "palette usage: flushed in {}ms",
            start.elapsed().as_millis()
        );
        Ok(())
    }

    pub(crate) fn book(&self) -> &UsageBook {
        &self.book
    }
}

impl Drop for UsageWriter {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            if let Err(err) = worker.join() {
                log::warn!("palette usage writer panicked: {err:?}");
            }
        }
    }
}

fn run_writer(path: &Path, debounce: Duration, messages: Receiver<WriterMessage>) {
    // Changes not yet on disk. A failed save keeps them for the next one.
    let mut pending = Vec::new();
    let mut closed = false;
    while !closed {
        let mut flushed = None;
        let mut next = messages.recv().map_err(RecvTimeoutError::from);
        loop {
            match next {
                Ok(WriterMessage::Change(key, change)) => pending.push((key, change)),
                Ok(WriterMessage::Flush(done)) => {
                    flushed = Some(done);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
            next = messages.recv_timeout(debounce);
        }

        let saved = save_changes(path, &mut pending);
        if let Err(err) = &saved {
            log::warn!("palette usage: {err}");
        }
        if let Some(done) = flushed {
            // The caller may have stopped waiting at its deadline.
            let _ = done.send(saved);
        }
    }
}

/// Merge `pending` into the file under its lock. Every channel's host shares
/// the file, so writing a snapshot would drop the others' picks.
fn save_changes(path: &Path, pending: &mut Vec<(String, UsageChange)>) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    let _lock = lock_usage(path)?;
    let mut book = load_usage(path)?;
    for (key, change) in pending.iter() {
        change.apply(&mut book, key);
    }
    crate::platform::fs::atomic_write(path, &book.to_json()?)?;
    log::info!(
        "palette usage: saved {} change(s), {} row(s) on disk",
        pending.len(),
        book.entries.len()
    );
    pending.clear();
    Ok(())
}

/// The lock on `path`, held until the returned file drops. It is a sibling
/// file because `atomic_write` replaces `path` itself.
fn lock_usage(path: &Path) -> Result<fs::File, String> {
    let lock_path = path.with_extension("json.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("create {}: {err}", parent.display()))?;
    }
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| format!("open {}: {err}", lock_path.display()))?;
    lock.lock()
        .map_err(|err| format!("lock {}: {err}", lock_path.display()))?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_increments_count_and_updates_last_pick() {
        let mut book = UsageBook::default();
        book.record("first", UNIX_EPOCH + Duration::from_secs(10));
        assert_eq!(
            book.get("first"),
            Some(UsageEntry {
                count: 1,
                last_pick: 10
            })
        );
        book.record("first", UNIX_EPOCH + Duration::from_secs(15));
        assert_eq!(
            book.get("first"),
            Some(UsageEntry {
                count: 2,
                last_pick: 15
            })
        );
    }

    #[test]
    fn record_saturates_count() {
        let mut book = UsageBook::from_json(
            br#"{"version":1,"entries":{"file":{"count":4294967295,"last_pick":1}}}"#,
        )
        .expect("load saturated count");
        book.record("file", UNIX_EPOCH + Duration::from_secs(2));
        assert_eq!(
            book.get("file"),
            Some(UsageEntry {
                count: u32::MAX,
                last_pick: 2
            })
        );
    }

    #[test]
    fn prune_removes_only_entries_older_than_the_cutoff() {
        let mut book = UsageBook::default();
        let cutoff = UNIX_EPOCH + Duration::from_secs(10);
        book.record("stale", cutoff - Duration::from_secs(1));
        book.record("boundary", cutoff);
        book.record("fresh", cutoff + Duration::from_secs(1));
        book.prune(cutoff + USAGE_FORGET_AFTER);
        assert_eq!(book.get("stale"), None);
        assert!(book.get("boundary").is_some());
        assert!(book.get("fresh").is_some());
    }

    #[test]
    fn json_round_trip_preserves_the_wire_shape() {
        let mut book = UsageBook::default();
        book.record("row/key", UNIX_EPOCH + Duration::from_secs(10));
        let bytes = book.to_json().expect("serialize usage");
        assert_eq!(
            bytes.as_slice(),
            br#"{"version":1,"entries":{"row/key":{"count":1,"last_pick":10}}}"#
        );
        assert_eq!(
            UsageBook::from_json(&bytes).expect("deserialize usage"),
            book
        );
    }

    #[test]
    fn unknown_version_reports_the_version_and_purpose() {
        let err = UsageBook::from_json(br#"{"version":42,"entries":[]}"#)
            .expect_err("reject an unknown version");
        assert!(err.contains("palette usage"), "{err}");
        assert!(err.contains("42"), "{err}");
    }

    #[test]
    fn load_reports_corrupt_file_and_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        fs::write(&path, b"{").expect("write corrupt usage");
        let err = load_usage(&path).expect_err("reject corrupt file");
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("EOF"), "{err}");
    }

    #[test]
    fn load_returns_empty_for_a_missing_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            load_usage(&dir.path().join(USAGE_FILE)).expect("load missing usage"),
            UsageBook::default()
        );
    }

    #[test]
    fn load_prunes_stale_entries() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let now = SystemTime::now();
        let mut book = UsageBook::default();
        book.record("stale", UNIX_EPOCH);
        book.record("fresh", now);
        fs::write(&path, book.to_json().expect("serialize usage")).expect("write usage");
        let mut fresh = UsageBook::default();
        fresh.record("fresh", now);
        assert_eq!(load_usage(&path).expect("load and prune usage"), fresh);
    }

    fn started(path: &Path, debounce: Duration) -> PaletteUsage {
        let mut usage = PaletteUsage::default();
        usage.start_with(path.to_path_buf(), debounce);
        usage
    }

    /// Starts and loads `path`.
    fn loaded(path: &Path, debounce: Duration) -> PaletteUsage {
        let mut usage = started(path, debounce);
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while usage.loading.is_some() {
            assert!(Instant::now() < deadline, "usage never loaded");
            usage.poll();
            thread::sleep(Duration::from_millis(5));
        }
        usage
    }

    /// Longer than any test waits, so only a flush or a drop saves.
    const NEVER: Duration = Duration::from_secs(600);

    fn flush_timeout() -> Duration {
        crate::testing::load_aware_timeout(Duration::from_secs(10))
    }

    #[test]
    fn a_burst_is_saved_once_the_debounce_is_quiet() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut usage = loaded(&path, USAGE_WRITE_DEBOUNCE);
        let start = Instant::now();
        for key in ["first", "second", "last"] {
            usage.record(key);
        }

        let deadline = start + flush_timeout();
        let bytes = loop {
            match fs::read(&path) {
                Ok(bytes) => break bytes,
                Err(err) if err.kind() == ErrorKind::NotFound && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("read debounced usage at {}: {err}", path.display()),
            }
        };
        assert!(
            start.elapsed() >= USAGE_WRITE_DEBOUNCE,
            "write landed before the debounce window elapsed"
        );
        let saved = UsageBook::from_json(&bytes).expect("read saved usage");
        assert_eq!(saved.entries.len(), 3, "{saved:?}");
        assert_eq!(&saved, usage.book());
    }

    #[test]
    fn flush_saves_a_pending_pick_without_waiting_for_the_debounce() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut usage = loaded(&path, NEVER);
        usage.record("pending");
        usage.flush(flush_timeout()).expect("flush");
        let saved = load_usage(&path).expect("load flushed usage");
        assert!(saved.get("pending").is_some(), "{saved:?}");
    }

    /// Done-when of stint 1738: the owner never polls again, as in a quit
    /// right after the pick, and the pick is still saved.
    #[test]
    fn a_pick_made_while_the_file_loads_reaches_disk() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut on_disk = UsageBook::default();
        on_disk.record("files:a", SystemTime::now());
        fs::write(&path, on_disk.to_json().expect("serialize")).expect("write usage");

        let mut usage = started(&path, NEVER);
        usage.record("files:b");
        assert!(usage.loading.is_some(), "the load is still in flight");
        usage.flush(flush_timeout()).expect("flush");

        let saved = load_usage(&path).expect("load saved usage");
        assert_eq!(saved.get("files:a"), on_disk.get("files:a"));
        assert_eq!(saved.get("files:b").map(|entry| entry.count), Some(1));
    }

    #[test]
    fn two_writers_keep_each_others_picks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut alpha = loaded(&path, NEVER);
        let mut beta = loaded(&path, NEVER);
        alpha.record("files:alpha");
        beta.record("files:beta");
        alpha.record("files:both");
        beta.record("files:both");
        alpha.flush(flush_timeout()).expect("flush alpha");
        beta.flush(flush_timeout()).expect("flush beta");

        let saved = load_usage(&path).expect("load merged usage");
        let count = |key| saved.get(key).map(|entry| entry.count);
        assert_eq!(count("files:alpha"), Some(1), "{saved:?}");
        assert_eq!(count("files:beta"), Some(1), "{saved:?}");
        assert_eq!(count("files:both"), Some(2), "{saved:?}");
    }

    /// The read and the replace are one step to other writers: a save waits
    /// for one under way in another host, then merges what it wrote.
    #[test]
    fn a_save_waits_for_another_hosts_save() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut usage = loaded(&path, NEVER);
        let other_host = lock_usage(&path).expect("hold the lock");
        usage.record("files:ours");
        usage
            .flush(Duration::from_millis(200))
            .expect_err("saved while another host held the lock");
        let mut theirs = UsageBook::default();
        theirs.record("files:theirs", SystemTime::now());
        fs::write(&path, theirs.to_json().expect("serialize")).expect("write usage");
        drop(other_host);

        usage.flush(flush_timeout()).expect("flush");
        let saved = load_usage(&path).expect("load merged usage");
        assert!(saved.get("files:ours").is_some(), "{saved:?}");
        assert!(saved.get("files:theirs").is_some(), "{saved:?}");
    }

    #[test]
    fn a_failed_save_keeps_the_pick_for_the_next_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut usage = loaded(&path, NEVER);
        fs::write(&path, b"{").expect("corrupt the file after it loaded");
        usage.record("files:a");
        usage
            .flush(flush_timeout())
            .expect_err("an unreadable file is not replaced");
        assert_eq!(fs::read(&path).expect("read usage"), b"{");

        fs::remove_file(&path).expect("remove the corrupt file");
        usage.flush(flush_timeout()).expect("flush");
        let saved = load_usage(&path).expect("load saved usage");
        assert!(saved.get("files:a").is_some(), "{saved:?}");
    }

    #[test]
    fn dropping_the_usage_saves_a_pending_pick() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut usage = loaded(&path, NEVER);
        usage.record("pending");
        drop(usage);
        let saved = load_usage(&path).expect("load saved usage");
        assert!(saved.get("pending").is_some(), "{saved:?}");
    }

    #[test]
    fn an_unreadable_file_is_never_replaced() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        fs::write(&path, b"{").expect("write corrupt usage");
        let mut usage = started(&path, Duration::ZERO);
        usage.record("early");
        while usage.loading.is_some() {
            usage.poll();
            thread::sleep(Duration::from_millis(5));
        }
        usage.record("late");
        drop(usage);
        assert_eq!(fs::read(&path).expect("read usage"), b"{");
    }

    #[test]
    fn usage_file_is_channel_neutral() {
        let dir = tempfile::tempdir().expect("temp dir");
        let _guard = crate::config::set_test_shared_dir(dir.path().to_path_buf());
        assert_eq!(usage_path(), dir.path().join("palette-usage.json"));
        assert!(
            !usage_path().starts_with(crate::config::config_dir()),
            "usage history must not live in the channel-scoped profile"
        );
    }

    #[test]
    fn a_pick_before_the_file_loads_is_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut saved = UsageBook::default();
        saved.record("files:a", SystemTime::now());
        fs::write(&path, saved.to_json().expect("serialize")).expect("write usage");
        let mut usage = PaletteUsage::default();
        usage.start(path.clone());
        usage.record("files:b");
        let deadline = Instant::now() + Duration::from_secs(5);
        while usage.loading.is_some() && Instant::now() < deadline {
            usage.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(usage.book().get("files:a").is_some(), "saved pick survives");
        assert!(usage.book().get("files:b").is_some(), "early pick replays");
    }

    #[test]
    fn usage_replays_early_resets_and_picks_in_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USAGE_FILE);
        let mut saved = UsageBook::default();
        for key in ["forgotten", "repicked", "untouched"] {
            saved.record(key, SystemTime::now());
        }
        fs::write(&path, saved.to_json().expect("serialize")).expect("write usage");

        let mut usage = PaletteUsage::default();
        usage.start(path.clone());
        usage.record("forgotten");
        usage.reset("forgotten");
        usage.reset("repicked");
        usage.record("repicked");
        let deadline = Instant::now() + Duration::from_secs(5);
        while usage.loading.is_some() && Instant::now() < deadline {
            usage.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(usage.loading.is_none(), "usage never loaded");
        drop(usage);

        let reloaded = load_usage(&path).expect("load saved usage");
        assert_eq!(reloaded.get("forgotten"), None);
        assert_eq!(reloaded.get("repicked").map(|entry| entry.count), Some(1));
        assert_eq!(reloaded.get("untouched"), saved.get("untouched"));
    }
}
