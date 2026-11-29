//! The channel-neutral state resource shared by the CLI and plugin runtimes.

use super::state_scope::{assert_within_scope, state_file, StateFormat, StateScope, UserDataKind};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Revision {
    Missing,
    Present([u8; 32]),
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
        match fs::symlink_metadata(&self.path) {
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
        // adding sidecar files to the user-data tier. Editors and older Plexi
        // versions can still write directly and are detected at the read below.
        let lock = File::open(&parent)
            .and_then(|dir| dir.lock().map(|()| dir))
            .map_err(|error| {
                CommitError::Failed(format!(
                    "lock plugin state directory {}: {error}",
                    parent.display()
                ))
            })?;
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
