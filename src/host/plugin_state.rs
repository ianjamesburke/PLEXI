//! The channel-neutral state resource shared by the CLI and plugin runtimes.
//!
//! Older Plexi builds and ordinary editors can write without taking this lock,
//! including between the revision check and atomic rename.

use super::state_scope::{
    assert_within_scope, resolve_existing_prefix, state_file, user_data_dir, StateScope,
    UserDataKind,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Revision {
    Missing,
    Present([u8; 32]),
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("missing"),
            Self::Present(digest) => write!(f, "sha256:{}", URL_SAFE_NO_PAD.encode(digest)),
        }
    }
}

impl std::str::FromStr for Revision {
    type Err = &'static str;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        if token == "missing" {
            return Ok(Self::Missing);
        }
        token
            .strip_prefix("sha256:")
            .and_then(|digest| URL_SAFE_NO_PAD.decode(digest).ok())
            .and_then(|digest| digest.try_into().ok())
            .map(Self::Present)
            .ok_or(
                "invalid expected revision. Use the revision from `plexi plugin state get --json`",
            )
    }
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) revision: Revision,
    pub(crate) bytes: Option<Vec<u8>>,
}

pub(super) const CONFLICT_REASON: &str = "state changed since it was read; reload state and retry";

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommitError {
    #[error("{CONFLICT_REASON}")]
    Conflict(Snapshot),
    #[error("{0}")]
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) struct PluginState {
    pub(crate) path: PathBuf,
    pub(crate) scope: StateScope,
    context_root: PathBuf,
    directory: PathBuf,
}

impl PluginState {
    /// Resolve `plugin_id`'s state file in `scope`. The first resolve in a
    /// tier runs the one `app_states` → `plugin_states` migration there, so
    /// nothing ever reads plugin state before its folder is migrated.
    pub(crate) fn resolve(
        scope: StateScope,
        plugin_id: &str,
        context_root: &Path,
    ) -> Result<Self, String> {
        let path = state_file(scope, plugin_id, context_root)?;
        // Scope check first: migration writes, and a symlinked `.plexi` or
        // `plugin_states` must be refused before anything is written through it.
        let directory =
            assert_within_scope(&path, scope, UserDataKind::PluginStates, context_root)?;
        if let Some(plexi_dir) =
            user_data_dir(scope, UserDataKind::PluginStates, context_root).parent()
        {
            super::plugin_state_migration::migrate(plexi_dir)?;
        }
        Ok(Self {
            path,
            scope,
            context_root: context_root.to_path_buf(),
            directory,
        })
    }

    /// The state file as shown to plugins and users: relative to the context
    /// root when inside it, else the bare file name. Never the absolute path.
    pub(crate) fn display_path(&self) -> String {
        self.path
            .strip_prefix(&self.context_root)
            .unwrap_or_else(|_| Path::new(self.path.file_name().unwrap_or_default()))
            .display()
            .to_string()
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    fn check_parent(&self) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or("plugin state path has no parent")?;
        let actual = resolve_existing_prefix(parent)?;
        if actual != self.directory {
            return Err(format!(
                "plugin state directory {} escapes its pinned scope",
                parent.display()
            ));
        }
        Ok(())
    }

    pub(crate) fn read(&self) -> Result<Snapshot, String> {
        self.check_parent()?;
        let missing = Snapshot {
            revision: Revision::Missing,
            bytes: None,
        };
        let describe = |error| format!("read plugin state {}: {error}", self.path.display());
        match fs::metadata(&self.path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(format!(
                    "plugin state {} is not a regular file",
                    self.path.display()
                ))
            }
            // A dangling symlink is a broken state file, not a missing one; a
            // later commit would otherwise replace the link itself.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if fs::symlink_metadata(&self.path).is_ok() {
                    return Err(format!(
                        "plugin state {} is not a regular file",
                        self.path.display()
                    ));
                }
                return Ok(missing);
            }
            Err(error) => return Err(describe(error)),
        }
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Snapshot {
                revision: Revision::Present(Sha256::digest(&bytes).into()),
                bytes: Some(bytes),
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(missing),
            Err(error) => Err(describe(error)),
        }
    }

    /// Success means the temporary file synced and its rename succeeded.
    pub(crate) fn commit(&self, expected: Revision, bytes: &[u8]) -> Result<Revision, CommitError> {
        decode(bytes).map_err(CommitError::Failed)?;
        self.check_parent().map_err(CommitError::Failed)?;
        let parent = self.directory();
        fs::create_dir_all(parent).map_err(|error| {
            CommitError::Failed(format!(
                "create plugin state directory {}: {error}",
                parent.display()
            ))
        })?;
        // A state file's inode changes on every atomic write. Lock the stable
        // directory instead, so two Plexi processes use the same lock without
        // adding sidecar files to the user-data tier.
        let lock = lock_directory(parent)?;
        let observed = self.read().map_err(CommitError::Failed)?;
        if observed.revision != expected {
            log::info!(
                "plugin_state: stale commit rejected for {}",
                self.path.display()
            );
            return Err(CommitError::Conflict(observed));
        }
        if self.scope == StateScope::Context {
            ensure_context_gitignore(&self.context_root);
        }
        crate::platform::fs::atomic_write(&self.path, bytes).map_err(CommitError::Failed)?;
        drop(lock);
        log::info!(
            "plugin_state: committed {} bytes to {}",
            bytes.len(),
            self.path.display()
        );
        Ok(Revision::Present(Sha256::digest(bytes).into()))
    }
}

fn lock_directory(parent: &Path) -> Result<File, CommitError> {
    let describe = |error| {
        CommitError::Failed(format!(
            "lock plugin state directory {}: {error}",
            parent.display()
        ))
    };
    let dir = File::open(parent).map_err(describe)?;
    dir.lock().map_err(describe)?;
    Ok(dir)
}

/// A single worker drains each active directory, retiring when its FIFO is
/// empty. Registry locking covers queue bookkeeping only.
enum SaveDisposition<'a> {
    Run { retire_worker: &'a mut dyn FnMut() },
    Refuse(&'static str),
}

type RunSave = Box<dyn FnOnce(SaveDisposition<'_>) + Send>;

pub(super) struct SaveJob {
    plugin: String,
    scope: String,
    run: RunSave,
}

impl SaveJob {
    pub(super) fn new<T>(
        plugin: String,
        scope: String,
        write: impl FnOnce() -> T + Send + 'static,
        complete: impl FnOnce(Result<T, &'static str>) + Send + 'static,
    ) -> Self {
        Self {
            plugin,
            scope,
            run: Box::new(move |disposition| {
                let result = match disposition {
                    SaveDisposition::Refuse(reason) => Err(reason),
                    SaveDisposition::Run { retire_worker } => {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(write)) {
                            Ok(result) => Ok(result),
                            Err(_) => {
                                retire_worker();
                                Err("The state save worker panicked; write could not be confirmed.")
                            }
                        }
                    }
                };
                complete(result);
            }),
        }
    }
}

#[derive(Default)]
struct SaveRegistry {
    directories: HashMap<PathBuf, VecDeque<QueuedSave>>,
    pending: HashMap<u64, (String, String)>,
    next_id: u64,
}

struct QueuedSave {
    id: u64,
    run: RunSave,
}

static SAVES: LazyLock<Mutex<SaveRegistry>> = LazyLock::new(|| Mutex::new(SaveRegistry::default()));
const MAX_QUEUED_SAVES: usize = 64;

fn saves() -> std::sync::MutexGuard<'static, SaveRegistry> {
    SAVES.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn enqueue_save(directory: PathBuf, job: SaveJob) -> Result<(), String> {
    let mut saves = saves();
    let id = saves.next_id;
    let queued = QueuedSave { id, run: job.run };
    match saves.directories.entry(directory.clone()) {
        std::collections::hash_map::Entry::Occupied(mut active) => {
            if active.get().len() >= MAX_QUEUED_SAVES {
                return Err("The state save queue is full. Retry the save.".into());
            }
            active.get_mut().push_back(queued);
        }
        std::collections::hash_map::Entry::Vacant(idle) => {
            std::thread::Builder::new()
                .name("plugin-state-save".into())
                .spawn(move || drain_saves(directory))
                .map_err(|error| format!("Start state save worker: {error}"))?;
            idle.insert(VecDeque::from([queued]));
        }
    }
    saves.next_id += 1;
    saves.pending.insert(id, (job.plugin, job.scope));
    Ok(())
}

fn drain_saves(directory: PathBuf) {
    loop {
        let job = {
            let mut saves = saves();
            match saves
                .directories
                .get_mut(&directory)
                .and_then(VecDeque::pop_front)
            {
                Some(job) => job,
                None => {
                    saves.directories.remove(&directory);
                    return;
                }
            }
        };
        let mut stranded = None;
        (job.run)(SaveDisposition::Run {
            retire_worker: &mut || {
                stranded = saves().directories.remove(&directory);
            },
        });
        saves().pending.remove(&job.id);
        if let Some(stranded) = stranded {
            for job in stranded {
                (job.run)(SaveDisposition::Refuse(
                    "An earlier job panicked in the state save worker. Retry the save.",
                ));
                saves().pending.remove(&job.id);
            }
            return;
        }
    }
}

pub(crate) fn saves_pending() -> bool {
    !saves().pending.is_empty()
}

pub(crate) fn warn_unsettled_saves() {
    let pending: Vec<_> = saves().pending.values().cloned().collect();
    for (plugin, scope) in pending {
        log::warn!("plugin::{plugin}: unsettled state save scope={scope}: quit wait expired");
    }
}

fn ensure_context_gitignore(root: &Path) {
    if let Err(error) = crate::workspace::secrets::ensure_plugin_state_gitignore(root) {
        log::warn!(
            "plugin_state: ensure {}/.plexi/.gitignore covers plugin_states/: {error}",
            root.display()
        );
    }
}

pub(crate) fn encode(values: &Map<String, Value>) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(values).map_err(|error| format!("serialize state JSON: {error}"))
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Map<String, Value>, String> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(state)) => Ok(state),
        Ok(other) => Err(format!(
            "state file is not a JSON object (got {})",
            value_kind(&other)
        )),
        Err(error) => Err(format!("parse state JSON: {error}")),
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a bool",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Barrier;

    pub(crate) fn pending_jobs_for(plugin_id: &str) -> usize {
        saves()
            .pending
            .values()
            .filter(|(plugin, _)| plugin == plugin_id)
            .count()
    }

    #[test]
    fn state_read_follows_a_symlinked_filename() {
        let root = tempfile::tempdir().unwrap();
        let resource = PluginState::resolve(StateScope::Context, "test.link", root.path()).unwrap();
        let parent = resource.path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let target = parent.join("target.json");
        let initial = br#"{"initial":true}"#;
        fs::write(&target, initial).unwrap();
        std::os::unix::fs::symlink(&target, &resource.path).unwrap();

        let snapshot = resource.read().unwrap();
        assert_eq!(snapshot.bytes.unwrap(), initial);
        let replacement = br#"{"updated":true}"#;
        resource.commit(snapshot.revision, replacement).unwrap();
        assert_eq!(fs::read(&resource.path).unwrap(), replacement);
        assert_eq!(fs::read(&target).unwrap(), initial);
    }

    #[test]
    fn state_refuses_a_symlinked_scope_directory_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let resource =
            PluginState::resolve(StateScope::Context, "test.escape", root.path()).unwrap();
        fs::create_dir(outside.path().join("plugin_states")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".plexi")).unwrap();

        assert!(resource.read().is_err());
        assert!(matches!(
            resource.commit(Revision::Missing, b"{}"),
            Err(CommitError::Failed(_))
        ));
        assert!(!outside
            .path()
            .join("plugin_states/test.escape.json")
            .exists());
    }

    #[test]
    fn resolve_refuses_a_symlinked_scope_directory_before_migrating() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let plexi = root.path().join(".plexi");
        fs::create_dir_all(plexi.join("app_states")).unwrap();
        fs::write(plexi.join("app_states/x.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(outside.path(), plexi.join("plugin_states")).unwrap();

        assert!(PluginState::resolve(StateScope::Context, "x", root.path()).is_err());
        assert!(
            fs::read_dir(outside.path()).unwrap().next().is_none(),
            "nothing may be written through the symlink"
        );
        assert!(
            plexi.join("app_states/x.json").exists(),
            "the old folder must stay in place"
        );
    }

    #[test]
    fn hold_state_directory_lock_in_child() {
        use std::io::{self, Write};
        let Some(directory) = std::env::var_os("PLEXI_TEST_STATE_LOCK_DIRECTORY") else {
            return;
        };
        let lock = File::open(directory).unwrap();
        lock.lock().unwrap();
        std::io::stdout().write_all(b"directory locked\n").unwrap();
        std::io::stdout().flush().unwrap();
        io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
    }

    pub(crate) struct HeldDirectoryLock {
        child: std::process::Child,
        release: Option<std::process::ChildStdin>,
    }

    impl HeldDirectoryLock {
        pub(crate) fn release(mut self) {
            self.release.take();
            assert!(self.child.wait().unwrap().success());
        }
    }

    impl Drop for HeldDirectoryLock {
        fn drop(&mut self) {
            self.release.take();
            let _ = self.child.wait();
        }
    }

    pub(crate) fn hold_directory_lock(parent: &Path) -> HeldDirectoryLock {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::plugin_state::tests::hold_state_directory_lock_in_child",
                "--nocapture",
            ])
            .env("PLEXI_TEST_STATE_LOCK_DIRECTORY", parent)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut held = HeldDirectoryLock {
            child,
            release: None,
        };
        held.release = held.child.stdin.take();
        let output = std::io::BufReader::new(held.child.stdout.as_mut().unwrap());
        assert!(output
            .lines()
            .any(|line| line.unwrap().contains("directory locked")));
        held
    }

    #[test]
    fn commit_waits_for_a_held_directory_lock() {
        let root = tempfile::tempdir().unwrap();
        let resource = PluginState::resolve(StateScope::Context, "test.lock", root.path()).unwrap();
        let parent = resource.path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let held = hold_directory_lock(parent);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            threads.spawn(|| tx.send(resource.commit(Revision::Missing, b"{}")).unwrap());
            let while_locked = rx.recv_timeout(std::time::Duration::from_millis(250));
            held.release();
            assert!(
                matches!(
                    while_locked,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ),
                "commit completed while directory was locked: {while_locked:?}"
            );
            assert!(rx.recv().unwrap().is_ok());
        });
        assert_eq!(fs::read(&resource.path).unwrap(), b"{}");
    }

    pub(crate) fn queue_test_commit(resource: PluginState) {
        enqueue_save(
            resource.directory().to_path_buf(),
            SaveJob::new(
                "test.quit-save".into(),
                "context".into(),
                move || resource.commit(Revision::Missing, b"{}"),
                |result| {
                    result.unwrap().unwrap();
                },
            ),
        )
        .unwrap();
    }

    #[test]
    fn state_save_worker_panic_fails_the_queue_and_allows_a_new_worker() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().to_path_buf();
        let (release, blocked) = mpsc::channel();
        let (first, panic_result) = mpsc::channel();
        enqueue_save(
            directory.clone(),
            SaveJob::new(
                "first".into(),
                "context".into(),
                move || {
                    blocked.recv().unwrap();
                    panic!("injected save panic");
                },
                move |outcome: Result<(), _>| first.send(outcome).unwrap(),
            ),
        )
        .unwrap();
        let (queued, queued_result) = mpsc::channel();
        enqueue_save(
            directory.clone(),
            SaveJob::new(
                "queued".into(),
                "context".into(),
                || (),
                move |outcome| queued.send(outcome).unwrap(),
            ),
        )
        .unwrap();
        release.send(()).unwrap();
        for outcome in [panic_result, queued_result] {
            assert!(outcome
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .contains("panicked"));
        }

        let file = directory.join("fresh");
        let replacement = file.clone();
        let (next, completed) = mpsc::channel();
        enqueue_save(
            directory,
            SaveJob::new(
                "fresh".into(),
                "context".into(),
                move || fs::write(replacement, b"new worker"),
                move |outcome| next.send(outcome).unwrap(),
            ),
        )
        .unwrap();
        completed
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(file).unwrap(), b"new worker");
    }

    #[test]
    fn simultaneous_commits_from_the_same_revision_have_one_winner() {
        let root = tempfile::tempdir().unwrap();
        let resource =
            PluginState::resolve(StateScope::Context, "test.state", root.path()).unwrap();
        let expected = resource.read().unwrap().revision;
        let barrier = Barrier::new(2);
        let first = br#"{"writer":1}"#;
        let second = br#"{"writer":2}"#;
        let (a, b) = std::thread::scope(|threads| {
            let a = threads.spawn(|| {
                barrier.wait();
                resource.commit(expected, first)
            });
            let b = threads.spawn(|| {
                barrier.wait();
                resource.commit(expected, second)
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let winner = match (a, b) {
            (Ok(_), Err(CommitError::Conflict(_))) => first,
            (Err(CommitError::Conflict(_)), Ok(_)) => second,
            outcomes => panic!("expected one commit and one conflict, got {outcomes:?}"),
        };
        assert_eq!(resource.read().unwrap().bytes.unwrap(), winner);
    }
}
