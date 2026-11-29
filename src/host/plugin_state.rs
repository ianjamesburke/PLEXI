//! The channel-neutral state resource shared by the CLI and plugin runtimes.
//!
//! Older Plexi builds that do not take this lock can still write between the
//! revision check and our atomic rename. Alpha already has that window between
//! its digest check and write. Closing it requires cooperation from both writers.

use super::state_scope::{assert_within_scope, state_file, StateFormat, StateScope, UserDataKind};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
            .ok_or("invalid expected revision. Use the revision from `plexi plugin state get --json`")
    }
}

pub(crate) struct Snapshot {
    pub(crate) revision: Revision,
    pub(crate) bytes: Option<Vec<u8>>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommitError {
    #[error("state changed since it was read; reload state and retry")]
    Conflict,
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug)]
pub(crate) struct PluginState {
    pub(crate) path: PathBuf,
    pub(crate) scope: StateScope,
    pub(crate) format: StateFormat,
    context_root: PathBuf,
}

impl PluginState {
    pub(crate) fn resolve(
        scope: StateScope,
        plugin_id: &str,
        format: StateFormat,
        context_root: &Path,
    ) -> Result<Self, String> {
        let resource = Self {
            path: state_file(scope, plugin_id, format, context_root)?,
            scope,
            format,
            context_root: context_root.to_path_buf(),
        };
        resource.checked_parent()?;
        Ok(resource)
    }

    fn checked_parent(&self) -> Result<PathBuf, String> {
        assert_within_scope(
            &self.path,
            self.scope,
            UserDataKind::PluginStates,
            &self.context_root,
        )
    }

    pub(crate) fn read(&self) -> Result<Snapshot, String> {
        self.checked_parent()?;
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
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(missing),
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

    pub(crate) fn commit(&self, expected: Revision, bytes: &[u8]) -> Result<Revision, CommitError> {
        decode(bytes, self.format).map_err(CommitError::Failed)?;
        let parent = self.checked_parent().map_err(CommitError::Failed)?;
        fs::create_dir_all(&parent).map_err(|error| {
            CommitError::Failed(format!(
                "create plugin state directory {}: {error}",
                parent.display()
            ))
        })?;
        // A state file's inode changes on every atomic write. Lock the stable
        // directory instead, so two Plexi processes use the same lock without
        // adding sidecar files to the user-data tier.
        let lock = lock_directory(&parent)?;
        if self.read().map_err(CommitError::Failed)?.revision != expected {
            log::info!(
                "plugin_state: stale commit rejected for {}",
                self.path.display()
            );
            return Err(CommitError::Conflict);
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
    // Python saves call this on the UI thread. Allow brief contention and
    // report the failure to the writer if the lock stays busy.
    let deadline = Instant::now() + Duration::from_millis(25);
    loop {
        match dir.try_lock() {
            Ok(()) => return Ok(dir),
            Err(TryLockError::Error(error)) => return Err(describe(error)),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CommitError::Failed(format!(
                        "plugin state directory is busy at {}. Retry the save",
                        parent.display()
                    )));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }
    }
}

fn ensure_context_gitignore(root: &Path) {
    if let Err(error) = crate::workspace::secrets::ensure_plugin_state_gitignore(root) {
        log::warn!(
            "plugin_state: ensure {}/.plexi/.gitignore covers app_states/: {error}",
            root.display()
        );
    }
}

pub(crate) fn encode(values: &Map<String, Value>, format: StateFormat) -> Result<Vec<u8>, String> {
    match format {
        StateFormat::Json => serde_json::to_vec_pretty(values)
            .map_err(|error| format!("serialize state JSON: {error}")),
        StateFormat::Markdown => match values.get("document") {
            Some(Value::String(document)) => Ok(document.as_bytes().to_vec()),
            Some(other) => Err(format!(
                "markdown state requires a string 'document' value, got {}",
                value_kind(other)
            )),
            None => Err("markdown state requires a 'document' key carrying the file text".into()),
        },
    }
}

pub(crate) fn decode(bytes: &[u8], format: StateFormat) -> Result<Map<String, Value>, String> {
    match format {
        StateFormat::Json => match serde_json::from_slice::<Value>(bytes) {
            Ok(Value::Object(state)) => Ok(state),
            Ok(other) => Err(format!(
                "state file is not a JSON object (got {})",
                value_kind(&other)
            )),
            Err(error) => Err(format!("parse state JSON: {error}")),
        },
        StateFormat::Markdown => {
            let text = std::str::from_utf8(bytes)
                .map_err(|error| format!("markdown state is not valid UTF-8: {error}"))?;
            Ok(Map::from_iter([(
                "document".into(),
                Value::String(text.into()),
            )]))
        }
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
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn state_read_follows_a_symlinked_filename() {
        let root = tempfile::tempdir().unwrap();
        let resource = PluginState::resolve(
            StateScope::Context,
            "test.link",
            StateFormat::Json,
            root.path(),
        )
        .unwrap();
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
        let resource = PluginState::resolve(
            StateScope::Context,
            "test.escape",
            StateFormat::Json,
            root.path(),
        )
        .unwrap();
        fs::create_dir(outside.path().join("app_states")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".plexi")).unwrap();

        assert!(resource.read().is_err());
        assert!(matches!(
            resource.commit(Revision::Missing, b"{}"),
            Err(CommitError::Failed(_))
        ));
        assert!(!outside.path().join("app_states/test.escape.json").exists());
    }

    #[test]
    fn commit_reports_a_held_directory_lock_before_it_is_released() {
        let root = tempfile::tempdir().unwrap();
        let resource = PluginState::resolve(
            StateScope::Context,
            "test.lock",
            StateFormat::Json,
            root.path(),
        )
        .unwrap();
        let parent = resource.path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let held_lock = File::open(parent).unwrap();
        held_lock.lock().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::thread::scope(|threads| {
            threads.spawn(|| tx.send(resource.commit(Revision::Missing, b"{}")).unwrap());
            let result = rx.recv_timeout(crate::testing::load_aware_timeout(
                std::time::Duration::from_secs(1),
            ));
            drop(held_lock);
            result
        });
        let error = result.expect("commit must return while the lock is held").unwrap_err();
        assert!(error.to_string().contains("state directory is busy"), "{error}");
        assert!(!resource.path.exists());
    }

    #[test]
    fn simultaneous_commits_from_the_same_revision_have_one_winner() {
        let root = tempfile::tempdir().unwrap();
        let resource = PluginState::resolve(
            StateScope::Context,
            "test.state",
            StateFormat::Json,
            root.path(),
        )
        .unwrap();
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
            (Ok(_), Err(CommitError::Conflict)) => first,
            (Err(CommitError::Conflict), Ok(_)) => second,
            outcomes => panic!("expected one commit and one conflict, got {outcomes:?}"),
        };
        assert_eq!(resource.read().unwrap().bytes.unwrap(), winner);
    }
}
