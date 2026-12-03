//! The one migration from `.plexi/app_states/` (JSON or Markdown files) to
//! `.plexi/plugin_states/` (JSON only), stint 1864.
//!
//! It runs once per `.plexi` tier folder, the first time anything addresses
//! plugin state there ([`super::plugin_state::PluginState::resolve`] is the
//! single caller). The old folder's presence is the only trigger, and the
//! migration ends by moving that folder whole into
//! `plugin_states/.app_states-backup`, so a second run finds nothing to do.
//! The backup sits inside the git-ignored `plugin_states/`, and its leading dot
//! keeps it out of the plugin id space.
//!
//! Per file in the old folder:
//! - `<id>.json` is copied byte for byte.
//! - `todo.md` becomes the Todo item list ([`todo_items_from_markdown`]).
//! - any other `<id>.md` becomes `{"document": "<text>"}`, the exact object the
//!   host handed that plugin when it read Markdown state.
//! - when `<id>.json` and `<id>.md` both exist, the newer modification time
//!   wins (a tie goes to the JSON) and the other is reported as superseded and
//!   kept only in the backup.
//! - an existing `plugin_states/<id>.json` wins; the old file stays in the
//!   backup and is reported as a conflict.
//! - a file that cannot be read stays in the backup and is reported.
//!
//! Delete this module, and the backup it leaves, once no supported release
//! reads `app_states/`.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The folder this migration retires. Nothing else may name it.
const OLD_DIR: &str = "app_states";
/// The backup folder name inside `plugin_states/`.
const BACKUP_DIR: &str = ".app_states-backup";
/// The Todo plugin's id: the one plugin whose Markdown has a JSON shape.
const TODO_ID: &str = "todo";

/// Serializes migrations inside one process; two tiers never share a folder,
/// but two panes resolving the same tier at once must not both copy.
static MIGRATING: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MigrationReport {
    /// File names written into `plugin_states/`.
    pub(crate) migrated: Vec<String>,
    /// Old files whose target already existed; the target was kept.
    pub(crate) conflicts: Vec<String>,
    /// Same-stem `.json`/`.md` pairs: (older file skipped, newer file kept).
    pub(crate) superseded: Vec<(String, String)>,
    /// Old files that could not be read, with the reason.
    pub(crate) unreadable: Vec<(String, String)>,
    /// Where the old folder now lives, when this run moved it.
    pub(crate) backup: Option<PathBuf>,
}

/// Migrate `<plexi_dir>/app_states` into `<plexi_dir>/plugin_states` if the
/// old folder exists. A no-op returning an empty report otherwise.
pub(crate) fn migrate(plexi_dir: &Path) -> Result<MigrationReport, String> {
    let old = plexi_dir.join(OLD_DIR);
    if std::fs::symlink_metadata(&old).is_err() {
        return Ok(MigrationReport::default());
    }
    let _guard = MIGRATING.lock().unwrap_or_else(|error| error.into_inner());
    let report = migrate_locked(plexi_dir, &old)?;
    if report.backup.is_some() {
        log::info!(
            "plugin_state_migration: {} migrated={:?} conflicts={:?} unreadable={:?} backup={}",
            plexi_dir.display(),
            report.migrated,
            report.conflicts,
            report.unreadable,
            report.backup.as_deref().unwrap_or(Path::new("")).display()
        );
    }
    for name in &report.conflicts {
        log::warn!(
            "plugin_state_migration: {}/{OLD_DIR}/{name} not migrated: plugin_states already holds \
             that plugin's state; the old file is kept in the backup",
            plexi_dir.display()
        );
    }
    for (skipped, kept) in &report.superseded {
        log::warn!(
            "plugin_state_migration: {dir}/{OLD_DIR}/{skipped} not migrated: {dir}/{OLD_DIR}/{kept} \
             is newer and was migrated instead; the older file is kept in the backup",
            dir = plexi_dir.display()
        );
    }
    for (name, reason) in &report.unreadable {
        log::warn!(
            "plugin_state_migration: {}/{OLD_DIR}/{name} could not be read ({reason}); \
             it is kept in the backup",
            plexi_dir.display()
        );
    }
    Ok(report)
}

fn migrate_locked(plexi_dir: &Path, old: &Path) -> Result<MigrationReport, String> {
    let metadata = match std::fs::symlink_metadata(old) {
        Ok(metadata) => metadata,
        // Another process finished first.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MigrationReport::default())
        }
        Err(error) => return Err(format!("inspect {}: {error}", old.display())),
    };
    if !metadata.is_dir() {
        return Err(format!(
            "{} is not a real directory (a symlink or a file); plugin state there was not \
             migrated. Move its files into {} by hand",
            old.display(),
            plexi_dir
                .join(super::state_scope::UserDataKind::PluginStates.dir())
                .display()
        ));
    }
    let new = plexi_dir.join(super::state_scope::UserDataKind::PluginStates.dir());
    std::fs::create_dir_all(&new).map_err(|error| format!("create {}: {error}", new.display()))?;

    let mut names: Vec<String> = std::fs::read_dir(old)
        .map_err(|error| format!("list {}: {error}", old.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    // JSON before Markdown, so a tie keeps the JSON.
    names.sort_by_key(|name| (!name.ends_with(".json"), name.clone()));

    let mut report = MigrationReport::default();
    // A plugin with both `<id>.json` and `<id>.md` keeps whichever was written last.
    let mut skipped = std::collections::HashSet::new();
    for name in &names {
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        let markdown = format!("{id}.md");
        if !names.contains(&markdown) {
            continue;
        }
        let modified = |file: &str| {
            std::fs::metadata(old.join(file))
                .and_then(|metadata| metadata.modified())
                .map_err(|error| {
                    format!("modification time of {}: {error}", old.join(file).display())
                })
        };
        if modified(&markdown)? > modified(name)? {
            report.superseded.push((name.clone(), markdown));
            skipped.insert(name.clone());
        } else {
            report.superseded.push((markdown.clone(), name.clone()));
            skipped.insert(markdown);
        }
    }
    names.retain(|name| !skipped.contains(name));
    for name in names {
        let source = old.join(&name);
        let (id, converted) = if let Some(id) = name.strip_suffix(".json") {
            (
                id,
                std::fs::read(&source).map_err(|error| error.to_string()),
            )
        } else if let Some(id) = name.strip_suffix(".md") {
            let text = std::fs::read(&source)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    String::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())
                });
            (id, text.and_then(|text| markdown_to_json(id, &text)))
        } else {
            continue;
        };
        let bytes = match converted {
            Ok(bytes) => bytes,
            Err(reason) => {
                report.unreadable.push((name, reason));
                continue;
            }
        };
        let target = new.join(format!("{id}.json"));
        if std::fs::symlink_metadata(&target).is_ok() {
            report.conflicts.push(name);
            continue;
        }
        crate::platform::fs::atomic_write(&target, &bytes)?;
        report.migrated.push(format!("{id}.json"));
    }

    let backup = free_backup_path(&new);
    std::fs::rename(old, &backup)
        .map_err(|error| format!("move {} to {}: {error}", old.display(), backup.display()))?;
    rewrite_gitignore(plexi_dir)?;
    report.backup = Some(backup);
    Ok(report)
}

fn free_backup_path(new: &Path) -> PathBuf {
    let mut candidate = new.join(BACKUP_DIR);
    let mut attempt = 2;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = new.join(format!("{BACKUP_DIR}.{attempt}"));
        attempt += 1;
    }
    candidate
}

fn markdown_to_json(id: &str, text: &str) -> Result<Vec<u8>, String> {
    let value = if id == TODO_ID {
        json!({ "items": todo_items_from_markdown(text) })
    } else {
        json!({ "document": text })
    };
    serde_json::to_vec_pretty(&value).map_err(|error| format!("serialize state JSON: {error}"))
}

/// Every non-blank line becomes one Todo item, in order, so no line is lost:
/// a checklist line (`- [ ] a`, `* [x] b`, loose spacing) keeps its text and
/// done flag, and any other line becomes an open item holding the line as
/// written. Migrated items carry no `body`. Ids follow the Todo contract: 8
/// lowercase hex characters, unique within the list.
pub(crate) fn todo_items_from_markdown(text: &str) -> Vec<Value> {
    static CHECKLIST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*[-*]\s*\[\s*([xX]?)\s*\]\s*(.*)$").expect("checklist regex")
    });
    let mut ids = std::collections::HashSet::new();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (item_text, done) = match CHECKLIST.captures(line) {
                Some(captures) => (captures[2].trim_end().to_string(), !captures[1].is_empty()),
                None => (line.trim().to_string(), false),
            };
            let id = loop {
                let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
                if ids.insert(id.clone()) {
                    break id;
                }
            };
            Value::Object(Map::from_iter([
                ("id".into(), Value::String(id)),
                ("text".into(), Value::String(item_text)),
                ("done".into(), Value::Bool(done)),
            ]))
        })
        .collect()
}

/// Swap the old `app_states/` ignore line for `plugin_states/`, keeping every
/// other line byte for byte.
fn rewrite_gitignore(plexi_dir: &Path) -> Result<(), String> {
    let path = plexi_dir.join(".gitignore");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let old_line = format!("{OLD_DIR}/");
    if !contents.lines().any(|line| line.trim() == old_line) {
        return Ok(());
    }
    let new_line = format!("{}/", super::state_scope::UserDataKind::PluginStates.dir());
    let has_new = contents.lines().any(|line| line.trim() == new_line);
    let mut replaced = false;
    let rewritten: String = contents
        .split_inclusive('\n')
        .filter_map(|line| {
            if line.trim() != old_line {
                return Some(line.to_string());
            }
            if has_new || replaced {
                return None;
            }
            replaced = true;
            Some(line.replacen(&old_line, &new_line, 1))
        })
        .collect();
    crate::platform::fs::atomic_write(&path, rewritten.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in fs::read_dir(&next).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let relative = path.strip_prefix(dir).unwrap().display().to_string();
                    out.push((relative, fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    fn seed(plexi: &Path) {
        let old = plexi.join("app_states");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("todo.md"), "- [ ] buy milk\n- [x] ship it\n").unwrap();
        fs::write(
            old.join("com.plexi.sysmon.json"),
            b"{\n  \"view\": \"cpu\"\n}",
        )
        .unwrap();
        fs::write(old.join("notes-lite.md"), "# Notes\n\nfree text\n").unwrap();
        fs::write(
            plexi.join(".gitignore"),
            "secrets.toml\napp_states/\ncache/\n",
        )
        .unwrap();
    }

    fn json_at(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn migrates_markdown_todo_and_json_state_once_and_keeps_a_backup() {
        let root = tempfile::tempdir().unwrap();
        let plexi = root.path().join(".plexi");
        seed(&plexi);
        let report = migrate(&plexi).unwrap();

        assert_eq!(
            report.migrated,
            ["com.plexi.sysmon.json", "notes-lite.json", "todo.json"]
        );
        assert!(report.conflicts.is_empty() && report.unreadable.is_empty());
        let new = plexi.join("plugin_states");
        assert!(
            !plexi.join("app_states").exists(),
            "old folder must be gone"
        );
        assert_eq!(
            fs::read(new.join("com.plexi.sysmon.json")).unwrap(),
            b"{\n  \"view\": \"cpu\"\n}",
            "JSON state is copied byte for byte"
        );
        assert_eq!(
            json_at(&new.join("notes-lite.json")),
            json!({ "document": "# Notes\n\nfree text\n" })
        );
        let todo = json_at(&new.join("todo.json"));
        let items = todo["items"].as_array().unwrap();
        let shape: Vec<_> = items
            .iter()
            .map(|item| (item["text"].clone(), item["done"].clone()))
            .collect();
        assert_eq!(
            shape,
            [
                (json!("buy milk"), json!(false)),
                (json!("ship it"), json!(true))
            ]
        );
        for item in items {
            let id = item["id"].as_str().unwrap();
            assert!(id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(item.get("body").is_none(), "migrated items carry no body");
        }
        assert_ne!(items[0]["id"], items[1]["id"]);

        let backup = new.join(".app_states-backup");
        assert_eq!(report.backup.as_deref(), Some(backup.as_path()));
        assert_eq!(
            fs::read_to_string(backup.join("todo.md")).unwrap(),
            "- [ ] buy milk\n- [x] ship it\n",
            "the original stays in the backup"
        );
        assert_eq!(
            fs::read_to_string(plexi.join(".gitignore")).unwrap(),
            "secrets.toml\nplugin_states/\ncache/\n"
        );

        let before = tree(&plexi);
        assert_eq!(migrate(&plexi).unwrap(), MigrationReport::default());
        assert_eq!(tree(&plexi), before, "a second run changes nothing");
    }

    #[test]
    fn todo_markdown_loses_no_line() {
        let items = todo_items_from_markdown(
            "# Groceries\n\n- [ ] milk\n  *[X]   eggs  \nremember the receipt\n",
        );
        let shape: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item["text"].as_str().unwrap(),
                    item["done"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("# Groceries", false),
                ("milk", false),
                ("eggs", true),
                ("remember the receipt", false),
            ]
        );
    }

    #[test]
    fn an_unreadable_source_is_kept_and_reported() {
        let root = tempfile::tempdir().unwrap();
        let plexi = root.path().join(".plexi");
        let old = plexi.join("app_states");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("todo.md"), [0xff, 0xfe, b'x']).unwrap();
        fs::write(old.join("other.json"), b"{}").unwrap();

        let report = migrate(&plexi).unwrap();
        assert_eq!(report.migrated, ["other.json"]);
        assert_eq!(
            report.unreadable,
            [("todo.md".to_string(), "not valid UTF-8".to_string())]
        );
        assert!(!plexi.join("plugin_states/todo.json").exists());
        assert_eq!(
            fs::read(plexi.join("plugin_states/.app_states-backup/todo.md")).unwrap(),
            [0xff, 0xfe, b'x']
        );
    }

    #[test]
    fn existing_new_state_wins_and_the_old_file_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let plexi = root.path().join(".plexi");
        fs::create_dir_all(plexi.join("plugin_states/.app_states-backup")).unwrap();
        fs::write(plexi.join("plugin_states/todo.json"), b"{\"items\":[]}").unwrap();
        let old = plexi.join("app_states");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("todo.md"), "- [ ] stale\n").unwrap();

        let report = migrate(&plexi).unwrap();
        assert_eq!(report.conflicts, ["todo.md"]);
        assert_eq!(
            fs::read(plexi.join("plugin_states/todo.json")).unwrap(),
            b"{\"items\":[]}"
        );
        assert_eq!(
            fs::read_to_string(plexi.join("plugin_states/.app_states-backup.2/todo.md")).unwrap(),
            "- [ ] stale\n",
            "a second backup never overwrites the first"
        );
    }

    fn set_mtime(path: &Path, seconds: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| {
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
            })
            .unwrap();
    }

    #[test]
    fn the_newer_of_a_json_and_markdown_pair_wins_and_the_other_is_reported() {
        for (json_mtime, md_mtime, winner) in [(1_000, 2_000, "md"), (2_000, 1_000, "json")] {
            let root = tempfile::tempdir().unwrap();
            let plexi = root.path().join(".plexi");
            let old = plexi.join("app_states");
            fs::create_dir_all(&old).unwrap();
            fs::write(
                old.join("todo.json"),
                br#"{"items":[{"text":"stale json"}]}"#,
            )
            .unwrap();
            fs::write(old.join("todo.md"), "- [ ] live markdown\n").unwrap();
            set_mtime(&old.join("todo.json"), json_mtime);
            set_mtime(&old.join("todo.md"), md_mtime);

            let report = migrate(&plexi).unwrap();
            let migrated = fs::read_to_string(plexi.join("plugin_states/todo.json")).unwrap();
            if winner == "md" {
                assert!(migrated.contains("live markdown"), "{migrated}");
                assert_eq!(
                    report.superseded,
                    [("todo.json".to_string(), "todo.md".to_string())]
                );
            } else {
                assert!(migrated.contains("stale json"), "{migrated}");
                assert_eq!(
                    report.superseded,
                    [("todo.md".to_string(), "todo.json".to_string())]
                );
            }
            assert!(report.conflicts.is_empty());
            assert!(plexi
                .join("plugin_states/.app_states-backup/todo.json")
                .exists());
            assert!(plexi
                .join("plugin_states/.app_states-backup/todo.md")
                .exists());
        }
    }

    #[test]
    fn a_tier_without_the_old_folder_is_untouched() {
        let root = tempfile::tempdir().unwrap();
        let plexi = root.path().join(".plexi");
        fs::create_dir_all(&plexi).unwrap();
        assert_eq!(migrate(&plexi).unwrap(), MigrationReport::default());
        assert!(!plexi.join("plugin_states").exists());
    }
}
