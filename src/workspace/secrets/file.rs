//! The file-writing layer: `plexi workspace init` scaffolding and the
//! in-place upserts that keep user comments in `secrets.toml` intact.

use std::path::Path;

use super::resolver::{WorkspaceConfig, WorkspaceSecrets};

/// `plexi workspace init` scaffolds all workspace files under `channel_dir`
/// (e.g. `.plexi-alpha/` or `.plexi/` for main):
///   - `<root>/<channel_dir>/workspace.toml` with a fresh UUID (idempotent)
///   - `<root>/<channel_dir>/secrets.toml` with `fallback = true`
///   - `<root>/<channel_dir>/.gitignore` so secrets never end up in git
///
/// `channel_dir` is the dot-prefixed workspace channel directory name
/// (e.g. `.plexi-alpha`, `.plexi`, `.plexi-pr-N`).
///
/// Returns the resolved `WorkspaceConfig` so the caller can echo the UUID.
pub fn init_workspace(workspace_root: &Path, channel_dir: &str) -> Result<WorkspaceConfig, String> {
    crate::app::retired_layout::check(&workspace_root.join(channel_dir))?;
    // Write workspace.toml under the channel dir
    let ws_path = workspace_root.join(channel_dir).join("workspace.toml");
    let cfg = if ws_path.exists() {
        let raw = std::fs::read_to_string(&ws_path)
            .map_err(|e| format!("read {}: {e}", ws_path.display()))?;
        toml::from_str::<WorkspaceConfig>(&raw)
            .map_err(|e| format!("parse {}: {e}", ws_path.display()))?
    } else {
        // Create the channel dir and write a fresh workspace.toml
        let dir = workspace_root.join(channel_dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::write(&ws_path, format!("id = \"{id}\"\n"))
            .map_err(|e| format!("write {}: {e}", ws_path.display()))?;
        WorkspaceConfig { id, context: None }
    };

    // secrets.toml under the channel dir
    let secrets_path = workspace_root.join(channel_dir).join("secrets.toml");
    if !secrets_path.exists() {
        let template = "# Workspace secret routing — see issue #322.\n\
                        # fallback: when no [apps.<id>] / [default] route matches a canonical\n\
                        # secret, true allows reading plexi:user:<name>; false errors loudly.\n\
                        fallback = true\n\
                        \n\
                        # [apps.<plugin-id>]\n\
                        # OPENAI_API_KEY = \"openai_personal\"\n\
                        \n\
                        # [default]\n\
                        # GITHUB_TOKEN = \"github_personal\"\n\
                        \n\
                        # [terminal.env]\n\
                        # inject = [\"OPENAI_API_KEY\"]\n";
        std::fs::write(&secrets_path, template)
            .map_err(|e| format!("write {}: {e}", secrets_path.display()))?;
    }

    // stub plugins.toml under the channel dir
    let plugins_toml = workspace_root.join(channel_dir).join("plugins.toml");
    if !plugins_toml.exists() {
        let stub = concat!(
            "schema_version = 2\n\n",
            "# Declare workspace app dependencies here.\n",
            "# Run `plexi plugin install` in this directory to install them.\n",
            "#\n",
            "# Example:\n",
            "#\n",
            "# [[plugin]]\n",
            "# id      = \"gh-issues\"\n",
            "# source  = \"local:gh-issues\"\n",
            "# version = \"bundled\"\n",
            "#\n",
            "# [[plugin]]\n",
            "# id      = \"my-tool\"\n",
            "# source  = \"github:org/my-tool\"\n",
            "# version = \"v1.0.0\"\n",
        );
        std::fs::write(&plugins_toml, stub)
            .map_err(|e| format!("write {}: {e}", plugins_toml.display()))?;
    }

    // stub commands.toml under the channel dir
    let commands_toml = workspace_root.join(channel_dir).join("commands.toml");
    if !commands_toml.exists() {
        let stub = concat!(
            "# Workspace commands — run with: plexi run <name>\n",
            "#\n",
            "# Simple form:   build = \"cargo build\"\n",
            "# With metadata: dev = { run = \"npm run dev\", description = \"Start dev server\" }\n",
            "# With secrets:  deploy = { run = \"./deploy.sh\", secrets = [\"API_KEY\"] }\n",
            "\n",
            "[commands]\n",
            "guess = \"$PLEXI_CONFIG_DIR/scripts/guess\"\n",
        );
        std::fs::write(&commands_toml, stub)
            .map_err(|e| format!("write {}: {e}", commands_toml.display()))?;
    }

    write_gitignore_if_absent(workspace_root)?;
    Ok(cfg)
}

/// What [`renew_workspace_id`] replaced.
#[derive(Debug, PartialEq, Eq)]
pub struct RenewedWorkspace {
    pub previous_id: String,
    /// Names the folder no longer exports to its terminals.
    pub unexported: Vec<String>,
}

/// How many names the file at `path` has.
#[cfg(unix)]
fn link_count(_path: &Path, meta: &std::fs::Metadata) -> Result<u64, String> {
    Ok(std::os::unix::fs::MetadataExt::nlink(meta))
}

/// How many names the file at `path` has. Windows answers only on an open file.
#[cfg(windows)]
fn link_count(path: &Path, _meta: &std::fs::Metadata) -> Result<u64, String> {
    std::fs::File::open(path)
        .and_then(|file| cap_std::fs::File::from_std(file).metadata())
        .map(|meta| cap_fs_ext::MetadataExt::nlink(&meta))
        .map_err(|error| format!("read {}: {error}", path.display()))
}

/// Give the workspace at `root` a new id, keeping the rest of its
/// `workspace.toml`. Nothing is saved under a new id, so this needs no consent,
/// and no saved value is moved or removed. The terminal injection list came
/// with the old id and can name global secrets, so it is emptied: kept, the
/// folder would have to ask again. `None` when there is no workspace yet.
pub fn renew_workspace_id(root: &Path) -> Result<Option<RenewedWorkspace>, String> {
    let dir = root.join(crate::config::workspace_channel_dir());
    crate::app::retired_layout::check(&dir)?;
    let path = dir.join("workspace.toml");
    // A link would change the id of the folder it leads to.
    for path in [&dir, &path] {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a link, so its id belongs to another folder. Replace it with this folder's own file, then rerun.",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        }
    }
    let router = dir.join("secrets.toml");
    let unexported = match std::fs::symlink_metadata(&router) {
        // It is edited in place, which would reach its other name too.
        Ok(meta)
            if meta.file_type().is_symlink()
                || link_count(&router, &meta)? > 1 =>
        {
            return Err(format!(
                "{} is a link, so it belongs to another folder too. Replace it with this folder's own file, then rerun.",
                router.display()
            ));
        }
        Ok(_) => WorkspaceSecrets::load(root)?
            .map(|router| router.terminal.env.inject)
            .unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("read {}: {error}", router.display())),
    };
    let raw = std::fs::read_to_string(&path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let previous_id = toml::from_str::<WorkspaceConfig>(&raw)
        .map_err(|error| format!("parse {}: {error}", path.display()))?
        .id;
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|error| format!("parse {}: {error}", path.display()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let value = doc
        .get_mut("id")
        .and_then(toml_edit::Item::as_value_mut)
        .ok_or_else(|| format!("parse {}: no id", path.display()))?;
    let decor = value.decor().clone();
    *value = id.as_str().into();
    *value.decor_mut() = decor;
    // A new file in its place, so a hard link's other name keeps its id.
    let mut file = tempfile::NamedTempFile::new_in(&dir)
        .map_err(|error| format!("create in {}: {error}", dir.display()))?;
    std::io::Write::write_all(&mut file, doc.to_string().as_bytes())
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    let mode = std::fs::metadata(&path)
        .map_err(|error| format!("read {}: {error}", path.display()))?
        .permissions();
    std::fs::set_permissions(file.path(), mode)
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    for name in &unexported {
        write_terminal_env_inject(root, name, false)?;
    }
    file.persist(&path)
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    log::info!(
        "workspace_secrets: new workspace id={id} previous={previous_id} unexported={} folder={}",
        unexported.len(),
        root.display()
    );
    Ok(Some(RenewedWorkspace {
        previous_id,
        unexported,
    }))
}

/// Ensure channel-neutral plugin state cannot be committed with a context root.
///
/// App state is personal, single-user, local data — never committed, never
/// shared. Existing user rules are preserved byte-for-byte and the required
/// entry is appended only when absent.
pub(crate) fn ensure_plugin_state_gitignore(workspace_root: &Path) -> Result<(), String> {
    use std::io::Write;

    let dir = workspace_root.join(".plexi");
    std::fs::create_dir_all(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let path = dir.join(".gitignore");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    if contents.lines().any(|line| line.trim() == "plugin_states/") {
        return Ok(());
    }
    let prefix = if contents.is_empty() || contents.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("open {} for append: {error}", path.display()))?;
    file.write_all(format!("{prefix}plugin_states/\n").as_bytes())
        .map_err(|error| format!("append {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("sync {}: {error}", path.display()))
}

/// Default contents for `<root>/.plexi/.gitignore`. Anything that holds a
/// secret value or is generated host state lives here.
const GITIGNORE_TEMPLATE: &str = "# Auto-generated by plexi workspace init.\n\
                                  # Edit this file freely — re-running init never overwrites it.\n\
                                  secrets.toml\n\
                                  cache/\n\
                                  agents/*/memory/\n\
                                  agents/*/logs/\n";

/// Write `<root>/.plexi/.gitignore` only when the file does not already exist.
/// User edits to an existing file are preserved verbatim.
fn write_gitignore_if_absent(workspace_root: &Path) -> Result<(), String> {
    let dir = workspace_root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(".gitignore");
    if path.exists() {
        return Ok(());
    }
    std::fs::write(&path, GITIGNORE_TEMPLATE)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

// ── Route auto-write ─────────────────────────────────────────────────────────

/// After a `plexi secret set` Keychain write, record the canonical→friendly
/// route in `<workspace_root>/.plexi/secrets.toml` under `[default]`.
///
/// - File absent: creates it with `fallback = true` + the route.
/// - Canonical already maps to the same friendly: no-op (idempotent).
/// - Canonical maps to a different friendly: updates the existing entry in-place.
/// - Canonical not present: injects a new entry, preserving existing content.
pub fn write_default_route(
    workspace_root: &Path,
    canonical: &str,
    friendly: &str,
) -> Result<(), String> {
    let secrets_path = workspace_root
        .join(crate::config::workspace_channel_dir())
        .join("secrets.toml");

    if !secrets_path.exists() {
        let dir = workspace_root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let content = upsert_default_route_line("fallback = true\n", canonical, friendly);
        return std::fs::write(&secrets_path, content)
            .map_err(|e| format!("write {}: {e}", secrets_path.display()));
    }

    let raw = std::fs::read_to_string(&secrets_path)
        .map_err(|e| format!("read {}: {e}", secrets_path.display()))?;

    // Idempotency: bail out only when the mapping already points at the same friendly name.
    if let Ok(Some(router)) = WorkspaceSecrets::load(workspace_root) {
        if router.default.get(canonical).map(|s| s.as_str()) == Some(friendly) {
            return Ok(());
        }
    }

    // Insert or update the canonical→friendly mapping.
    let updated = upsert_default_route_line(&raw, canonical, friendly);
    std::fs::write(&secrets_path, updated)
        .map_err(|e| format!("write {}: {e}", secrets_path.display()))
}

/// Update `[terminal.env] inject = [...]` in workspace `secrets.toml`.
///
/// Injection is off for a new secret. The Secrets manager toggle is the only
/// caller that turns it on, so the TOML file stays the durable source of
/// policy. Agent panes never receive these names (`withhold_terminal_secrets`).
pub fn write_terminal_env_inject(
    workspace_root: &Path,
    canonical: &str,
    enabled: bool,
) -> Result<(), String> {
    let secrets_path = workspace_root
        .join(crate::config::workspace_channel_dir())
        .join("secrets.toml");

    if !secrets_path.exists() {
        let dir = workspace_root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let inject = if enabled {
            format!("  \"{canonical}\",\n")
        } else {
            String::new()
        };
        let content = format!("fallback = true\n\n[terminal.env]\ninject = [\n{inject}]\n");
        return std::fs::write(&secrets_path, content)
            .map_err(|e| format!("write {}: {e}", secrets_path.display()));
    }

    let raw = std::fs::read_to_string(&secrets_path)
        .map_err(|e| format!("read {}: {e}", secrets_path.display()))?;

    let at = |error| format!("{}: {error}", secrets_path.display());
    let mut names = WorkspaceSecrets::parse(&raw).map_err(at)?.terminal.env.inject;
    let already_present = names.iter().any(|name| name == canonical);
    if enabled && !already_present {
        names.push(canonical.to_string());
    } else if !enabled && already_present {
        names.retain(|name| name != canonical);
    } else {
        return Ok(());
    }

    let updated = set_terminal_env_inject(&raw, &names).map_err(at)?;
    std::fs::write(&secrets_path, updated)
        .map_err(|e| format!("write {}: {e}", secrets_path.display()))
}

/// Insert or update `canonical = "friendly"` in the `[default]` section of a
/// raw `secrets.toml` string, creating the section if absent.
/// If an existing `canonical = "..."` line is found, it is replaced in-place.
/// All other content and comments are preserved.
fn upsert_default_route_line(raw: &str, canonical: &str, friendly: &str) -> String {
    let canonical = toml_edit::Key::new(canonical);
    let entry_line = format!("{canonical} = {}", toml_edit::Value::from(friendly));
    let lines: Vec<&str> = raw.lines().collect();
    let trailing_newline = raw.ends_with('\n');

    if let Some(start) = lines.iter().position(|l| {
        let t = l.trim();
        t == "[default]" || (t.starts_with("[default]") && t[9..].trim_start().starts_with('#'))
    }) {
        // End of section: next uncommented table header, or EOF.
        let end = lines[start + 1..]
            .iter()
            .position(|l| {
                let t = l.trim();
                t.starts_with('[') && !t.starts_with('#')
            })
            .map(|p| start + 1 + p)
            .unwrap_or(lines.len());

        // Check for an existing entry for this canonical key and replace it if found.
        let canonical_prefix = format!("{canonical} = ");
        let existing = lines[start + 1..end]
            .iter()
            .position(|l| l.trim().starts_with(&canonical_prefix))
            .map(|p| start + 1 + p);

        let result = if let Some(idx) = existing {
            let mut parts: Vec<&str> = Vec::with_capacity(lines.len());
            parts.extend_from_slice(&lines[..idx]);
            parts.push(&entry_line);
            parts.extend_from_slice(&lines[idx + 1..]);
            parts
        } else {
            // No existing entry — append inside section before next section header.
            let mut parts: Vec<&str> = Vec::with_capacity(lines.len() + 1);
            parts.extend_from_slice(&lines[..end]);
            parts.push(&entry_line);
            parts.extend_from_slice(&lines[end..]);
            parts
        };

        let joined = result.join("\n");
        if trailing_newline {
            format!("{joined}\n")
        } else {
            joined
        }
    } else {
        // No [default] section — append one.
        let base = raw.trim_end_matches('\n');
        format!("{base}\n\n[default]\n{entry_line}\n")
    }
}

/// `raw` with its terminal injection list holding exactly `names`, however the
/// list is written. Comments and everything else stay. Refused when the result
/// would not read back as that.
fn set_terminal_env_inject(raw: &str, names: &[String]) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut =
        raw.parse().map_err(|error| format!("parse secrets.toml: {error}"))?;
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for key in ["terminal", "env"] {
        if !table.contains_key(key) {
            let mut added = toml_edit::Table::new();
            added.set_implicit(true);
            table.insert(key, added.into());
        }
        table = table
            .get_mut(key)
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| format!("secrets.toml: {key} is not a table"))?;
    }
    if !table.contains_key("inject") {
        table.insert("inject", toml_edit::Array::new().into());
    }
    let list = table
        .get_mut("inject")
        .and_then(toml_edit::Item::as_array_mut)
        .ok_or("secrets.toml: inject is not a list")?;
    list.retain(|value| value.as_str().is_some_and(|value| names.iter().any(|name| name == value)));
    for name in names {
        if !list.iter().any(|value| value.as_str() == Some(name)) {
            list.push(name);
        }
    }
    let updated = doc.to_string();
    if WorkspaceSecrets::parse(&updated)?.terminal.env.inject != names {
        return Err("secrets.toml: the terminal list could not be edited".into());
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_config_load_or_init_writes_uuid_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let cfg = init_workspace(tmp.path(), &channel_dir).expect("load_or_init");
        assert!(uuid::Uuid::parse_str(&cfg.id).is_ok());
        // Idempotent — second call returns the same id.
        let cfg2 = init_workspace(tmp.path(), &channel_dir).expect("second load");
        assert_eq!(cfg.id, cfg2.id);
    }

    #[test]
    fn init_workspace_creates_workspace_and_secrets_files() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        init_workspace(tmp.path(), &channel_dir).expect("init_workspace");
        assert!(tmp
            .path()
            .join(&channel_dir)
            .join("workspace.toml")
            .is_file());
        let secrets_raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        // Generated secrets.toml must parse cleanly with the required field.
        let parsed = WorkspaceSecrets::parse(&secrets_raw).expect("template parses");
        assert!(parsed.fallback);
    }

    #[test]
    fn init_writes_gitignore_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let gitignore = tmp.path().join(&channel_dir).join(".gitignore");
        assert!(!gitignore.exists());

        init_workspace(tmp.path(), &channel_dir).expect("init_workspace");

        assert!(
            gitignore.is_file(),
            "init must create {channel_dir}/.gitignore"
        );
        let raw = std::fs::read_to_string(&gitignore).unwrap();
        assert!(raw.contains("secrets.toml"), "got: {raw}");
        assert!(raw.contains("cache/"), "got: {raw}");
    }

    #[test]
    fn init_preserves_existing_gitignore() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let dir = tmp.path().join(&channel_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gitignore = dir.join(".gitignore");
        let custom = "# my own rules\nfoo\nbar\n";
        std::fs::write(&gitignore, custom).unwrap();

        init_workspace(tmp.path(), &channel_dir).expect("init_workspace");

        let raw = std::fs::read_to_string(&gitignore).unwrap();
        assert_eq!(
            raw, custom,
            "init must NOT overwrite an existing .gitignore"
        );
    }

    #[test]
    fn plugin_state_gitignore_preserves_rules_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let neutral_dir = tmp.path().join(".plexi");
        std::fs::create_dir_all(&neutral_dir).unwrap();
        let gitignore = neutral_dir.join(".gitignore");
        std::fs::write(&gitignore, "# personal\ncustom/\n").unwrap();

        ensure_plugin_state_gitignore(tmp.path()).expect("first ensure");
        ensure_plugin_state_gitignore(tmp.path()).expect("second ensure");

        assert_eq!(
            std::fs::read_to_string(gitignore).unwrap(),
            "# personal\ncustom/\nplugin_states/\n"
        );
    }

    /// Stint 1887: a duplicated folder takes its own id in one step, keeps the
    /// rest of its file, and reaches none of the original's values.
    #[test]
    fn a_new_id_parts_a_copy_from_its_original() {
        use crate::broker::gate::PermissionMonitor;
        use crate::workspace::secrets::{
            bind_workspace, FolderAccess, InMemoryKeychain, NonDestructiveStore, SecretStore,
        };
        let parent = tempfile::tempdir().unwrap();
        let (original, copy) = (parent.path().join("original"), parent.path().join("copy"));
        let channel = crate::config::workspace_channel_dir();
        assert_eq!(renew_workspace_id(&original), Ok(None), "no workspace yet");
        let old = init_workspace(&original, &channel).unwrap().id;
        let file = |root: &Path| root.join(&channel).join("workspace.toml");
        std::fs::create_dir_all(copy.join(&channel)).unwrap();
        let text = format!("# mine\nid = \"{old}\" # kept\n\n[context]\nname = \"App\"\n");
        std::fs::write(file(&copy), &text).unwrap();
        let untouched = std::fs::read_to_string(file(&original)).unwrap();

        let store = InMemoryKeychain::new();
        store.set(&format!("plexi:{old}:NAME"), "canary").unwrap();
        let monitor = PermissionMonitor::ephemeral();
        monitor.allow_secret_folder_for_test(&original, &old);
        assert!(matches!(
            bind_workspace(&monitor, &store, &old, &copy, 0),
            Ok(FolderAccess::Held(_))
        ));

        std::fs::write(
            copy.join(&channel).join("secrets.toml"),
            "fallback = true # mine\n\n[terminal.env]\ninject = [\"NAME\", \"GLOBAL\"]\n",
        )
        .unwrap();
        let renewed = renew_workspace_id(&copy).unwrap().unwrap();
        assert_eq!(renewed.previous_id, old);
        assert_eq!(renewed.unexported, ["NAME", "GLOBAL"]);
        let router = WorkspaceSecrets::load(&copy).unwrap().unwrap();
        assert!(router.terminal.env.inject.is_empty());
        let new = init_workspace(&copy, &channel).unwrap().id;
        assert_ne!(new, old);
        assert_eq!(std::fs::read_to_string(file(&copy)).unwrap(), text.replace(&old, &new));
        assert_eq!(std::fs::read_to_string(file(&original)).unwrap(), untouched);
        assert!(matches!(
            bind_workspace(&monitor, &store, &new, &copy, 0),
            Ok(FolderAccess::Empty { new_id: true })
        ));
        assert!(store.get(&format!("plexi:{old}:NAME")).unwrap().is_some());

        // Another folder's file reached through a link is not changed.
        let linked = parent.path().join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(original.join(&channel), linked.join(&channel)).unwrap();
        assert!(renew_workspace_id(&linked).is_err());
        std::fs::remove_file(file(&copy)).unwrap();
        std::os::unix::fs::symlink(file(&original), file(&copy)).unwrap();
        assert!(renew_workspace_id(&copy).is_err());
        std::fs::remove_file(file(&copy)).unwrap();
        std::fs::hard_link(file(&original), file(&copy)).unwrap();
        assert!(renew_workspace_id(&copy).unwrap().is_some());
        assert_eq!(std::fs::read_to_string(file(&original)).unwrap(), untouched);
        let router = copy.join(&channel).join("secrets.toml");
        std::fs::remove_file(&router).unwrap();
        std::os::unix::fs::symlink(original.join(&channel).join("secrets.toml"), &router).unwrap();
        assert!(renew_workspace_id(&copy).is_err(), "the original's list is not edited");
        std::fs::remove_file(&router).unwrap();
        std::fs::write(file(&copy), "id = [").unwrap();
        assert!(renew_workspace_id(&copy).is_err());
    }

    /// The standing ruling made effective: in a real git repository, a state
    /// file under `<root>/.plexi/plugin_states/` must be invisible to git after
    /// the ensure runs — a user cannot accidentally commit their plugin state.
    #[test]
    fn plugin_state_gitignore_is_effective_in_a_real_repo() {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-q"]).status.success(), "git init");

        ensure_plugin_state_gitignore(repo.path()).expect("ensure gitignore");
        let state_dir = repo.path().join(".plexi").join("plugin_states");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("todo.json"), b"{\"k\":1}").unwrap();

        let check = git(&["check-ignore", "-q", ".plexi/plugin_states/todo.json"]);
        assert!(
            check.status.success(),
            "git must ignore the state file (check-ignore exit {:?})",
            check.status.code()
        );
        let status = git(&["status", "--porcelain"]);
        let listing = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(
            !listing.contains("plugin_states"),
            "git status must not surface plugin state: {listing:?}"
        );
    }

    // ── write_default_route tests ──────────────────────────────────────────────

    #[test]
    fn write_default_route_creates_file_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        write_default_route(tmp.path(), "AGE", "AGE").expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert!(raw.contains("fallback = true"), "missing fallback: {raw}");
        assert!(raw.contains("[default]"), "missing section: {raw}");
        assert!(raw.contains("AGE = \"AGE\""), "missing route: {raw}");
        WorkspaceSecrets::parse(&raw).expect("created file must parse");
    }

    #[test]
    fn write_default_route_idempotent_when_route_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n[default]\nAGE = \"AGE\"\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();
        write_default_route(tmp.path(), "AGE", "AGE").expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        // Content must not grow — no duplicate entries.
        assert_eq!(
            raw.matches("AGE = \"AGE\"").count(),
            1,
            "duplicate entry: {raw}"
        );
    }

    #[test]
    fn write_default_route_appends_to_existing_default_section() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n[default]\nGITHUB_TOKEN = \"gh_personal\"\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();
        write_default_route(tmp.path(), "AGE", "AGE").expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert!(
            raw.contains("GITHUB_TOKEN = \"gh_personal\""),
            "existing entry lost: {raw}"
        );
        assert!(raw.contains("AGE = \"AGE\""), "new entry missing: {raw}");
        WorkspaceSecrets::parse(&raw).expect("file must still parse");
    }

    #[test]
    fn write_default_route_appends_new_section_when_none_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n# [default]\n# GITHUB_TOKEN = \"gh\"\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();
        write_default_route(tmp.path(), "AGE", "AGE").expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert!(raw.contains("[default]"), "section missing: {raw}");
        assert!(raw.contains("AGE = \"AGE\""), "entry missing: {raw}");
        WorkspaceSecrets::parse(&raw).expect("file must parse");
    }

    #[test]
    fn write_default_route_with_alias_writes_friendly_name() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        write_default_route(tmp.path(), "OPENAI_API_KEY", "openai_personal")
            .expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert!(
            raw.contains("OPENAI_API_KEY = \"openai_personal\""),
            "route wrong: {raw}"
        );
    }

    #[test]
    fn write_default_route_updates_existing_entry_when_alias_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n[default]\nOPENAI_API_KEY = \"old_alias\"\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();
        write_default_route(tmp.path(), "OPENAI_API_KEY", "new_alias").expect("should succeed");
        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert!(
            raw.contains("OPENAI_API_KEY = \"new_alias\""),
            "updated entry missing: {raw}"
        );
        assert!(!raw.contains("old_alias"), "stale entry not removed: {raw}");
        WorkspaceSecrets::parse(&raw).expect("must parse");
    }

    #[test]
    fn write_terminal_env_inject_creates_file_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();

        write_terminal_env_inject(tmp.path(), "OPENROUTER_API_KEY", true).expect("should succeed");

        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        let parsed = WorkspaceSecrets::parse(&raw).expect("must parse");
        assert!(parsed.fallback);
        assert_eq!(
            parsed.terminal.env.inject,
            vec!["OPENROUTER_API_KEY".to_string()]
        );
    }

    #[test]
    fn write_terminal_env_inject_adds_and_removes_name() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n[default]\nOPENAI_API_KEY = \"openai\"\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();

        write_terminal_env_inject(tmp.path(), "OPENAI_API_KEY", true).expect("enable");
        write_terminal_env_inject(tmp.path(), "OPENROUTER_API_KEY", true).expect("enable");
        write_terminal_env_inject(tmp.path(), "OPENAI_API_KEY", false).expect("disable");

        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        let parsed = WorkspaceSecrets::parse(&raw).expect("must parse");
        assert_eq!(
            parsed.default.get("OPENAI_API_KEY").map(String::as_str),
            Some("openai")
        );
        assert_eq!(
            parsed.terminal.env.inject,
            vec!["OPENROUTER_API_KEY".to_string()]
        );
    }

    /// The list is edited where it stands. A second `[terminal.env]` would make
    /// the file unreadable.
    fn edits_terminal_list(list: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let id = init_workspace(tmp.path(), &channel_dir).unwrap().id;
        let path = tmp.path().join(&channel_dir).join("secrets.toml");
        let text = format!("# top\nfallback = true\n{list}\n[default] # routes\nA = \"a\"\n");
        std::fs::write(&path, text).unwrap();
        let injected = || {
            let raw = std::fs::read_to_string(&path).unwrap();
            for comment in ["# top", "# mine", "[default] # routes"] {
                assert!(raw.contains(comment), "{comment}: {raw}");
            }
            let router = WorkspaceSecrets::parse(&raw).unwrap_or_else(|e| panic!("{e}: {raw}"));
            assert_eq!(router.default["A"], "a");
            router.terminal.env.inject
        };
        write_terminal_env_inject(tmp.path(), "C", true).unwrap();
        assert_eq!(injected(), ["A", "B", "C"]);
        write_terminal_env_inject(tmp.path(), "B", false).unwrap();
        assert_eq!(injected(), ["A", "C"]);
        let renewed = renew_workspace_id(tmp.path()).unwrap().unwrap();
        assert_eq!(renewed.unexported, ["A", "C"]);
        assert!(injected().is_empty());
        assert_ne!(init_workspace(tmp.path(), &channel_dir).unwrap().id, id);
    }

    #[test]
    fn a_dotted_terminal_list_is_edited() {
        edits_terminal_list("terminal.env.inject = [\"A\", \"B\"] # mine\n");
    }

    #[test]
    fn a_spaced_terminal_list_is_edited() {
        edits_terminal_list("[ terminal.env ] # mine\ninject = [\n  \"A\", # first\n  \"B\",\n]\n");
    }

    #[test]
    fn an_inline_terminal_list_is_edited() {
        edits_terminal_list("[terminal] # mine\nenv = { inject = [\"A\", \"B\"] }\n");
        edits_terminal_list("terminal = { env = { inject = [\"A\", \"B\"] } } # mine\n");
    }

    #[test]
    fn a_terminal_list_under_a_bare_terminal_table_is_added() {
        let raw = "fallback = true\n[terminal] # mine\n[default]\nA = \"a\"\n";
        let out = set_terminal_env_inject(raw, &["A".into()]).unwrap();
        assert!(out.contains("[terminal] # mine"), "{out}");
        assert_eq!(WorkspaceSecrets::parse(&out).unwrap().terminal.env.inject, ["A"]);
    }

    /// A file that cannot be edited safely is left as it was, id included.
    #[test]
    fn a_terminal_list_that_cannot_be_edited_is_refused() {
        for text in [
            "fallback = true\n[terminal.env]\ninject = [\n",
            "[terminal.env]\ninject = [\"A\"]\n",
            "fallback = true\nterminal = [[[\"A\"]]]\n",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let channel_dir = crate::config::workspace_channel_dir();
            let id = init_workspace(tmp.path(), &channel_dir).unwrap().id;
            let path = tmp.path().join(&channel_dir).join("secrets.toml");
            std::fs::write(&path, text).unwrap();
            assert!(write_terminal_env_inject(tmp.path(), "B", true).is_err(), "{text}");
            assert!(renew_workspace_id(tmp.path()).is_err(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            let now = crate::workspace::secrets::WorkspaceConfig::load(tmp.path());
            assert_eq!(now.unwrap().unwrap().id, id);
        }
    }

    #[test]
    fn write_terminal_env_inject_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        let initial = "fallback = true\n\n[terminal.env]\ninject = [\n  \"OPENAI_API_KEY\",\n]\n";
        std::fs::write(tmp.path().join(&channel_dir).join("secrets.toml"), initial).unwrap();

        write_terminal_env_inject(tmp.path(), "OPENAI_API_KEY", true).expect("enable");

        let raw =
            std::fs::read_to_string(tmp.path().join(&channel_dir).join("secrets.toml")).unwrap();
        assert_eq!(
            raw.matches("OPENAI_API_KEY").count(),
            1,
            "duplicate entry: {raw}"
        );
    }

    #[test]
    fn upsert_default_route_line_appends_when_no_section() {
        let raw = "fallback = true\n";
        let out = upsert_default_route_line(raw, "X", "x_alias");
        assert!(out.contains("[default]"), "{out}");
        assert!(out.contains("X = \"x_alias\""), "{out}");
        WorkspaceSecrets::parse(&out).expect("must parse: {out}");
    }

    #[test]
    fn upsert_default_route_line_inserts_before_next_section() {
        let raw = "fallback = true\n\n[default]\nA = \"a\"\n\n[apps.foo]\nB = \"b\"\n";
        let out = upsert_default_route_line(raw, "C", "c");
        // C must appear inside [default], before [plugins.foo]
        let default_pos = out.find("[default]").unwrap();
        let apps_pos = out.find("[apps.foo]").unwrap();
        let c_pos = out.find("C = \"c\"").unwrap();
        assert!(
            c_pos > default_pos && c_pos < apps_pos,
            "C not in [default]: {out}"
        );
        WorkspaceSecrets::parse(&out).expect("must parse");
    }

    #[test]
    fn upsert_default_route_line_handles_inline_comment_on_section_header() {
        let raw = "fallback = true\n\n[default] # route table\nA = \"a\"\n";
        let out = upsert_default_route_line(raw, "B", "b_alias");
        assert!(out.contains("B = \"b_alias\""), "entry missing: {out}");
        assert!(
            out.contains("[default] # route table"),
            "header modified: {out}"
        );
        WorkspaceSecrets::parse(&out).expect("must parse");
    }

    #[test]
    fn upsert_default_route_line_replaces_existing_entry() {
        let raw = "fallback = true\n\n[default]\nFOO = \"old\"\nBAR = \"bar\"\n";
        let out = upsert_default_route_line(raw, "FOO", "new");
        assert!(out.contains("FOO = \"new\""), "replacement missing: {out}");
        assert!(
            !out.contains("FOO = \"old\""),
            "old entry not removed: {out}"
        );
        assert!(out.contains("BAR = \"bar\""), "sibling entry lost: {out}");
        WorkspaceSecrets::parse(&out).expect("must parse");
    }
}
