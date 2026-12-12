pub mod edit;
pub(crate) mod profile_format;
pub(crate) mod profile_home;
mod profile_name;
pub(crate) mod test_hooks;
pub mod watcher;

pub(crate) use profile_home::{profile_home, profile_home_or_exit};
pub(crate) use profile_name::require_source_profile;
pub use profile_name::{ProfileName, ProfileSelection};

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// ── Config validation (#1116) ───────────────────────────────────────────────

#[derive(Debug)]
pub enum ConfigDiagnostic {
    WorkspaceGlobalOnly {
        path: String,
        key: String,
    },
    ReadError {
        path: String,
        error: String,
    },
    ParseError {
        path: String,
        error: String,
    },
    UnknownKey {
        path: String,
        table: String,
        key: String,
    },
    DeprecatedSection {
        path: String,
        section: String,
        hint: String,
        /// true → error (config key completely removed); false → warning (migration path still works).
        error: bool,
    },
    InvalidKeyBinding {
        path: String,
        error: String,
    },
    InvalidValue {
        path: String,
        key: String,
        error: String,
    },
    MisplacedTable {
        path: String,
        table: String,
        source_file: &'static str,
        target_config_path: String,
    },
}

impl ConfigDiagnostic {
    pub fn is_error(&self) -> bool {
        match self {
            Self::ReadError { .. }
            | Self::ParseError { .. }
            | Self::InvalidKeyBinding { .. }
            | Self::InvalidValue { .. } => true,
            Self::DeprecatedSection { error, .. } => *error,
            Self::UnknownKey { .. }
            | Self::MisplacedTable { .. }
            | Self::WorkspaceGlobalOnly { .. } => false,
        }
    }

    /// True when a hot reload should keep the current config: the file cannot
    /// be parsed, or a key binding conflicts. Other errors name a key the
    /// loader skips while applying the rest of the file.
    pub fn blocks_reload(&self) -> bool {
        matches!(
            self,
            Self::ReadError { .. } | Self::ParseError { .. } | Self::InvalidKeyBinding { .. }
        )
    }
}

impl std::fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkspaceGlobalOnly { path, key } => write!(
                f,
                "{path}: `{key}` is global-only and ignored in workspace config"
            ),
            Self::ReadError { path, error } => write!(f, "{path}: read error: {error}"),
            Self::ParseError { path, error } => write!(f, "{path}: {error}"),
            Self::InvalidKeyBinding { path, error } => write!(f, "{path}: {error}"),
            Self::InvalidValue { path, key, error } => write!(f, "{path}: {key} {error}"),
            Self::MisplacedTable {
                path,
                table,
                source_file,
                target_config_path,
            } => write!(
                f,
                "{path}: [{table}] is ignored in {source_file}; put it in {target_config_path}"
            ),
            Self::UnknownKey { path, table, key } => {
                if table.is_empty() {
                    write!(f, "{path}: unknown key `{key}`")?;
                } else {
                    write!(f, "{path}: unknown key `{key}` in [{table}]")?;
                }
                if let Some(new_key) = renamed_key(table, key) {
                    write!(f, "; renamed, use `{new_key}` instead")?;
                }
                Ok(())
            }
            Self::DeprecatedSection {
                path,
                section,
                hint,
                error,
            } => {
                let severity = if *error { "error" } else { "warning" };
                write!(f, "{path}: {severity}: `{section}` is deprecated. {hint}")
            }
        }
    }
}

const KNOWN_TOP_LEVEL: &[&str] = &[
    "core_only",
    "config_version",
    "font_size",
    "ui_scale",
    "theme_preset",
    "theme",
    "attention",
    "effects",
    "terminal",
    "log",
    "notifications",
    "ai",
    "confirm_quit",
    "confirm_close",
    "confirm_context_close",
    "keybindings",
    "keys",
    "focus_history_depth",
    "agents",
    "cli",
    "explorer",
    "marketplace",
    "cloud",
    "permissions",
    "file_handlers",
    "views",
    "experiments",
    "pane_gap",
    "pane_corner_radius",
    "pane_title_font_size",
    "osc_pane_title",
];
const KNOWN_AGENTS: &[&str] = &[
    "restore_mode",
    "standby_scrollback_lines",
    "stalled_after_secs",
    "stale_failure_hours",
    "os_notifications",
];
const KNOWN_CLI: &[&str] = &["tips"];
const KNOWN_VIEW: &[&str] = &["placement"];
const KNOWN_EXPLORER: &[&str] = &["show_hidden", "folders_first", "sort", "columns"];
const KNOWN_PERMISSIONS: &[&str] = &[
    "soft_grant_days",
    "assistant_mode",
    "default_posture",
    "allow",
    "ask",
    "deny",
];
const KNOWN_THEME: &[&str] = &[
    "pip_working",
    "pip_idle",
    "pip_blocked",
    "pip_dim",
    "state_preset",
    "state_working",
    "state_waiting",
    "state_blocked",
    "state_needs_you",
    "state_interrupted",
    "state_error",
    "preset",
    "bg_darkest",
    "bg_sidebar",
    "bg_toolbar",
    "terminal_bg",
    "bg_hover",
    "bg_sidebar_hover",
    "bg_active",
    "text_primary",
    "text_dim",
    "text_section",
    "accent",
    "border",
    "foreground",
    "background",
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright_black",
    "bright_red",
    "bright_green",
    "bright_yellow",
    "bright_blue",
    "bright_magenta",
    "bright_cyan",
    "bright_white",
    "bright_foreground",
];
const KNOWN_TERMINAL: &[&str] = &["minimum_contrast", "open_in_plexi"];
const KNOWN_EFFECTS: &[&str] = &["crt", "ghost", "ghost_opacity"];
const KNOWN_LOG: &[&str] = &["level", "retention_days"];
const KNOWN_CLOUD: &[&str] = &["retain_local_history"];
const KNOWN_NOTIFICATIONS: &[&str] = &["enabled", "focus_mode", "sound"];
const KNOWN_AI: &[&str] = &["per_app_daily_usd", "global_daily_usd", "client"];
/// `[agents]` keys removed by the named-entry cut. Never read; only named in errors.
const RETIRED_AGENT_KEYS: &[&str] = &["low", "medium", "high"];

/// The shipped template's `[agents.default]` entry as an `[agents.<name>]` table, paste-ready.
pub fn agent_snippet(name: &str) -> String {
    let template: toml::Table = CONFIG_TEMPLATE
        .parse()
        .expect("scripts/default-config.toml parses");
    let entry = template
        .get("agents")
        .and_then(|agents| agents.get(DEFAULT_AGENT_ENTRY))
        .expect("scripts/default-config.toml ships [agents.default]");
    let snippet = toml::Table::from_iter([(
        "agents".to_string(),
        toml::Value::Table(toml::Table::from_iter([(name.to_string(), entry.clone())])),
    )]);
    toml::to_string(&snippet).expect("serialize the agents snippet")
}

/// Why a removed key no longer works, with the entry that replaces it.
fn retired_key_error(path: &str) -> String {
    format!(
        "was removed; use named [agents.<name>] entries. Add this to {path}:\n{}",
        agent_snippet(DEFAULT_AGENT_ENTRY)
    )
}
const KNOWN_MARKETPLACE: &[&str] = &[
    "registry_url",
    "cdn_url",
    "submit_url",
    "account_backend",
    "account_email",
];
/// The account token goes only to the compiled-in account host (stint 1288).
const RETIRED_ACCOUNT_URL_ERROR: &str =
    "was removed: Plexi sends the account token only to plexiapp.com, so a config line cannot move it. Delete this line.";
/// Diagnostics for config text about to be written to `path`. Lets `config set`
/// refuse a value the loader would reject.
/// The settings `data` gives, as a host load would read them.
pub(crate) fn parse_text(data: &str) -> PlexiConfig {
    parse_config_lenient(data, Path::new("config.toml")).0
}

pub(crate) fn validate_text(data: &str, path: &Path) -> Vec<ConfigDiagnostic> {
    parse_config_lenient(data, path).1
}

fn key_binding_errors(config: &PlexiConfig) -> Vec<String> {
    let bindings = crate::host::keys::build_key_bindings(config.keybindings.as_ref());
    let mut errors = bindings.conflicts();
    if let Some(user_keys) = config.keys.as_ref() {
        errors.extend(crate::host::keys::validate_user_keys(user_keys, &bindings));
    }
    errors
}

/// Key binding errors of `global` with `workspace` overlaid, the way the host
/// loads them.
fn merged_key_binding_errors(global: &PlexiConfig, workspace: PlexiConfig) -> Vec<String> {
    let mut merged = global.clone();
    merged.overlay(workspace);
    key_binding_errors(&merged)
}

/// Key binding errors that exist only once `workspace` is overlaid on `global`.
/// Errors either file has alone are left to [`validate_from_path`] and
/// [`validate_workspace_from_path`].
pub fn validate_merged_key_bindings(global: &Path, workspace: &Path) -> Vec<ConfigDiagnostic> {
    let (global_cfg, _) = validate_file(global);
    let (workspace_cfg, _) = validate_file(workspace);
    let mut already_reported = key_binding_errors(&global_cfg);
    already_reported.extend(key_binding_errors(&workspace_cfg));
    let diags: Vec<_> = merged_key_binding_errors(&global_cfg, workspace_cfg)
        .into_iter()
        .filter(|error| !already_reported.contains(error))
        .map(|error| ConfigDiagnostic::InvalidKeyBinding {
            path: format!("{} + {}", global.display(), workspace.display()),
            error,
        })
        .collect();
    log::info!(
        "config: checked merged key bindings global={} workspace={} errors={}",
        global.display(),
        workspace.display(),
        diags.len()
    );
    diags
}

pub fn validate_from_path(path: &Path) -> Vec<ConfigDiagnostic> {
    let (config, mut diags) = validate_file(path);
    diags.extend(key_binding_errors(&config).into_iter().map(|error| {
        ConfigDiagnostic::InvalidKeyBinding {
            path: path.display().to_string(),
            error,
        }
    }));
    diags
}

/// [`validate_from_path`] for a workspace config, which the host only ever
/// loads over `global`: a chord `global` freed is free here too.
pub fn validate_workspace_from_path(global: &Path, workspace: &Path) -> Vec<ConfigDiagnostic> {
    let (global_cfg, _) = validate_file(global);
    let (workspace_cfg, mut diags) = validate_file(workspace);
    let alone = key_binding_errors(&workspace_cfg);
    let merged = merged_key_binding_errors(&global_cfg, workspace_cfg);
    diags.extend(
        alone
            .into_iter()
            .filter(|error| merged.contains(error))
            .map(|error| ConfigDiagnostic::InvalidKeyBinding {
                path: workspace.display().to_string(),
                error,
            }),
    );
    diags
}

/// Parse `path` and report everything wrong with it except its key bindings.
/// A missing or unreadable file yields the default config.
fn validate_file(path: &Path) -> (PlexiConfig, Vec<ConfigDiagnostic>) {
    let path_str = path.display().to_string();

    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Default::default(),
        Err(e) => {
            return (
                PlexiConfig::default(),
                vec![ConfigDiagnostic::ReadError {
                    path: path_str,
                    error: e.to_string(),
                }],
            );
        }
    };

    parse_config_lenient(&data, path)
}

/// Parse config text the way the host loads it: every valid setting is kept,
/// and each retired, unknown, or invalid key is reported. Retired `[ai]` keys,
/// keys whose value does not deserialize, and `[file_handlers]` entries whose
/// spec is rejected are dropped, so one bad key falls back to its default
/// instead of discarding the file. Only a TOML syntax error, which leaves no
/// key structure to recover, yields the default config.
fn parse_config_lenient(data: &str, path: &Path) -> (PlexiConfig, Vec<ConfigDiagnostic>) {
    let (mut cfg, mut diags) = deserialize_config_lenient(data, path);
    retain_valid_file_handlers(&mut cfg, &path.display().to_string(), &mut diags);
    retain_valid_agent_entries(&mut cfg, &path.display().to_string(), &mut diags);
    (cfg, diags)
}

/// Drop each `[agents.<name>]` entry that [`AgentEntryConfig::validate`]
/// rejects, naming the entry field, so a bad entry is never launched.
fn retain_valid_agent_entries(
    cfg: &mut PlexiConfig,
    path_str: &str,
    diags: &mut Vec<ConfigDiagnostic>,
) {
    let Some(agents) = cfg.agents.as_mut() else {
        return;
    };
    agents.entries.retain(|name, entry| match entry.validate() {
        Ok(_) => true,
        Err((field, error)) => {
            log::info!("config: agents.{name} rejected: {field} {error}");
            diags.push(ConfigDiagnostic::InvalidValue {
                path: path_str.to_string(),
                key: format!("agents.{name}.{field}"),
                error: format!("{error}; entry ignored"),
            });
            false
        }
    });
}

/// Drop each `[file_handlers]` entry whose spec
/// [`crate::app::file_handlers::FileHandler::parse`] rejects, reporting it as
/// an invalid value so the setting is never accepted and then ignored.
fn retain_valid_file_handlers(
    cfg: &mut PlexiConfig,
    path_str: &str,
    diags: &mut Vec<ConfigDiagnostic>,
) {
    let Some(handlers) = cfg.file_handlers.as_mut() else {
        return;
    };
    let mut rejected: Vec<(String, String)> = handlers
        .iter()
        .filter_map(|(ext, spec)| {
            crate::app::file_handlers::FileHandler::parse(spec)
                .err()
                .map(|err| (ext.clone(), err))
        })
        .collect();
    rejected.sort();
    for (ext, err) in rejected {
        handlers.remove(&ext);
        log::info!("config: file_handlers.{ext} rejected: {err}");
        diags.push(ConfigDiagnostic::InvalidValue {
            path: path_str.to_string(),
            key: format!("file_handlers.{ext}"),
            error: format!("is invalid and was ignored ({err})"),
        });
    }
}

/// Deserialize config text, dropping keys whose value does not deserialize.
/// See [`parse_config_lenient`].
fn deserialize_config_lenient(data: &str, path: &Path) -> (PlexiConfig, Vec<ConfigDiagnostic>) {
    let path_str = path.display().to_string();
    let mut table: toml::Table = match toml::from_str(data) {
        Ok(table) => table,
        Err(e) => {
            return (
                PlexiConfig::default(),
                vec![ConfigDiagnostic::ParseError {
                    path: path_str,
                    error: e.to_string(),
                }],
            );
        }
    };
    let mut diags = key_diagnostics(&table, path, &path_str);

    // Unknown and retired keys never fail deserialization, so a clean parse of
    // the original text is the config exactly as written.
    if let Ok(cfg) = toml::from_str::<PlexiConfig>(data) {
        return (cfg, diags);
    }

    // Adding a canonical ID to a config that uses its old spelling should
    // update the binding. Serde treats both keys as a duplicate field.
    if let Some(bindings) = table.get_mut("keybindings").and_then(toml::Value::as_table_mut) {
        for &(id, alias) in KEYBINDING_ALIASES {
            if bindings.contains_key(id) {
                bindings.remove(alias);
            }
        }
    }

    let mut legacy = match table.get("ai") {
        Some(toml::Value::Table(ai)) => legacy_ai_keys(ai),
        _ => Vec::new(),
    };
    legacy.extend(agent_scalar_keys_to_drop(&table));
    for key in legacy {
        let segments: Vec<String> = key.split('.').map(str::to_string).collect();
        remove_key_path(&mut table, &segments);
    }

    // Each pass drops at least one key, so the key count bounds the loop.
    for _ in 0..=count_keys(&table) {
        let error = match toml::Value::Table(table.clone()).try_into::<PlexiConfig>() {
            Ok(cfg) => return (cfg, diags),
            Err(e) => e,
        };
        let Some((segments, message)) = find_invalid_key(&table, &[]) else {
            diags.push(ConfigDiagnostic::ParseError {
                path: path_str,
                error: error.to_string(),
            });
            return (PlexiConfig::default(), diags);
        };
        remove_key_path(&mut table, &segments);
        diags.push(ConfigDiagnostic::InvalidValue {
            path: path_str.clone(),
            key: segments.join("."),
            error: format!("is invalid and was ignored ({message})"),
        });
    }
    diags.push(ConfigDiagnostic::ParseError {
        path: path_str,
        error: "could not isolate the invalid keys; using defaults".into(),
    });
    (PlexiConfig::default(), diags)
}

/// Deserialize a config containing only `tree`, returning serde's message on failure.
fn probe_config(tree: toml::Table) -> Result<(), String> {
    toml::Value::Table(tree)
        .try_into::<PlexiConfig>()
        .map(drop)
        .map_err(|e| e.message().trim().to_string())
}

/// A table holding `value` at `segments` and nothing else.
fn isolate_key(segments: &[String], value: toml::Value) -> toml::Table {
    let mut value = value;
    for segment in segments[1..].iter().rev() {
        let mut parent = toml::Table::new();
        parent.insert(segment.clone(), value);
        value = toml::Value::Table(parent);
    }
    let mut root = toml::Table::new();
    root.insert(segments[0].clone(), value);
    root
}

/// The first key under `prefix` whose value fails to deserialize on its own,
/// narrowed to the deepest such key. A table is only narrowed when it is valid
/// empty; otherwise it has required fields and is reported as a whole.
fn find_invalid_key(table: &toml::Table, prefix: &[String]) -> Option<(Vec<String>, String)> {
    for (key, value) in table {
        let mut segments = prefix.to_vec();
        segments.push(key.clone());
        let Err(message) = probe_config(isolate_key(&segments, value.clone())) else {
            continue;
        };
        if let toml::Value::Table(inner) = value {
            let empty = toml::Value::Table(toml::Table::new());
            if probe_config(isolate_key(&segments, empty)).is_ok() {
                if let Some(found) = find_invalid_key(inner, &segments) {
                    return Some(found);
                }
            }
        }
        return Some((segments, message));
    }
    None
}

fn remove_key_path(table: &mut toml::Table, segments: &[String]) {
    match segments {
        [] => {}
        [leaf] => {
            table.remove(leaf);
        }
        [head, rest @ ..] => {
            if let Some(toml::Value::Table(inner)) = table.get_mut(head) {
                remove_key_path(inner, rest);
            }
        }
    }
}

fn count_keys(table: &toml::Table) -> usize {
    table
        .values()
        .map(|value| match value {
            toml::Value::Table(inner) => 1 + count_keys(inner),
            _ => 1,
        })
        .sum()
}

/// Structural diagnostics for a parsed config table: unknown, misplaced,
/// deprecated, and retired keys, plus `[experiments]` validation.
fn key_diagnostics(table: &toml::Table, path: &Path, path_str: &str) -> Vec<ConfigDiagnostic> {
    let mut diags = Vec::new();
    let path_str = path_str.to_string();
    let target_commands_path = matching_commands_display_path(path);
    for key in table.keys() {
        if KNOWN_COMMANDS_TOP_LEVEL.contains(&key.as_str()) {
            diags.push(ConfigDiagnostic::MisplacedTable {
                path: path_str.clone(),
                table: key.clone(),
                source_file: "config.toml",
                target_config_path: target_commands_path.clone(),
            });
        } else if !KNOWN_TOP_LEVEL.contains(&key.as_str()) && key != "models" {
            diags.push(ConfigDiagnostic::UnknownKey {
                path: path_str.clone(),
                table: String::new(),
                key: key.clone(),
            });
        }
    }

    if table
        .get("experiments")
        .and_then(toml::Value::as_table)
        .is_some_and(|t| t.contains_key("relay"))
    {
        diags.push(ConfigDiagnostic::InvalidValue {
            path: path_str.clone(),
            key: "experiments.relay".into(),
            error: "was removed; delete this key".into(),
        });
    }
    if table.contains_key("experiments") {
        if let Err(error) = experiments_from_path(path) {
            diags.push(ConfigDiagnostic::ParseError {
                path: path_str.clone(),
                error,
            });
        }
    }

    if let Some(toml::Value::Table(t)) = table.get("attention") {
        check_unknown_keys(
            t,
            "attention",
            &["style", "intensity", "dock"],
            &path_str,
            &mut diags,
        );
    }
    if let Some(toml::Value::Table(t)) = table.get("theme") {
        check_unknown_keys(t, "theme", KNOWN_THEME, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("effects") {
        check_unknown_keys(t, "effects", KNOWN_EFFECTS, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("terminal") {
        check_unknown_keys(t, "terminal", KNOWN_TERMINAL, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("log") {
        check_unknown_keys(t, "log", KNOWN_LOG, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("notifications") {
        check_unknown_keys(
            t,
            "notifications",
            KNOWN_NOTIFICATIONS,
            &path_str,
            &mut diags,
        );
    }
    if let Some(toml::Value::Table(t)) = table.get("ai") {
        check_unknown_keys(t, "ai", KNOWN_AI, &path_str, &mut diags);
        for key in legacy_ai_keys(t) {
            diags.push(ConfigDiagnostic::InvalidValue {
                path: path_str.clone(),
                key,
                error: LEGACY_AI_ERROR.into(),
            });
        }
    }
    if table.contains_key("models") {
        diags.push(ConfigDiagnostic::InvalidValue {
            path: path_str.clone(),
            key: "models".into(),
            error: retired_key_error(&path_str),
        });
    }
    if let Some(toml::Value::Table(t)) = table.get("keybindings") {
        check_unknown_keys(t, "keybindings", KNOWN_KEYBINDINGS, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("agents") {
        for (key, value) in t {
            if value.is_table() || KNOWN_AGENTS.contains(&key.as_str()) {
                continue;
            }
            if RETIRED_AGENT_KEYS.contains(&key.as_str()) {
                diags.push(ConfigDiagnostic::InvalidValue {
                    path: path_str.clone(),
                    key: format!("agents.{key}"),
                    error: retired_key_error(&path_str),
                });
            } else {
                diags.push(ConfigDiagnostic::UnknownKey {
                    path: path_str.clone(),
                    table: "agents".into(),
                    key: key.clone(),
                });
            }
        }
    }
    if let Some(toml::Value::Table(t)) = table.get("cli") {
        check_unknown_keys(t, "cli", KNOWN_CLI, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("explorer") {
        check_unknown_keys(t, "explorer", KNOWN_EXPLORER, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("views") {
        for (view, value) in t {
            if !crate::pane_ops::create::is_builtin_view_id(view) {
                diags.push(ConfigDiagnostic::UnknownKey {
                    path: path_str.clone(),
                    table: "views".to_string(),
                    key: view.clone(),
                });
            } else if let toml::Value::Table(view_table) = value {
                let section = format!("views.{view}");
                check_unknown_keys(view_table, &section, KNOWN_VIEW, &path_str, &mut diags);
            }
        }
    }
    if let Some(toml::Value::Table(t)) = table.get("marketplace") {
        for key in t.keys() {
            if key == "account_url" {
                diags.push(ConfigDiagnostic::InvalidValue {
                    path: path_str.clone(),
                    key: "marketplace.account_url".into(),
                    error: RETIRED_ACCOUNT_URL_ERROR.into(),
                });
            } else if !KNOWN_MARKETPLACE.contains(&key.as_str()) {
                diags.push(ConfigDiagnostic::UnknownKey {
                    path: path_str.clone(),
                    table: "marketplace".into(),
                    key: key.clone(),
                });
            }
        }
    }
    if let Some(toml::Value::Table(t)) = table.get("cloud") {
        check_unknown_keys(t, "cloud", KNOWN_CLOUD, &path_str, &mut diags);
    }
    if let Some(toml::Value::Table(t)) = table.get("permissions") {
        check_unknown_keys(t, "permissions", KNOWN_PERMISSIONS, &path_str, &mut diags);
    }
    if table.contains_key("quick_note") {
        diags.push(ConfigDiagnostic::DeprecatedSection {
            path: path_str.clone(),
            section: "quick_note".to_string(),
            hint: "Quick note now saves directly to notes/inbox/ — remove the [[quick_note.destinations]] section from your config. See https://plexiapp.com/docs/config".to_string(),
            error: true,
        });
    }
    if table.contains_key("theme_preset") {
        diags.push(ConfigDiagnostic::DeprecatedSection {
            path: path_str.clone(),
            section: "theme_preset".to_string(),
            hint: "Use [theme] preset = \"name\" instead. See https://plexiapp.com/docs/config"
                .to_string(),
            error: false, // still works via fallback; migrate at your convenience
        });
    }
    diags
}

/// `[agents]` scalars that are neither settings nor entries (retired tier
/// commands and typos). Already reported; dropped so they cannot be read as an
/// entry.
fn agent_scalar_keys_to_drop(table: &toml::Table) -> Vec<String> {
    let Some(toml::Value::Table(agents)) = table.get("agents") else {
        return Vec::new();
    };
    agents
        .iter()
        .filter(|(key, value)| !value.is_table() && !KNOWN_AGENTS.contains(&key.as_str()))
        .map(|(key, _)| format!("agents.{key}"))
        .collect()
}

fn legacy_ai_keys(ai: &toml::map::Map<String, toml::Value>) -> Vec<String> {
    let mut keys = Vec::new();
    if ai.contains_key("backend") {
        keys.push("ai.backend".to_string());
    }
    for (provider, value) in ai {
        if provider == "backend" {
            continue;
        }
        if matches!(provider.as_str(), "openrouter" | "ollama" | "local") {
            if let Some(table) = value.as_table() {
                for key in table.keys() {
                    keys.push(format!("ai.{provider}.{key}"));
                }
            } else {
                keys.push(format!("ai.{provider}"));
            }
        } else if value
            .as_table()
            .is_some_and(|table| table.contains_key("api_key_env"))
        {
            // Providers outside the retired built-in set can still carry the
            // old credential field. Reject it here rather than letting TOML
            // deserialization silently discard an unknown provider table.
            keys.push(format!("ai.{provider}.api_key_env"));
        }
    }
    keys
}

fn legacy_ai_error(data: &str) -> Option<String> {
    let value: toml::Value = toml::from_str(data).ok()?;
    let ai = value.get("ai")?.as_table()?;
    legacy_ai_keys(ai)
        .into_iter()
        .next()
        .map(|key| format!("{key} {LEGACY_AI_ERROR}"))
}

const LEGACY_AI_ERROR: &str =
    "is no longer supported; use named [agents.<name>] entries with harness = \"pi\" instead (provider = \"openai-compatible\" with base_url for Ollama, LM Studio or another local server)";

const KNOWN_COMMANDS_TOP_LEVEL: &[&str] = &["commands", "secrets"];

/// Format the matching `config.toml` display path for a `commands.toml` path:
/// `~/.plexi-<channel>/config.toml` for the global commands file, or
/// `<repo>/.plexi-<channel>/config.toml` for a workspace commands file.
pub fn matching_config_display_path(commands_path: &Path) -> String {
    if commands_path == crate::cli::global_commands_path() {
        format!("~/{}/config.toml", workspace_channel_dir())
    } else {
        commands_path
            .with_file_name("config.toml")
            .display()
            .to_string()
    }
}

/// Format the matching `commands.toml` display path for a `config.toml` path.
pub fn matching_commands_display_path(cfg_path: &Path) -> String {
    if cfg_path == config_path() {
        format!("~/{}/commands.toml", workspace_channel_dir())
    } else {
        cfg_path
            .with_file_name("commands.toml")
            .display()
            .to_string()
    }
}

pub fn validate_commands_from_path(path: &Path) -> Vec<ConfigDiagnostic> {
    let path_str = path.display().to_string();
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            return vec![ConfigDiagnostic::ReadError {
                path: path_str,
                error: e.to_string(),
            }];
        }
    };
    validate_commands_from_str(&data, path)
}

pub fn validate_commands_from_str(data: &str, path: &Path) -> Vec<ConfigDiagnostic> {
    let mut diags = Vec::new();
    let path_str = path.display().to_string();

    if let Err(e) = toml::from_str::<crate::cli::PlexiCommands>(data) {
        diags.push(ConfigDiagnostic::ParseError {
            path: path_str,
            error: e.to_string(),
        });
        return diags;
    }

    if let Ok(value) = toml::from_str::<toml::Value>(data) {
        if let Some(table) = value.as_table() {
            let target_config_path = matching_config_display_path(path);
            for (key, val) in table {
                if KNOWN_COMMANDS_TOP_LEVEL.contains(&key.as_str()) {
                    continue;
                }
                if KNOWN_TOP_LEVEL.contains(&key.as_str()) || val.is_table() {
                    diags.push(ConfigDiagnostic::MisplacedTable {
                        path: path_str.clone(),
                        table: key.clone(),
                        source_file: "commands.toml",
                        target_config_path: target_config_path.clone(),
                    });
                } else {
                    diags.push(ConfigDiagnostic::UnknownKey {
                        path: path_str.clone(),
                        table: String::new(),
                        key: key.clone(),
                    });
                }
            }
        }
    }

    diags
}

/// Keys removed by the plugin rename. Never accepted; only named in diagnostics.
fn renamed_key(table: &str, key: &str) -> Option<&'static str> {
    match (table, key) {
        ("keybindings", "force_reload_app") => Some("force_reload_view"),
        _ => None,
    }
}

fn check_unknown_keys(
    table: &toml::map::Map<String, toml::Value>,
    section: &str,
    known: &[&str],
    path: &str,
    diags: &mut Vec<ConfigDiagnostic>,
) {
    for key in table.keys() {
        if !known.contains(&key.as_str()) {
            diags.push(ConfigDiagnostic::UnknownKey {
                path: path.to_string(),
                table: section.to_string(),
                key: key.clone(),
            });
        }
    }
}

macro_rules! keybindings_config {
    ($($id:ident [$($alias:literal),*]: $mode:ident $default:tt => $action:expr, $context:ident, $exact:literal, $no_repeat:literal;
        $visibility:ident($($spec:tt)*);)*) => {
        const KNOWN_KEYBINDINGS: &[&str] = &[$(stringify!($id), $($alias,)*)*];
        const KEYBINDING_ALIASES: &[(&str, &str)] = &[$($((stringify!($id), $alias),)*)*];
        #[cfg(test)]
        const CANONICAL_KEYBINDINGS: &[&str] = &[$(stringify!($id),)*];

        /// Optional chord overrides by stable command ID.
        #[cfg_attr(test, derive(Serialize))]
        #[derive(Deserialize, Default, Clone)]
        pub struct KeybindingsConfig {
            $(
                $(#[serde(alias = $alias)])*
                pub $id: Option<String>,
            )*
        }

        impl KeybindingsConfig {
            fn overlay(&mut self, other: Self) {
                $(if other.$id.is_some() {
                    self.$id = other.$id;
                })*
            }
        }
    };
}
crate::host::keys::commands!(keybindings_config);

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct PlexiConfig {
    /// Disable all plugins for this host session. Profile-only; restart required.
    pub core_only: Option<bool>,
    pub config_version: Option<u32>,
    pub font_size: Option<f32>,
    /// App-wide UI scale (browser-style zoom). Default 1.0; clamped on use.
    pub ui_scale: Option<f32>,
    /// Inter-pane gap width in pixels. Default: 4.0. Clamped to [0.0, 20.0].
    pub pane_gap: Option<f32>,
    /// Pane corner radius in points. Default: 6 (the shared pane style token).
    pub pane_corner_radius: Option<u8>,
    /// Pane title bar font size. Default: 11.0. Clamped to [6.0, 32.0].
    pub pane_title_font_size: Option<f32>,
    /// Apply OSC 0/1/2 title sequences from terminal processes as pane names.
    /// Defaults to true; set false to keep terminal pane names manual-only.
    pub osc_pane_title: Option<bool>,
    pub theme_preset: Option<String>,
    pub theme: Option<ThemeConfig>,
    pub attention: Option<AttentionConfig>,
    pub effects: Option<EffectsConfig>,
    pub terminal: Option<TerminalConfig>,
    pub log: Option<LogConfig>,
    pub notifications: Option<NotificationsConfig>,
    pub ai: Option<AiConfig>,
    /// Set to false to quit immediately on Cmd+Q without triple-press confirmation (default: true).
    pub confirm_quit: Option<bool>,
    /// Set to false to close panes immediately on Cmd+W without a confirmation dialog (default: true).
    pub confirm_close: Option<bool>,
    /// Set to false to close contexts immediately on Cmd+Shift+W without a confirmation dialog (default: true).
    pub confirm_context_close: Option<bool>,
    pub keybindings: Option<KeybindingsConfig>,
    /// User-command shortcut bindings (`[keys] "<chord>" = "run:<command>"`).
    pub keys: Option<std::collections::HashMap<String, String>>,
    pub focus_history_depth: Option<usize>,
    pub agents: Option<AgentsConfig>,
    pub cli: Option<CliConfig>,
    /// Explorer view preferences (`[explorer]`). Global config only.
    pub explorer: Option<ExplorerConfig>,
    pub marketplace: Option<MarketplaceConfig>,
    /// Optional cloud link (`[cloud]`). Local use never reads this. See
    /// [`CloudConfig`].
    pub cloud: Option<CloudConfig>,
    /// Permissions broker settings (`[permissions]`).
    pub permissions: Option<PermissionsConfig>,
    /// Per-extension file-open handlers (`[file_handlers]`). Keys are bare,
    /// lowercase extensions (`md`, not `.md`); values are `kind:value` handler
    /// specs resolved by [`crate::app::file_handlers::FileHandler`]:
    ///   `app:<id>` — open in a Plexi plugin by registry id
    ///   `os`       — hand to the OS default opener (`open` / `xdg-open`)
    /// Any other spec, including `cmd:<command>`, is reported at load and
    /// dropped.
    /// A user entry overrides any manifest-declared `file_types` association.
    /// Unmapped extensions fall through to manifest associations, then builtin
    /// media players, then the OS default.
    pub file_handlers: Option<std::collections::HashMap<String, String>>,
    /// Built-in view settings (`[views.<id>]`), keyed by built-in view id.
    pub views: Option<std::collections::HashMap<String, ViewConfig>>,
}

pub const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh"];

/// The `[agents.<name>]` entry the Assistant, plugin AI and `pane new --agent`
/// use when nothing names one.
pub const DEFAULT_AGENT_ENTRY: &str = "default";

/// One `[agents.<name>]` entry as written. A Pi entry (`harness = "pi"`) names
/// the provider, model and thinking level Plexi routes through its proxy and
/// secret store; any other entry is a launch command and carries no model id.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentEntryConfig {
    /// `"pi"` for a Plexi-owned Pi entry. Omit for a launch-command entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Pi entries: model registry provider, e.g. `openrouter`. Required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Pi entries: provider model identifier. Required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Pi entries: `off`, `minimal`, `low`, `medium`, `high`, or `xhigh`. Required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// `provider = "openai-compatible"` entries: the API root that serves `chat/completions`, e.g. `http://localhost:11434/v1`. Required for that provider, refused for any other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `provider = "openai-compatible"` entries: name of the Plexi secret holding the endpoint's key. Not accepted: Plexi sends a provider key only to OpenRouter, so omit it for a keyless endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_secret: Option<String>,
    /// Command entries: the shell command that launches the agent CLI. Required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// The provider of a Pi entry that sends requests to a `base_url` it names.
pub const OPENAI_COMPATIBLE_PROVIDER: &str = "openai-compatible";

/// A Pi model target Plexi owns.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PiTarget {
    pub provider: String,
    pub model: String,
    pub thinking: String,
    /// Set exactly when `provider` is [`OPENAI_COMPATIBLE_PROVIDER`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// Where Plexi sends a Pi target's model requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRoute {
    /// OpenRouter, with the host's OpenRouter key.
    OpenRouter,
    /// A keyless OpenAI-compatible endpoint; `chat_url` is its `chat/completions` URL.
    OpenAiCompatible { chat_url: String },
}

/// A usable `base_url`: an http(s) URL with a host and no credentials,
/// query or fragment, since the URL is logged and shown in errors.
fn validate_base_url(raw: &str) -> Result<String, String> {
    let url = url::Url::parse(raw).map_err(|error| format!("{raw:?} is not a URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!(
            "{raw:?} must be an http:// or https:// URL with a host"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("must not carry credentials; keys never go in config".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!("{raw:?} must not have a query or fragment"));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

impl PiTarget {
    /// The route the Assistant proxy and plugin AI use for this target, or why
    /// Plexi cannot route it (a provider only Pi itself can reach).
    pub fn route(&self) -> Result<ModelRoute, String> {
        match (self.provider.as_str(), self.base_url.as_deref()) {
            ("openrouter", None) => Ok(ModelRoute::OpenRouter),
            (OPENAI_COMPATIBLE_PROVIDER, Some(base_url)) => Ok(ModelRoute::OpenAiCompatible {
                chat_url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            }),
            (provider, _) => Err(format!(
                "provider {provider:?} is reached by Pi itself; the Assistant and plugin AI route only \"openrouter\" and \"{OPENAI_COMPATIBLE_PROVIDER}\""
            )),
        }
    }

    /// Pi 1.7 launch flags for this target.
    pub fn launch_args(&self) -> [String; 6] {
        [
            "--provider".into(),
            self.provider.clone(),
            "--model".into(),
            self.model.clone(),
            "--thinking".into(),
            self.thinking.clone(),
        ]
    }
}

/// A validated `[agents.<name>]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEntry {
    Pi(PiTarget),
    Command(String),
}

impl AgentEntryConfig {
    /// The validated entry, or the offending field and the reason.
    pub fn validate(&self) -> Result<AgentEntry, (&'static str, String)> {
        let token = |field: &'static str, value: &Option<String>| match value.as_deref() {
            None => Err((
                field,
                "is required for a harness = \"pi\" entry".to_string(),
            )),
            Some(v) if v.is_empty() || v.chars().any(char::is_whitespace) => Err((
                field,
                "must be a non-empty string without whitespace".to_string(),
            )),
            Some(v) => Ok(v.to_string()),
        };
        match self.harness.as_deref() {
            Some("pi") => {
                if self.command.is_some() {
                    return Err((
                        "command",
                        "is not allowed on a harness = \"pi\" entry; Plexi launches Pi itself"
                            .into(),
                    ));
                }
                let provider = token("provider", &self.provider)?;
                let model = token("model", &self.model)?;
                let thinking = token("thinking", &self.thinking)?;
                if !THINKING_LEVELS.contains(&thinking.as_str()) {
                    return Err((
                        "thinking",
                        format!("{thinking:?} is not one of {}", THINKING_LEVELS.join("|")),
                    ));
                }
                let base_url = match (provider.as_str(), self.base_url.as_deref()) {
                    (OPENAI_COMPATIBLE_PROVIDER, None) => {
                        return Err((
                            "base_url",
                            format!("is required for provider = \"{OPENAI_COMPATIBLE_PROVIDER}\""),
                        ))
                    }
                    (OPENAI_COMPATIBLE_PROVIDER, Some(raw)) => {
                        Some(validate_base_url(raw).map_err(|error| ("base_url", error))?)
                    }
                    (_, Some(_)) => {
                        return Err((
                            "base_url",
                            format!(
                                "is only allowed with provider = \"{OPENAI_COMPATIBLE_PROVIDER}\""
                            ),
                        ))
                    }
                    (_, None) => None,
                };
                if self.api_key_secret.is_some() {
                    // A provider key goes only to OpenRouter's compiled-in endpoint (stint 1288).
                    return Err((
                        "api_key_secret",
                        "is not supported: Plexi sends a provider key only to OpenRouter. Remove api_key_secret to use a keyless endpoint, or use provider = \"openrouter\"".into(),
                    ));
                }
                Ok(AgentEntry::Pi(PiTarget {
                    provider,
                    model,
                    thinking,
                    base_url,
                }))
            }
            Some(other) => Err((
                "harness",
                format!(
                    "{other:?} is not a known harness; use \"pi\", or omit harness and set command"
                ),
            )),
            None => {
                for (field, value) in [
                    ("provider", &self.provider),
                    ("model", &self.model),
                    ("thinking", &self.thinking),
                    ("base_url", &self.base_url),
                    ("api_key_secret", &self.api_key_secret),
                ] {
                    if value.is_some() {
                        return Err((
                            field,
                            "is only allowed on a harness = \"pi\" entry; a command entry carries no model".into(),
                        ));
                    }
                }
                match self.command.as_deref().map(str::trim) {
                    Some(command) if !command.is_empty() => {
                        Ok(AgentEntry::Command(command.to_string()))
                    }
                    Some(_) => Err(("command", "must be non-empty".into())),
                    None => Err((
                        "command",
                        "is required; set command, or harness = \"pi\" with provider, model and thinking".into(),
                    )),
                }
            }
        }
    }
}

/// The validated `[agents.<name>]` entries of a loaded config.
#[derive(Serialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(transparent)]
pub struct AgentEntries(std::collections::BTreeMap<String, AgentEntryConfig>);

impl AgentEntries {
    #[cfg(test)]
    pub fn from_toml(text: &str) -> Self {
        toml::from_str::<PlexiConfig>(text)
            .expect("test agent entries parse")
            .agent_entries()
    }

    /// Entry names in order.
    pub fn names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }

    /// Names of the `harness = "pi"` entries, in order.
    pub fn pi_names(&self) -> Vec<String> {
        self.0
            .iter()
            .filter(|(_, entry)| matches!(entry.validate(), Ok(AgentEntry::Pi(_))))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The entry called `name`, or `default` when `None`.
    pub fn resolve(&self, name: Option<&str>) -> Result<AgentEntry, String> {
        let name = name.unwrap_or(DEFAULT_AGENT_ENTRY);
        let entry = self.0.get(name).ok_or_else(|| {
            let names = self.names();
            let configured = if names.is_empty() {
                "none are configured".to_string()
            } else {
                format!("configured entries: {}", names.join(", "))
            };
            format!(
                "no [agents.{name}] entry in {}; {configured}. Add this to it:\n{}",
                config_path().display(),
                agent_snippet(name)
            )
        })?;
        entry
            .validate()
            .map_err(|(field, error)| format!("agents.{name}.{field} {error}"))
    }

    /// The Pi target called `name`, or `default` when `None`.
    pub fn pi(&self, name: Option<&str>) -> Result<PiTarget, String> {
        let label = name.unwrap_or(DEFAULT_AGENT_ENTRY);
        match self.resolve(name)? {
            AgentEntry::Pi(target) => Ok(target),
            AgentEntry::Command(_) => Err(format!(
                "[agents.{label}] is a command entry; Plexi AI needs a harness = \"pi\" entry"
            )),
        }
    }
}

/// Settings for one built-in view (`[views.<id>]`, e.g. `[views.text-editor]`).
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct ViewConfig {
    /// Where the view opens: `overlay`, `split_h`, `split_right`, `split_v`, `split_below`, `split_left`, `split_above`, `tab` or `new_window`. Default: `overlay`; the Assistant and the scratchpad (Cmd+Shift+Space, a `text-editor`) open as `split_right`. The Assistant also treats `overlay` as `split_right`.
    #[serde(default, deserialize_with = "deserialize_placement")]
    pub placement: Option<String>,
}

fn deserialize_placement<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let placement = String::deserialize(deserializer)?;
    if crate::app::registry::VALID_PLACEMENTS.contains(&placement.as_str()) {
        Ok(Some(placement))
    } else {
        Err(serde::de::Error::custom(format!(
            "{placement:?} is not one of {}",
            crate::app::registry::VALID_PLACEMENTS.join("|")
        )))
    }
}

/// CLI behavior configuration.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct CliConfig {
    /// Print contextual tips after CLI commands. Default: `true`. Set to `false` to suppress.
    pub tips: Option<bool>,
}

/// What every Explorer shows (`[explorer]`). The Explorer writes these when
/// you change them there; a workspace config cannot override them.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct ExplorerConfig {
    /// Show names that start with a dot. Default: `false`.
    pub show_hidden: Option<bool>,
    /// List folders above files. Default: `false`.
    pub folders_first: Option<bool>,
    /// Sort column and direction (`asc` or `desc`). Columns: `name`, `kind`, `size`, `modified`, `created`, `extension`, `permissions`. Default: `"modified desc"`.
    pub sort: Option<crate::file_browser::helpers::SortDescriptor>,
    /// Columns shown beside the name. Default: `["size", "modified"]`.
    pub columns: Option<std::collections::BTreeSet<crate::file_browser::ColumnId>>,
}

/// Hosted marketplace configuration (`[marketplace]`). All fields optional —
/// the hosted catalog/CDN default to `plexiapp.com` in code (see
/// `crate::app::marketplace::DEFAULT_REGISTRY_URL`), so an empty section uses
/// the official registry. `submit_url` and `account_backend` are intentionally
/// unset by default: publishing and accounts fail closed until they are wired
/// up.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct MarketplaceConfig {
    /// Override the catalog index URL. Default: official `plexiapp.com` index.
    pub registry_url: Option<String>,
    /// Override the package CDN base. Default: official `plexiapp.com` CDN.
    pub cdn_url: Option<String>,
    /// Publisher submission endpoint. Unset = publishing prepared locally but
    /// not uploaded (fails closed with a clear message).
    pub submit_url: Option<String>,
    /// Account/auth backend selector. `"plexi"` enables plexiapp.com accounts;
    /// unset / `"none"` = stub (login fails closed). Selects the provider in
    /// `crate::app::account::account_provider()`.
    pub account_backend: Option<String>,
    /// Default email pre-filled by `plexi account login`. Unset = prompt.
    pub account_email: Option<String>,
}

/// Cloud link settings (`[cloud]`).
///
/// An account is optional. Local use never requires one; a session only links
/// this desktop to cloud features. This section does not change that.
/// The one flag here decides whether the retention job may also delete local
/// ledger rows and assistant conversations.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct CloudConfig {
    /// When `true`, delete local `ai-ledger.jsonl` rows and assistant
    /// conversation files older than 30 days. Unset or `false` keeps them.
    /// Logs Plexi controls are pruned either way.
    pub retain_local_history: Option<bool>,
}

/// Default expiry window in days for soft permission grants (`--grant tool=allow:soft`).
pub const DEFAULT_SOFT_GRANT_DAYS: u32 = 30;

/// Permissions broker configuration (`[permissions]`).
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct PermissionsConfig {
    /// Expiry window in days for soft grants (`--grant tool=allow:soft`). After this window, a soft grant reverts to `ask`. Default: 30.
    pub soft_grant_days: Option<u32>,
    /// How the Assistant answers Pi's own tool prompts in a context that has no mode chosen in its pane: `ask`, `trust_context` or `full_auto`. Default: `ask`. Global config only. Secrets, other contexts and sensitive plugin permissions ask in every mode.
    pub assistant_mode: Option<AssistantToolMode>,
}

/// How the Assistant answers Pi's own tool prompts (`[permissions] assistant_mode`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AssistantToolMode {
    /// Every Pi tool call asks.
    Ask,
    /// Pi tool calls run unprompted unless they name a path outside the context root.
    TrustContext,
    /// No Pi tool call asks.
    FullAuto,
}

pub const DEFAULT_ASSISTANT_TOOL_MODE: AssistantToolMode = AssistantToolMode::Ask;

impl AssistantToolMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::TrustContext => "trust_context",
            Self::FullAuto => "full_auto",
        }
    }
}

impl PermissionsConfig {
    fn overlay(&mut self, other: Self) {
        if other.soft_grant_days.is_some() {
            self.soft_grant_days = other.soft_grant_days;
        }
        // assistant_mode is global-only: a cloned repository must not be able
        // to turn off the Assistant's tool prompts.
    }

    pub fn effective_soft_grant_days(&self) -> u32 {
        self.soft_grant_days.unwrap_or(DEFAULT_SOFT_GRANT_DAYS)
    }
}

/// Non-model AI settings (`ai.query` capability).
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct AiConfig {
    /// Per-plugin daily spend cap in USD. Default $1.00.
    // Keep the existing on-disk setting so a vocabulary change cannot reset a spend limit.
    #[serde(rename = "per_app_daily_usd")]
    pub per_plugin_daily_usd: Option<f64>,
    /// Global daily spend cap across all plugins in USD. Default $10.00.
    pub global_daily_usd: Option<f64>,
    /// Default ledger client tag for Assistant and agent runs that do not set
    /// one. Free-form (`narrative`, `du`, `personal`). A blank or missing
    /// value leaves the row's client null.
    pub client: Option<String>,
}

impl AiConfig {
    /// Resolved per-plugin daily spend cap. Falls back to $1.00 if unset.
    pub fn effective_per_plugin_daily_usd(&self) -> f64 {
        self.per_plugin_daily_usd.unwrap_or(1.0)
    }

    /// Resolved global daily spend cap. Falls back to $10.00 if unset.
    pub fn effective_global_daily_usd(&self) -> f64 {
        self.global_daily_usd.unwrap_or(10.0)
    }
}

impl AiConfig {
    /// Overlay `other` on top of `self` — any `Some` field in `other` wins.
    pub fn overlay(&mut self, other: Self) {
        if other.per_plugin_daily_usd.is_some() {
            self.per_plugin_daily_usd = other.per_plugin_daily_usd;
        }
        if other.global_daily_usd.is_some() {
            self.global_daily_usd = other.global_daily_usd;
        }
        if other
            .client
            .as_ref()
            .is_some_and(|client| !client.trim().is_empty())
        {
            self.client = other.client;
        }
    }
}

/// Startup restoration policy for saved agent sessions (`[agents] restore_mode`).
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentRestoreMode {
    /// Active-context agent panes with a session ID auto-resume; background and
    /// sub-context agent panes restore into lightweight Standby until Enter is
    /// pressed or explicit input is sent.
    #[default]
    Lazy,
    /// All restored agent panes with a session ID auto-resume immediately on startup.
    Eager,
    /// Agent panes restore as plain terminal shells without auto-resuming.
    Off,
}

/// `[agents]`: agent pane settings plus the named `[agents.<name>]` entries.
#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct AgentsConfig {
    /// Raise silent macOS attention notifications while Plexi is unfocused (default true).
    /// Uses provisional authorization without a permission dialog; enable banners in macOS
    /// notification settings if desired. Disabled in tests; other platforms log only.
    pub os_notifications: Option<bool>,
    /// Idle ephemeral worker stall threshold in seconds (default 120).
    pub stalled_after_secs: Option<u64>,
    /// Age threshold in hours after which failed runs collapse into the older fleet group (default 12).
    pub stale_failure_hours: Option<u64>,
    /// Startup restoration mode for saved agent sessions: `"lazy"` (default), `"eager"`, or `"off"`.
    pub restore_mode: Option<AgentRestoreMode>,
    /// Number of scrollback lines saved for a lazy-restored Standby pane (default 20).
    pub standby_scrollback_lines: Option<usize>,
    /// Named entries (`[agents.<name>]`). See [`AgentEntryConfig`].
    #[serde(flatten)]
    pub entries: std::collections::BTreeMap<String, AgentEntryConfig>,
}

impl AgentsConfig {
    fn overlay(&mut self, other: Self) {
        if other.os_notifications.is_some() {
            self.os_notifications = other.os_notifications;
        }
        if other.stalled_after_secs.is_some() {
            self.stalled_after_secs = other.stalled_after_secs;
        }
        if other.stale_failure_hours.is_some() {
            self.stale_failure_hours = other.stale_failure_hours;
        }
        // A workspace entry replaces the global entry of the same name whole.
        self.entries.extend(other.entries);
        if other.restore_mode.is_some() {
            self.restore_mode = other.restore_mode;
        }
        if other.standby_scrollback_lines.is_some() {
            self.standby_scrollback_lines = other.standby_scrollback_lines;
        }
    }
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct NotificationsConfig {
    /// Master switch. If false, incoming notifications are silently dropped —
    /// plugins still send them, but the modal never appears and the queue stays
    /// empty. Defaults to true.
    pub enabled: Option<bool>,
    /// Focus mode. When true, no notification auto-surfaces. Everything queues
    /// silently; the user reviews via Cmd+Shift+A.
    /// Defaults to false.
    pub focus_mode: Option<bool>,
    /// Path to an audio file (WAV, MP3, FLAC, OGG) played once when a
    /// notification arrives, so an agent waiting on input can pull a human
    /// back while Plexi is in the background. Unset (the default) means no
    /// sound; an explicitly empty string also means no sound, so a workspace
    /// overlay can set `sound = ""` to silence a globally configured cue.
    /// The cue only fires for a notification that may interrupt: `enabled =
    /// false` drops it before the cue, `focus_mode = true` suppresses it, and
    /// an invisible notification arrives silently.
    pub sound: Option<String>,
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct LogConfig {
    pub level: Option<String>,
    pub retention_days: Option<u32>,
}

impl LogConfig {
    /// Convert the `level` string to a `log::LevelFilter`.
    /// Returns `None` if unset; invalid values are ignored (returns `None`).
    pub fn level_filter(&self) -> Option<log::LevelFilter> {
        match self.level.as_deref() {
            Some("error") => Some(log::LevelFilter::Error),
            Some("warn") => Some(log::LevelFilter::Warn),
            Some("info") => Some(log::LevelFilter::Info),
            Some("debug") => Some(log::LevelFilter::Debug),
            _ => None,
        }
    }
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct EffectsConfig {
    pub crt: Option<bool>,
    pub ghost: Option<bool>,
    /// Opacity for unfocused panes when ghost is enabled. Range 0.0–1.0; default 0.75.
    /// Setting this implies ghost = true unless `ghost = false` is explicit.
    pub ghost_opacity: Option<f32>,
}

/// Default minimum glyph/background contrast ratio. 3.0 is the WCAG floor for
/// large text, which Ghostty's `minimum-contrast` documents as the floor for
/// readable terminal text.
pub const DEFAULT_TERMINAL_MINIMUM_CONTRAST: f32 = 3.0;

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Default, Clone)]
pub struct TerminalConfig {
    /// Minimum WCAG contrast ratio between each text cell's foreground and its
    /// background, 1.0 to 21.0. Colors programs choose for themselves are moved
    /// toward black or white until they reach it. 1.0 turns the adjustment off.
    /// Default 3.0. Applies live on config reload.
    #[serde(default, deserialize_with = "terminal_minimum_contrast")]
    pub minimum_contrast: Option<f32>,
    /// Plain `open PATH` in a terminal pane shows PATH in a Plexi pane when
    /// Plexi has a view for it; everything else goes to macOS `open`.
    /// Default true. false leaves `open` as the plain macOS command. Applies
    /// to panes opened after the change.
    pub open_in_plexi: Option<bool>,
}

fn terminal_minimum_contrast<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<f32>, D::Error> {
    let value = Option::<f32>::deserialize(d)?;
    let (lo, hi) = (egui_term::MIN_CONTRAST_OFF, egui_term::MIN_CONTRAST_MAX);
    if value.is_some_and(|v| !v.is_finite() || !(lo..=hi).contains(&v)) {
        return Err(serde::de::Error::custom(format!(
            "terminal.minimum_contrast must be between {lo} and {hi}"
        )));
    }
    Ok(value)
}

impl TerminalConfig {
    fn overlay(&mut self, other: Self) {
        if other.minimum_contrast.is_some() {
            self.minimum_contrast = other.minimum_contrast;
        }
        if other.open_in_plexi.is_some() {
            self.open_in_plexi = other.open_in_plexi;
        }
    }
}

impl PlexiConfig {
    /// Resolved terminal minimum contrast ratio (1.0 means off).
    pub fn terminal_minimum_contrast(&self) -> f32 {
        self.terminal
            .as_ref()
            .and_then(|t| t.minimum_contrast)
            .unwrap_or(DEFAULT_TERMINAL_MINIMUM_CONTRAST)
    }

    /// Whether plain `open` in a terminal pane routes to Plexi (default true).
    pub fn terminal_open_in_plexi(&self) -> bool {
        self.terminal
            .as_ref()
            .and_then(|t| t.open_in_plexi)
            .unwrap_or(true)
    }
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AttentionStyle {
    Off,
    Subtle,
    #[default]
    Normal,
    Loud,
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AttentionDock {
    None,
    #[default]
    Badge,
    BounceOnce,
    BounceUntilFocused,
}

#[cfg_attr(test, derive(Serialize))]
#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq)]
pub struct AttentionConfig {
    /// Attention style: off, subtle, normal (default), or loud.
    pub style: Option<AttentionStyle>,
    /// Halo and border opacity multiplier, 0.0 to 1.0. Default: 1.0.
    #[serde(default, deserialize_with = "attention_intensity")]
    pub intensity: Option<f32>,
    /// Dock delivery: none, badge (default), bounce-once, bounce-until-focused.
    pub dock: Option<AttentionDock>,
}

fn attention_intensity<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f32>, D::Error> {
    let value = Option::<f32>::deserialize(d)?;
    if value.is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v)) {
        return Err(serde::de::Error::custom(
            "attention.intensity must be between 0 and 1",
        ));
    }
    Ok(value)
}

impl AttentionConfig {
    fn overlay(&mut self, other: Self) {
        if other.style.is_some() {
            self.style = other.style;
        }
        if other.intensity.is_some() {
            self.intensity = other.intensity;
        }
        if other.dock.is_some() {
            self.dock = other.dock;
        }
    }
}

fn state_preset<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if value
        .as_deref()
        .is_some_and(|v| !crate::ui::theme::STATE_PRESETS.contains(&v))
    {
        return Err(serde::de::Error::custom(
            "theme.state_preset must be default, okabe-ito, high-contrast, or mono",
        ));
    }
    Ok(value)
}

fn theme_preset<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if value
        .as_deref()
        .is_some_and(|v| crate::ui::theme::preset_colors(v).is_none())
    {
        return Err(serde::de::Error::custom(format!(
            "unknown theme preset; valid presets: {}",
            crate::ui::theme::preset_names().join(", ")
        )));
    }
    Ok(value)
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ThemeConfig {
    /// Theme preset name. Applied first; individual color fields override the preset.
    #[serde(default, deserialize_with = "theme_preset")]
    pub preset: Option<String>,
    /// Agent states: default, okabe-ito, high-contrast, mono. Default: okabe-ito.
    #[serde(default, deserialize_with = "state_preset")]
    pub state_preset: Option<String>,
    pub state_working: Option<String>,
    pub state_waiting: Option<String>,
    pub state_blocked: Option<String>,
    pub state_needs_you: Option<String>,
    pub state_interrupted: Option<String>,
    pub state_error: Option<String>,

    // UI chrome
    pub bg_darkest: Option<String>,
    pub bg_sidebar: Option<String>,
    pub bg_toolbar: Option<String>,
    pub terminal_bg: Option<String>,
    pub bg_hover: Option<String>,
    pub bg_sidebar_hover: Option<String>,
    pub bg_active: Option<String>,
    pub text_primary: Option<String>,
    pub text_dim: Option<String>,
    pub text_section: Option<String>,
    pub accent: Option<String>,
    pub border: Option<String>,
    // Terminal ANSI palette
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub black: Option<String>,
    pub red: Option<String>,
    pub green: Option<String>,
    pub yellow: Option<String>,
    pub blue: Option<String>,
    pub magenta: Option<String>,
    pub cyan: Option<String>,
    pub white: Option<String>,
    pub bright_black: Option<String>,
    pub bright_red: Option<String>,
    pub bright_green: Option<String>,
    pub bright_yellow: Option<String>,
    pub bright_blue: Option<String>,
    pub bright_magenta: Option<String>,
    pub bright_cyan: Option<String>,
    pub bright_white: Option<String>,
    pub bright_foreground: Option<String>,
    // Activity pip color overrides — optional; fall back to success/warning/danger.
    pub pip_working: Option<String>,
    pub pip_idle: Option<String>,
    pub pip_blocked: Option<String>,
    // Opacity multiplier for unfocused pips. Default 0.72.
    pub pip_dim: Option<f32>,
}

use std::sync::{Mutex, OnceLock};

static PROFILE_OVERRIDE: OnceLock<Option<ProfileName>> = OnceLock::new();

/// Install the invocation's validated profile selection. Called once from
/// `main` with the selection the CLI front end validated. `Default` falls
/// through to binary-name detection; `Named` uses `.plexi-<name>`.
pub fn set_profile(selection: ProfileSelection) {
    let name = selection.into_name();
    log::info!("config: profile selection {name:?}");
    if PROFILE_OVERRIDE.set(name).is_err() {
        log::error!("config: profile selection was already installed; keeping the first");
    }
}

/// The profile named by an explicit `--profile <name>`, if any. It is target
/// routing that outranks the binary's channel and every environment variable:
/// the profile dir, the host endpoint and child host processes all follow it.
pub fn explicit_profile() -> Option<&'static str> {
    PROFILE_OVERRIDE
        .get()
        .and_then(|profile| profile.as_ref())
        .map(ProfileName::as_str)
}

/// The profile dir name for an explicit `--profile <name>`: `.plexi-<name>`.
pub fn explicit_profile_dir_name() -> Option<String> {
    explicit_profile().map(named_profile_dir_name)
}

/// The profile dir name for a profile named by `--profile <name>`.
pub fn named_profile_dir_name(profile: &str) -> String {
    format!(".plexi-{profile}")
}

/// The profile belongs to another build: its plugin tree or SDK is missing,
/// or the SDK stamp names a different build. Changing that is a migration,
/// which never runs under a live host of another build (stint 1609).
fn profile_build_is_stale(dir: &Path) -> bool {
    let sdk = dir.join("sdk");
    !dir.join("plugins").is_dir()
        || !sdk.join("plexi_sdk").is_dir()
        || !sdk.join("pyproject.toml").is_file()
        || !std::fs::read_to_string(sdk.join(".sdk_version"))
            .is_ok_and(|version| version.trim() == env!("PLEXI_BUILD_ID"))
}

/// Read-only freshness check shared by both sides of the initialization lock.
fn profile_initialization_needed() -> Result<bool, String> {
    let dir = config_dir();
    Ok(profile_build_is_stale(&dir)
        || crate::cli::install_host::core_pack_needs_seeding(&dir.join("plugins"))
        || !crate::cli::install_host::orphaned_pre_v3_first_party_apps(&dir.join("plugins"))
            .is_empty()
        || crate::distribution::profile_needs_seeding()?)
}

/// Why profile initialization stopped before the host could start. A retired
/// plugin layout keeps its structure so startup can name the path and the fix
/// instead of a flattened string.
#[derive(Debug)]
pub enum ProfileInitError {
    UnsafeProfile(String),
    RetiredLayout(crate::app::retired_layout::RetiredLayout),
    Format(profile_format::FormatRefusal),
    Other(String),
}

impl std::fmt::Display for ProfileInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RetiredLayout(error) => error.fmt(f),
            Self::Format(refusal) => refusal.fmt(f),
            Self::UnsafeProfile(message) | Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for ProfileInitError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Exclusive hold on the profile's `initialization.lock`. Profile migration
/// and seeding happen only while one is held, and a host claims `host.lock`
/// only while holding one, so a CLI's host check and its migration can never
/// straddle a host's claim (stint 1609).
#[derive(Debug)]
pub struct ProfileInitLock {
    /// The OS releases the lock when this file closes.
    _file: std::fs::File,
}

/// A host of another build that owns this profile, or a probe that could not
/// rule one out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForeignHost {
    Running {
        pid: Option<u32>,
        evidence: plexi_distribution::host_presence::Evidence,
        /// The live host's build, from the SDK stamp it wrote at launch.
        profile_build: Option<String>,
    },
    Unknown(String),
}

impl ForeignHost {
    /// The refusal for a command that reads or writes the profile's plugins
    /// or SDK while the profile still belongs to the live host's build.
    pub fn command_refusal(&self, restart: &str) -> String {
        let fix = format!("Quit and reopen Plexi to finish the upgrade, or run: {restart}");
        match self {
            Self::Running {
                pid, profile_build, ..
            } => {
                let pid = pid.map_or_else(|| "pid unknown".to_string(), |pid| format!("pid {pid}"));
                let build = profile_build.as_deref().unwrap_or("an older build");
                format!(
                    "Plexi ({pid}) is still running {build} on this profile, and this command needs the profile upgraded to {}. {fix}",
                    env!("PLEXI_BUILD_ID")
                )
            }
            Self::Unknown(reason) => format!(
                "cannot tell whether Plexi is running on this profile ({reason}), and this command needs the profile upgraded to {}. {fix}",
                env!("PLEXI_BUILD_ID")
            ),
        }
    }
}

impl std::fmt::Display for ForeignHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running {
                pid,
                evidence,
                profile_build,
            } => write!(
                f,
                "live host pid={pid:?} evidence={evidence:?} profile_build={profile_build:?}"
            ),
            Self::Unknown(reason) => write!(f, "host presence unknown: {reason}"),
        }
    }
}

/// What a CLI command's profile initialization did.
#[derive(Debug)]
pub enum ProfileInit {
    /// The profile is current; nothing was locked.
    Current,
    /// Seed the profile, then drop the lock.
    Initialize(ProfileInitLock),
    /// The profile belongs to a live host of another build and was left
    /// untouched; the migration waits for the next host start.
    Deferred(ForeignHost),
}

// Fresh-profile seeding took 1.8–3.6 seconds in stint 1567 (PR #3226).
const PROFILE_INITIALIZATION_LOCK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(120);
const PROFILE_INITIALIZATION_WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a CLI's host check waits for a pre-lock host's endpoint.
const FOREIGN_HOST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// CLI commands: fresh profiles need no writable files. Re-check after
/// acquiring the lock: another process may have completed initialization while
/// we waited. A profile of another build is migrated only when no host is
/// running on it (stint 1609).
pub fn lock_profile_initialization() -> Result<ProfileInit, ProfileInitError> {
    lock_profile_initialization_with_timeout(PROFILE_INITIALIZATION_LOCK_TIMEOUT)
}

fn lock_profile_initialization_with_timeout(
    timeout: std::time::Duration,
) -> Result<ProfileInit, ProfileInitError> {
    let dir = config_dir();
    crate::cli::host::ensure_real_profile_dir(&dir).map_err(ProfileInitError::UnsafeProfile)?;
    if !profile_initialization_needed()? {
        return Ok(ProfileInit::Current);
    }
    let lock = open_initialization_lock(&dir, timeout)?;
    if !profile_initialization_needed()? {
        return Ok(ProfileInit::Current);
    }
    if profile_build_is_stale(&dir) {
        if let Some(host) = foreign_host(&dir) {
            return Ok(ProfileInit::Deferred(host));
        }
    }
    crate::app::retired_layout::check(&dir).map_err(ProfileInitError::RetiredLayout)?;
    Ok(ProfileInit::Initialize(lock))
}

/// Host launches: always take the lock, before claiming `host.lock`, even on
/// a current profile; a CLI of another build may be about to check for a host.
pub fn lock_profile_for_host_launch() -> Result<ProfileInitLock, ProfileInitError> {
    let dir = config_dir();
    crate::cli::host::ensure_real_profile_dir(&dir).map_err(ProfileInitError::UnsafeProfile)?;
    open_initialization_lock(&dir, PROFILE_INITIALIZATION_LOCK_TIMEOUT)
}

/// Refuse a profile in the retired plugin layout, whatever build it belongs
/// to, or one whose saved-data format this build does not read; stamp a
/// fresh profile's format. Only the claimed host calls this, still holding the lock it claimed
/// under. Returns whether the profile needs seeding.
pub fn initialize_claimed_profile(
    _claimed_under: &ProfileInitLock,
) -> Result<bool, ProfileInitError> {
    let dir = config_dir();
    crate::app::retired_layout::check(&dir).map_err(ProfileInitError::RetiredLayout)?;
    profile_format::gate_host_start(&dir)?;
    Ok(profile_initialization_needed()?)
}

/// A live host on `dir`, or a probe that cannot rule one out. Called inside
/// the initialization lock, so no host of this design can claim meanwhile.
fn foreign_host(dir: &Path) -> Option<ForeignHost> {
    use plexi_distribution::host_presence::{probe, Presence};
    match probe(dir, std::time::Instant::now() + FOREIGN_HOST_PROBE_TIMEOUT) {
        Presence::NotRunning => None,
        Presence::Running { pid, evidence } => Some(ForeignHost::Running {
            pid,
            evidence,
            profile_build: std::fs::read_to_string(dir.join("sdk/.sdk_version"))
                .ok()
                .map(|build| build.trim().to_string())
                .filter(|build| !build.is_empty()),
        }),
        Presence::Unknown(reason) => Some(ForeignHost::Unknown(reason)),
    }
}

fn open_initialization_lock(
    dir: &Path,
    timeout: std::time::Duration,
) -> Result<ProfileInitLock, ProfileInitError> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join("initialization.lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let start = std::time::Instant::now();
    let mut notified = false;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(ProfileInitLock { _file: lock }),
            Err(std::fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    return Err(format!(
                        "timed out waiting for profile initialization lock {}; another Plexi process is initializing this profile; wait for it to finish, then retry",
                        path.display()
                    ).into());
                }
                if !notified && elapsed >= PROFILE_INITIALIZATION_WAIT_NOTICE {
                    eprintln!(
                        "Waiting for another Plexi process to initialize this profile ({}).",
                        path.display()
                    );
                    notified = true;
                }
                let mut remaining = timeout.saturating_sub(elapsed);
                if !notified {
                    remaining =
                        remaining.min(PROFILE_INITIALIZATION_WAIT_NOTICE.saturating_sub(elapsed));
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("lock {}: {error}", path.display()).into());
            }
        }
    }
}

/// Ensure the plugins directory and embedded SDK exist. Caller holds the initialization lock.
/// Returns whether this is the first launch (no plugins directory yet).
pub fn ensure_profile_initialized() -> bool {
    let dir = config_dir();
    // Install metadata may have created the profile before the first plugin launch.
    let is_new = !dir.join("plugins").is_dir();
    if let Err(e) = std::fs::create_dir_all(dir.join("plugins")) {
        eprintln!("profile init: failed to create plugins directory: {e}");
        return false;
    }

    // Only re-extract when the embedded SDK version differs from what was last written.
    // This preserves manual edits and symlinks placed in the profile SDK dir during
    // normal launches while still ensuring upgrades land the correct version.
    let sdk_dir = dir.join("sdk");
    let sdk_dest = sdk_dir.join("plexi_sdk");
    let stamp_path = sdk_dir.join(".sdk_version");
    let current_version = env!("PLEXI_BUILD_ID");
    let needs_extract = !sdk_dest.exists()
        || !sdk_dir.join("pyproject.toml").is_file()
        || std::fs::read_to_string(&stamp_path)
            .map(|v| v.trim() != current_version)
            .unwrap_or(true);

    if needs_extract {
        let _ = std::fs::remove_dir_all(&sdk_dest);
        if let Err(e) = std::fs::create_dir_all(&sdk_dest) {
            eprintln!("profile init: failed to create sdk dir: {e}");
        } else {
            let embedded_sdk =
                include_dir::include_dir!("$CARGO_MANIFEST_DIR/sdk/python/plexi_sdk");
            if let Err(e) = embedded_sdk.extract(&sdk_dest) {
                eprintln!("profile init: failed to seed SDK: {e}");
            } else {
                let _ = std::fs::create_dir_all(&sdk_dir);
                if let Err(e) = std::fs::write(
                    sdk_dir.join("pyproject.toml"),
                    include_str!("../../sdk/python/pyproject.toml"),
                ) {
                    eprintln!("profile init: failed to seed SDK metadata: {e}");
                } else {
                    let _ = std::fs::write(&stamp_path, current_version);
                    log::info!(
                        "profile init: seeded SDK v{current_version} to {}",
                        sdk_dest.display()
                    );
                }
            }
        }
    } else {
        log::info!("profile init: SDK v{current_version} up to date, skipping extract");
    }

    is_new
}

/// Returns the build channel for this binary: the suffix after `plexi-`, or `None` for the bare `plexi` binary (main channel).
pub fn build_channel() -> Option<String> {
    #[cfg(test)]
    if let Some(channel) = test_channel_override() {
        return Some(channel);
    }
    channel_from_basename(&current_exe_basename()).map(str::to_string)
}

/// True when this binary was compiled for, and is currently running as, the
/// same disposable per-PR test channel (`pr-<N>`).
///
/// This is the *only* sanctioned way to ask "is this a throwaway test build?".
/// Runtime naming alone is not trusted: renaming a production binary to
/// `plexi-pr-1` must not unlock test-only behavior. `scripts/install.sh` embeds
/// the marker only while building an all-digit PR channel.
pub fn is_test_channel(channel: Option<&str>) -> bool {
    is_matching_test_channel(option_env!("PLEXI_BUILD_TEST_CHANNEL"), channel)
}

fn is_matching_test_channel(compiled: Option<&str>, runtime: Option<&str>) -> bool {
    let Some(compiled) = compiled else {
        return false;
    };
    compiled == runtime.unwrap_or_default()
        && compiled
            .strip_prefix("pr-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Strip the Windows executable suffix before deriving a Plexi channel.
///
/// `current_exe()` includes `.exe` on Windows. Channel names are part of
/// persistent profile and named-pipe identities, so `plexi-alpha.exe` must
/// name the same channel as the Unix/macOS `plexi-alpha` binary. Accept the
/// suffix on every platform so this pure naming rule stays testable without a
/// Windows-only test build.
fn channel_binary_basename(basename: &str) -> &str {
    basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".EXE"))
        .unwrap_or(basename)
}

/// Maps a binary basename to its config directory name.
/// A bare binary and the stable channel aliases use the unsuffixed directory.
fn channel_suffix_from_basename(basename: &str) -> String {
    let channel = channel_from_basename(basename).unwrap_or("stable");
    plexi_distribution::host_presence::profile_dir_name(channel)
}

/// The channel named by the running binary itself, if any: `plexi-alpha` →
/// `Some("alpha")`, `plexi` → `None`.
pub(crate) fn channel_from_basename(basename: &str) -> Option<&str> {
    channel_binary_basename(basename)
        .strip_prefix("plexi-")
        .filter(|s| !s.is_empty())
}

/// Resolve the profile dir name (`.plexi`, `.plexi-alpha`, …) from the running
/// binary's basename and the ambient `PLEXI_CHANNEL`.
///
/// A channel-named binary is an *explicit address*: `plexi-alpha` always means
/// the alpha profile, even when invoked from inside a pane of another channel,
/// whose `PLEXI_CHANNEL` is inherited through the environment. Only the bare
/// `plexi` binary carries no channel of its own, so it adopts the surrounding
/// pane's `PLEXI_CHANNEL` when one is set (#2109) and falls back to `.plexi`
/// outside any pane.
///
/// See `src/cli/AGENTS.md` ("Environment classification (`self-identity` vs
/// `target-routing`)") for the canonical precedence table. Self-identity env
/// vars (`PLEXI_PANE_ID`, `PLEXI_CONTEXT_*`, `PLEXI_RUNNING`) are never
/// consulted here.
pub(crate) fn resolve_channel_dir(basename: &str, env_channel: Option<&str>) -> String {
    if channel_from_basename(basename).is_some() {
        return channel_suffix_from_basename(basename);
    }
    match env_channel.filter(|c| !c.is_empty()) {
        Some(channel) => format!(".plexi-{channel}"),
        None => channel_suffix_from_basename(basename),
    }
}

/// Basename of the running binary, defaulting to `plexi` when it cannot be read.
/// The single source for "what am I called?" — every channel, profile, and
/// self-update decision derives from this, never from its own `current_exe()`
/// call.
pub fn current_exe_basename() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "plexi".to_string())
}

/// Ambient `PLEXI_CHANNEL`, or `None` when unset or empty. Always `None` under
/// `cfg(test)`: unit tests must never resolve state from the channel of the
/// pane running them (tests use `set_test_channel`/`set_test_profile_dir`).
fn env_channel() -> Option<String> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        std::env::var("PLEXI_CHANNEL")
            .ok()
            .filter(|c| !c.is_empty())
    }
}

/// The profile dir name for this process, resolved once and cached — both
/// inputs (binary basename, `PLEXI_CHANNEL`) are fixed for the process lifetime.
fn process_channel_dir() -> String {
    static CHANNEL_DIR: OnceLock<String> = OnceLock::new();
    CHANNEL_DIR
        .get_or_init(|| {
            let basename = current_exe_basename();
            let env = env_channel();
            let dir = resolve_channel_dir(&basename, env.as_deref());
            log::info!("channel dir resolved to {dir} (binary {basename}, PLEXI_CHANNEL={env:?})");
            dir
        })
        .clone()
}

#[cfg(test)]
thread_local! {
    /// Per-thread channel override for tests. Tests must use `set_test_channel`
    /// instead of mutating PLEXI_CHANNEL — env mutation races with parallel
    /// tests that read channel dirs.
    static TEST_CHANNEL_OVERRIDE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_channel_override() -> Option<String> {
    TEST_CHANNEL_OVERRIDE.with(|c| c.borrow().clone())
}

/// RAII guard that clears the per-thread test channel override on drop.
#[cfg(test)]
pub struct TestChannelGuard;

#[cfg(test)]
impl Drop for TestChannelGuard {
    fn drop(&mut self) {
        TEST_CHANNEL_OVERRIDE.with(|c| *c.borrow_mut() = None);
    }
}

/// Override the channel for the current test thread. Hold the returned guard
/// for the duration of the test.
#[cfg(test)]
pub fn set_test_channel(channel: &str) -> TestChannelGuard {
    TEST_CHANNEL_OVERRIDE.with(|c| *c.borrow_mut() = Some(channel.to_string()));
    TestChannelGuard
}

#[cfg(test)]
static NEXT_TEST_DIR_GUARD_TOKEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[cfg(test)]
thread_local! {
    static TEST_PROFILE_DIR_OVERRIDE: std::cell::RefCell<Vec<(u64, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Test-only parent for the legacy process-shared fallback profile. This
    /// lets a regression test reproduce fallback interference without writing
    /// to the suite's real `/tmp/plexi-t-<pid>` directory.
    static TEST_PROFILE_FALLBACK_BASE_OVERRIDE: std::cell::RefCell<Vec<(u64, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// RAII guard that removes its per-thread test profile dir override on drop.
#[cfg(test)]
pub struct TestProfileDirGuard {
    token: u64,
}

#[cfg(test)]
impl Drop for TestProfileDirGuard {
    fn drop(&mut self) {
        let token = self.token;
        TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow_mut().retain(|(t, _)| *t != token));
    }
}

/// Override the full profile directory for the current test thread. The returned
/// guard must be held for the duration of the test; dropping it removes this
/// guard's override while preserving any outer or sibling live guard on the thread.
///
/// Prefer this over `set_test_channel` for new tests — it redirects `config_dir()`
/// and `config_path()` to a fully isolated tempdir rather than a subdir of $HOME.
#[cfg(test)]
pub fn set_test_profile_dir(path: std::path::PathBuf) -> TestProfileDirGuard {
    let token = NEXT_TEST_DIR_GUARD_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow_mut().push((token, path)));
    TestProfileDirGuard { token }
}

/// RAII guard that removes a test-only legacy fallback base override on drop.
///
/// This is exclusively for tests that need to demonstrate why direct config
/// tests must install [`set_test_profile_dir`]. Production resolution continues
/// to use the platform's normal temporary directory.
#[cfg(test)]
pub(crate) struct TestProfileFallbackBaseGuard {
    token: u64,
}

#[cfg(test)]
impl Drop for TestProfileFallbackBaseGuard {
    fn drop(&mut self) {
        let token = self.token;
        TEST_PROFILE_FALLBACK_BASE_OVERRIDE.with(|c| c.borrow_mut().retain(|(t, _)| *t != token));
    }
}

/// Override the parent directory for the legacy process-shared fallback profile
/// on the current test thread.
///
/// This must not substitute for [`set_test_profile_dir`]: it deliberately
/// preserves the fallback's shared `<base>/plexi-t-<pid>` shape so tests can
/// prove an isolated profile guard is required.
#[cfg(test)]
pub(crate) fn set_test_profile_fallback_base(
    path: std::path::PathBuf,
) -> TestProfileFallbackBaseGuard {
    let token = NEXT_TEST_DIR_GUARD_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TEST_PROFILE_FALLBACK_BASE_OVERRIDE.with(|c| c.borrow_mut().push((token, path)));
    TestProfileFallbackBaseGuard { token }
}

/// The isolated profile directory installed by [`set_test_profile_dir`], if any.
///
/// Notes-index persistence consults this instead of `config_dir()` so a test
/// that never installed an override cannot read or write a real channel profile
/// (`config_dir()` asserts when the channel dir is a real profile name).
#[cfg(test)]
pub(crate) fn test_profile_dir_override() -> Option<std::path::PathBuf> {
    TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow().last().map(|(_, dir)| dir.clone()))
}

#[cfg(test)]
fn test_profile_fallback_base_override() -> Option<std::path::PathBuf> {
    TEST_PROFILE_FALLBACK_BASE_OVERRIDE.with(|c| c.borrow().last().map(|(_, dir)| dir.clone()))
}

/// Returns the workspace channel directory name for the current binary.
/// This is the dot-prefixed dir used inside workspace roots to scope
/// workspace state per channel: `.plexi` (main), `.plexi-alpha`, `.plexi-beta`,
/// `.plexi-pr-N`, etc. This is the single source of truth for workspace
/// channel dirs — never derive it independently elsewhere.
pub fn workspace_channel_dir() -> String {
    #[cfg(test)]
    if let Some(channel) = test_channel_override() {
        return format!(".plexi-{channel}");
    }
    if let Some(dir) = explicit_profile_dir_name() {
        return dir;
    }
    let channel_dir = process_channel_dir();
    #[cfg(test)]
    assert_test_profile_is_isolated(&channel_dir);
    channel_dir
}

/// Returns the config directory name for this process. Same resolution as
/// [`workspace_channel_dir`] — the profile dir and the workspace channel dir
/// are always the same channel.
fn config_dir_name() -> String {
    workspace_channel_dir()
}

/// Whether `name` is a channel profile directory name: `.plexi` or
/// `.plexi-<channel>`.
pub(crate) fn is_profile_dir_name(name: &str) -> bool {
    name == ".plexi" || name.starts_with(".plexi-")
}

#[cfg(test)]
fn assert_test_profile_is_isolated(dir: &str) {
    let is_real_profile = matches!(
        dir,
        ".plexi" | ".plexi-alpha" | ".plexi-beta" | ".plexi-stable"
    ) || dir
        .strip_prefix(".plexi-pr-")
        .is_some_and(|suffix| !suffix.is_empty());
    assert!(
        !is_real_profile,
        "test resolved config/workspace state to real channel profile dir {dir:?}; use set_test_profile_dir for isolated test state"
    );
}

/// The `[experiments]` table of a config file, read-only. It turns nothing on
/// (stint 1288): the host files a request for names the sealed policy lacks.
/// A missing file means none; an unknown name or a non-boolean value is an error.
pub fn experiments_from_path(
    path: &Path,
) -> Result<std::collections::BTreeSet<crate::release::ReleaseFeature>, String> {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    // Parse as a bare value so an unrelated config error elsewhere in the file
    // cannot silently drop the experiment switches.
    let value: toml::Value = match toml::from_str(&data) {
        Ok(v) => v,
        Err(e) => {
            log::warn!(
                "experiments: {} does not parse ({e}); all experiments stay off",
                path.display()
            );
            return Ok(Default::default());
        }
    };
    let Some(table) = value.get("experiments") else {
        return Ok(Default::default());
    };
    let mut table = table.clone();
    if let Some(entries) = table.as_table_mut() {
        entries.remove("relay");
    }
    let table: std::collections::BTreeMap<String, bool> = table.try_into().map_err(|e| {
        format!(
            "[experiments] in {} must map names to true/false: {e}",
            path.display()
        )
    })?;
    crate::release::parse_experiments(&table).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn config_dir() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(dir) = test_profile_dir_override() {
            return dir;
        }
        #[cfg(unix)]
        let base = test_profile_fallback_base_override().unwrap_or_else(|| PathBuf::from("/tmp"));
        #[cfg(not(unix))]
        let base = test_profile_fallback_base_override().unwrap_or_else(std::env::temp_dir);
        let fallback = base.join(format!("plexi-t-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&fallback);
        return fallback;
    }
    #[cfg(not(test))]
    {
        profile_home_or_exit().join(config_dir_name())
    }
}

/// Channel-neutral state directory, always `~/.plexi` regardless of which
/// channel's binary is running. For state that is global to the machine rather
/// than scoped to a release channel — anything a third party reads by absolute
/// path, where the last channel to write must not own it. Everything else
/// belongs in `config_dir()`.
pub fn shared_dir() -> PathBuf {
    #[cfg(test)]
    {
        let override_dir =
            TEST_SHARED_DIR_OVERRIDE.with(|c| c.borrow().last().map(|(_, dir)| dir.clone()));
        if let Some(dir) = override_dir {
            return dir;
        }
        // Same per-process fallback as `config_dir()`: a test that forgot
        // `set_test_shared_dir` must not resolve the real `~/.plexi`, which is
        // also the stable channel profile holding its `config.toml`.
        let fallback = std::env::temp_dir()
            .join(format!("plexi-shared-t-{}", std::process::id()))
            .join(SHARED_DIR_NAME);
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    }
    #[cfg(not(test))]
    {
        shared_dir_on_disk()
    }
}

/// Also locates the pre-fetched, read-only development bundle cache in tests.
pub(crate) fn shared_dir_on_disk() -> PathBuf {
    profile_home_or_exit().join(SHARED_DIR_NAME)
}

const SHARED_DIR_NAME: &str = ".plexi";

#[cfg(test)]
thread_local! {
    static TEST_SHARED_DIR_OVERRIDE: std::cell::RefCell<Vec<(u64, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// RAII guard that removes its per-thread test shared dir override on drop.
#[cfg(test)]
pub struct TestSharedDirGuard {
    token: u64,
}

#[cfg(test)]
impl Drop for TestSharedDirGuard {
    fn drop(&mut self) {
        let token = self.token;
        TEST_SHARED_DIR_OVERRIDE.with(|c| c.borrow_mut().retain(|(t, _)| *t != token));
    }
}

/// Redirect `shared_dir()` to an isolated tempdir for the current test thread.
/// The returned guard must be held for the duration of the test.
#[cfg(test)]
pub fn set_test_shared_dir(path: std::path::PathBuf) -> TestSharedDirGuard {
    let token = NEXT_TEST_DIR_GUARD_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TEST_SHARED_DIR_OVERRIDE.with(|c| c.borrow_mut().push((token, path)));
    TestSharedDirGuard { token }
}

pub fn workspace_config_path(workspace_root: &Path) -> PathBuf {
    workspace_config_path_for_channel(workspace_root, &workspace_channel_dir())
}

fn workspace_config_path_for_channel(workspace_root: &Path, channel_dir: &str) -> PathBuf {
    workspace_root.join(channel_dir).join("config.toml")
}

/// Dev override: when `PLEXI_SDK_PATH` is set, Python plugins import the SDK from
/// that directory (which must contain the `plexi_sdk` package) instead of the
/// binary-embedded copy. This enables live SDK iteration — edit
/// `sdk/python/plexi_sdk/*.py`, re-render, no rebuild. Returns the path only if
/// it exists and actually contains a `plexi_sdk` package; otherwise `None` so a
/// stale/typo'd value fails loudly via the missing-import rather than silently.
pub fn sdk_path_override() -> Option<PathBuf> {
    let raw = std::env::var_os("PLEXI_SDK_PATH")?;
    let path = PathBuf::from(raw);
    if path.join("plexi_sdk").join("__init__.py").is_file() {
        Some(path)
    } else {
        eprintln!(
            "PLEXI_SDK_PATH={} does not contain a plexi_sdk package (expected {}/plexi_sdk/__init__.py) — ignoring",
            path.display(),
            path.display()
        );
        None
    }
}

/// Builds the `PYTHONPATH` value for Python plugin subprocesses.
///
/// This is the single source for how PYTHONPATH is constructed. Both
/// WASM launch and static render paths call this so the
/// priority is defined in exactly one place:
///   `PLEXI_SDK_PATH` override → debug checkout SDK → config-dir SDK → bundle SDK (when present)
pub fn build_pythonpath(bundle_sdk: Option<&std::path::Path>) -> String {
    let mut entries = Vec::new();
    if let Some(dev_sdk) = sdk_path_override() {
        entries.push(dev_sdk);
    }
    if let Some(source_sdk) = source_sdk_path() {
        entries.push(source_sdk);
    }
    let sdk_dir = config_dir().join("sdk");
    entries.push(sdk_dir);
    if let Some(bsdk) = bundle_sdk.filter(|p| p.exists()) {
        entries.push(bsdk.to_path_buf());
    }
    std::env::join_paths(entries)
        .expect("SDK paths must not contain the platform path separator")
        .to_string_lossy()
        .into_owned()
}

fn source_sdk_path() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
        if path.join("plexi_sdk").join("__init__.py").is_file() {
            return Some(path);
        }
    }
    None
}

pub const CONFIG_TEMPLATE: &str = include_str!("../../scripts/default-config.toml");

pub const CURRENT_CONFIG_VERSION: u32 = 1;

/// Migrates an existing config file forward to `CURRENT_CONFIG_VERSION`.
///
/// Uses line-based text manipulation to preserve comments. Each version bump
/// adds a migration arm keyed by the target version. After all migrations run,
/// the `config_version` line is written back so subsequent calls are no-ops.
pub fn migrate_config(path: &Path) {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            log::warn!("config migrate: failed to read {}: {e}", path.display());
            return;
        }
    };

    // Read the version from the raw table, not a strict `PlexiConfig` parse:
    // one invalid key elsewhere must not make the version read as 0 and
    // rewrite the file on every load (the config watcher reloads on write).
    let table = match data.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => {
            log::warn!(
                "config migrate: {} is not valid TOML, skipping: {e}",
                path.display()
            );
            return;
        }
    };
    let current_version = table
        .get("config_version")
        .and_then(toml::Value::as_integer)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    if current_version >= CURRENT_CONFIG_VERSION {
        return;
    }

    log::info!(
        "config migrate: {} at v{current_version}, migrating to v{CURRENT_CONFIG_VERSION}",
        path.display()
    );

    let mut lines: Vec<String> = data.lines().map(str::to_owned).collect();
    let mut version = current_version;

    // v0 → v1: add config_version field after the opening comment header
    if version < 1 {
        if !lines.iter().any(|l| l.starts_with("config_version")) {
            let insert_at = lines
                .iter()
                .position(|l| !l.starts_with('#') && !l.trim().is_empty())
                .unwrap_or(0);
            lines.insert(insert_at, String::new());
            lines.insert(insert_at, "config_version = 1".to_string());
        } else {
            for l in lines.iter_mut() {
                if l.starts_with("config_version") {
                    *l = "config_version = 1".to_string();
                    break;
                }
            }
        }
        version = 1;
    }

    let trailing_newline = data.ends_with('\n');
    let mut updated = lines.join("\n");
    if trailing_newline {
        updated.push('\n');
    }

    if updated == data {
        log::info!(
            "config migrate: {} unchanged, skipping write",
            path.display()
        );
        return;
    }

    match std::fs::write(path, &updated) {
        Ok(()) => log::info!("config migrate: {} migrated to v{version}", path.display()),
        Err(e) => log::error!("config migrate: failed to write {}: {e}", path.display()),
    }
}

/// The global config path, with its parent and a commented template written
/// on first use. The host opens the returned path in a Plexi text-editor pane.
pub fn ensure_config_file() -> PathBuf {
    ensure_config_file_at(config_path())
}

/// The workspace config path for `workspace_root`, with its parent and a
/// commented template written on first use. Global and workspace entries share
/// the same editor handoff.
pub fn ensure_workspace_config_file(workspace_root: &Path) -> PathBuf {
    ensure_config_file_at_with_template(
        workspace_config_path(workspace_root),
        "# Settings here override your global config for this repo.\n# Uncomment only the settings you want to override.\n#\n# font_size = 14.0\n#\n# [theme]\n# preset = \"plexi-dusk\"\n#\n# [terminal]\n# minimum_contrast = 3.0\n",
    )
}

fn ensure_config_file_at(path: PathBuf) -> PathBuf {
    ensure_config_file_at_with_template(path, CONFIG_TEMPLATE)
}

fn ensure_config_file_at_with_template(path: PathBuf, template: &str) -> PathBuf {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::error!(
                    "ensure_config_file: could not create {}: {e}",
                    parent.display()
                );
            }
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                match file.write_all(template.as_bytes()) {
                    Ok(()) => log::info!("config: created template at {}", path.display()),
                    Err(e) => log::error!(
                        "config: could not write template to {}: {e}",
                path.display()
                    ),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => log::error!("config: could not create {}: {e}", path.display()),
        }
    }
    path
}

/// Workspace entries that override global configuration, including unset global entries.
pub(crate) fn workspace_config_shadows(root: &Path, saved_key: Option<&str>) -> Vec<(String, String)> {
    fn read(path: &Path) -> Option<toml::Table> {
        match std::fs::read_to_string(path) {
            Ok(data) => match toml::from_str(&data) {
                Ok(table) => Some(table),
                Err(e) => { log::error!("config: cannot parse {}: {e}", path.display()); None }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log::error!("config: cannot read {}: {e}", path.display());
                None
            }
        }
    }
    fn visit(
        prefix: &str,
        workspace: &toml::Table,
        global: Option<&toml::Table>,
        saved_key: Option<&str>,
        ignored: &[String],
        out: &mut Vec<(String, String)>,
    ) {
        for (key, value) in workspace {
            let name = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if (name == "ai.client" && value.as_str().is_some_and(|v| v.trim().is_empty()))
                || (name == "notifications.sound" && value.as_str() == Some("") && global.and_then(|table| table.get(key)).is_none())
                || ignored.iter().any(|ignored| name == *ignored || name.starts_with(&format!("{ignored}."))) {
                continue;
            }
            let old = global.and_then(|table| table.get(key));
            if let Some(table) = value.as_table() {
                visit(&name, table, old.and_then(toml::Value::as_table), saved_key, ignored, out);
            } else if saved_key == Some(name.as_str()) || old.is_none_or(|previous| previous != value) {
                let shown = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                out.push((name, shown));
            }
        }
    }
    let workspace_path = workspace_config_path(root);
    let Some(mut workspace) = read(&workspace_path) else {
        return Vec::new();
    };
    let mut ignored: Vec<String> = validate_from_path(&workspace_path).into_iter().filter_map(|diag| match diag {
        ConfigDiagnostic::InvalidValue { key, .. } => Some(key),
        ConfigDiagnostic::UnknownKey { table, key, .. } => Some(if table.is_empty() { key } else { format!("{table}.{key}") }),
        ConfigDiagnostic::MisplacedTable { table, .. } => Some(table),
        ConfigDiagnostic::DeprecatedSection { section, .. } => Some(section),
        _ => None,
    }).chain(["effects.crt".to_owned()]).collect();
    for key in [
        "focus_history_depth",
        "cli",
        "explorer",
        "file_handlers",
        "config_version",
        "experiments",
        "marketplace",
    ] {
        workspace.remove(key);
    }
    let global_config = PlexiConfig::load_from_path(&config_path()).unwrap_or_default();
    let workspace_config = PlexiConfig::load_from_path(&workspace_path).unwrap_or_default();
    let global_bindings = crate::host::keys::build_key_bindings(global_config.keybindings.as_ref());
    if global_config.theme.as_ref().and_then(|theme| theme.preset.as_ref()).is_some() {
        ignored.push("theme_preset".to_owned());
    }
    let resolved_global_theme = crate::ui::theme::resolve_theme_config(&global_config);
    let mut merged_config = global_config;
    merged_config.overlay(workspace_config);
    let effective_bindings = crate::host::keys::build_key_bindings(merged_config.keybindings.as_ref());
    if let Some(bindings) = workspace.get("keybindings").and_then(toml::Value::as_table) {
        for key in bindings.keys() {
            if global_bindings.chord_for_id(key) == effective_bindings.chord_for_id(key)
                && KNOWN_KEYBINDINGS.contains(&key.as_str()) {
                ignored.push(format!("keybindings.{key}"));
            }
        }
    }
    let mut global = read(&config_path()).unwrap_or_default();
    global.entry("font_size").or_insert(toml::Value::Float(crate::ui::theme::FONT_SIZE as f64));
    global.entry("ui_scale").or_insert(toml::Value::Float(crate::app::ui_scale::UI_SCALE_DEFAULT as f64));
    for (key, default) in [
        ("confirm_quit", true), ("confirm_close", false),
        ("confirm_context_close", true), ("osc_pane_title", PlexiConfig::default().osc_pane_title_enabled()),
    ] { global.entry(key).or_insert(toml::Value::Boolean(default)); }
    let ai_defaults = AiConfig::default();
    for (section, key, default) in [
        ("attention", "style", toml::Value::String("normal".to_owned())),
        ("attention", "intensity", toml::Value::Float(1.0)),
        ("attention", "dock", toml::Value::String("badge".to_owned())),
        ("theme", "state_preset", toml::Value::String("okabe-ito".to_owned())),
        ("theme", "pip_dim", toml::Value::Float(0.72)),
        ("log", "level", toml::Value::String("info".to_owned())),
        ("log", "retention_days", toml::Value::Integer(30)),
        ("agents", "os_notifications", toml::Value::Boolean(true)),
        ("agents", "stalled_after_secs", toml::Value::Integer(120)),
        ("agents", "stale_failure_hours", toml::Value::Integer(crate::agent::fleet::DEFAULT_STALE_FAILURE_HOURS as i64)),
        ("agents", "restore_mode", toml::Value::String("lazy".to_owned())),
        ("agents", "standby_scrollback_lines", toml::Value::Integer(PlexiConfig::default().standby_scrollback_lines() as i64)),
        ("effects", "ghost", toml::Value::Boolean(true)),
        ("effects", "ghost_opacity", toml::Value::Float(EffectsConfig::default().unfocused_opacity().unwrap_or(0.75) as f64)),
        ("notifications", "enabled", toml::Value::Boolean(true)),
        ("notifications", "focus_mode", toml::Value::Boolean(false)),
        ("ai", "per_app_daily_usd", toml::Value::Float(ai_defaults.effective_per_plugin_daily_usd())),
        ("ai", "global_daily_usd", toml::Value::Float(ai_defaults.effective_global_daily_usd())),
        ("terminal", "minimum_contrast", toml::Value::Float(DEFAULT_TERMINAL_MINIMUM_CONTRAST as f64)),
        ("terminal", "open_in_plexi", toml::Value::Boolean(PlexiConfig::default().terminal_open_in_plexi())),
        ("permissions", "soft_grant_days", toml::Value::Integer(DEFAULT_SOFT_GRANT_DAYS as i64)),
        ("permissions", "assistant_mode", toml::Value::String(DEFAULT_ASSISTANT_TOOL_MODE.as_str().to_owned())),
        ("cloud", "retain_local_history", toml::Value::Boolean(CloudConfig::default().retain_local_history())),
    ] {
        let section = global.entry(section).or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(table) = section.as_table_mut() { table.entry(key).or_insert(default); }
    }
    global.entry("pane_gap").or_insert(toml::Value::Float(4.0));
    global
        .entry("pane_corner_radius")
        .or_insert(toml::Value::Integer(
            crate::ui::style::RADIUS_PANE.nw as i64,
        ));
    global
        .entry("pane_title_font_size")
        .or_insert(toml::Value::Float(12.0));
    let legacy_preset = global
        .get("theme_preset")
        .and_then(toml::Value::as_str)
        .unwrap_or(crate::ui::theme::DEFAULT_PRESET)
        .to_owned();
    global
        .entry("theme_preset")
        .or_insert(toml::Value::String(legacy_preset.clone()));
    let theme = global
        .entry("theme")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let Some(theme) = theme.as_table_mut() {
        theme.entry("preset").or_insert(toml::Value::String(legacy_preset));
        match toml::Value::try_from(resolved_global_theme) {
            Ok(toml::Value::Table(resolved)) => {
                for (key, value) in resolved { theme.entry(key).or_insert(value); }
            }
            Ok(_) => log::error!("config: resolved theme did not serialize as a table"),
            Err(error) => log::error!("config: could not serialize resolved theme: {error}"),
        }
    }
    let mut result = Vec::new();
    visit("", &workspace, Some(&global), saved_key, &ignored, &mut result);
    result
}

/// Opens `path` with a fallback chain: VS Code → system default → TextEdit.
/// Returns `true` if any opener succeeded. Used by `plexi config edit` when
/// `$EDITOR` is unset; the in-host config entry points use the Plexi editor.
#[cfg(target_os = "macos")]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    let candidates: &[&[&str]] = &[&["-a", "Visual Studio Code"], &["-t"], &["-a", "TextEdit"]];
    // `open` hands the file to LaunchServices and returns; the editor is not
    // its descendant, so the helper's session ending does not touch it.
    const OPEN_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
    for args in candidates {
        let opened = crate::host::env::helper("open")
            .args(*args)
            .arg(path)
            .run("`open`", OPEN_LIMIT);
        if let Err(error) = &opened {
            log::info!("open_file_with_fallback: `open {args:?}` failed: {error}");
            // A next opener is tried only when this one refused; after a hang
            // or an `open` that could not be stopped, a second could open the
            // file twice.
            if !error.is_tool_failure() {
                return false;
            }
        }
        if opened.is_ok() {
            log::info!(
                "open_file_with_fallback: opened {} (args: {:?})",
                path.display(),
                args
            );
            return true;
        }
        let opener_desc = if args.is_empty() {
            "system default".to_string()
        } else {
            format!("{:?}", args)
        };
        log::warn!(
            "open_file_with_fallback: opener {} failed for {}, trying next",
            opener_desc,
            path.display()
        );
    }
    false
}

/// Linux opener chain: VS Code → the XDG default handler. `xdg-open` is the
/// desktop-agnostic entry point every Linux DE honours, so there is no third
/// candidate worth adding — a machine with no XDG handler has no configured
/// editor to fall back to, and the caller reports that honestly.
#[cfg(target_os = "linux")]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    for opener in ["code", "xdg-open"] {
        let mut command = crate::host::env::command(opener);
        match command
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {
                log::info!(
                    "open_file_with_fallback: opened {} with {opener}",
                    path.display()
                );
                return true;
            }
            Ok(status) => log::warn!(
                "open_file_with_fallback: {opener} exited {status:?} for {}, trying next",
                path.display()
            ),
            Err(e) => log::warn!(
                "open_file_with_fallback: {opener} unavailable ({e}) for {}, trying next",
                path.display()
            ),
        }
    }
    log::warn!(
        "open_file_with_fallback: no opener succeeded for {}",
        path.display()
    );
    false
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    log::warn!(
        "open_file_with_fallback: no platform implementation for {}",
        path.display()
    );
    false
}

impl PlexiConfig {
    /// The valid `[agents.<name>]` entries. Invalid ones were reported and
    /// dropped at load.
    pub fn agent_entries(&self) -> AgentEntries {
        AgentEntries(
            self.agents
                .as_ref()
                .map(|agents| {
                    agents
                        .entries
                        .iter()
                        .filter(|(_, entry)| entry.validate().is_ok())
                        .map(|(name, entry)| (name.clone(), entry.clone()))
                        .collect()
                })
                .unwrap_or_default(),
        )
    }
    pub fn osc_pane_title_enabled(&self) -> bool {
        self.osc_pane_title.unwrap_or(true)
    }

    pub fn soft_grant_days(&self) -> u32 {
        self.permissions
            .as_ref()
            .map(PermissionsConfig::effective_soft_grant_days)
            .unwrap_or(DEFAULT_SOFT_GRANT_DAYS)
    }

    /// The Assistant tool mode for a context with none chosen in its pane.
    pub fn assistant_tool_mode(&self) -> AssistantToolMode {
        self.permissions
            .as_ref()
            .and_then(|permissions| permissions.assistant_mode)
            .unwrap_or(DEFAULT_ASSISTANT_TOOL_MODE)
    }

    pub fn agent_restore_mode(&self) -> AgentRestoreMode {
        self.agents
            .as_ref()
            .and_then(|a| a.restore_mode)
            .unwrap_or_default()
    }

    /// Number of terminal scrollback lines retained for a Standby restore view.
    pub fn standby_scrollback_lines(&self) -> usize {
        self.agents
            .as_ref()
            .and_then(|a| a.standby_scrollback_lines)
            .unwrap_or(20)
    }

    /// Load the global config only — no project-level merge. Most call sites
    /// should prefer [`load_with_workspace`] so a workspace's
    /// channel-scoped config can override.
    pub fn load() -> Self {
        let path = config_path();
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, CONFIG_TEMPLATE) {
                Ok(()) => log::info!("config: created default config at {path:?}"),
                Err(e) => log::warn!("config: could not write default config to {path:?}: {e}"),
            }
        }
        migrate_config(&path);
        Self::load_from_path(&path).unwrap_or_default()
    }

    /// Load `path` as a `PlexiConfig`. Returns `None` if the file is absent or
    /// unreadable. A retired, unknown, or invalid key is logged as an error
    /// and skipped; every other setting still loads.
    pub(crate) fn load_from_path(path: &Path) -> Option<Self> {
        Self::load_from_path_with_diagnostics(path).map(|(cfg, _)| cfg)
    }

    /// [`Self::load_from_path`] plus the diagnostics for every key it skipped.
    fn load_from_path_with_diagnostics(path: &Path) -> Option<(Self, Vec<ConfigDiagnostic>)> {
        let data = match std::fs::read_to_string(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                log::error!("config: failed to read {}: {e}", path.display());
                return None;
            }
        };
        let (cfg, diags) = parse_config_lenient(&data, path);
        log::info!(
            "config: loaded {} config_version={} skipped={}",
            path.display(),
            cfg.config_version.unwrap_or(0),
            diags.len()
        );
        for diag in &diags {
            match diag {
                ConfigDiagnostic::DeprecatedSection { error: false, .. } => {
                    log::warn!("config: {diag}")
                }
                _ => log::error!("config: setting not applied: {diag}"),
            }
        }
        if cfg.effects.as_ref().is_some_and(|e| e.crt.is_some()) {
            log::debug!(
                "config: ignoring retired `[effects] crt` toggle in {}",
                path.display()
            );
        }
        Some((cfg, diags))
    }

    /// CLI-only strict parser used by machine-readable config access.
    pub(crate) fn load_from_path_for_cli(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(data) => {
                if let Some(error) = legacy_ai_error(&data) {
                    return Err(error);
                }
                let (cfg, diags) = parse_config_lenient(&data, path);
                match diags.iter().find(|diag| diag.is_error()) {
                    Some(diag) => Err(diag.to_string()),
                    None => Ok(Some(cfg)),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Load the global config and overlay the workspace's channel-scoped
    /// config on top if it exists. Project-level values override globals on a
    /// per-field basis; unset project fields preserve the global value.
    pub fn load_with_workspace(workspace_root: Option<&Path>) -> Self {
        let mut merged = Self::load();
        let Some(root) = workspace_root else {
            return merged;
        };
        let project_path = workspace_config_path(root);
        if let Some(project) = Self::load_from_path(&project_path) {
            merged.overlay(project);
        }
        merged
    }

    /// Field-level overlay of `other` on top of `self`. Any `Some(_)` value in
    /// `other` replaces the corresponding field in `self`. Nested structs
    /// (theme, effects, log, notifications) are overlaid recursively.
    fn overlay(&mut self, other: Self) {
        // core_only is host-wide startup policy from the profile, never a workspace override.
        // explorer is one choice for every Explorer, written to the profile only.
        if let Some(attention) = other.attention {
            self.attention
                .get_or_insert_with(Default::default)
                .overlay(attention);
        }
        if other.font_size.is_some() {
            self.font_size = other.font_size;
        }
        if other.ui_scale.is_some() {
            self.ui_scale = other.ui_scale;
        }
        if other.theme_preset.is_some() {
            self.theme_preset = other.theme_preset;
        }
        if other.confirm_quit.is_some() {
            self.confirm_quit = other.confirm_quit;
        }
        if other.confirm_close.is_some() {
            self.confirm_close = other.confirm_close;
        }
        if other.confirm_context_close.is_some() {
            self.confirm_context_close = other.confirm_context_close;
        }
        if other.pane_gap.is_some() {
            self.pane_gap = other.pane_gap;
        }
        if other.pane_corner_radius.is_some() {
            self.pane_corner_radius = other.pane_corner_radius;
        }
        if other.pane_title_font_size.is_some() {
            self.pane_title_font_size = other.pane_title_font_size;
        }
        if other.osc_pane_title.is_some() {
            self.osc_pane_title = other.osc_pane_title;
        }
        match (self.theme.as_mut(), other.theme) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.theme = Some(incoming),
            _ => {}
        }
        match (self.effects.as_mut(), other.effects) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.effects = Some(incoming),
            _ => {}
        }
        match (self.terminal.as_mut(), other.terminal) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.terminal = Some(incoming),
            _ => {}
        }
        match (self.log.as_mut(), other.log) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.log = Some(incoming),
            _ => {}
        }
        match (self.notifications.as_mut(), other.notifications) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.notifications = Some(incoming),
            _ => {}
        }
        match (self.ai.as_mut(), other.ai) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.ai = Some(incoming),
            _ => {}
        }
        match (self.keybindings.as_mut(), other.keybindings) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.keybindings = Some(incoming),
            _ => {}
        }
        match (self.keys.as_mut(), other.keys) {
            (Some(existing), Some(incoming)) => existing.extend(incoming),
            (None, Some(incoming)) => self.keys = Some(incoming),
            _ => {}
        }
        match (self.agents.as_mut(), other.agents) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.agents = Some(incoming),
            _ => {}
        }
        match (self.marketplace.as_mut(), other.marketplace) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.marketplace = Some(incoming),
            _ => {}
        }
        match (self.cloud.as_mut(), other.cloud) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(incoming)) => self.cloud = Some(incoming),
            _ => {}
        }
        match (self.permissions.as_mut(), other.permissions) {
            (Some(existing), Some(incoming)) => existing.overlay(incoming),
            (None, Some(mut incoming)) => {
                // assistant_mode is global-only; see PermissionsConfig::overlay.
                incoming.assistant_mode = None;
                self.permissions = Some(incoming);
            }
            _ => {}
        }
        match (self.views.as_mut(), other.views) {
            (Some(existing), Some(incoming)) => {
                for (view, incoming) in incoming {
                    if incoming.placement.is_some() {
                        existing.insert(view, incoming);
                    }
                }
            }
            (None, Some(incoming)) => self.views = Some(incoming),
            _ => {}
        }
    }

    pub(crate) fn explorer_prefs(&self) -> crate::file_browser::ExplorerPrefs {
        crate::file_browser::ExplorerPrefs::from_config(self.explorer.as_ref())
    }

    pub(crate) fn overlay_for_cli(&mut self, other: Self) {
        self.overlay(other);
    }
}

impl CloudConfig {
    fn overlay(&mut self, other: Self) {
        if other.retain_local_history.is_some() {
            self.retain_local_history = other.retain_local_history;
        }
    }

    /// Local ledger and conversation prune. Unset means keep local history.
    pub fn retain_local_history(&self) -> bool {
        self.retain_local_history.unwrap_or(false)
    }
}

impl MarketplaceConfig {
    fn overlay(&mut self, other: Self) {
        macro_rules! overlay_field {
            ($field:ident) => {
                if other.$field.is_some() {
                    self.$field = other.$field;
                }
            };
        }
        overlay_field!(registry_url);
        overlay_field!(cdn_url);
        overlay_field!(submit_url);
        overlay_field!(account_backend);
        overlay_field!(account_email);
    }
}

/// Resolved marketplace settings for the active channel. Loads the global
/// config (workspace overlay does not apply to marketplace endpoints — they are
/// machine-level, not project-level). Returns the configured values, falling
/// back to in-code defaults at the call site.
fn marketplace_config() -> MarketplaceConfig {
    PlexiConfig::load().marketplace.unwrap_or_default()
}

/// Catalog index URL override, if the user set one.
pub fn marketplace_registry_url() -> Option<String> {
    marketplace_config().registry_url
}

/// Package CDN base override, if set.
pub fn marketplace_cdn_url() -> Option<String> {
    marketplace_config().cdn_url
}

/// Publisher submission endpoint, if configured. `None` = publishing fails
/// closed (prepared but not uploaded).
pub fn marketplace_submit_url() -> Option<String> {
    marketplace_config().submit_url
}

/// Account/auth backend selector (e.g. `"none"`, `"plexi"`). `None` = stub.
pub fn marketplace_account_backend() -> Option<String> {
    marketplace_config().account_backend
}

/// The accounts service the account token goes to: the compiled-in product
/// host. Only test builds may point it elsewhere (stint 1288).
pub fn marketplace_account_url() -> String {
    test_hooks::ACCOUNT_URL
        .value()
        .and_then(|url| url.into_string().ok())
        .unwrap_or_else(|| crate::app::account::DEFAULT_ACCOUNT_URL.to_string())
}

/// Default email pre-filled by `plexi account login`, if set.
pub fn marketplace_account_email() -> Option<String> {
    marketplace_config().account_email
}

impl ThemeConfig {
    fn overlay(&mut self, other: Self) {
        macro_rules! overlay_field {
            ($field:ident) => {
                if other.$field.is_some() {
                    self.$field = other.$field;
                }
            };
        }
        overlay_field!(preset);
        overlay_field!(state_preset);
        overlay_field!(state_working);
        overlay_field!(state_waiting);
        overlay_field!(state_blocked);
        overlay_field!(state_needs_you);
        overlay_field!(state_interrupted);
        overlay_field!(state_error);

        overlay_field!(bg_darkest);
        overlay_field!(bg_sidebar);
        overlay_field!(bg_toolbar);
        overlay_field!(terminal_bg);
        overlay_field!(bg_hover);
        overlay_field!(bg_sidebar_hover);
        overlay_field!(bg_active);
        overlay_field!(text_primary);
        overlay_field!(text_dim);
        overlay_field!(text_section);
        overlay_field!(accent);
        overlay_field!(border);
        overlay_field!(foreground);
        overlay_field!(background);
        overlay_field!(black);
        overlay_field!(red);
        overlay_field!(green);
        overlay_field!(yellow);
        overlay_field!(blue);
        overlay_field!(magenta);
        overlay_field!(cyan);
        overlay_field!(white);
        overlay_field!(bright_black);
        overlay_field!(bright_red);
        overlay_field!(bright_green);
        overlay_field!(bright_yellow);
        overlay_field!(bright_blue);
        overlay_field!(bright_magenta);
        overlay_field!(bright_cyan);
        overlay_field!(bright_white);
        overlay_field!(bright_foreground);
        overlay_field!(pip_working);
        overlay_field!(pip_idle);
        overlay_field!(pip_blocked);
        overlay_field!(pip_dim);
    }
}

impl EffectsConfig {
    fn overlay(&mut self, other: Self) {
        if other.crt.is_some() {
            self.crt = other.crt;
        }
        if other.ghost.is_some() {
            self.ghost = other.ghost;
        }
        if other.ghost_opacity.is_some() {
            self.ghost_opacity = other.ghost_opacity;
        }
    }

    /// Resolved unfocused-pane opacity.
    /// `ghost = false` disables; otherwise ghost defaults on at 0.75 opacity.
    pub fn unfocused_opacity(&self) -> Option<f32> {
        if self.ghost == Some(false) {
            None
        } else {
            Some(self.ghost_opacity.unwrap_or(0.75).clamp(0.0, 1.0))
        }
    }
}

impl LogConfig {
    fn overlay(&mut self, other: Self) {
        if other.level.is_some() {
            self.level = other.level;
        }
        if other.retention_days.is_some() {
            self.retention_days = other.retention_days;
        }
    }
}

impl NotificationsConfig {
    fn overlay(&mut self, other: Self) {
        if other.enabled.is_some() {
            self.enabled = other.enabled;
        }
        if other.focus_mode.is_some() {
            self.focus_mode = other.focus_mode;
        }
        if other.sound.is_some() {
            self.sound = other.sound;
        }
    }

    /// The configured arrival-cue path, with `sound = ""` normalized to unset.
    /// An explicitly empty value means "no sound" — never "open the empty path
    /// and log a playback error on every notification". Every reader of the
    /// cue path resolves it through here; nothing reads `sound` directly.
    pub fn cue_sound(&self) -> Option<String> {
        self.sound.clone().filter(|s| !s.is_empty())
    }
}

// ── Adopted workspace root (set once by main when an explicit path arg is
// given) ─────────────────────────────────────────────────────────────────────

static ADOPTED_WORKSPACE_ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Set the explicit workspace root adopted from a `plexi <path>` arg. Called
/// once from `main()` after CLI parsing. Subsequent calls are silently ignored
/// — the binary commits to one workspace per process.
pub fn set_adopted_workspace_root(root: Option<PathBuf>) {
    let _ = ADOPTED_WORKSPACE_ROOT.set(root);
}

/// Return the workspace root adopted via `plexi <path>` (the "open folder"
/// arg). When unset, callers should fall back to walking up from CWD via
/// [`crate::app::registry::resolve_workspace_root`].
pub fn adopted_workspace_root() -> Option<PathBuf> {
    ADOPTED_WORKSPACE_ROOT.get().and_then(|opt| opt.clone())
}

// ── Adopted context path (set once by main when `plexi <path>` targets a
// directory without a `.plexi/` workspace) ──────────────────────────────────

static ADOPTED_CONTEXT_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Store a directory path for context-only opening (no workspace).
/// Called from `parse_workspace_path_arg` when the target dir has no `.plexi/`.
pub fn set_adopted_context_path(path: PathBuf) {
    if let Ok(mut guard) = ADOPTED_CONTEXT_PATH.lock() {
        *guard = Some(path);
    }
}

/// The adopted context path, without consuming it.
pub fn adopted_context_path() -> Option<PathBuf> {
    ADOPTED_CONTEXT_PATH
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Consume the adopted context path. Returns `Some` at most once.
pub fn take_adopted_context_path() -> Option<PathBuf> {
    ADOPTED_CONTEXT_PATH
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
}

/// Convenience: the active workspace root for this process. Returns the
/// adopted root if set, otherwise walks up from the current working
/// directory looking for a `.plexi/` ancestor.
pub fn active_workspace_root() -> Option<PathBuf> {
    if let Some(adopted) = adopted_workspace_root() {
        return Some(adopted);
    }
    let cwd = std::env::current_dir().ok()?;
    crate::app::registry::resolve_workspace_root(&cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Fix round 1 defect 3: a workspace overlay setting `[notifications]
    /// sound` must override the global value, not be silently discarded.
    /// Stint 2120: a config without the key keeps prompting, a bad value is
    /// named, and a workspace config cannot relax the global choice.
    #[test]
    fn assistant_mode_defaults_to_ask_names_a_bad_value_and_is_global_only() {
        use AssistantToolMode::{Ask, FullAuto, TrustContext};
        assert_eq!(parse_text("").assistant_tool_mode(), Ask);
        assert_eq!(
            parse_text("[permissions]\nassistant_mode = \"trust_context\"\n").assistant_tool_mode(),
            TrustContext
        );
        let diagnostics = validate_text(
            "[permissions]\nassistant_mode = \"yolo\"\n",
            Path::new("config.toml"),
        );
        let named = diagnostics.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(named.iter().any(|line| line.contains("assistant_mode")), "{named:?}");
        for global in ["[permissions]\nassistant_mode = \"ask\"\n", ""] {
            let mut merged = parse_text(global);
            merged.overlay(parse_text("[permissions]\nassistant_mode = \"full_auto\"\n"));
            assert_eq!(merged.assistant_tool_mode(), Ask, "global {global:?}");
            assert_ne!(merged.assistant_tool_mode(), FullAuto);
        }
    }

    #[test]
    fn notifications_overlay_carries_sound() {
        let mut base = NotificationsConfig {
            sound: Some("/global/cue.wav".to_string()),
            ..Default::default()
        };
        base.overlay(NotificationsConfig {
            sound: Some("/workspace/cue.wav".to_string()),
            ..Default::default()
        });
        assert_eq!(base.sound.as_deref(), Some("/workspace/cue.wav"));

        // An overlay that says nothing about sound keeps the global value.
        base.overlay(NotificationsConfig::default());
        assert_eq!(base.sound.as_deref(), Some("/workspace/cue.wav"));
    }

    /// `sound = ""` means "no sound" — never a `File::open("")` error logged
    /// on every notification. A workspace overlay uses it to silence a
    /// globally configured cue.
    #[test]
    fn empty_sound_normalizes_to_unset() {
        let cfg = NotificationsConfig {
            sound: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(cfg.cue_sound(), None);

        let cfg = NotificationsConfig {
            sound: Some("/tmp/cue.wav".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.cue_sound().as_deref(), Some("/tmp/cue.wav"));
        assert_eq!(NotificationsConfig::default().cue_sound(), None);
    }

    #[test]
    fn config_dir_name_bare_plexi() {
        let result = channel_suffix_from_basename("plexi");
        assert_eq!(result, ".plexi");
    }

    #[test]
    fn config_dir_name_alpha() {
        assert_eq!(channel_suffix_from_basename("plexi-alpha"), ".plexi-alpha");
    }

    #[test]
    fn windows_executable_suffix_does_not_become_part_of_the_channel() {
        assert_eq!(
            channel_suffix_from_basename("plexi-alpha.exe"),
            ".plexi-alpha"
        );
        assert_eq!(channel_from_basename("plexi-alpha.exe"), Some("alpha"));
        assert_eq!(
            resolve_channel_dir("plexi-alpha.exe", Some("beta")),
            ".plexi-alpha"
        );
    }

    #[test]
    fn only_numbered_pr_channels_are_test_channels() {
        assert!(is_matching_test_channel(Some("pr-1"), Some("pr-1")));
        assert!(is_matching_test_channel(Some("pr-2493"), Some("pr-2493")));

        for (compiled, runtime) in [
            (None, Some("pr-1")),
            (Some("pr-1"), None),
            (Some("pr-1"), Some("main")),
            (Some("pr-1"), Some("alpha")),
            (Some("pr-1"), Some("beta")),
            (Some("pr-1"), Some("pr-2")),
            (Some("pr-"), Some("pr-")),
            (Some("pr-evil"), Some("pr-evil")),
            (Some("pr-12a"), Some("pr-12a")),
            (Some("PR-1"), Some("PR-1")),
        ] {
            assert!(
                !is_matching_test_channel(compiled, runtime),
                "compiled={compiled:?}, runtime={runtime:?} must not be a test channel"
            );
        }
    }

    #[test]
    fn config_dir_name_gpui() {
        assert_eq!(channel_suffix_from_basename("plexi-gpui"), ".plexi-gpui");
    }

    #[test]
    fn config_dir_name_pr() {
        assert_eq!(
            channel_suffix_from_basename("plexi-pr-817"),
            ".plexi-pr-817"
        );
    }

    #[test]
    fn config_dir_name_path_with_alpha_component() {
        // A binary at /Users/alpha/bin/plexi must NOT resolve to .plexi-alpha.
        // The extractor must use basename only, not the full path.
        assert_eq!(channel_suffix_from_basename("plexi"), ".plexi");
    }

    #[test]
    fn config_dir_name_respects_test_channel_override() {
        let _guard = set_test_channel("pr-999");
        assert_eq!(config_dir_name(), ".plexi-pr-999");
    }

    #[test]
    fn workspace_channel_dir_respects_test_channel_override() {
        let _guard = set_test_channel("pr-999");
        assert_eq!(workspace_channel_dir(), ".plexi-pr-999");
    }

    #[test]
    fn ambient_channel_does_not_select_a_real_profile_in_tests_child() {
        if std::env::var_os("TEST_AMBIENT_CHANNEL_CHILD").is_none() {
            return;
        }
        assert_ne!(workspace_channel_dir(), ".plexi-beta");
        assert_ne!(config_dir_name(), ".plexi-beta");
    }

    #[test]
    fn ambient_channel_does_not_select_a_real_profile_in_tests() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::tests::ambient_channel_does_not_select_a_real_profile_in_tests_child",
            ])
            .env("PLEXI_CHANNEL", "beta")
            .env("TEST_AMBIENT_CHANNEL_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn channel_named_binary_wins_over_ambient_channel() {
        // A `plexi-alpha` shim invoked from inside a beta pane addresses alpha.
        assert_eq!(
            resolve_channel_dir("plexi-alpha", Some("beta")),
            ".plexi-alpha"
        );
        assert_eq!(
            resolve_channel_dir("plexi-pr-42", Some("beta")),
            ".plexi-pr-42"
        );
        assert_eq!(
            resolve_channel_dir("plexi-beta", Some("alpha")),
            ".plexi-beta"
        );
    }

    #[test]
    fn bare_binary_adopts_ambient_channel() {
        // The bare binary names no channel of its own, so the pane's channel
        // decides which profile it talks to (#2109).
        assert_eq!(
            resolve_channel_dir("plexi", Some("pr-999")),
            ".plexi-pr-999"
        );
        assert_eq!(resolve_channel_dir("plexi", Some("beta")), ".plexi-beta");
    }

    #[test]
    fn bare_binary_outside_a_pane_uses_stable_profile() {
        assert_eq!(resolve_channel_dir("plexi", None), ".plexi");
        assert_eq!(resolve_channel_dir("plexi", Some("")), ".plexi");
    }

    #[test]
    #[should_panic(expected = "real channel profile dir \".plexi-beta\"")]
    fn isolated_profile_guard_names_real_profile_dir() {
        assert_test_profile_is_isolated(".plexi-beta");
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn ui_scale_round_trips_and_is_a_known_key() {
        let cfg: PlexiConfig = toml::from_str("ui_scale = 1.3\n").unwrap();
        assert_eq!(cfg.ui_scale, Some(1.3));
        let none: PlexiConfig = toml::from_str("font_size = 14.0\n").unwrap();
        assert_eq!(none.ui_scale, None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "ui_scale = 1.3\n").unwrap();
        assert!(validate_from_path(&path).is_empty());
    }

    #[test]
    fn pane_corner_radius_parses_validates_and_overlays() {
        let mut config: PlexiConfig = toml::from_str("pane_corner_radius = 12\n").unwrap();
        assert_eq!(config.pane_corner_radius, Some(12));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "pane_corner_radius = 12\n").unwrap();
        assert!(validate_from_path(&path).is_empty());
        config.overlay(toml::from_str("pane_corner_radius = 0\n").unwrap());
        assert_eq!(config.pane_corner_radius, Some(0));
        assert!(toml::from_str::<PlexiConfig>("pane_corner_radius = -1\n").is_err());
        assert!(toml::from_str::<PlexiConfig>("pane_corner_radius = 256\n").is_err());
    }

    #[test]
    fn ui_scale_out_of_range_clamps_on_use() {
        use crate::app::ui_scale::clamp_scale;
        for (raw, want) in [(9.0_f32, 2.0_f32), (0.01, 0.6), (-3.0, 0.6), (1.25, 1.25)] {
            let cfg: PlexiConfig = toml::from_str(&format!("ui_scale = {raw}\n")).unwrap();
            assert_eq!(cfg.ui_scale.map(clamp_scale), Some(want));
        }
    }

    #[test]
    fn ui_scale_overlay_prefers_project_value() {
        let mut global: PlexiConfig = toml::from_str("ui_scale = 1.1\n").unwrap();
        let project: PlexiConfig = toml::from_str("ui_scale = 1.5\n").unwrap();
        global.overlay(project);
        assert_eq!(global.ui_scale, Some(1.5));
    }

    #[test]
    fn validate_valid_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "font_size = 14.0\n[theme]\npreset = \"dracula\"\n").unwrap();
        let diags = validate_from_path(&path);
        assert!(diags.is_empty(), "expected no diagnostics, got: {diags:?}");
    }

    const PI_DEFAULT: &str = "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"vendor/fast\"\nthinking = \"low\"\n";

    fn rendered_diagnostics(
        text: &str,
    ) -> (Vec<ConfigDiagnostic>, String, PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        let diags = validate_from_path(&path);
        let rendered = diags
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        (diags, rendered, path, dir)
    }

    #[test]
    fn agent_entries_resolve_pi_and_command_entries_and_default() {
        let entries = AgentEntries::from_toml(&format!(
            "{PI_DEFAULT}[agents.claude]\ncommand = \"claude\"\n[agents]\nrestore_mode = \"eager\"\n"
        ));
        let pi = PiTarget {
            provider: "openrouter".into(),
            model: "vendor/fast".into(),
            thinking: "low".into(),
            base_url: None,
        };
        assert_eq!(entries.resolve(None), Ok(AgentEntry::Pi(pi.clone())));
        assert_eq!(
            entries.resolve(Some("default")),
            Ok(AgentEntry::Pi(pi.clone()))
        );
        assert_eq!(entries.pi(None), Ok(pi));
        assert_eq!(
            entries.resolve(Some("claude")),
            Ok(AgentEntry::Command("claude".into()))
        );
        assert_eq!(
            entries.names(),
            vec!["claude".to_string(), "default".to_string()]
        );
        assert_eq!(entries.pi_names(), vec!["default".to_string()]);
        let err = entries.pi(Some("claude")).unwrap_err();
        assert!(err.contains("[agents.claude] is a command entry"), "{err}");
    }

    /// Stint 2119: a keyless OpenAI-compatible entry routes to its own
    /// `base_url`; OpenRouter keeps its route; other providers are Pi's own.
    #[test]
    fn openai_compatible_entry_routes_to_its_base_url() {
        let entries = AgentEntries::from_toml(&format!(
            "{PI_DEFAULT}[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"qwen2.5-coder:7b\"\nthinking = \"off\"\nbase_url = \"http://localhost:11434/v1/\"\n\
             [agents.pi-own]\nharness = \"pi\"\nprovider = \"anthropic\"\nmodel = \"big\"\nthinking = \"high\"\n"
        ));
        let local = entries.pi(Some("local")).unwrap();
        assert_eq!(local.base_url.as_deref(), Some("http://localhost:11434/v1"));
        assert_eq!(
            local.route(),
            Ok(ModelRoute::OpenAiCompatible {
                chat_url: "http://localhost:11434/v1/chat/completions".into()
            })
        );
        assert_eq!(
            entries.pi(None).unwrap().route(),
            Ok(ModelRoute::OpenRouter)
        );
        let err = entries.pi(Some("pi-own")).unwrap().route().unwrap_err();
        assert!(
            err.contains("\"anthropic\" is reached by Pi itself"),
            "{err}"
        );
    }

    #[test]
    fn unknown_or_missing_agent_entry_errors_name_the_key_file_and_entries() {
        let entries = AgentEntries::from_toml(PI_DEFAULT);
        let err = entries.resolve(Some("c-large")).unwrap_err();
        let path = config_path().display().to_string();
        assert!(
            err.contains(&format!("no [agents.c-large] entry in {path}")),
            "{err}"
        );
        assert!(
            err.contains("config.toml; configured entries: default. Add this to it:\n"),
            "{err}"
        );
        // The unknown name gets the shipped entry under its own name, paste-ready.
        let snippet = err.split_once("Add this to it:\n").unwrap().1;
        assert_eq!(snippet, agent_snippet("c-large"));
        assert!(snippet.starts_with("[agents.c-large]\n"), "{snippet}");
        assert_eq!(
            AgentEntries::from_toml(snippet).pi(Some("c-large")).unwrap(),
            AgentEntries::from_toml(CONFIG_TEMPLATE).pi(None).unwrap()
        );
        // A name that needs quoting stays paste-ready.
        let err = entries.resolve(Some("my agent")).unwrap_err();
        let snippet = err.split_once("Add this to it:\n").unwrap().1;
        assert!(snippet.starts_with("[agents.\"my agent\"]\n"), "{snippet}");
        assert!(
            AgentEntries::from_toml(snippet).pi(Some("my agent")).is_ok(),
            "{snippet}"
        );
        // An install from before the [agents] table: the error is paste-ready.
        let err = AgentEntries::default().resolve(None).unwrap_err();
        assert!(
            err.contains(&format!(
                "no [agents.default] entry in {path}; none are configured. Add this to it:\n"
            )),
            "{err}"
        );
        let snippet = err.split_once("Add this to it:\n").unwrap().1;
        assert_eq!(snippet, agent_snippet(DEFAULT_AGENT_ENTRY));
        let pasted = AgentEntries::from_toml(snippet);
        assert!(
            matches!(pasted.resolve(None), Ok(AgentEntry::Pi(_))),
            "{snippet}"
        );
        assert_eq!(
            pasted.pi(None).unwrap(),
            AgentEntries::from_toml(CONFIG_TEMPLATE).pi(None).unwrap(),
            "the snippet is the shipped default"
        );
    }

    #[test]
    fn agent_entry_validation_names_the_entry_field() {
        for (text, key, reason) in [
            ("[agents.default]\nharness = \"pi\"\nmodel = \"m\"\nthinking = \"low\"\n", "agents.default.provider", "is required"),
            ("[agents.default]\nharness = \"pi\"\nprovider = \"p\"\nthinking = \"low\"\n", "agents.default.model", "is required"),
            ("[agents.default]\nharness = \"pi\"\nprovider = \"p\"\nmodel = \"m\"\nthinking = \"turbo\"\n", "agents.default.thinking", "is not one of"),
            ("[agents.default]\nharness = \"pi\"\nprovider = \"bad provider\"\nmodel = \"m\"\nthinking = \"low\"\n", "agents.default.provider", "without whitespace"),
            ("[agents.x]\nharness = \"aider\"\ncommand = \"aider\"\n", "agents.x.harness", "is not a known harness"),
            ("[agents.claude]\ncommand = \"claude\"\nmodel = \"claude-sonnet\"\n", "agents.claude.model", "a command entry carries no model"),
            ("[agents.claude]\nthinking = \"low\"\n", "agents.claude.thinking", "is only allowed"),
            ("[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\n", "agents.local.base_url", "is required for provider"),
            ("[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"http://localhost:1/v1\"\n", "agents.default.base_url", "is only allowed with provider"),
            ("[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"file:///tmp/x\"\n", "agents.local.base_url", "must be an http"),
            ("[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"http://user:pw@localhost/v1\"\n", "agents.local.base_url", "must not carry credentials"),
            ("[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"http://localhost:11434/v1\"\napi_key_secret = \"my-endpoint-key\"\n", "agents.local.api_key_secret", "only to OpenRouter"),
            ("[agents.claude]\ncommand = \"claude\"\nbase_url = \"http://localhost:1/v1\"\n", "agents.claude.base_url", "is only allowed"),
            ("[agents.empty]\ncommand = \" \"\n", "agents.empty.command", "must be non-empty"),
        ] {
            let (diags, rendered, path, _dir) = rendered_diagnostics(text);
            assert!(diags.iter().any(ConfigDiagnostic::is_error), "{text}: {rendered}");
            assert!(rendered.contains(&format!("{}: {key} ", path.display())), "{text}: {rendered}");
            assert!(rendered.contains(reason), "{text}: {rendered}");
            let cfg = PlexiConfig::load_from_path(&path).unwrap();
            assert!(cfg.agent_entries().names().is_empty(), "{text}: an invalid entry must be dropped");
        }
    }

    #[test]
    fn retired_model_and_tier_keys_fail_with_the_key_and_file_named() {
        for (text, key) in [
            ("[models.fast]\nmodel = \"x\"\n", "models"),
            ("[models.slow]\nthinking = \"high\"\n", "models"),
            ("[agents]\nlow = \"claude\"\n", "agents.low"),
            ("[agents]\nmedium = \"claude\"\n", "agents.medium"),
            ("[agents]\nhigh = \"claude\"\n", "agents.high"),
        ] {
            let (diags, rendered, path, _dir) =
                rendered_diagnostics(&format!("{PI_DEFAULT}{text}"));
            assert!(
                diags.iter().any(ConfigDiagnostic::is_error),
                "{text}: {rendered}"
            );
            assert!(
                rendered.contains(&format!("{}: {key} was removed; use", path.display())),
                "{text}: {rendered}"
            );
            assert!(
                rendered.contains(&format!(
                    "Add this to {}:\n{}",
                    path.display(),
                    agent_snippet(DEFAULT_AGENT_ENTRY)
                )),
                "{text}: {rendered}"
            );
            assert!(rendered.contains("[agents.<name>]"), "{text}: {rendered}");
            assert!(!rendered.contains("unknown key"), "{text}: {rendered}");
            let err = PlexiConfig::load_from_path_for_cli(&path)
                .err()
                .expect("cli load refuses");
            assert!(err.contains(&format!("{key} was removed")), "{err}");
            // The rest of the file still loads.
            let cfg = PlexiConfig::load_from_path(&path).unwrap();
            assert_eq!(
                cfg.agent_entries().names(),
                vec!["default".to_string()],
                "{text}"
            );
        }
    }

    #[test]
    fn agent_entries_workspace_overlay_replaces_entries_by_name() {
        let mut global: PlexiConfig = toml::from_str(&format!(
            "{PI_DEFAULT}[agents.claude]\ncommand = \"claude\"\n"
        ))
        .unwrap();
        global.overlay(
            toml::from_str("[agents.default]\nharness = \"pi\"\nprovider = \"p\"\nmodel = \"ws/model\"\nthinking = \"high\"\n")
                .unwrap(),
        );
        let entries = global.agent_entries();
        assert_eq!(entries.pi(None).unwrap().model, "ws/model");
        assert_eq!(
            entries.resolve(Some("claude")),
            Ok(AgentEntry::Command("claude".into()))
        );
    }

    #[test]
    fn validate_reports_removed_hide_pane_keybinding_as_unknown() {
        // Stint 1457: pane hiding was removed. A config that still binds
        // `hide_pane` gets the ordinary unknown-key warning and keeps loading;
        // `park_context` stays a known action.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[keybindings]\nhide_pane = \"cmd+u\"\npark_context = \"cmd+shift+u\"\n",
        )
        .unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1, "expected one diagnostic, got: {diags:?}");
        assert!(
            matches!(
                &diags[0],
                ConfigDiagnostic::UnknownKey { table, key, .. }
                    if table == "keybindings" && key == "hide_pane"
            ),
            "{diags:?}"
        );
        assert!(!diags[0].is_error(), "an unknown keybinding is a warning");
    }

    #[test]
    fn validate_marketplace_config_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[marketplace]\n\
             registry_url = \"https://plexiapp.com/registry/v1/index.json\"\n\
             cdn_url = \"https://plexiapp.com/registry/v1/packages\"\n\
             submit_url = \"https://plexiapp.com/registry/v1/submit\"\n\
             account_backend = \"plexi\"\n\
             account_email = \"publisher@example.com\"\n",
        )
        .unwrap();
        let diags = validate_from_path(&path);
        assert!(diags.is_empty(), "expected no diagnostics, got: {diags:?}");
    }

    /// Stint 1288 item 4: the account token goes only to the compiled-in
    /// account host; a config line cannot move it, and the line is reported.
    #[test]
    fn anchors_config_account_url_does_not_move_the_account_host() {
        let dir = tempfile::tempdir().unwrap();
        let _profile = set_test_profile_dir(dir.path().to_path_buf());
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[marketplace]\naccount_url = \"http://127.0.0.1:9/elsewhere\"\n",
        )
        .unwrap();
        assert_eq!(
            marketplace_account_url(),
            crate::app::account::DEFAULT_ACCOUNT_URL
        );
        let diags = validate_from_path(&path);
        assert!(
            diags
                .iter()
                .any(|d| d.is_error() && d.to_string().contains("account_url")),
            "{diags:?}"
        );
    }

    #[test]
    fn validate_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "font_size = not_a_number\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].is_error());
        assert!(diags[0].to_string().contains("config.toml"));
    }

    #[test]
    fn validate_unknown_key_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "font_size = 14.0\nfoobar = true\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1);
        assert!(!diags[0].is_error());
        assert!(diags[0].to_string().contains("foobar"));
    }

    #[test]
    fn validate_osc_pane_title_top_level_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "osc_pane_title = false\n").unwrap();
        let diags = validate_from_path(&path);
        assert!(diags.is_empty(), "expected no diagnostics, got: {diags:?}");
    }

    #[test]
    fn osc_pane_title_defaults_on() {
        let default_cfg = PlexiConfig::default();
        assert!(default_cfg.osc_pane_title_enabled());

        let top_level_disabled: PlexiConfig = toml::from_str("osc_pane_title = false\n").unwrap();
        assert!(!top_level_disabled.osc_pane_title_enabled());
    }

    /// Stint 2093: a built-in view placement parses, a bad value or an
    /// unknown view id is reported by its key, and the workspace overrides.
    #[test]
    fn views_placement_is_validated_and_workspace_overrides_it() {
        let (config, diags) = parse_config_lenient(
            "[views.text-editor]\nplacement = \"split_h\"\n",
            Path::new("config.toml"),
        );
        assert!(diags.is_empty(), "{diags:?}");
        let placement = |config: &PlexiConfig| {
            config.views.as_ref().unwrap()["text-editor"]
                .placement
                .clone()
        };
        assert_eq!(placement(&config).as_deref(), Some("split_h"));

        let (bad, diags) = parse_config_lenient(
            "[views.text-editor]\nplacement = \"sideways\"\n[views.nope]\nplacement = \"tab\"\n[views.agents]\nsize = 3\n",
            Path::new("config.toml"),
        );
        let messages: Vec<String> = diags.iter().map(ToString::to_string).collect();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("views.text-editor.placement") && m.contains("sideways")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`nope`") && m.contains("[views]")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`size`") && m.contains("[views.agents]")),
            "{messages:?}"
        );
        assert_eq!(placement(&bad), None, "a bad value never applies");

        let mut merged = config;
        merged.overlay(
            parse_config_lenient(
                "[views.text-editor]\nplacement = \"overlay\"\n",
                Path::new("config.toml"),
            )
            .0,
        );
        assert_eq!(placement(&merged).as_deref(), Some("overlay"));
    }

    #[test]
    fn validate_unknown_key_in_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[effects]\ncrt = true\nfake_flag = true\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].to_string().contains("fake_flag"));
        assert!(diags[0].to_string().contains("[effects]"));
    }

    #[test]
    fn validate_old_force_reload_app_names_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[keybindings]\nforce_reload_app = \"cmd+r\"\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1);
        let message = diags[0].to_string();
        assert!(message.contains("unknown key `force_reload_app` in [keybindings]"), "{message}");
        assert!(message.contains("use `force_reload_view`"), "{message}");
    }

    /// Stint 1970 removed the `edit_commands` binding with no alias: a config
    /// still naming it gets one warning that names the key and its table.
    #[test]
    fn validate_removed_edit_commands_binding_is_a_named_unknown_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[keybindings]\nedit_commands = \"cmd+shift+e\"\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(
            !diags[0].is_error(),
            "a warning, the rest of the file still loads"
        );
        let message = diags[0].to_string();
        assert!(
            message.contains("unknown key `edit_commands` in [keybindings]"),
            "{message}"
        );
    }

    #[test]
    fn canonical_binding_wins_over_its_alias_in_the_same_scope() {
        let (config, diagnostics) = parse_config_lenient(
            "[keybindings]\nforce_reload_plugin = 'cmd+alt+r'\nforce_reload_view = 'cmd+alt+f'\n",
            Path::new("config.toml"),
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(config.keybindings.unwrap().force_reload_view.as_deref(), Some("cmd+alt+f"));
    }

    #[test]
    fn validate_beta_section_is_unknown_after_effects_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[beta]\nghost = true\n").unwrap();
        let diags = validate_from_path(&path);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].to_string().contains("unknown key `beta`"));
    }

    #[test]
    fn terminal_open_in_plexi_defaults_on_and_overlays() {
        let mut cfg = PlexiConfig::default();
        assert!(cfg.terminal_open_in_plexi());
        cfg.overlay(toml::from_str("[terminal]\nopen_in_plexi = false\n").unwrap());
        assert!(!cfg.terminal_open_in_plexi());
        cfg.overlay(toml::from_str("[terminal]\nminimum_contrast = 4.5\n").unwrap());
        assert!(!cfg.terminal_open_in_plexi(), "an unrelated overlay keeps it");
    }

    #[test]
    fn terminal_minimum_contrast_defaults_to_three_and_overlays() {
        let mut cfg = PlexiConfig::default();
        assert_eq!(cfg.terminal_minimum_contrast(), 3.0);
        cfg.overlay(toml::from_str("[terminal]\nminimum_contrast = 4.5\n").unwrap());
        assert_eq!(cfg.terminal_minimum_contrast(), 4.5);
        cfg.overlay(toml::from_str("[terminal]\nminimum_contrast = 1.0\n").unwrap());
        assert_eq!(cfg.terminal_minimum_contrast(), 1.0);
    }

    #[test]
    fn terminal_minimum_contrast_out_of_range_is_reported_and_ignored() {
        for bad in ["0.5", "21.5", "-1.0", "nan", "\"high\""] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fs::write(&path, format!("[terminal]\nminimum_contrast = {bad}\n")).unwrap();
            let diags = validate_from_path(&path);
            assert!(
                diags.iter().any(|d| matches!(d, ConfigDiagnostic::InvalidValue { key, .. } if key == "terminal.minimum_contrast")),
                "{bad}: expected InvalidValue, got {diags:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for ok in ["1.0", "3.0", "21.0"] {
            fs::write(&path, format!("[terminal]\nminimum_contrast = {ok}\n")).unwrap();
            assert!(validate_from_path(&path).is_empty(), "{ok} must validate");
        }
        fs::write(&path, "[terminal]\nminimum_contrast = 0.5\n").unwrap();
        let (cfg, _) = parse_config_lenient(&fs::read_to_string(&path).unwrap(), &path);
        assert_eq!(
            cfg.terminal_minimum_contrast(),
            3.0,
            "bad value falls back to the default"
        );
    }

    #[test]
    fn effects_ghost_defaults_on_at_point_seven_five() {
        let cfg = EffectsConfig::default();
        assert_eq!(cfg.unfocused_opacity(), Some(0.75));

        let disabled: EffectsConfig = toml::from_str("ghost = false\n").unwrap();
        assert_eq!(disabled.unfocused_opacity(), None);

        let custom: EffectsConfig = toml::from_str("ghost_opacity = 0.6\n").unwrap();
        assert_eq!(custom.unfocused_opacity(), Some(0.6));
    }

    #[test]
    fn legacy_effects_table_loads_cleanly_without_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[effects]\ncrt = true\nghost = true\nghost_opacity = 0.8\n",
        )
        .unwrap();

        let diags = validate_from_path(&path);
        assert!(
            diags.is_empty(),
            "legacy [effects] table must validate cleanly: {diags:?}"
        );

        let loaded = PlexiConfig::load_from_path(&path).expect("legacy [effects] must load");
        let effects = loaded.effects.expect("effects table should be parsed");
        assert_eq!(effects.crt, Some(true));
        assert_eq!(effects.unfocused_opacity(), Some(0.8));
    }

    #[test]
    fn validate_missing_file_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.toml");
        let diags = validate_from_path(&path);
        assert!(diags.is_empty());
    }

    #[test]
    fn workspace_shadow_detector_compares_common_implicit_defaults() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(config_path(), "").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "ui_scale = 1.0\nconfirm_quit = true\nconfirm_close = false\nconfirm_context_close = true\nosc_pane_title = true\n[effects]\nghost = true\nghost_opacity = 0.75\n[notifications]\nenabled = true\nfocus_mode = false\n[ai]\nper_app_daily_usd = 1.0\nglobal_daily_usd = 10.0\n[terminal]\nminimum_contrast = 3.0\n[permissions]\nsoft_grant_days = 30\n[cloud]\nretain_local_history = false\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).is_empty());
        std::fs::write(&path, "ui_scale = 1.5\n[terminal]\nminimum_contrast = 4.0\n[permissions]\nsoft_grant_days = 10\n[cloud]\nretain_local_history = true\n").unwrap();
        let keys: Vec<_> = workspace_config_shadows(workspace.path(), None).into_iter().map(|(key, _)| key).collect();
        for key in ["ui_scale", "terminal.minimum_contrast", "permissions.soft_grant_days", "cloud.retain_local_history"] { assert!(keys.contains(&key.to_owned()), "missing {key}: {keys:?}"); }
    }

    #[test]
    fn workspace_legacy_theme_preset_does_not_override_global_theme_table() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(config_path(), "[theme]\npreset = \"plexi-dusk\"\n").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "theme_preset = \"plexi-night\"\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).is_empty());
    }

    #[test]
    fn workspace_shadow_detector_compares_preset_theme_colors() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(config_path(), "[theme]\npreset = \"plexi-dusk\"\n").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let accent = crate::ui::theme::preset_colors("plexi-dusk").unwrap().accent.unwrap();
        std::fs::write(&path, format!("[theme]\naccent = \"{accent}\"\n")).unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).is_empty());
        std::fs::write(&path, "[theme]\naccent = \"#010203\"\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).iter().any(|(key, _)| key == "theme.accent"));
    }

    #[test]
    fn workspace_shadow_detector_compares_resolved_default_keybindings() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(config_path(), "").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[keybindings]\nquit = \"cmd+q\"\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).is_empty());
        std::fs::write(&path, "[keybindings]\nquit = \"cmd+alt+q\"\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).iter().any(|(key, _)| key == "keybindings.quit"));
    }

    #[test]
    fn workspace_shadow_detector_ignores_unapplied_keys() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(config_path(), "[theme]\npreset = \"plexi-dusk\"\n").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "unknown_key = 42\n[theme]\npreset = \"not-a-preset\"\n").unwrap();
        assert!(workspace_config_shadows(workspace.path(), None).is_empty());
    }

    #[test]
    fn workspace_overlay_preserves_other_global_fields_in_each_section() {
        let mut global = String::from(r#"
font_size = 15.0
ui_scale = 1.2
[attention]
style = "loud"
intensity = 0.7
dock = "badge"
[effects]
ghost = true
ghost_opacity = 0.6
[terminal]
minimum_contrast = 4.0
open_in_plexi = true
[log]
level = "debug"
retention_days = 7
[notifications]
enabled = true
focus_mode = true
sound = "ding.wav"
[ai]
per_app_daily_usd = 2.0
global_daily_usd = 5.0
client = "team"
[agents]
os_notifications = true
stalled_after_secs = 60
stale_failure_hours = 5
restore_mode = "eager"
standby_scrollback_lines = 42
[agents.default]
harness = "pi"
provider = "vendor"
model = "model"
thinking = "high"
[agents.claude]
command = "claude"
[marketplace]
registry_url = "https://example.com"
cdn_url = "https://example.com/cdn"
submit_url = "https://example.com/submit"
account_backend = "none"
account_email = "test@example.com"
[cloud]
retain_local_history = true
[permissions]
soft_grant_days = 9
[keys]
"cmd+1" = "run:first"
"cmd+2" = "run:second"
[theme]
"#);
        for key in KNOWN_THEME {
            if *key == "pip_dim" {
                global.push_str("pip_dim = 0.5\n");
            } else {
                let value = match *key { "preset" => "plexi-night", "state_preset" => "mono", _ => "#123456" };
                global.push_str(&format!("{key} = \"{value}\"\n"));
            }
        }
        global.push_str("[keybindings]\n");
        for key in CANONICAL_KEYBINDINGS { global.push_str(&format!("{key} = \"cmd+f\"\n")); }
        let original: PlexiConfig = toml::from_str(&global).unwrap();
        let cases = [
            ("[attention]\nstyle = \"off\"", vec!["attention", "style"]),
            ("[theme]\npreset = \"plexi-dawn\"", vec!["theme", "preset"]),
            ("[effects]\nghost = false", vec!["effects", "ghost"]),
            ("[terminal]\nminimum_contrast = 2.0", vec!["terminal", "minimum_contrast"]),
            ("[terminal]\nopen_in_plexi = false", vec!["terminal", "open_in_plexi"]),
            ("[log]\nlevel = \"info\"", vec!["log", "level"]),
            ("[notifications]\nenabled = false", vec!["notifications", "enabled"]),
            ("[ai]\nclient = \"personal\"", vec!["ai", "client"]),
            ("[keybindings]\nquit = \"cmd+q\"", vec!["keybindings", "quit"]),
            ("[keys]\n\"cmd+1\" = \"run:other\"", vec!["keys", "cmd+1"]),
            (
                "[agents.claude]\ncommand = \"other\"",
                vec!["agents", "claude"],
            ),
            (
                "[marketplace]\ncdn_url = \"https://other.example\"",
                vec!["marketplace", "cdn_url"],
            ),
            (
                "[cloud]\nretain_local_history = false",
                vec!["cloud", "retain_local_history"],
            ),
            (
                "[permissions]\nsoft_grant_days = 10",
                vec!["permissions", "soft_grant_days"],
            ),
        ];
        for (text, path) in cases {
            let incoming: PlexiConfig = toml::from_str(text).unwrap();
            let incoming_json = serde_json::to_value(&incoming).unwrap();
            let mut expected = serde_json::to_value(&original).unwrap();
            let mut input_value = &incoming_json;
            let mut expected_value = &mut expected;
            for key in &path { input_value = &input_value[*key]; expected_value = &mut expected_value[*key]; }
            *expected_value = input_value.clone();
            let mut actual = original.clone();
            actual.overlay(incoming);
            assert_eq!(serde_json::to_value(actual).unwrap(), expected, "overlay {text}");
        }
    }

    #[test]
    fn project_config_overrides_global() {
        let global_dir = tempfile::tempdir().unwrap();
        let global_path = global_dir.path().join("config.toml");
        write(
            &global_path,
            "font_size = 14.0\n[log]\nlevel = \"info\"\n[theme]\naccent = \"#aaaaaa\"\n",
        );

        let workspace = tempfile::tempdir().unwrap();
        let project_path = workspace.path().join(".plexi").join("config.toml");
        write(
            &project_path,
            "font_size = 18.0\n[log]\nlevel = \"debug\"\n",
        );

        let mut merged = PlexiConfig::load_from_path(&global_path).unwrap_or_default();
        if let Some(project) = PlexiConfig::load_from_path(&project_path) {
            merged.overlay(project);
        }
        assert_eq!(merged.font_size, Some(18.0));
        assert_eq!(
            merged.log.as_ref().and_then(|l| l.level.clone()),
            Some("debug".to_string())
        );
        // Theme accent untouched by project — global value must survive.
        assert_eq!(
            merged.theme.as_ref().and_then(|t| t.accent.clone()),
            Some("#aaaaaa".to_string())
        );
    }

    #[test]
    fn workspace_config_path_uses_channel_dir() {
        let workspace = tempfile::tempdir().unwrap();

        assert_eq!(
            workspace_config_path_for_channel(workspace.path(), ".plexi"),
            workspace.path().join(".plexi").join("config.toml")
        );
        assert_eq!(
            workspace_config_path_for_channel(workspace.path(), ".plexi-alpha"),
            workspace.path().join(".plexi-alpha").join("config.toml")
        );
        assert_eq!(
            workspace_config_path_for_channel(workspace.path(), ".plexi-pr-817"),
            workspace.path().join(".plexi-pr-817").join("config.toml")
        );
    }

    #[test]
    fn missing_project_config_keeps_global() {
        let global_dir = tempfile::tempdir().unwrap();
        let global_path = global_dir.path().join("config.toml");
        write(
            &global_path,
            "font_size = 12.0\n[log]\nlevel = \"warn\"\n[theme]\naccent = \"#bbbbbb\"\n",
        );

        // Workspace exists but has no main-channel config.toml.
        let workspace = tempfile::tempdir().unwrap();
        let project_path = workspace.path().join(".plexi").join("config.toml");
        assert!(!project_path.exists());

        let mut merged = PlexiConfig::load_from_path(&global_path).unwrap_or_default();
        if let Some(project) = PlexiConfig::load_from_path(&project_path) {
            merged.overlay(project);
        }
        assert_eq!(merged.font_size, Some(12.0));
        assert_eq!(
            merged.log.as_ref().and_then(|l| l.level.clone()),
            Some("warn".to_string())
        );
        assert_eq!(
            merged.theme.as_ref().and_then(|t| t.accent.clone()),
            Some("#bbbbbb".to_string())
        );
    }

    #[test]
    fn project_partial_override_preserves_unset_global() {
        let global_dir = tempfile::tempdir().unwrap();
        let global_path = global_dir.path().join("config.toml");
        write(
            &global_path,
            "font_size = 14.0\nconfirm_close = true\n\
             [theme]\naccent = \"#cccccc\"\nbg_darkest = \"#000000\"\n\
             [log]\nlevel = \"info\"\n",
        );

        let workspace = tempfile::tempdir().unwrap();
        let project_path = workspace.path().join(".plexi").join("config.toml");
        // Only override [log] level. Everything else must remain global.
        write(&project_path, "[log]\nlevel = \"debug\"\n");

        let mut merged = PlexiConfig::load_from_path(&global_path).unwrap_or_default();
        if let Some(project) = PlexiConfig::load_from_path(&project_path) {
            merged.overlay(project);
        }
        // Project value wins.
        assert_eq!(
            merged.log.as_ref().and_then(|l| l.level.clone()),
            Some("debug".to_string())
        );
        // Globals preserved.
        assert_eq!(merged.font_size, Some(14.0));
        assert_eq!(merged.confirm_close, Some(true));
        assert_eq!(
            merged.theme.as_ref().and_then(|t| t.accent.clone()),
            Some("#cccccc".to_string())
        );
        assert_eq!(
            merged.theme.as_ref().and_then(|t| t.bg_darkest.clone()),
            Some("#000000".to_string())
        );
    }

    #[test]
    fn migrate_config_adds_version_to_v0() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "font_size = 14.0\n").unwrap();
        migrate_config(&path);
        let result = fs::read_to_string(&path).unwrap();
        assert!(
            result.contains("config_version = 1"),
            "version should be added: {result}"
        );
        assert!(
            result.contains("font_size = 14.0"),
            "font_size should be preserved: {result}"
        );
    }

    #[test]
    fn migrate_config_no_op_when_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let content = "config_version = 1\nfont_size = 14.0\n";
        fs::write(&path, content).unwrap();
        migrate_config(&path);
        let result = fs::read_to_string(&path).unwrap();
        assert_eq!(
            result, content,
            "should not modify an already-current config"
        );
    }

    #[test]
    fn migrate_config_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let content = "# My comment\nfont_size = 14.0\n";
        fs::write(&path, content).unwrap();
        migrate_config(&path);
        let result = fs::read_to_string(&path).unwrap();
        assert!(
            result.contains("# My comment"),
            "comments should be preserved: {result}"
        );
        assert!(
            result.contains("config_version = 1"),
            "version should be added: {result}"
        );
    }

    #[test]
    fn migrate_config_with_invalid_key_writes_version_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let content = "# header\nfont_size = \"huge\"\n\n[ai]\nbackend = \"ollama\"\n\n[ai.ollama]\nhost = \"http://localhost:11434\"\n";
        fs::write(&path, content).unwrap();
        assert!(toml::from_str::<PlexiConfig>(content).is_err());

        migrate_config(&path);
        let migrated = fs::read_to_string(&path).unwrap();
        assert_eq!(migrated.matches("config_version").count(), 1, "{migrated}");
        assert!(migrated.contains("config_version = 1"), "{migrated}");
        assert!(migrated.contains("font_size = \"huge\""), "{migrated}");
        assert!(migrated.contains("backend = \"ollama\""), "{migrated}");

        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        migrate_config(&path);
        assert_eq!(fs::read_to_string(&path).unwrap(), migrated);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn migrate_config_leaves_invalid_toml_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let content = "font_size = = 14\n";
        fs::write(&path, content).unwrap();
        migrate_config(&path);
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn config_docs_explain_channel_discipline() {
        let reference = include_str!("../../website/src/content/docs/config.md");
        assert!(reference.contains("Existing configuration is preserved on every channel"));
        assert!(reference.contains("Beta is the staging channel"));
        assert!(reference.contains("PR builds are isolated"));
        assert!(include_str!("../../docs/CONFIG.md").contains("config.md#channel-discipline"));
    }

    /// Stint 0285 shipped the CPython-in-WASM sandbox and 0512 corrected the
    /// docs that still described the deleted native-subprocess model. This
    /// test used to assert the opposite — that public docs deny Python
    /// sandboxing — which kept a false security claim pinned in place. The
    /// invariant it guards now is the true one: no public doc may tell a
    /// reader that Python plugins run unsandboxed as native processes.
    #[test]
    fn public_security_docs_do_not_deny_python_sandboxing() {
        for (name, doc) in [
            ("README.md", include_str!("../../README.md")),
            (
                "apps.md",
                include_str!("../../website/src/content/docs/plugins.md"),
            ),
            (
                "sdk.md",
                include_str!("../../website/src/content/docs/sdk.md"),
            ),
            (
                "pgap.md",
                include_str!("../../website/src/content/docs/pgap.md"),
            ),
        ] {
            for claim in [
                "Python plugins are native processes",
                "Python plugins are native subprocesses",
                "not sandboxed",
                "not a Python process sandbox",
                "do not sandbox",
            ] {
                assert!(
                    !doc.contains(claim),
                    "{name} claims {claim:?}; Python plugins run sandboxed through the \
                     CPython-in-WASM adapter (docs/wasm-runtime.md § Security Model)"
                );
            }
        }
    }
}

#[cfg(test)]
mod legacy_ai_rejection_tests {
    use super::*;

    #[test]
    fn removed_ai_keys_fail_check_and_cli_load_and_are_reported_by_host_load() {
        assert!(LEGACY_AI_ERROR.contains("provider = \"openai-compatible\" with base_url"));
        for key in [
            "backend",
            "openrouter.model_low",
            "openrouter.api_key_env",
            "ollama.host",
            "local.base_url",
            "anthropic.api_key_env",
        ] {
            let (section, field) = key
                .split_once('.')
                .map_or(("ai".to_string(), key.to_string()), |(section, field)| {
                    (format!("ai.{section}"), field.to_string())
                });
            let text = format!("[{section}]\n{field} = \"value\"\n");
            let temp = tempfile::tempdir().unwrap();
            let global = temp.path().join("config.toml");
            let workspace = temp.path().join("workspace/.plexi/config.toml");
            std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
            for path in [&global, &workspace] {
                std::fs::write(path, &text).unwrap();
                let diagnostics = validate_from_path(path);
                let expected = format!("ai.{key} {LEGACY_AI_ERROR}");
                assert!(
                    diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.to_string().contains(&expected)),
                    "check must reject {}: {diagnostics:?}",
                    path.display()
                );
                match PlexiConfig::load_from_path_for_cli(path) {
                    Err(error) => {
                        assert_eq!(error, expected, "load must reject {}", path.display())
                    }
                    Ok(_) => panic!("load must reject {}", path.display()),
                }
                let (_, load_diagnostics) = PlexiConfig::load_from_path_with_diagnostics(path)
                    .expect("host load keeps the file");
                assert!(
                    load_diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.to_string().contains(&expected)),
                    "host load must report {}: {load_diagnostics:?}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(test)]
mod per_key_load_tests {
    use super::*;

    fn load(text: &str) -> (PlexiConfig, Vec<ConfigDiagnostic>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        PlexiConfig::load_from_path_with_diagnostics(&path).expect("config file exists")
    }

    fn keys(diagnostics: &[ConfigDiagnostic]) -> Vec<String> {
        diagnostics
            .iter()
            .filter_map(|diagnostic| match diagnostic {
                ConfigDiagnostic::InvalidValue { key, .. } => Some(key.clone()),
                ConfigDiagnostic::UnknownKey { table, key, .. } if table.is_empty() => {
                    Some(key.clone())
                }
                ConfigDiagnostic::UnknownKey { table, key, .. } => Some(format!("{table}.{key}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn config_template_preset_is_the_default_preset() {
        let (cfg, diagnostics) = load(CONFIG_TEMPLATE);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(
            cfg.theme.and_then(|t| t.preset).as_deref(),
            Some(crate::ui::theme::DEFAULT_PRESET),
            "scripts/default-config.toml [theme] preset must equal theme::DEFAULT_PRESET"
        );
    }

    #[test]
    fn clean_config_loads_every_value_without_diagnostics() {
        let (cfg, diagnostics) = load(
            "config_version = 1\nfont_size = 15.0\nconfirm_quit = false\n\
             [theme]\npreset = \"catppuccin-mocha\"\n\
             [notifications]\nenabled = false\nfocus_mode = true\n",
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(cfg.font_size, Some(15.0));
        assert_eq!(cfg.confirm_quit, Some(false));
        assert_eq!(
            cfg.theme.and_then(|t| t.preset).as_deref(),
            Some("catppuccin-mocha")
        );
        let notifications = cfg.notifications.unwrap();
        assert_eq!(notifications.enabled, Some(false));
        assert_eq!(notifications.focus_mode, Some(true));
    }

    #[test]
    fn legacy_ai_keys_are_reported_and_other_settings_still_load() {
        let (cfg, diagnostics) = load(
            "font_size = 16.0\n\
             [theme]\npreset = \"catppuccin-mocha\"\n\
             [ai]\nbackend = \"openrouter\"\n\
             [ai.openrouter]\napi_key_env = \"OPENROUTER_API_KEY\"\n\
             model_low = \"a/low\"\nmodel_medium = \"a/medium\"\nmodel_high = \"a/high\"\n",
        );
        let reported = keys(&diagnostics);
        for key in [
            "ai.backend",
            "ai.openrouter.api_key_env",
            "ai.openrouter.model_low",
            "ai.openrouter.model_medium",
            "ai.openrouter.model_high",
        ] {
            assert!(
                reported.iter().any(|k| k == key),
                "{key} not reported: {diagnostics:?}"
            );
        }
        assert!(diagnostics.iter().any(ConfigDiagnostic::is_error));
        assert_eq!(cfg.font_size, Some(16.0));
        assert_eq!(
            cfg.theme.and_then(|t| t.preset).as_deref(),
            Some("catppuccin-mocha")
        );
    }

    /// `cmd:` file handlers are not implemented, so the loader reports them
    /// instead of accepting a value it would silently treat as `os`.
    #[test]
    fn unsupported_cmd_file_handler_is_reported() {
        let (cfg, diagnostics) = load(
            "[file_handlers]\nmd = \"cmd:code -w\"\npdf = \"os\"\npng = \"app:image-viewer\"\n",
        );
        assert_eq!(keys(&diagnostics), ["file_handlers.md"], "{diagnostics:?}");
        assert!(diagnostics[0].is_error());
        assert!(
            diagnostics[0].to_string().contains("cmd:"),
            "{}",
            diagnostics[0]
        );
        let handlers = cfg.file_handlers.expect("file_handlers loaded");
        assert!(
            !handlers.contains_key("md"),
            "rejected handler must not apply"
        );
        assert_eq!(handlers.get("pdf").map(String::as_str), Some("os"));
        assert_eq!(
            handlers.get("png").map(String::as_str),
            Some("app:image-viewer")
        );
    }

    #[test]
    fn one_wrong_type_is_reported_and_other_settings_still_load() {
        let (cfg, diagnostics) = load(
            "font_size = \"huge\"\nconfirm_quit = false\npane_gap = 6.0\n\
             [theme]\npreset = \"catppuccin-mocha\"\n",
        );
        assert_eq!(keys(&diagnostics), ["font_size"], "{diagnostics:?}");
        assert!(diagnostics[0].is_error());
        assert!(diagnostics[0].to_string().contains("config.toml"));
        assert_eq!(cfg.font_size, None);
        assert_eq!(cfg.confirm_quit, Some(false));
        assert_eq!(cfg.pane_gap, Some(6.0));
        assert_eq!(
            cfg.theme.and_then(|t| t.preset).as_deref(),
            Some("catppuccin-mocha")
        );
    }

    #[test]
    fn nested_wrong_types_drop_only_their_own_keys() {
        let (cfg, diagnostics) = load(
            "confirm_quit = true\nfocus_history_depth = \"lots\"\n\
             [notifications]\nenabled = \"yes\"\nfocus_mode = true\n\
             [theme]\npreset = 7\nstate_working = \"#00ff00\"\n",
        );
        let mut reported = keys(&diagnostics);
        reported.sort();
        assert_eq!(
            reported,
            [
                "focus_history_depth",
                "notifications.enabled",
                "theme.preset"
            ],
            "{diagnostics:?}"
        );
        assert_eq!(cfg.confirm_quit, Some(true));
        let notifications = cfg.notifications.unwrap();
        assert_eq!(notifications.enabled, None);
        assert_eq!(notifications.focus_mode, Some(true));
        let theme = cfg.theme.unwrap();
        assert_eq!(theme.preset, None);
        assert_eq!(theme.state_working.as_deref(), Some("#00ff00"));
    }

    #[test]
    fn unknown_keys_are_reported_at_load_and_ignored() {
        let (cfg, diagnostics) = load("font_size = 13.0\nfont_szie = 20.0\n");
        assert_eq!(keys(&diagnostics), ["font_szie"], "{diagnostics:?}");
        assert_eq!(cfg.font_size, Some(13.0));
    }

    #[test]
    fn config_check_reports_each_invalid_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "font_size = \"huge\"\nconfirm_quit = \"no\"\n[theme]\npreset = \"dracula\"\n",
        )
        .unwrap();
        let diagnostics = validate_from_path(&path);
        let mut reported = keys(&diagnostics);
        reported.sort();
        assert_eq!(reported, ["confirm_quit", "font_size"], "{diagnostics:?}");
        assert!(diagnostics.iter().all(ConfigDiagnostic::is_error));
        assert!(!diagnostics.iter().any(ConfigDiagnostic::blocks_reload));
    }

    #[test]
    fn syntax_error_still_falls_back_to_defaults_and_blocks_reload() {
        let (cfg, diagnostics) = load("font_size = 14.0\nconfirm_quit = \n");
        assert_eq!(cfg.font_size, None);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].blocks_reload());
    }
}

#[cfg(test)]
mod test_isolation_tests {
    use super::*;

    #[test]
    fn test_profile_and_shared_dirs_never_resolve_into_real_home() {
        let home = dirs::home_dir().expect("home dir");
        for dir in [config_dir(), shared_dir()] {
            assert!(
                !dir.starts_with(&home) || dir.starts_with(std::env::temp_dir()),
                "test resolved {} inside the real home",
                dir.display()
            );
            assert_ne!(dir, home.join(".plexi"));
            assert_ne!(dir, home.join(".plexi-alpha"));
        }
    }
}

#[cfg(test)]
mod distribution_profile_tests {
    #[cfg(unix)]
    fn expect_link_refusal(profile: &std::path::Path, link: &std::path::Path) {
        let _guard = super::set_test_profile_dir(profile.to_owned());
        let error = super::lock_profile_for_host_launch()
            .unwrap_err()
            .to_string();
        assert!(error.contains(&link.display().to_string()), "{error}");
        assert!(
            error.contains("symlink") && error.contains("replace"),
            "{error}"
        );
        assert!(!profile.join("initialization.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cli_init_refuses_named_profile_symlink_to_standing_profile() {
        let home = tempfile::tempdir().unwrap();
        let standing = home.path().join(super::named_profile_dir_name("alpha"));
        let named = home.path().join(super::named_profile_dir_name("sandbox"));
        std::fs::create_dir(&standing).unwrap();
        std::os::unix::fs::symlink(&standing, &named).unwrap();
        let _guard = super::set_test_profile_dir(named.clone());

        let error = super::lock_profile_initialization().unwrap_err();
        let super::ProfileInitError::UnsafeProfile(message) = error else {
            panic!("expected unsafe profile refusal, got {error:?}");
        };
        assert!(message.contains("symlink"), "{message}");
        assert!(message.contains(&named.display().to_string()), "{message}");
        assert!(
            message.contains(&standing.display().to_string()),
            "{message}"
        );
        assert!(!standing.join("initialization.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn anchors_host_launch_refuses_symlinked_profile() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::os::unix::fs::symlink(dir.path(), &profile).unwrap();
        expect_link_refusal(&profile, &profile);
    }

    #[cfg(unix)]
    #[test]
    fn anchors_host_launch_refuses_symlinked_host_dir() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host");
        std::os::unix::fs::symlink(dir.path().join("missing"), &host).unwrap();
        expect_link_refusal(dir.path(), &host);
    }

    #[test]
    fn anchors_host_launch_locks_plain_profile() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(profile.join("host")).unwrap();
        let _guard = super::set_test_profile_dir(profile.clone());
        let _lock = super::lock_profile_for_host_launch().unwrap();
        assert!(profile.join("initialization.lock").is_file());
    }

    #[test]
    fn initialization_lock_times_out_with_path_and_retry() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("initialization.lock");
        let held = std::fs::File::create(&path).unwrap();
        held.lock().unwrap();
        let profile = dir.path().to_path_buf();
        let (send, receive) = std::sync::mpsc::channel();
        let start = Instant::now();
        let worker = std::thread::spawn(move || {
            let _guard = super::set_test_profile_dir(profile);
            send.send(
                super::lock_profile_initialization_with_timeout(Duration::from_millis(200))
                    .map_err(|e| e.to_string()),
            )
            .unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        drop(held);
        worker.join().unwrap();
        let error = result
            .expect("initialization lock wait exceeded its limit")
            .unwrap_err();
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(
            error.contains("another Plexi process is initializing this profile"),
            "{error}"
        );
        assert!(error.contains("retry"), "{error}");
    }

    #[test]
    fn initialized_read_only_profile_never_opens_initialization_lock() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        super::ensure_profile_initialized();
        crate::cli::install_host::apply_core_pack_always(
            &crate::cli::install_host::GitCloner::default(),
            &dir.path().join("plugins"),
        );
        // A directory at the lock path makes any read-write open fail, even as root.
        std::fs::create_dir(dir.path().join("initialization.lock")).unwrap();
        #[cfg(unix)]
        let original_permissions = {
            use std::os::unix::fs::PermissionsExt;
            let original = std::fs::metadata(dir.path()).unwrap().permissions();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            original
        };
        let result = super::lock_profile_initialization();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), original_permissions).unwrap();
        assert!(
            matches!(result, Ok(super::ProfileInit::Current)),
            "fresh profile attempted a write lock: {result:?}"
        );
    }

    #[test]
    fn stale_profile_still_requires_exclusive_initialization() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        assert!(matches!(
            super::lock_profile_initialization().unwrap(),
            super::ProfileInit::Initialize(_)
        ));
        super::ensure_profile_initialized();
        crate::cli::install_host::apply_core_pack_always(
            &crate::cli::install_host::GitCloner::default(),
            &dir.path().join("plugins"),
        );
        assert!(matches!(
            super::lock_profile_initialization().unwrap(),
            super::ProfileInit::Current
        ));
        std::fs::write(dir.path().join("sdk/.sdk_version"), "old-build").unwrap();
        assert!(matches!(
            super::lock_profile_initialization().unwrap(),
            super::ProfileInit::Initialize(_)
        ));
    }

    /// A profile initialized for this build whose SDK stamp then names
    /// `old-build`: what a profile looks like under an older live host after
    /// a new build is installed.
    fn profile_of_another_build(dir: &std::path::Path) {
        super::ensure_profile_initialized();
        crate::cli::install_host::apply_core_pack_always(
            &crate::cli::install_host::GitCloner::default(),
            &dir.join("plugins"),
        );
        std::fs::write(dir.join("sdk/.sdk_version"), "old-build").unwrap();
    }

    /// The live host's lock, held through a separate open file as another
    /// process would hold it.
    fn hold_host_lock(dir: &std::path::Path, pid: u32) -> std::fs::File {
        let path = dir.join(plexi_distribution::host_presence::LOCK_FILE);
        std::fs::write(&path, pid.to_string()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        file.lock().unwrap();
        file
    }

    fn assert_untouched(dir: &std::path::Path) {
        assert_eq!(
            std::fs::read_to_string(dir.join("sdk/.sdk_version")).unwrap(),
            "old-build",
            "the SDK was swapped under the live host"
        );
    }

    /// Stint 1609, ruling B: a new build's CLI under a live host of another
    /// build leaves the profile alone and says why.
    #[test]
    fn stale_profile_under_a_live_host_is_deferred_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        profile_of_another_build(dir.path());
        let _host = hold_host_lock(dir.path(), 4312);
        match super::lock_profile_initialization().unwrap() {
            super::ProfileInit::Deferred(super::ForeignHost::Running {
                pid,
                evidence,
                profile_build,
            }) => {
                assert_eq!(pid, Some(4312));
                assert_eq!(evidence, plexi_distribution::host_presence::Evidence::Lock);
                assert_eq!(profile_build.as_deref(), Some("old-build"));
            }
            other => panic!("expected a deferral for the live host: {other:?}"),
        }
        assert_untouched(dir.path());
    }

    /// A host from before `host.lock` shows only by answering on its socket.
    #[cfg(unix)]
    #[test]
    fn stale_profile_under_a_pre_lock_host_is_deferred_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        profile_of_another_build(dir.path());
        let _listener = std::os::unix::net::UnixListener::bind(
            plexi_distribution::host_presence::endpoint_in(dir.path()),
        )
        .unwrap();
        assert!(
            matches!(
                super::lock_profile_initialization().unwrap(),
                super::ProfileInit::Deferred(super::ForeignHost::Running {
                    evidence: plexi_distribution::host_presence::Evidence::Endpoint,
                    ..
                })
            ),
            "a pre-lock host's profile was not deferred"
        );
        assert_untouched(dir.path());
    }

    /// A probe that cannot rule a host out never migrates.
    #[cfg(unix)]
    #[test]
    fn stale_profile_with_an_unreadable_host_lock_is_deferred_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        profile_of_another_build(dir.path());
        let lock = dir
            .path()
            .join(plexi_distribution::host_presence::LOCK_FILE);
        std::fs::write(&lock, "").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = super::lock_profile_initialization();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
        match result.unwrap() {
            super::ProfileInit::Deferred(host @ super::ForeignHost::Unknown(_)) => {
                let refusal = host.command_refusal("plexi-alpha host restart");
                assert!(
                    refusal.contains("cannot tell whether Plexi is running"),
                    "{refusal}"
                );
                assert!(refusal.contains("Quit and reopen Plexi"), "{refusal}");
            }
            other => panic!("expected an unknown-host deferral: {other:?}"),
        }
        assert_untouched(dir.path());
    }

    /// Seeding a profile already stamped for this build (a deleted core
    /// plugin) is not a migration and still runs beside a live host.
    #[test]
    fn current_profile_reseeds_beside_a_live_host() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        profile_of_another_build(dir.path());
        std::fs::write(dir.path().join("sdk/.sdk_version"), env!("PLEXI_BUILD_ID")).unwrap();
        let plugins = dir.path().join("plugins");
        let core = std::fs::read_dir(&plugins)
            .unwrap()
            .flatten()
            .find(|entry| entry.path().is_dir())
            .expect("the core pack seeded a plugin")
            .path();
        std::fs::remove_dir_all(&core).unwrap();
        let _host = hold_host_lock(dir.path(), 4312);
        assert!(matches!(
            super::lock_profile_initialization().unwrap(),
            super::ProfileInit::Initialize(_)
        ));
    }

    /// The refusal names the live host, its build and the fix.
    #[test]
    fn refusal_names_the_live_host_and_the_fix() {
        let refusal = super::ForeignHost::Running {
            pid: Some(4312),
            evidence: plexi_distribution::host_presence::Evidence::Lock,
            profile_build: Some("old-build".into()),
        }
        .command_refusal("plexi-alpha host restart");
        for needle in [
            "pid 4312",
            "old-build",
            env!("PLEXI_BUILD_ID"),
            "Quit and reopen Plexi",
            "plexi-alpha host restart",
        ] {
            assert!(refusal.contains(needle), "{needle:?} missing: {refusal}");
        }
    }

    /// The race design-1609 closes: a host launch claims `host.lock` only
    /// inside the initialization lock, so a CLI that checked for a host
    /// inside that lock cannot migrate after a claim it did not see.
    #[test]
    fn host_launch_claims_only_inside_the_initialization_lock() {
        use plexi_distribution::host_presence::{endpoint_in, probe, Presence};
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let held = std::fs::File::create(dir.path().join("initialization.lock")).unwrap();
        held.lock().unwrap();
        let profile = dir.path().to_path_buf();
        let launch = std::thread::spawn(move || {
            let _guard = super::set_test_profile_dir(profile.clone());
            let lock = super::lock_profile_for_host_launch().unwrap();
            // Returned, not dropped, so the claimed host stays alive.
            let claimed = crate::app::host_instance::claim(&profile, &endpoint_in(&profile), None);
            (lock, claimed)
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            probe(dir.path(), Instant::now() + Duration::from_millis(100)),
            Presence::NotRunning,
            "the host claimed while a CLI held the initialization lock"
        );
        drop(held);
        let (_lock, claimed) = launch.join().unwrap();
        assert!(
            matches!(claimed, Ok(crate::app::host_instance::Launch::Host(_))),
            "the host did not claim after the lock was released"
        );
    }

    #[test]
    fn installer_metadata_does_not_suppress_first_launch_seeding() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_profile_dir(dir.path().to_path_buf());
        std::fs::write(dir.path().join("installed_tag"), "v0.3.4").unwrap();
        assert!(super::ensure_profile_initialized());
        assert!(!super::ensure_profile_initialized());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sdk/.sdk_version")).unwrap(),
            env!("PLEXI_BUILD_ID")
        );
    }
}
