//! The store behind the native WASM `host-state` import.
//!
//! An installed plugin's state is a JSON object in the same resource Python
//! plugins and `plexi plugin state` use ([`PluginState`]), under the plugin's
//! first declared scope. A bare `.wasm` declares no scope and keeps its state
//! in memory.
//!
//! The guest writes one key at a time, so staleness is judged per key: a write
//! is refused when that key changed or vanished on disk since the guest last
//! saw it, and other writers' keys are carried through untouched. The world has
//! no state-changed event, so a guest observes external commits when it reads.

use crate::app::registry::InstalledPlugin;
use crate::host::plugin_state::{decode, encode, CommitError, PluginState, Revision};
use crate::host::state_scope::{StateFormat, StateScope};
use crate::host::wasm_view::StateSnapshot;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The sole key of an object standing for bytes that are not canonical JSON.
const BYTES_TAG: &str = "$plexi_bytes";

/// How often a write re-reads after another writer commits between its read
/// and its commit.
const COMMIT_ATTEMPTS: usize = 4;

const MOVED_REASON: &str = "the context root changed; read state and retry";

pub struct StateStore {
    backing: Backing,
}

enum Backing {
    Memory(HashMap<String, Vec<u8>>),
    File(Box<FileState>),
}

struct FileState {
    plugin_id: String,
    scope: StateScope,
    context_root: PathBuf,
    /// An address the scope guard refuses blocks every read and write.
    resource: Result<PluginState, String>,
    /// Each key as the guest last saw it.
    seen: Map<String, Value>,
    /// Set by a retarget until the guest has been told once.
    moved: bool,
}

impl StateStore {
    pub fn ephemeral() -> Self {
        StateStore {
            backing: Backing::Memory(HashMap::new()),
        }
    }

    /// Open an installed plugin's state, first copying in what this profile's
    /// pre-service `wasm-state` file held for `workspace_root`.
    pub(crate) fn installed(
        profile_dir: &Path,
        installed: &InstalledPlugin,
        workspace_root: &Path,
        context_root: &Path,
    ) -> Result<Self, String> {
        let plugin_id = &installed.manifest.id;
        if installed.state_format != StateFormat::Json {
            return Err(format!(
                "plugin '{plugin_id}' is native WASM and declares [state] format = \"{}\"; \
                 set format = \"json\" in its manifest",
                installed.state_format.as_str()
            ));
        }
        let scope = *installed
            .state_scopes
            .first()
            .ok_or_else(|| format!("plugin '{plugin_id}' declares an empty state scope list"))?;
        let resource = PluginState::resolve(scope, plugin_id, StateFormat::Json, context_root)?;
        copy_in(
            profile_dir,
            &legacy_state_path(profile_dir, plugin_id, workspace_root),
            &resource,
        )?;
        Self::open(plugin_id, scope, context_root)
    }

    pub(crate) fn open(
        plugin_id: &str,
        scope: StateScope,
        context_root: &Path,
    ) -> Result<Self, String> {
        let resource = PluginState::resolve(scope, plugin_id, StateFormat::Json, context_root)?;
        let (seen, _) = load(&resource)?;
        log::info!(
            "wasm_state: opened plugin={plugin_id} scope={} entries={} path={}",
            scope.as_str(),
            seen.len(),
            resource.path.display()
        );
        Ok(StateStore {
            backing: Backing::File(Box::new(FileState {
                plugin_id: plugin_id.to_string(),
                scope,
                context_root: context_root.to_path_buf(),
                resource: Ok(resource),
                seen,
                moved: false,
            })),
        })
    }

    pub(crate) fn is_persistent(&self) -> bool {
        matches!(self.backing, Backing::File(_))
    }

    /// The store a reloaded guest starts with: the same address read afresh, or
    /// a copy of the in-memory map.
    pub(crate) fn reopen(&self) -> Result<Self, String> {
        match &self.backing {
            Backing::Memory(data) => Ok(StateStore {
                backing: Backing::Memory(data.clone()),
            }),
            Backing::File(file) => Self::open(&file.plugin_id, file.scope, &file.context_root),
        }
    }

    /// Follow the pane's context root. Global state has no address to move.
    pub(crate) fn retarget(&mut self, context_root: &Path) {
        let Backing::File(file) = &mut self.backing else {
            return;
        };
        if file.scope != StateScope::Context || file.context_root == context_root {
            return;
        }
        log::info!(
            "wasm_state: plugin={} context root changed {} -> {}",
            file.plugin_id,
            file.context_root.display(),
            context_root.display()
        );
        file.context_root = context_root.to_path_buf();
        file.resource =
            PluginState::resolve(file.scope, &file.plugin_id, StateFormat::Json, context_root);
        if let Err(error) = &file.resource {
            log::error!("wasm_state: plugin={}: {error}", file.plugin_id);
        }
        file.moved = true;
    }

    pub fn get(&mut self, key: &str) -> Option<Vec<u8>> {
        match &mut self.backing {
            Backing::Memory(data) => data.get(key).cloned(),
            Backing::File(file) => {
                match file.read() {
                    Ok((values, _)) => remember(&mut file.seen, key, values.get(key)),
                    Err(error) => log::error!(
                        "wasm_state: plugin={} get failed, serving the last value read: {error}",
                        file.plugin_id
                    ),
                }
                file.seen.get(key).map(value_to_bytes)
            }
        }
    }

    pub fn set(&mut self, key: String, bytes: Vec<u8>) -> Result<(), String> {
        match &mut self.backing {
            Backing::Memory(data) => {
                data.insert(key, bytes);
                Ok(())
            }
            Backing::File(file) => file.write(&key, Some(bytes_to_value(&bytes))),
        }
    }

    pub fn delete(&mut self, key: &str) -> Result<(), String> {
        match &mut self.backing {
            Backing::Memory(data) => {
                data.remove(key);
                Ok(())
            }
            Backing::File(file) => file.write(key, None),
        }
    }

    pub fn list_prefix(&mut self, prefix: &str) -> Vec<String> {
        let keys: Vec<String> = match &mut self.backing {
            Backing::Memory(data) => data.keys().cloned().collect(),
            Backing::File(file) => match file.read() {
                Ok((values, _)) => values.keys().cloned().collect(),
                Err(error) => {
                    log::error!(
                        "wasm_state: plugin={} list failed, serving the last keys read: {error}",
                        file.plugin_id
                    );
                    file.seen.keys().cloned().collect()
                }
            },
        };
        keys.into_iter().filter(|k| k.starts_with(prefix)).collect()
    }

    pub fn snapshot(&mut self) -> StateSnapshot {
        let entries = match &mut self.backing {
            Backing::Memory(data) => data.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Backing::File(file) => {
                match file.read() {
                    Ok((values, _)) => file.seen = values,
                    Err(error) => log::error!(
                        "wasm_state: plugin={} snapshot failed, serving the last one read: {error}",
                        file.plugin_id
                    ),
                }
                file.seen
                    .iter()
                    .map(|(k, v)| (k.clone(), value_to_bytes(v)))
                    .collect()
            }
        };
        StateSnapshot { entries }
    }
}

impl FileState {
    fn resource(&self) -> Result<&PluginState, String> {
        self.resource.as_ref().map_err(Clone::clone)
    }

    fn read(&self) -> Result<(Map<String, Value>, Revision), String> {
        load(self.resource()?)
    }

    /// Set (`Some`) or delete (`None`) one key.
    fn write(&mut self, key: &str, value: Option<Value>) -> Result<(), String> {
        let plugin_id = &self.plugin_id;
        let resource = self.resource.as_ref().map_err(Clone::clone)?;
        for _ in 0..COMMIT_ATTEMPTS {
            let (mut values, revision) = load(resource).inspect_err(|error| {
                log::error!("wasm_state: plugin={plugin_id} write refused: {error}");
            })?;
            if std::mem::take(&mut self.moved) {
                self.seen = values;
                log::info!("wasm_state: plugin={plugin_id} stale write refused after retarget");
                return Err(MOVED_REASON.into());
            }
            if values.get(key) != self.seen.get(key) {
                remember(&mut self.seen, key, values.get(key));
                log::info!(
                    "wasm_state: plugin={plugin_id} stale write refused for {}",
                    resource.path.display()
                );
                return Err(crate::host::plugin_state::CONFLICT_REASON.into());
            }
            if values.get(key) == value.as_ref() {
                return Ok(());
            }
            remember(&mut values, key, value.as_ref());
            match resource.commit(revision, &encode(&values, StateFormat::Json)?) {
                Ok(_) => {
                    remember(&mut self.seen, key, value.as_ref());
                    return Ok(());
                }
                Err(CommitError::Conflict(_)) => continue,
                Err(CommitError::Failed(error)) => {
                    log::error!("wasm_state: plugin={plugin_id} write failed: {error}");
                    return Err(error);
                }
            }
        }
        log::warn!("wasm_state: plugin={plugin_id} write gave up: state kept changing");
        Err(crate::host::plugin_state::CONFLICT_REASON.into())
    }
}

fn remember(values: &mut Map<String, Value>, key: &str, value: Option<&Value>) {
    match value {
        Some(value) => values.insert(key.to_string(), value.clone()),
        None => values.remove(key),
    };
}

fn load(resource: &PluginState) -> Result<(Map<String, Value>, Revision), String> {
    let snapshot = resource.read()?;
    let values = match &snapshot.bytes {
        Some(bytes) => decode(bytes, StateFormat::Json)
            .map_err(|error| format!("read plugin state {}: {error}", resource.path.display()))?,
        None => Map::new(),
    };
    Ok((values, snapshot.revision))
}

fn tagged_bytes(value: &Value) -> Option<Vec<u8>> {
    let object = value.as_object().filter(|object| object.len() == 1)?;
    STANDARD.decode(object.get(BYTES_TAG)?.as_str()?).ok()
}

/// Bytes become plain JSON when that JSON reads back as exactly the same bytes,
/// and the tagged base64 form otherwise. Both directions are lossless.
fn bytes_to_value(bytes: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if tagged_bytes(&value).is_none() && value.to_string().as_bytes() == bytes {
            return value;
        }
    }
    Value::Object(Map::from_iter([(
        BYTES_TAG.to_string(),
        Value::String(STANDARD.encode(bytes)),
    )]))
}

fn value_to_bytes(value: &Value) -> Vec<u8> {
    tagged_bytes(value).unwrap_or_else(|| value.to_string().into_bytes())
}

/// Where builds before the state service kept a native WASM plugin's state. The
/// name is lossy (`/a/b` and `/a_b` share one file), so it is only ever a
/// source to copy from.
pub(crate) fn legacy_state_path(
    profile_dir: &Path,
    plugin_id: &str,
    workspace_root: &Path,
) -> PathBuf {
    let sanitise = |input: &str| {
        let out: String = input
            .chars()
            .map(|ch| match ch {
                ch if ch.is_ascii_alphanumeric() => ch,
                '-' | '_' | '.' => ch,
                _ => '_',
            })
            .collect();
        if out.is_empty() {
            "root".to_string()
        } else {
            out
        }
    };
    profile_dir
        .join("wasm-state")
        .join(sanitise(plugin_id))
        .join(format!(
            "{}.json",
            sanitise(&workspace_root.display().to_string())
        ))
}

/// Copy one pre-service file into `resource`, once per source. The source is
/// never changed, and existing state is never overwritten. The marker lives in
/// the profile, so deleting the new state later does not bring the old back.
fn copy_in(profile_dir: &Path, source: &Path, resource: &PluginState) -> Result<(), String> {
    let marker = profile_dir.join("wasm-state-copied").join(format!(
        "{:x}",
        Sha256::digest(source.as_os_str().as_encoded_bytes())
    ));
    if marker.exists() {
        return Ok(());
    }
    let keep = |error: String| {
        log::error!(
            "wasm_state: copy-in failed, {} is kept unchanged: {error}",
            source.display()
        );
        format!(
            "copy old plugin state {}: {error}. The file is kept unchanged; fix or move it",
            source.display()
        )
    };
    let bytes = match std::fs::read(source) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(keep(error.to_string())),
    };
    let skipped = || {
        log::warn!(
            "wasm_state: {} not copied: {} already has state",
            source.display(),
            resource.path.display()
        );
    };
    if resource.read()?.revision == Revision::Missing {
        let old: HashMap<String, Vec<u8>> =
            serde_json::from_slice(&bytes).map_err(|error| keep(error.to_string()))?;
        let values: Map<String, Value> = old
            .iter()
            .map(|(key, bytes)| (key.clone(), bytes_to_value(bytes)))
            .collect();
        match resource.commit(Revision::Missing, &encode(&values, StateFormat::Json)?) {
            Ok(_) => log::info!(
                "wasm_state: copied {} entries from {} to {}",
                values.len(),
                source.display(),
                resource.path.display()
            ),
            Err(CommitError::Conflict(_)) => skipped(),
            Err(CommitError::Failed(error)) => return Err(keep(error)),
        }
    } else {
        skipped();
    }
    let parent = marker.parent().ok_or("copy-in marker has no parent")?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    crate::platform::fs::atomic_write(&marker, source.as_os_str().as_encoded_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "test.wasm-state";

    fn open(root: &Path) -> StateStore {
        StateStore::open(ID, StateScope::Context, root).unwrap()
    }

    fn resource(root: &Path) -> PluginState {
        PluginState::resolve(StateScope::Context, ID, StateFormat::Json, root).unwrap()
    }

    fn external_write(root: &Path, json: &str) {
        let resource = resource(root);
        std::fs::create_dir_all(resource.path.parent().unwrap()).unwrap();
        std::fs::write(&resource.path, json).unwrap();
    }

    fn on_disk(root: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(resource(root).path).unwrap()).unwrap()
    }

    #[test]
    fn values_are_plain_json_and_other_bytes_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let mut store = open(root.path());
        let cases: [(&str, &[u8]); 5] = [
            ("number", b"5000"),
            ("binary", &[0xd0, 0x07, 0, 0]),
            ("spaced", b"{ \"a\": 1 }"),
            ("huge", b"123456789012345678901234567890"),
            ("lookalike", br#"{"$plexi_bytes":"aGk="}"#),
        ];
        for (key, bytes) in cases {
            store.set(key.into(), bytes.to_vec()).unwrap();
        }
        let mut reopened = store.reopen().unwrap();
        for (key, bytes) in cases {
            assert_eq!(reopened.get(key).as_deref(), Some(bytes), "{key}");
        }
        let disk = on_disk(root.path());
        assert_eq!(disk["number"], serde_json::json!(5000));
        assert_eq!(
            disk["binary"],
            serde_json::json!({"$plexi_bytes":"0AcAAA=="})
        );
    }

    #[test]
    fn external_edit_is_read_and_a_stale_write_is_reported_once() {
        let root = tempfile::tempdir().unwrap();
        external_write(root.path(), r#"{"count":1}"#);
        let mut store = open(root.path());
        external_write(root.path(), r#"{"count":2,"other":true}"#);

        let error = store.set("count".into(), b"10".to_vec()).unwrap_err();
        assert!(error.contains("state changed since it was read"), "{error}");
        assert_eq!(on_disk(root.path())["count"], 2);

        assert_eq!(store.get("count").as_deref(), Some(&b"2"[..]));
        store.set("count".into(), b"3".to_vec()).unwrap();
        assert_eq!(
            on_disk(root.path()),
            serde_json::json!({"count":3,"other":true})
        );
    }

    #[test]
    fn a_write_leaves_another_writers_keys_alone() {
        let root = tempfile::tempdir().unwrap();
        external_write(root.path(), r#"{"mine":1}"#);
        let mut store = open(root.path());
        external_write(root.path(), r#"{"mine":1,"theirs":2}"#);
        store.set("mine".into(), b"3".to_vec()).unwrap();
        assert_eq!(
            on_disk(root.path()),
            serde_json::json!({"mine":3,"theirs":2})
        );
    }

    #[test]
    fn a_write_after_a_deletion_is_refused() {
        let root = tempfile::tempdir().unwrap();
        external_write(root.path(), r#"{"count":1}"#);
        let mut store = open(root.path());
        std::fs::remove_file(resource(root.path()).path).unwrap();
        assert!(store.set("count".into(), b"2".to_vec()).is_err());
        assert!(!resource(root.path()).path.exists());
    }

    #[test]
    fn malformed_state_blocks_writes_and_is_not_reset() {
        let root = tempfile::tempdir().unwrap();
        external_write(root.path(), r#"{"count":1}"#);
        let mut store = open(root.path());
        external_write(root.path(), "not json");
        assert_eq!(store.get("count").as_deref(), Some(&b"1"[..]));
        assert!(store.set("count".into(), b"2".to_vec()).is_err());
        assert_eq!(
            std::fs::read(resource(root.path()).path).unwrap(),
            b"not json"
        );
        assert!(StateStore::open(ID, StateScope::Context, root.path()).is_err());
    }

    #[test]
    fn a_retargeted_store_refuses_the_next_write_then_follows() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        external_write(old.path(), r#"{"count":1}"#);
        let mut store = open(old.path());
        store.retarget(new.path());
        let error = store.set("count".into(), b"2".to_vec()).unwrap_err();
        assert!(error.contains("context root changed"), "{error}");
        assert!(!resource(new.path()).path.exists());
        store.set("count".into(), b"2".to_vec()).unwrap();
        assert_eq!(on_disk(new.path())["count"], 2);
        assert_eq!(on_disk(old.path())["count"], 1);
    }

    #[test]
    fn roots_the_old_sanitiser_merged_keep_separate_state() {
        let base = tempfile::tempdir().unwrap();
        let nested = base.path().join("a/b");
        let flat = base.path().join("a_b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&flat).unwrap();
        let profile = base.path().join("profile");
        assert_eq!(
            legacy_state_path(&profile, ID, &nested),
            legacy_state_path(&profile, ID, &flat),
            "fixture: the two roots must collide under the old naming"
        );
        open(&nested).set("who".into(), b"1".to_vec()).unwrap();
        assert_eq!(open(&flat).get("who"), None);
    }

    fn old_file(profile: &Path, root: &Path, contents: &[u8]) -> PathBuf {
        let source = legacy_state_path(profile, ID, root);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, contents).unwrap();
        source
    }

    #[test]
    fn copy_in_runs_once_and_leaves_the_original() {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        // The old shape: each value is an array of bytes.
        let original = br#"{"interval":[53,48,48,48],"raw":[0,255]}"#;
        let source = old_file(profile.path(), root.path(), original);
        let resource = resource(root.path());

        copy_in(profile.path(), &source, &resource).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert_eq!(
            on_disk(root.path()),
            serde_json::json!({"interval":5000,"raw":{"$plexi_bytes":"AP8="}})
        );
        assert_eq!(open(root.path()).get("raw"), Some(vec![0, 255]));

        std::fs::remove_file(&resource.path).unwrap();
        copy_in(profile.path(), &source, &resource).unwrap();
        assert!(!resource.path.exists(), "a second run must do nothing");
    }

    #[test]
    fn copy_in_never_overwrites_existing_state() {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let source = old_file(profile.path(), root.path(), br#"{"count":[49]}"#);
        external_write(root.path(), r#"{"count":7}"#);
        copy_in(profile.path(), &source, &resource(root.path())).unwrap();
        assert_eq!(on_disk(root.path())["count"], 7);
    }

    #[test]
    fn an_unreadable_source_is_kept_and_reported() {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let source = old_file(profile.path(), root.path(), b"garbage");
        let error = copy_in(profile.path(), &source, &resource(root.path())).unwrap_err();
        assert!(error.contains("kept unchanged"), "{error}");
        assert_eq!(std::fs::read(&source).unwrap(), b"garbage");
        assert!(!resource(root.path()).path.exists());

        std::fs::write(&source, br#"{"count":[49]}"#).unwrap();
        copy_in(profile.path(), &source, &resource(root.path())).unwrap();
        assert_eq!(on_disk(root.path())["count"], 1);
    }
}
