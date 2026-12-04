use serde::Deserialize;
use std::collections::HashMap;

pub(super) const PLUGIN_ID: &str = "plexi-run";
pub(super) fn commands_file() -> String {
    format!("{}/commands.toml", crate::config::workspace_channel_dir())
}

/// Parsed workspace (`<repo>/.plexi-<channel>/commands.toml`, or `<repo>/.plexi/commands.toml` on stable)
/// or global (`~/.plexi-<channel>/commands.toml`, or `~/.plexi/commands.toml` on stable) commands file.
#[derive(Deserialize)]
pub struct PlexiCommands {
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub commands: HashMap<String, CommandEntry>,
}

#[derive(Deserialize, Default)]
pub struct SecretsConfig {
    #[serde(default)]
    pub required: Vec<String>,
}

/// A command entry: a bare string (`build = "cargo build"`), an inline table
/// (`build = { run = "cargo build", description = "..." }`), or a multi-step
/// workflow (`[commands.play]\nsteps = ["pane new --right -- mixer", ...]`).
/// The nested-section form (`[commands.build]\nrun = "..."`) is TOML-equivalent to the
/// inline-table form and parses identically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEntry {
    Simple(String),
    Full(CommandDef),
}

impl CommandEntry {
    pub fn run(&self) -> &str {
        match self {
            CommandEntry::Simple(s) => s,
            CommandEntry::Full(d) => &d.run,
        }
    }

    pub fn steps(&self) -> &[String] {
        match self {
            CommandEntry::Simple(_) => &[],
            CommandEntry::Full(d) => &d.steps,
        }
    }

    pub fn on_load(&self) -> &[String] {
        match self {
            CommandEntry::Simple(_) => &[],
            CommandEntry::Full(d) => &d.on_load,
        }
    }

    pub fn description(&self) -> Option<&str> {
        match self {
            CommandEntry::Simple(_) => None,
            CommandEntry::Full(d) => d.description.as_deref(),
        }
    }

    pub fn secrets(&self) -> &[String] {
        match self {
            CommandEntry::Simple(_) => &[],
            CommandEntry::Full(d) => &d.secrets,
        }
    }

    pub fn split(&self) -> bool {
        match self {
            CommandEntry::Simple(_) => false,
            CommandEntry::Full(d) => d.split,
        }
    }

    /// The command's argument fields, in `$1`..`$N` order: the declared
    /// `args` names, or `Argument N` for each position the steps read.
    pub fn arg_labels(&self) -> Vec<String> {
        match self {
            CommandEntry::Full(d) if !d.args.is_empty() => d.args.clone(),
            _ => (1..=self.positional_arg_count())
                .map(|n| format!("Argument {n}"))
                .collect(),
        }
    }

    fn positional_arg_count(&self) -> usize {
        std::iter::once(self.run())
            .chain(self.on_load().iter().map(String::as_str))
            .map(run::positional_arg_count)
            .max()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDef {
    pub run: String,
    pub steps: Vec<String>,
    pub on_load: Vec<String>,
    pub description: Option<String>,
    pub secrets: Vec<String>,
    pub split: bool,
    /// Names of the `$1`..`$N` arguments, in order. Empty when undeclared.
    pub args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    Single(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommandDef {
    run: Option<String>,
    steps: Option<Vec<String>>,
    on_load: Option<StringOrVec>,
    description: Option<String>,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    split: bool,
    #[serde(default)]
    args: Vec<String>,
}

impl<'de> Deserialize<'de> for CommandEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = toml::Value::deserialize(deserializer)?;
        match value {
            toml::Value::String(s) => Ok(CommandEntry::Simple(s)),
            toml::Value::Table(_) => {
                let raw: RawCommandDef = value.try_into().map_err(serde::de::Error::custom)?;
                let on_load = raw.on_load.map(StringOrVec::into_vec).unwrap_or_default();
                if raw.args.iter().any(|name| name.trim().is_empty()) {
                    return Err(serde::de::Error::custom("`args` cannot contain an empty name"));
                }
                if on_load.iter().any(|step| step.trim().is_empty()) {
                    return Err(serde::de::Error::custom(
                        "`on_load` cannot contain an empty step",
                    ));
                }
                match (raw.run, raw.steps) {
                    (Some(_), Some(_)) => Err(serde::de::Error::custom(
                        "command entry cannot specify both `run` and `steps`",
                    )),
                    (None, None) => Err(serde::de::Error::custom(
                        "command entry must specify `run` or `steps`",
                    )),
                    (Some(run), None) => checked_args(CommandEntry::Full(CommandDef {
                        run,
                        steps: Vec::new(),
                        on_load,
                        description: raw.description,
                        secrets: raw.secrets,
                        split: raw.split,
                        args: raw.args,
                    })),
                    (None, Some(steps)) => {
                        if steps.is_empty() {
                            return Err(serde::de::Error::custom("`steps` cannot be empty"));
                        }
                        if steps.iter().any(|step| step.trim().is_empty()) {
                            return Err(serde::de::Error::custom(
                                "`steps` cannot contain an empty step",
                            ));
                        }
                        let run = steps.join(" && ");
                        checked_args(CommandEntry::Full(CommandDef {
                            run,
                            steps,
                            on_load,
                            description: raw.description,
                            secrets: raw.secrets,
                            split: raw.split,
                            args: raw.args,
                        }))
                    }
                }
            }
            _ => Err(serde::de::Error::custom(
                "command entry must be a string or a table with `run` or `steps`",
            )),
        }
    }
}

/// Declared `args` must name every position the steps read, so the fields
/// the palette shows and the arguments the steps use never disagree.
fn checked_args<E: serde::de::Error>(entry: CommandEntry) -> Result<CommandEntry, E> {
    if let CommandEntry::Full(def) = &entry {
        let used = entry.positional_arg_count();
        if !def.args.is_empty() && def.args.len() < used {
            return Err(E::custom(format!(
                "`args` names {} argument(s) but the steps read ${used}; name every argument",
                def.args.len()
            )));
        }
    }
    Ok(entry)
}

/// List executable files in a scripts directory.
pub(super) fn list_global_scripts(scripts_dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(scripts_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            path.is_file() && is_executable(&path)
        })
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

pub(super) fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.exists()
    }
}

/// Default starter template written when `Open commands: everywhere` or `this repo` creates a missing
/// workspace (`<repo>/.plexi-<channel>/commands.toml`, or `<repo>/.plexi/commands.toml` on stable)
/// or global (`~/.plexi-<channel>/commands.toml`, or `~/.plexi/commands.toml` on stable) `commands.toml`.
pub const COMMANDS_TEMPLATE: &str = "\
# Plexi Commands
#
# Define named shell commands for this channel scope (global: ~/.plexi-<channel>/commands.toml,
# or ~/.plexi/commands.toml on stable; workspace: <repo>/.plexi-<channel>/commands.toml,
# or <repo>/.plexi/commands.toml on stable). Run them from the command palette (Cmd+P)
# or the terminal (`plexi run <name>`, `plexi run --json`).
# Workspace commands override global commands of the same name.
#
# [commands]
# hello = \"echo hi\"
# dev = { run = \"npm run dev\", description = \"Start the dev server\" }
# deploy = { run = \"./deploy.sh\", description = \"Deploy\", secrets = [\"API_KEY\"] }
#
# Multi-step workflow (`steps` run in order and stop at the first failure;
# bind to a shortcut in config.toml with `[keys]` `\"cmd+shift+p\" = \"run:play\"`):
# [commands.play]
# description = \"Start mixer + muted nooise\"
# steps = [
#   \"pane new --right -- mixer\",
#   \"pane new --down -- nooise --mute\",
# ]
#
# Arguments: steps read `$1`..`$N`. Cmd+P asks for each in a field named by
# `args` before it runs; `plexi run <name> -- <values>` passes them directly:
# [commands.worktree]
# args = [\"branch\"]
# steps = [\"pane new --worktree $1 -n $1\", \"pane focus $1\"]
#
# Give a global script (scripts/wt) palette fields with an entry of another name:
# new-wt = { run = \"plexi run wt -- $1\", args = [\"branch\"] }

[commands]
";

/// Path to the channel-global `commands.toml` (`~/.plexi[-<channel>]/commands.toml`).
pub fn global_commands_path() -> std::path::PathBuf {
    crate::config::config_dir().join("commands.toml")
}

/// Ensure the effective `commands.toml` exists on disk, creating it from
/// [`COMMANDS_TEMPLATE`] when missing, and return its path.
///
/// When `workspace_root` is `Some(root)`, targets `<root>/<workspace_channel_dir()>/commands.toml`.
/// When `None`, targets `<config_dir()>/commands.toml`.
pub fn ensure_commands_file(workspace_root: Option<&std::path::Path>) -> std::path::PathBuf {
    let path = match workspace_root {
        Some(root) => root.join(commands_file()),
        None => global_commands_path(),
    };
    if !path.exists() {
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::warn!(
                    "commands: failed to create directory {}: {e}",
                    parent.display()
                );
                return path;
            }
        }
        match std::fs::write(&path, COMMANDS_TEMPLATE) {
            Ok(()) => log::info!("commands: created template at {}", path.display()),
            Err(e) => log::warn!("commands: failed to write {}: {e}", path.display()),
        }
    }
    path
}

/// Resolve the workspace root for `commands.toml` lookup from `cwd`.
///
/// Walks up via [`crate::view::registry::resolve_workspace_root`]; if that
/// returns `None` (for example in a scratch directory under `$HOME`), falls
/// back to `cwd` itself when `cwd/<workspace_channel_dir()>/commands.toml`
/// exists and is distinct from [`global_commands_path`].
pub fn resolve_commands_workspace_root(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Some(root) = crate::app::registry::resolve_workspace_root(cwd) {
        return Some(root);
    }
    let candidate = cwd.join(commands_file());
    if candidate.is_file() && candidate != global_commands_path() {
        return Some(cwd.to_path_buf());
    }
    None
}

pub(super) fn merged_secret_names(config: &PlexiCommands, entry: &CommandEntry) -> Vec<String> {
    let mut keys: Vec<String> = config.secrets.required.clone();
    for k in entry.secrets() {
        if !keys.contains(k) {
            keys.push(k.clone());
        }
    }
    keys
}

/// Scope of a user-authored command surfaced in the command palette and `plexi run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UserCommandScope {
    /// Defined in the focused workspace's channel-scoped `commands.toml`.
    Workspace,
    /// Defined in the global profile (`config_dir()/commands.toml` or `config_dir()/scripts/`).
    Global,
}

impl UserCommandScope {
    pub fn as_str(self) -> &'static str {
        match self {
            UserCommandScope::Workspace => "workspace",
            UserCommandScope::Global => "global",
        }
    }
}

/// A user-authored command resolved for the command palette and `plexi run`.
///
/// Mirrors what `plexi run <name>` resolves from the given workspace cwd:
/// global commands (`config_dir()/commands.toml` and executable scripts in
/// `config_dir()/scripts/`) merge with workspace commands
/// (`<workspace>/.plexi[-channel]/commands.toml`), with workspace winning on
/// name collisions. `secrets` lists required secret names only — never values.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedUserCommand {
    pub name: String,
    pub scope: UserCommandScope,
    pub description: Option<String>,
    /// Shell snippet or joined step preview for `commands.toml` entries (shown as preview text).
    /// `None` for global scripts — the run target is the script file itself.
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_load: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub split: bool,
    /// Argument field labels for `$1`..`$N`, in order (`CommandEntry::arg_labels`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// Resolve merged global + workspace user commands, returning an error string if
/// a present `commands.toml` cannot be read or parsed.
///
/// Precedence (highest wins per command `name`):
/// 1. Workspace `<workspace_root>/<workspace_channel_dir()>/commands.toml` (`scope = workspace`)
/// 2. Global `<config_dir()>/commands.toml` (`scope = global`)
/// 3. Executable scripts in `<config_dir()>/scripts/` (`scope = global`)
pub fn resolve_user_commands_checked(
    workspace_root: Option<&std::path::Path>,
) -> Result<Vec<ResolvedUserCommand>, String> {
    let mut merged: std::collections::BTreeMap<String, ResolvedUserCommand> =
        std::collections::BTreeMap::new();

    // 1. Global scripts (`config_dir()/scripts/`).
    let scripts_dir = crate::config::config_dir().join("scripts");
    for name in list_global_scripts(&scripts_dir) {
        merged.insert(
            name.clone(),
            ResolvedUserCommand {
                name,
                scope: UserCommandScope::Global,
                description: None,
                run: None,
                steps: Vec::new(),
                on_load: Vec::new(),
                secrets: Vec::new(),
                split: false,
                args: Vec::new(),
            },
        );
    }

    // 2. Global `config_dir()/commands.toml` (overrides same-named global scripts).
    let global_path = global_commands_path();
    match std::fs::read_to_string(&global_path) {
        Ok(contents) => {
            let config: PlexiCommands = toml::from_str(&contents)
                .map_err(|e| format!("failed to parse {}: {e}", global_path.display()))?;
            for (name, entry) in &config.commands {
                merged.insert(
                    name.clone(),
                    ResolvedUserCommand {
                        name: name.clone(),
                        scope: UserCommandScope::Global,
                        description: entry.description().map(|s| s.to_string()),
                        run: Some(entry.run().to_string()),
                        steps: entry.steps().to_vec(),
                        on_load: entry.on_load().to_vec(),
                        secrets: merged_secret_names(&config, entry),
                        split: entry.split(),
                        args: entry.arg_labels(),
                    },
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!("could not read {}: {e}", global_path.display()));
        }
    }

    // 3. Workspace `<workspace_root>/.plexi[-channel]/commands.toml` (overrides global per name).
    if let Some(root) = workspace_root {
        let rel_file = commands_file();
        let config_path = root.join(&rel_file);
        if config_path != global_path {
            match std::fs::read_to_string(&config_path) {
                Ok(contents) => {
                    let config: PlexiCommands = toml::from_str(&contents)
                        .map_err(|e| format!("failed to parse {rel_file}: {e}"))?;
                    for (name, entry) in &config.commands {
                        merged.insert(
                            name.clone(),
                            ResolvedUserCommand {
                                name: name.clone(),
                                scope: UserCommandScope::Workspace,
                                description: entry.description().map(|s| s.to_string()),
                                run: Some(entry.run().to_string()),
                                steps: entry.steps().to_vec(),
                                on_load: entry.on_load().to_vec(),
                                secrets: merged_secret_names(&config, entry),
                                split: entry.split(),
                                args: entry.arg_labels(),
                            },
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!("could not read {}: {e}", config_path.display()));
                }
            }
        }
    }

    let cmds: Vec<ResolvedUserCommand> = merged.into_values().collect();
    log::info!(
        "commands: resolved {} merged command(s) (workspace_root={:?})",
        cmds.len(),
        workspace_root
    );
    Ok(cmds)
}

/// Resolve user commands for the command palette, mirroring `plexi run`
/// per-name layering: global commands (`config_dir()/commands.toml` and
/// `config_dir()/scripts/`) merge with workspace commands
/// (`<workspace>/.plexi[-channel]/commands.toml`), and workspace entries win on
/// name collisions. A present-but-unparseable `commands.toml` yields no
/// commands rather than silently masking the parse error, because `plexi run`
/// errors in that state.
///
/// Reads the files fresh on every call, so the palette hot-reloads on the next
/// open with no mtime bookkeeping — same pattern as palette note loading.
pub fn resolve_user_commands(workspace_root: Option<&std::path::Path>) -> Vec<ResolvedUserCommand> {
    match resolve_user_commands_checked(workspace_root) {
        Ok(cmds) => cmds,
        Err(err) => {
            log::warn!("palette: {err}; no commands surfaced");
            Vec::new()
        }
    }
}

pub mod args;
pub use args::{resolve_target_from_candidates, ContextTarget, PaneTarget};

/// Top-level command names and aliases of the clap tree, cached after the
/// first call. This is the one answer to "is this word a Plexi command"; never
/// keep a hand-written copy of it.
pub(crate) fn known_subcommands() -> &'static std::collections::HashSet<String> {
    use clap::CommandFactory;
    static INSTANCE: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| {
        args::Cli::command()
            .get_subcommands()
            .flat_map(|c| {
                std::iter::once(c.get_name().to_string())
                    .chain(c.get_all_aliases().map(str::to_string))
            })
            .collect()
    })
}

fn extract_context_name(entry: &serde_json::Value) -> String {
    let Some(name_val) = entry.get("name") else {
        return String::new();
    };
    if let Ok(cn) = serde_json::from_value::<crate::host::context::ContextName>(name_val.clone()) {
        return cn.displayed().to_string();
    }
    if let Some(s) = name_val.as_str() {
        return s.to_string();
    }
    if let Some(obj) = name_val.as_object() {
        for key in ["custom", "auto"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                return s.to_string();
            }
        }
    }
    String::new()
}

impl ContextTarget {
    /// Resolve this target to a numeric context ID:
    /// 1. Numeric ID -> returns immediately without a socket round-trip.
    /// 2. Queries the host's context list (`list_contexts`) over the command socket,
    ///    then applies exact name match -> unique prefix match -> ambiguity/not-found error.
    pub fn resolve(&self, mode: OutputMode) -> Result<u64, i32> {
        let q = self.as_str().trim();
        if let Some(id) = self.numeric_id() {
            log::info!("cli:target: context target {q:?} resolved directly as numeric id={id}");
            return Ok(id);
        }
        let content = request(
            serde_json::json!({ "type": "list_contexts" }),
            "list-contexts-target-resolve",
            "context target lookup",
            mode,
        )?;
        let entries: Vec<serde_json::Value> = serde_json::from_str(&content).map_err(|e| {
            log::warn!("cli:target: failed to parse list_contexts response: {e}");
            eprintln!("error: failed to parse context list from host: {e}");
            1
        })?;
        let candidates: Vec<(u64, String)> = entries
            .iter()
            .filter_map(|v| {
                let id = v.get("context_id")?.as_u64()?;
                let name = extract_context_name(v);
                Some((id, name))
            })
            .collect();
        match resolve_target_from_candidates("context", q, &candidates) {
            Ok(id) => {
                log::info!("cli:target: context target {q:?} resolved to context_id={id}");
                Ok(id)
            }
            Err(msg) => {
                log::warn!("cli:target: context target {q:?} failed: {msg}");
                eprintln!("error: {msg}");
                Err(1)
            }
        }
    }
}

impl PaneTarget {
    /// Resolve this target to a numeric pane ID:
    /// 1. Numeric ID -> returns immediately without a socket round-trip.
    /// 2. Queries the host's pane list (`list_panes`) over the command socket,
    ///    then applies exact name match -> unique prefix match -> ambiguity/not-found error.
    pub fn resolve(&self, mode: OutputMode) -> Result<u64, i32> {
        let q = self.as_str().trim();
        if let Some(id) = self.numeric_id() {
            log::info!("cli:target: pane target {q:?} resolved directly as numeric id={id}");
            return Ok(id);
        }
        let content = request(
            serde_json::json!({ "type": "list_panes" }),
            "list-panes-target-resolve",
            "pane target lookup",
            mode,
        )?;
        let entries: Vec<serde_json::Value> = serde_json::from_str(&content).map_err(|e| {
            log::warn!("cli:target: failed to parse list_panes response: {e}");
            eprintln!("error: failed to parse pane list from host: {e}");
            1
        })?;
        let candidates: Vec<(u64, String)> = entries
            .iter()
            .filter_map(|v| {
                let id = v.get("id")?.as_u64()?;
                let title = v.get("title").and_then(|n| n.as_str()).unwrap_or("");
                Some((id, title.to_string()))
            })
            .collect();
        match resolve_target_from_candidates("pane", q, &candidates) {
            Ok(id) => {
                log::info!("cli:target: pane target {q:?} resolved to pane_id={id}");
                Ok(id)
            }
            Err(msg) => {
                let role_candidates: Vec<(u64, String)> = entries
                    .iter()
                    .filter_map(|v| {
                        let id = v.get("id")?.as_u64()?;
                        let role = v
                            .get("agent_role")
                            .and_then(|n| n.as_str())
                            .filter(|s| !s.is_empty())?;
                        Some((id, role.to_string()))
                    })
                    .collect();
                if let Ok(id) = resolve_target_from_candidates("pane", q, &role_candidates) {
                    log::info!(
                        "cli:target: pane target {q:?} resolved via agent_role to pane_id={id}"
                    );
                    return Ok(id);
                }
                log::warn!("cli:target: pane target {q:?} failed: {msg}");
                eprintln!("error: {msg}");
                Err(1)
            }
        }
    }
}

pub fn resolve_opt_context_target(
    target: Option<&ContextTarget>,
    mode: OutputMode,
) -> Result<Option<u64>, i32> {
    match target {
        Some(t) => t.resolve(mode).map(Some),
        None => Ok(None),
    }
}

pub fn resolve_opt_pane_target(
    target: Option<&PaneTarget>,
    mode: OutputMode,
) -> Result<Option<u64>, i32> {
    match target {
        Some(t) => t.resolve(mode).map(Some),
        None => Ok(None),
    }
}
pub mod crawl;
pub mod experiments;
pub mod front;
pub mod help;
pub mod introspect;
pub(crate) mod queued_spawn;
pub(crate) mod reply;
pub(crate) use reply::OutputMode;
pub mod registry;
pub mod setup;
pub mod skill_draft;
pub mod skill_install;
#[cfg(test)]
mod skill_surface;
#[cfg(test)]
pub mod test_env;
pub mod trace;
#[cfg(test)]
mod v1_surface;

pub mod account;
pub mod agent;
pub mod agents_api;
pub mod ai;
pub mod changes;
pub mod completions;
pub mod config_cli;
pub mod context_cli;
pub mod debug;
pub mod demo;
pub mod descriptor;
pub mod doctor;
pub mod events;
pub mod host;
pub mod install;
mod install_hint;
pub mod install_host;
pub(crate) mod lease;
pub mod ledger;
pub mod list;
pub mod marketplace;
pub mod notes;
pub mod notify;
pub mod open;
mod file_open;
pub use file_open::file_open_cli;
pub mod pane;
pub mod permissions;
pub mod plugin;
pub mod plugin_check;
pub mod plugin_guide;
pub mod plugin_state;
pub mod registry_watch;
pub mod release_resolver;
pub mod routine;
pub mod run;
pub mod updater;
pub mod validate;
pub mod workspace;

pub(super) fn print_tip(msg: &str) {
    let config = crate::config::PlexiConfig::load_with_workspace(
        crate::config::active_workspace_root().as_deref(),
    );
    let enabled = config.cli.as_ref().and_then(|c| c.tips).unwrap_or(true);
    if enabled {
        log::info!("cli:tip: {msg}");
        if std::env::var_os("NO_COLOR").is_none() {
            eprintln!("\x1b[2mtip: {msg}\x1b[0m");
        } else {
            eprintln!("tip: {msg}");
        }
    }
}

/// Pretty-print a JSON payload, or pass plain text through verbatim.
pub(super) fn print_json_output(json_str: &str) -> i32 {
    match serde_json::from_str::<serde_json::Value>(json_str) {
        Ok(v) => match serde_json::to_string_pretty(&v) {
            Ok(pretty) => {
                println!("{pretty}");
                0
            }
            Err(e) => {
                eprintln!("error: could not serialize: {e}");
                1
            }
        },
        Err(_) => {
            print!("{json_str}");
            0
        }
    }
}

/// Stint 1655: caller identity compares the objects endpoints name, never
/// their spelling.
#[cfg(all(test, unix))]
mod caller_relation_tests {
    use super::{endpoint_relation, CallerRelation};

    #[test]
    fn one_object_under_two_spellings_is_the_same_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("team/notify.sock");
        std::fs::create_dir(dir.path().join("team")).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        let alias = dir.path().join("alias.sock");
        std::fs::hard_link(&real, &alias).unwrap();
        assert_eq!(endpoint_relation(Some(&real), &real), CallerRelation::Same);
        assert_eq!(endpoint_relation(Some(&alias), &real), CallerRelation::Same);
        // On a case-insensitive volume a case alias is the same object; on a
        // case-sensitive one it does not exist and is another endpoint.
        let case_alias = dir.path().join("TEAM/notify.sock");
        let expected = if case_alias.exists() {
            CallerRelation::Same
        } else {
            CallerRelation::Unknown
        };
        assert_eq!(endpoint_relation(Some(&case_alias), &real), expected);
    }

    #[test]
    fn distinct_missing_or_absent_sources_are_never_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.sock");
        let b = dir.path().join("b.sock");
        let _a = std::os::unix::net::UnixListener::bind(&a).unwrap();
        let _b = std::os::unix::net::UnixListener::bind(&b).unwrap();
        let gone = dir.path().join("gone.sock");
        assert_eq!(endpoint_relation(Some(&a), &b), CallerRelation::Different);
        assert_eq!(
            endpoint_relation(Some(&a), &gone),
            CallerRelation::Different
        );
        assert_eq!(endpoint_relation(Some(&gone), &a), CallerRelation::Unknown);
        assert_eq!(
            endpoint_relation(Some(&gone), &gone),
            CallerRelation::Unknown
        );
        assert_eq!(endpoint_relation(None, &a), CallerRelation::Unknown);
    }
}

#[cfg(test)]
mod socket_resolution_tests {
    use super::{command_socket_available_from, resolve_command_socket_from, NO_COMMAND_SOCKET};
    use plexi_distribution::host_presence::endpoint_in;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    /// Stint 1124: with no routing input the error names `--socket`.
    #[test]
    fn no_host_error_names_the_socket_flag() {
        assert!(
            NO_COMMAND_SOCKET.contains("--socket"),
            "{NO_COMMAND_SOCKET}"
        );
        assert!(!NO_COMMAND_SOCKET.contains("run this inside a Plexi terminal pane"));
    }

    #[test]
    fn binary_channel_wins_over_ambient_socket() {
        let actual = resolve_command_socket_from(
            None,
            Some("pr-2765"),
            None,
            Some(OsStr::new("/Users/test/.plexi-beta/notify.sock")),
            || PathBuf::from("/Users/test"),
        );

        assert_eq!(
            actual,
            Some(endpoint_in(Path::new("/Users/test/.plexi-pr-2765")))
        );
    }

    #[test]
    fn alpha_binary_ignores_ambient_beta_socket() {
        let actual = resolve_command_socket_from(
            None,
            Some("alpha"),
            None,
            Some(OsStr::new("/tmp/beta.sock")),
            || PathBuf::from("/Users/test"),
        );

        assert_eq!(
            actual,
            Some(endpoint_in(Path::new("/Users/test/.plexi-alpha")))
        );
    }

    #[test]
    fn bare_binary_preserves_ambient_socket() {
        let actual = resolve_command_socket_from(
            None,
            None,
            None,
            Some(OsStr::new("/tmp/ambient.sock")),
            || panic!("ambient route looked up a profile home"),
        );

        assert_eq!(actual, Some(PathBuf::from("/tmp/ambient.sock")));
    }

    #[test]
    fn suffixed_binary_matching_ambient_socket_resolves_same_endpoint() {
        let actual = resolve_command_socket_from(
            None,
            Some("alpha"),
            None,
            Some(OsStr::new("/Users/test/.plexi-alpha/notify.sock")),
            || PathBuf::from("/Users/test"),
        );

        assert_eq!(
            actual,
            Some(endpoint_in(Path::new("/Users/test/.plexi-alpha")))
        );
    }

    #[test]
    fn explicit_socket_override_wins_for_suffixed_binary() {
        let actual = resolve_command_socket_from(
            Some(Path::new("/tmp/explicit.sock")),
            Some("pr-2384"),
            None,
            Some(OsStr::new("/tmp/ambient.sock")),
            || panic!("explicit socket looked up a profile home"),
        );

        assert_eq!(actual, Some(PathBuf::from("/tmp/explicit.sock")));
    }

    #[test]
    fn explicit_socket_override_enables_direct_dispatch_without_ambient_socket() {
        assert!(command_socket_available_from(true, false));
    }

    #[test]
    fn binary_suffix_alone_does_not_enable_direct_dispatch() {
        let resolved = resolve_command_socket_from(None, Some("alpha"), None, None, || {
            PathBuf::from("/Users/test")
        });

        assert_eq!(
            (resolved, command_socket_available_from(false, false)),
            (
                Some(PathBuf::from("/Users/test/.plexi-alpha/notify.sock")),
                false,
            )
        );
    }

    #[test]
    fn nested_channel_matrix_routes_without_env_stripping() {
        let home = Path::new("/Users/test");
        let inherited_env = [
            ("PLEXI_CHANNEL", "beta"),
            ("PLEXI_SOCKET", "/Users/test/.plexi-beta/notify.sock"),
            ("PLEXI_PANE_ID", "42"),
            ("PLEXI_CONTEXT_ID", "7"),
            ("PLEXI_CONTEXT_ROOT", "/Users/test/workspace"),
            ("PLEXI_RUNNING", "1"),
        ];
        let env_get = |key: &str| -> Option<&str> {
            inherited_env
                .iter()
                .find_map(|(k, v)| (*k == key).then_some(*v))
        };

        // Self-identity vars stay intact for default resolution (e.g. pane slot write).
        assert_eq!(env_get("PLEXI_PANE_ID"), Some("42"));
        assert_eq!(env_get("PLEXI_CONTEXT_ID"), Some("7"));
        assert_eq!(env_get("PLEXI_CONTEXT_ROOT"), Some("/Users/test/workspace"));
        assert_eq!(env_get("PLEXI_RUNNING"), Some("1"));

        // (1) Channel-named shim with inherited beta routing + self-identity env
        // resolves both profile dir and command socket to the shim's channel.
        let shim_basename = "plexi-pr-2765";
        let shim_channel = crate::config::channel_from_basename(shim_basename);
        assert_eq!(shim_channel, Some("pr-2765"));
        let shim_profile_dir =
            crate::config::resolve_channel_dir(shim_basename, env_get("PLEXI_CHANNEL"));
        let shim_socket = resolve_command_socket_from(
            None,
            shim_channel,
            None,
            env_get("PLEXI_SOCKET").map(OsStr::new),
            || home.to_owned(),
        );
        assert_eq!(shim_profile_dir, ".plexi-pr-2765");
        assert_eq!(shim_socket, Some(endpoint_in(&home.join(".plexi-pr-2765"))));

        // (2) Explicit `--socket` overrides the shim's channel and ambient env.
        let explicit_socket = Path::new("/tmp/custom-override.sock");
        let overridden_socket = resolve_command_socket_from(
            Some(explicit_socket),
            shim_channel,
            None,
            env_get("PLEXI_SOCKET").map(OsStr::new),
            || home.to_owned(),
        );
        assert_eq!(overridden_socket, Some(explicit_socket.to_path_buf()));

        // (3) Bare `plexi` adopts inherited `PLEXI_CHANNEL` and `PLEXI_SOCKET`.
        let bare_basename = "plexi";
        let bare_channel = crate::config::channel_from_basename(bare_basename);
        assert_eq!(bare_channel, None);
        let bare_profile_dir =
            crate::config::resolve_channel_dir(bare_basename, env_get("PLEXI_CHANNEL"));
        let bare_socket = resolve_command_socket_from(
            None,
            bare_channel,
            None,
            env_get("PLEXI_SOCKET").map(OsStr::new),
            || home.to_owned(),
        );
        assert_eq!(bare_profile_dir, ".plexi-beta");
        assert_eq!(
            bare_socket,
            Some(PathBuf::from("/Users/test/.plexi-beta/notify.sock"))
        );
    }
}

/// Printed when no routing input names a host.
pub(super) const NO_COMMAND_SOCKET: &str = "error: no Plexi host to talk to: PLEXI_SOCKET is \
     not set. Run this inside a Plexi pane, or pass --socket <path> to name the host";

/// Resolve the command socket endpoint from target-routing inputs.
///
/// Precedence: explicit `--socket` > target profile (an explicit `--profile`,
/// else the binary channel identity `plexi-<channel>`) > ambient
/// `PLEXI_SOCKET` (bare `plexi` with no `--profile` only) > `None`.
///
/// See `src/cli/AGENTS.md` ("Environment classification (`self-identity` vs
/// `target-routing`)") for the canonical precedence table. Self-identity env
/// vars (`PLEXI_PANE_ID`, `PLEXI_CONTEXT_ID`, `PLEXI_CONTEXT_ROOT`,
/// `PLEXI_RUNNING`) are never consulted for socket routing.
fn resolve_command_socket_from(
    explicit_socket: Option<&std::path::Path>,
    channel: Option<&str>,
    profile: Option<&str>,
    ambient_socket: Option<&std::ffi::OsStr>,
    home: impl FnOnce() -> std::path::PathBuf,
) -> Option<std::path::PathBuf> {
    if let Some(socket) = explicit_socket {
        return Some(socket.to_path_buf());
    }
    // An explicit `--profile` or the binary's own channel outranks inherited
    // routing env: the CLI addresses that profile's endpoint and ignores an
    // ambient PLEXI_SOCKET stamped by whichever host spawned the pane.
    if channel.is_some() || profile.is_some() {
        let target = host::HostTarget::resolve(
            channel.map(str::to_owned),
            profile.map(str::to_owned),
            &home(),
        );
        return Some(target.socket());
    }
    ambient_socket.map(std::path::PathBuf::from)
}

/// How the calling process relates to the host this invocation addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerRelation {
    /// The caller's own host (`PLEXI_SOCKET`) is the target host.
    Same,
    /// The caller belongs to another host.
    Different,
    /// The relationship cannot be established (no source endpoint, or one
    /// that cannot be inspected). Identity defaults are withheld and
    /// destructive own-host decisions refuse.
    Unknown,
}

/// Compare a caller's source endpoint with the target endpoint by the object
/// they name, never by spelling: on a case-insensitive volume `.plexi-Team`
/// and `.plexi-team` are one socket.
pub(crate) fn endpoint_relation(
    source: Option<&std::path::Path>,
    target: &std::path::Path,
) -> CallerRelation {
    let Some(source) = source else {
        return CallerRelation::Unknown;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity =
            |path: &std::path::Path| std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
        match (identity(source), identity(target)) {
            (Ok(a), Ok(b)) => {
                if a == b {
                    CallerRelation::Same
                } else {
                    CallerRelation::Different
                }
            }
            // A live source and no target cannot be one object.
            (Ok(_), Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                CallerRelation::Different
            }
            (source_result, target_result) => {
                log::warn!(
                    "cli: caller endpoint identity unknown source={source:?} ({:?}) target={target:?} ({:?})",
                    source_result.err(),
                    target_result.err()
                );
                CallerRelation::Unknown
            }
        }
    }
    #[cfg(windows)]
    {
        // Named-pipe names are case-insensitive and carry no file identity.
        if source
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy())
        {
            CallerRelation::Same
        } else {
            CallerRelation::Different
        }
    }
}

static CALLER_RELATION: std::sync::OnceLock<Option<CallerRelation>> = std::sync::OnceLock::new();

/// The relation computed once by [`settle_caller_identity`]; `None` for a
/// caller that is not a Plexi pane.
pub(crate) fn caller_relation() -> Option<CallerRelation> {
    CALLER_RELATION.get().copied().flatten()
}

/// Compute the caller's relation to the effective endpoint once, before any
/// pane default or trace reads inherited identity, and remove that identity
/// unless the caller is a pane of the target host. Lifecycle commands pass
/// their validated host's socket (`host::host_target`); every other command
/// addresses its command socket, an explicit `--socket` included, compared
/// by endpoint object like any other target.
pub(crate) fn settle_caller_identity(
    explicit_socket: Option<&std::path::Path>,
    lifecycle_socket: Option<&std::path::Path>,
) -> Vec<String> {
    let pane = std::env::var("PLEXI_PANE_ID").is_ok_and(|id| !id.is_empty());
    let source = std::env::var_os("PLEXI_SOCKET").map(std::path::PathBuf::from);
    let lifecycle = lifecycle_socket.is_some();
    let target = if let Some(socket) = lifecycle_socket {
        Some(socket.to_path_buf())
    } else {
        resolve_command_socket_from(
            explicit_socket,
            command_binary_channel().as_deref(),
            crate::config::explicit_profile(),
            None,
            command_profile_home,
        )
    };
    // Without a target of its own, bare `plexi` addresses the caller's own
    // socket.
    let relation = match &target {
        Some(target) => endpoint_relation(source.as_deref(), target),
        None => CallerRelation::Same,
    };
    log::info!(
        "cli: caller relation={relation:?} pane={pane} source={source:?} target={target:?} lifecycle={lifecycle}"
    );
    if CALLER_RELATION.set(pane.then_some(relation)).is_err() {
        log::error!("cli: caller relation was already settled; keeping the first");
    }
    if relation == CallerRelation::Same || (source.is_none() && !pane) {
        return Vec::new();
    }
    const IDENTITY: &[&str] = &[
        "PLEXI_PANE_ID",
        "PLEXI_CONTEXT_ID",
        "PLEXI_CONTEXT_ROOT",
        "PLEXI_CONTEXT_NAME",
        "PLEXI_CONTEXT_DESCRIPTION",
        "PLEXI_CONTEXT_DEPTH",
        "PLEXI_RUNNING",
        "PLEXI_CALL_CREDENTIAL",
        "PLEXI_HOST_SESSION",
    ];
    let mut dropped = Vec::new();
    for key in IDENTITY {
        if std::env::var_os(key).is_some() {
            std::env::remove_var(key);
            dropped.push((*key).to_string());
        }
    }
    dropped
}

static COMMAND_SOCKET_OVERRIDE: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

pub fn set_command_socket_override(path: std::path::PathBuf) {
    if let Ok(mut guard) = COMMAND_SOCKET_OVERRIDE.lock() {
        log::info!("cli: set explicit command socket override path={path:?}");
        *guard = Some(path);
    }
}

#[cfg(test)]
pub fn clear_command_socket_override() {
    if let Ok(mut guard) = COMMAND_SOCKET_OVERRIDE.lock() {
        *guard = None;
    }
}

fn command_socket_available_from(explicit_override: bool, ambient_socket: bool) -> bool {
    explicit_override || ambient_socket
}

pub(super) fn command_socket_available() -> bool {
    let has_override = COMMAND_SOCKET_OVERRIDE
        .lock()
        .ok()
        .is_some_and(|g| g.is_some());
    command_socket_available_from(has_override, std::env::var_os("PLEXI_SOCKET").is_some())
}

pub(super) fn poll_reply(
    response_file: &str,
    timeout: Option<std::time::Duration>,
) -> reply::HostReply {
    reply::HostReply::decode(crate::rpc::poll_string(response_file, timeout))
}

/// [`poll_reply`] for a spawn the host may hold on a person's Allow: after
/// the host says so, the wait is [`PERSON_WAIT_BOUND`] instead of `timeout`.
pub(crate) fn poll_spawn_reply(
    response_file: &str,
    timeout: std::time::Duration,
) -> reply::HostReply {
    reply::HostReply::decode(crate::rpc::poll_string_awaiting_person(
        response_file,
        timeout,
        PERSON_WAIT_BOUND,
        &mut || eprintln!("{PERSON_WAIT_NOTICE}"),
    ))
}

/// What a CLI caller held on a person's Allow prints to stderr.
pub(super) const PERSON_WAIT_NOTICE: &str = "Waiting for Allow in the Plexi window (Needs you)...";

/// How long a spawn held on a person waits: the host's own bound plus a
/// margin, so the host's typed timeout always arrives first.
pub(super) const PERSON_WAIT_BOUND: std::time::Duration =
    std::time::Duration::from_secs(crate::app::held_open::HELD_OPEN_TIMEOUT.as_secs() + 10);

/// How long an outside-pane spawn waits for the host to answer its queue file.
pub(super) const QUEUED_SPAWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Mint a response file for `prefix`, inject it into `payload`, and send the
/// request over the command socket.
///
/// Returns the response-file path once the whole newline-framed request has
/// been accepted, or the CLI exit code when the transport failed. The one
/// place the `response_file` key is put on a request — a command that needs a
/// non-standard poll (raw bytes, slot replies) sends here and polls itself;
/// everything else uses [`request`].
pub(super) fn send_request(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
) -> Result<String, i32> {
    send_request_connected(payload, prefix, label).map(|(path, _stream)| path)
}

fn send_request_connected(
    mut payload: serde_json::Value,
    prefix: &str,
    label: &str,
) -> Result<(String, crate::platform::ipc::IpcStream), i32> {
    let response_file = crate::rpc::response_file(prefix, "json");
    let Some(fields) = payload.as_object_mut() else {
        log::error!("{label}:cli: request payload is not a JSON object");
        eprintln!("error: internal: {label} request payload is not a JSON object");
        return Err(1);
    };
    fields.insert(
        "response_file".to_string(),
        serde_json::Value::String(response_file.clone()),
    );
    log::info!("{label}:cli: request sent to reply transport");
    let stream = send_to_socket_connected(payload, CliDiagnostics::Stderr)?;
    Ok((response_file, stream))
}

/// Send a request and wait for the host's reply: the standard CLI round trip.
/// `label` names the command in the timeout and poll error messages.
pub(super) fn request(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    mode: OutputMode,
) -> Result<String, i32> {
    request_with(payload, prefix, label, crate::rpc::DEFAULT_TIMEOUT, mode)
}

/// [`request`] with an explicit poll window, for verbs the host answers on its
/// own longer deadline.
pub(super) fn request_with(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    timeout: std::time::Duration,
    mode: OutputMode,
) -> Result<String, i32> {
    request_reply(payload, prefix, label, timeout)?.payload_or_report(label, mode)
}

pub(super) fn request_reply(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    timeout: std::time::Duration,
) -> Result<reply::HostReply, i32> {
    // Keep the connection alive through the reply for peer attribution.
    let (response_file, _stream) = send_request_connected(payload, prefix, label)?;
    Ok(poll_reply(&response_file, Some(timeout)))
}

/// Spawn-queue writer gate (stint 0532): outside a Plexi pane, a spawn
/// request may only be queued when this channel's host is actually accepting
/// IPC on its notify socket. A file queued into the void fires on some later
/// host boot as a window nothing attributes — an implicit desktop escape.
/// Fail loudly and typed instead. `plexi host start` is exempt by design: it
/// seeds the queue explicitly and launches the draining host itself in the
/// same command.
pub(super) fn require_spawn_servicing_host(intent: &str) -> Result<(), i32> {
    let socket = crate::platform::ipc::endpoint_path();
    if spawn_socket_accepting(&socket) {
        return Ok(());
    }
    let channel = channel_label_from(
        crate::config::config_dir()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(""),
    );
    log::warn!(
        "spawn_gate: refused '{intent}' — host not servicing pane spawns on channel {channel} (socket {socket:?})"
    );
    eprintln!("{}", spawn_gate_error(&channel, &socket));
    print_tip("start a host for this channel with `plexi host start`, or run this from inside a Plexi pane");
    Err(1)
}

pub(super) fn spawn_socket_accepting(socket: &std::path::Path) -> bool {
    crate::platform::ipc::IpcStream::connect(socket).is_ok()
}

/// Human channel name from a profile dir basename: `.plexi-alpha` → `alpha`,
/// bare `.plexi` → `default`.
fn channel_label_from(profile_dir_basename: &str) -> String {
    match profile_dir_basename.strip_prefix(".plexi-") {
        Some(ch) if !ch.is_empty() => ch.to_string(),
        _ => "default".to_string(),
    }
}

fn spawn_gate_error(channel: &str, socket: &std::path::Path) -> String {
    format!(
        "error: host not servicing pane spawns on channel {channel} (no running host at {}); nothing was spawned",
        socket.display()
    )
}

/// Unix-epoch milliseconds stamp for spawn-queue file attribution.
pub(super) fn spawn_queued_at_ms() -> u64 {
    crate::platform::clock::now_millis() as u64
}

fn command_binary_channel() -> Option<String> {
    let channel = crate::config::build_channel();
    #[cfg(test)]
    {
        let is_cargo_test_artifact = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(|parent| parent.ends_with("deps")))
            .unwrap_or(false);
        if is_cargo_test_artifact {
            return None;
        }
    }
    channel
}

fn command_profile_home() -> std::path::PathBuf {
    crate::config::profile_home_or_exit()
}

pub(super) fn resolve_command_socket() -> Option<std::path::PathBuf> {
    let channel = command_binary_channel();
    let named = crate::config::explicit_profile();
    let profile = named.or(channel.as_deref());
    let ambient = std::env::var_os("PLEXI_SOCKET");
    let explicit = COMMAND_SOCKET_OVERRIDE.lock().ok().and_then(|g| g.clone());
    let socket = resolve_command_socket_from(
        explicit.as_deref(),
        channel.as_deref(),
        named,
        ambient.as_deref(),
        command_profile_home,
    );
    if let Some(path) = socket.as_ref() {
        let source = if explicit.is_some() {
            "--socket"
        } else if crate::config::explicit_profile().is_some() {
            "--profile"
        } else if profile.is_some() {
            "binary-channel"
        } else {
            "PLEXI_SOCKET"
        };
        if explicit.is_none() && profile.is_some() {
            if let Some(ignored) = ambient.as_ref() {
                if ignored.as_os_str() != path.as_os_str() {
                    log::info!(
                        "cli: ignored ambient PLEXI_SOCKET={ignored:?} because {source} names profile {profile:?}"
                    );
                }
            }
        }
        log::info!(
            "cli: resolved command socket source={source} profile={profile:?} path={path:?}"
        );
    }
    socket
}

/// The host a secret command talks to: the usual routing, else this binary's
/// own channel host, so a clean shell with no `PLEXI_SOCKET` still finds it.
pub(crate) fn resolve_secret_socket() -> std::path::PathBuf {
    secret_socket_from(
        resolve_command_socket(),
        crate::config::build_channel(),
        command_profile_home,
    )
}

fn secret_socket_from(
    routed: Option<std::path::PathBuf>,
    channel: Option<String>,
    home: impl FnOnce() -> std::path::PathBuf,
) -> std::path::PathBuf {
    routed.unwrap_or_else(|| host::HostTarget::resolve(channel, None, &home()).socket())
}

const SOCKET_TRANSPORT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug)]
enum SocketTransportError {
    ConnectTimeout,
    Connect(std::io::Error),
    /// Only the Unix raw-fd transport can stop part-way through a frame and
    /// report how far it got; the Windows path hands the whole line to the
    /// pipe buffer in one call.
    #[cfg(unix)]
    WriteTimeout {
        bytes_written: usize,
    },
    Write {
        source: std::io::Error,
        bytes_written: usize,
    },
}

/// Bounded connect + write for a fire-and-forget CLI request.
///
/// Unix takes the raw-fd path below rather than `UnixStream`: std offers no
/// `connect_timeout` for `AF_UNIX`, and a plain `connect` against a listener
/// with a full backlog blocks forever — a hung terminal for the caller. A
/// non-blocking socket driven by `poll` is the only way to hold a deadline
/// across both the connect and the write.
#[cfg(unix)]
fn wait_for_socket(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    deadline: std::time::Instant,
) -> std::io::Result<bool> {
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().max(1).min(i32::MAX as u128) as i32;
        let mut poll_fd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn classify_connect_wait(result: std::io::Result<bool>) -> Result<(), SocketTransportError> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(SocketTransportError::ConnectTimeout),
        Err(error) => Err(SocketTransportError::Connect(error)),
    }
}

#[cfg(unix)]
fn connect_unix_deadline(
    socket_path: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<std::os::fd::OwnedFd, SocketTransportError> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    let path = socket_path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= addr.sun_path.len() {
        return Err(SocketTransportError::Connect(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unix socket path is too long",
        )));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        addr.sun_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as u8;
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(path.iter().copied()) {
        *dst = src as libc::c_char;
    }

    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as libc::socklen_t;

    // A full accept queue is answered with EAGAIN, not EINPROGRESS, and the
    // difference matters: EINPROGRESS means the connect started and will
    // complete, while EAGAIN means it never started and must be reissued
    // (unix(7)). Waiting for POLLOUT on a socket that is not connecting
    // returns immediately — writable, with SO_ERROR 0 — so treating EAGAIN
    // like EINPROGRESS hands back an unconnected fd whose first write fails
    // ENOTCONN, reporting a saturated host as a write-phase failure. Each
    // retry gets a fresh socket; the loop is bounded by the caller's
    // deadline.
    let mut backlog_retries = 0u32;
    loop {
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_fd) };
        let fd_flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        if fd_flags < 0
            || unsafe { libc::fcntl(raw_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
        {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }

        let rc = unsafe {
            libc::connect(
                raw_fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc == 0 {
            return Ok(fd);
        }
        let error = std::io::Error::last_os_error();
        let code = error.raw_os_error();
        if code.is_some_and(|code| code == libc::EAGAIN || code == libc::EWOULDBLOCK) {
            if std::time::Instant::now() >= deadline {
                log::info!(
                    "cli_transport: listener backlog full at {} after {backlog_retries} retries — connect deadline expired",
                    socket_path.display()
                );
                return Err(SocketTransportError::ConnectTimeout);
            }
            backlog_retries += 1;
            drop(fd);
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        if code != Some(libc::EINPROGRESS) {
            return Err(SocketTransportError::Connect(error));
        }

        classify_connect_wait(wait_for_socket(raw_fd, libc::POLLOUT, deadline))?;
        let mut socket_error: libc::c_int = 0;
        let mut socket_error_len = std::mem::size_of_val(&socket_error) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                raw_fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut socket_error as *mut _ as *mut libc::c_void,
                &mut socket_error_len,
            )
        };
        if rc < 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        if socket_error != 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::from_raw_os_error(socket_error),
            ));
        }
        return Ok(fd);
    }
}

#[cfg(unix)]
fn send_line_to_socket(
    socket_path: &std::path::Path,
    line: &[u8],
    timeout: std::time::Duration,
) -> Result<crate::platform::ipc::IpcStream, SocketTransportError> {
    use std::os::fd::AsRawFd as _;

    let deadline = std::time::Instant::now() + timeout;
    let fd = connect_unix_deadline(socket_path, deadline)?;
    let raw_fd = fd.as_raw_fd();
    let mut written = 0;
    while written < line.len() {
        if std::time::Instant::now() >= deadline {
            return Err(SocketTransportError::WriteTimeout {
                bytes_written: written,
            });
        }
        let rc = unsafe {
            libc::write(
                raw_fd,
                line[written..].as_ptr() as *const libc::c_void,
                line.len() - written,
            )
        };
        if rc > 0 {
            written += rc as usize;
            continue;
        }
        if rc == 0 {
            return Err(SocketTransportError::Write {
                source: std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "socket accepted zero bytes",
                ),
                bytes_written: written,
            });
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if error
            .raw_os_error()
            .is_some_and(|code| code == libc::EAGAIN || code == libc::EWOULDBLOCK)
        {
            match wait_for_socket(raw_fd, libc::POLLOUT, deadline) {
                Ok(true) => continue,
                Ok(false) => {
                    return Err(SocketTransportError::WriteTimeout {
                        bytes_written: written,
                    });
                }
                Err(source) => {
                    return Err(SocketTransportError::Write {
                        source,
                        bytes_written: written,
                    });
                }
            }
        }
        return Err(SocketTransportError::Write {
            source: error,
            bytes_written: written,
        });
    }
    let stream: crate::platform::ipc::IpcStream = fd.into();
    let _ = stream.set_nonblocking(false);
    if let Ok(text) = std::str::from_utf8(line) {
        if let Some(token) = crate::rpc::extract_response_file_token(text) {
            if let Ok(cloned) = stream.try_clone() {
                crate::rpc::register_client_stream(token, cloned);
            }
        }
    }
    Ok(stream)
}

/// Windows counterpart of the raw-fd path above.
///
/// `ipc::connect_timeout` already bounds the connect (`WaitNamedPipeW` with
/// the remaining budget), so only the write needs covering here. A request is
/// one JSON line — far under the pipe's 64 KiB buffer — so the write lands in
/// the kernel buffer and returns without waiting for the host to read it.
/// There is therefore no blocking window for a write deadline to police, and
/// `WriteTimeout` is unreachable on this path.
#[cfg(windows)]
fn send_line_to_socket(
    socket_path: &std::path::Path,
    line: &[u8],
    timeout: std::time::Duration,
) -> Result<crate::platform::ipc::IpcStream, SocketTransportError> {
    use std::io::Write as _;

    let mut stream = crate::platform::ipc::connect_timeout(socket_path, timeout).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            SocketTransportError::ConnectTimeout
        } else {
            SocketTransportError::Connect(e)
        }
    })?;
    stream
        .write_all(line)
        .and_then(|()| stream.flush())
        .map_err(|source| SocketTransportError::Write {
            source,
            // `write_all` does not report a partial count; the frame either
            // landed whole or the caller must retry the whole thing.
            bytes_written: 0,
        })?;
    if let Ok(text) = std::str::from_utf8(line) {
        if let Some(token) = crate::rpc::extract_response_file_token(text) {
            if let Ok(cloned) = stream.try_clone() {
                crate::rpc::register_client_stream(token, cloned);
            }
        }
    }
    Ok(stream)
}

/// The fire-and-forget verbs whose caller matters to the host: the CLI waits
/// for the host's identity ack before disconnecting for these only, the same
/// set both alpha endpoints use, so a newer CLI adds no wait against an older
/// host (Codex 3290 r4). Pane driving that is not in the set is served to an
/// unidentified caller.
const IDENTITY_ACK_VERBS: &[&str] = &[
    "agent_ask", "agent_call", "agent_done", "agent_message", "agent_new_chat", "agent_open",
    "agent_reopen", "agent_spawn", "agent_wait", "agents_api", "call_plugin_tool",
    "caller_context", "create_context", "create_sub_context", "dismiss_notification",
    "file_open", "focus_context", "list_plugin_tools", "needs_you_api", "notify",
    "pane_message_send", "secret_get", "secret_set", "secret_delete", "folder_secret_exec", "run_secrets", "folder_secret_read", "folder_secret_set", "folder_secret_rm", "pane_secret_list", "permissions", "resource_lease",
    "send_to_pane", "set_agent_state", "spawn_pane",
];

/// Hold a fire-and-forget connection until the host acks that it read our
/// peer identity (`PEER_IDENTITY_ACK` in `src/app/mod.rs`), for a verb whose
/// caller matters. A request with a reply token holds its connection until
/// the reply and returns at once. A missed ack is logged, not fatal: the
/// request was already delivered.
pub(crate) fn await_peer_identity_ack(stream: &mut crate::platform::ipc::IpcStream, line: &str) {
    let verb = serde_json::from_str::<serde_json::Value>(line.trim())
        .ok()
        .and_then(|frame| frame["type"].as_str().map(str::to_string))
        .unwrap_or_default();
    if !IDENTITY_ACK_VERBS.contains(&verb.as_str())
        || crate::rpc::extract_response_file_token(line).is_some()
    {
        return;
    }
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
    let mut ack = [0u8; 1];
    if let Err(error) = std::io::Read::read_exact(stream, &mut ack) {
        log::warn!("cli: peer identity ack not received: {error}");
    }
}

#[derive(Clone, Copy)]
enum CliDiagnostics {
    Stderr,
    LogOnly,
}

impl CliDiagnostics {
    fn print(self, message: std::fmt::Arguments<'_>) {
        if matches!(self, Self::Stderr) {
            crate::write_stderr_diagnostic(message);
        }
    }
}

pub(super) fn send_to_socket(payload: serde_json::Value) -> i32 {
    send_to_socket_with_diagnostics(payload, CliDiagnostics::Stderr)
}

fn send_to_socket_with_diagnostics(payload: serde_json::Value, diagnostics: CliDiagnostics) -> i32 {
    match send_to_socket_connected(payload, diagnostics) {
        Ok(_) => 0,
        Err(code) => code,
    }
}

pub(super) fn try_send_to_socket_quiet(payload: serde_json::Value) {
    if let Some(socket_path) = resolve_command_socket() {
        let line = format!("{payload}\n");
        if let Ok(mut stream) = send_line_to_socket(
            &socket_path,
            line.as_bytes(),
            std::time::Duration::from_millis(250),
        ) {
            await_peer_identity_ack(&mut stream, &line);
        }
    }
}

fn send_to_socket_connected(
    payload: serde_json::Value,
    diagnostics: CliDiagnostics,
) -> Result<crate::platform::ipc::IpcStream, i32> {
    let socket_path = match payload["type"].as_str() {
        Some(
            "secret_get" | "secret_set" | "secret_delete" | "folder_secret_exec" | "run_secrets" | "folder_secret_read"
            | "folder_secret_set" | "folder_secret_rm" | "pane_secret_list" | "secret_list",
        ) => resolve_secret_socket(),
        _ => resolve_command_socket().ok_or_else(|| {
            log::warn!("cli: {NO_COMMAND_SOCKET}");
            diagnostics.print(format_args!("{NO_COMMAND_SOCKET}"));
            1
        })?,
    };
    let line = format!("{}\n", payload);
    let started = std::time::Instant::now();
    match send_line_to_socket(&socket_path, line.as_bytes(), SOCKET_TRANSPORT_DEADLINE) {
        Ok(mut stream) => {
            log::info!(
                "cli: socket transport complete path={socket_path:?} bytes={} elapsed_ms={}",
                line.len(),
                started.elapsed().as_millis()
            );
            await_peer_identity_ack(&mut stream, &line);
            Ok(stream)
        }
        Err(SocketTransportError::Connect(e))
            if e.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            log::warn!("cli: socket connect failed path={socket_path:?}: {e}");
            crate::platform::ipc::remove_stale_endpoint(&socket_path);
            diagnostics.print(format_args!(
                "error: Plexi is not responding (stale socket removed). Is Plexi running?"
            ));
            Err(1)
        }
        Err(SocketTransportError::ConnectTimeout) => {
            log::warn!(
                "cli: socket connect timed out path={socket_path:?} deadline_ms={}",
                SOCKET_TRANSPORT_DEADLINE.as_millis()
            );
            diagnostics.print(format_args!(
                "error: timed out connecting to PLEXI_SOCKET {socket_path:?}; request was not delivered"
            ));
            Err(1)
        }
        Err(SocketTransportError::Connect(e)) => {
            log::warn!("cli: socket connect failed path={socket_path:?}: {e}");
            diagnostics.print(format_args!(
                "error: could not connect to PLEXI_SOCKET {socket_path:?}: {e}"
            ));
            Err(1)
        }
        #[cfg(unix)]
        Err(SocketTransportError::WriteTimeout { bytes_written }) => {
            log::warn!(
                "cli: socket write timed out path={socket_path:?} bytes_written={bytes_written} payload_bytes={} deadline_ms={}",
                line.len(),
                SOCKET_TRANSPORT_DEADLINE.as_millis()
            );
            if bytes_written == 0 {
                diagnostics.print(format_args!(
                    "error: timed out writing request to PLEXI_SOCKET {socket_path:?}; the incomplete frame was not delivered and is safe to retry"
                ));
            } else {
                diagnostics.print(format_args!(
                    "error: timed out writing request to PLEXI_SOCKET {socket_path:?} after {bytes_written}/{} bytes; the incomplete frame was not delivered and is safe to retry",
                    line.len()
                ));
            }
            Err(1)
        }
        Err(SocketTransportError::Write {
            source,
            bytes_written,
        }) => {
            log::warn!(
                "cli: socket write failed path={socket_path:?} bytes_written={bytes_written} payload_bytes={}: {source}",
                line.len()
            );
            if bytes_written == 0 {
                diagnostics.print(format_args!("error: could not write request to socket: {source}"));
            } else {
                diagnostics.print(format_args!(
                    "error: socket write failed after {bytes_written}/{} bytes: {source}; the incomplete frame was not delivered and is safe to retry",
                    line.len()
                ));
            }
            Err(1)
        }
    }
}

#[cfg(test)]
mod transport_deadline_tests {
    use super::{connect_unix_deadline, send_line_to_socket, SocketTransportError};
    use std::io::{BufRead as _, BufReader};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    fn unique_socket_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pxt-{label}-{}-{:x}",
            std::process::id(),
            crate::platform::clock::now_nanos() & 0xffff_ffff
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// Upper bound for "the call hung", far above any transport deadline in
    /// this module. Starved CI runners deschedule a test for seconds, so
    /// these tests prove deadlines by event order and use this bound only to
    /// turn a hang into a failure.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    #[test]
    fn connected_socket_is_closed_on_exec() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let fd = connect_unix_deadline(&socket, Instant::now() + HANG_GUARD).unwrap();
        let raw_fd = fd.as_raw_fd();

        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD: {}", std::io::Error::last_os_error());
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "test -e /dev/fd/$0"])
            .arg(raw_fd.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(1), "child tested fd {raw_fd}: {status}");
    }

    #[test]
    fn stalled_write_returns_with_phase_and_partial_byte_count() {
        let dir = unique_socket_dir("write");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // The peer accepts and never reads until the client has returned, so a
        // call that returns `WriteTimeout` with bytes still unsent proves the
        // deadline fired without the peer's help. Only if the client has not
        // returned within HANG_GUARD does the peer drain, which unblocks a
        // write that ignored its deadline so it finishes with `Ok` and fails
        // `expect_err`. No assertion compares wall-clock durations, so a
        // starved runner cannot flip the verdict.
        let peer = std::thread::spawn(move || {
            use std::io::Read;
            let (mut stream, _) = listener.accept().expect("accept");
            if release_rx.recv_timeout(HANG_GUARD).is_err() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut sink = vec![0u8; 1 << 20];
                while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
            }
        });

        // The deadline covers connect plus write, so a starved run may spend
        // it all before the first byte; zero written is still a valid timeout.
        let line = vec![b'x'; 32 * 1024 * 1024];
        let error = send_line_to_socket(&socket, &line, Duration::from_millis(100))
            .expect_err("stalled write must time out");
        // A peer that already gave up has dropped its receiver.
        let _ = release_tx.send(());
        peer.join().expect("peer");

        assert!(
            matches!(
                error,
                SocketTransportError::WriteTimeout { bytes_written }
                    if bytes_written < line.len()
            ),
            "expected WriteTimeout with an incomplete byte count, got {error:?}"
        );
    }

    #[test]
    fn saturated_listener_returns_connect_phase_within_deadline() {
        let dir = unique_socket_dir("connect");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        // How many connects a kernel queues before refusing is not portable:
        // `UnixListener::bind` picks its own backlog hint, and Linux caps it
        // at `net.core.somaxconn` (4096 by default), so the queue here is far
        // deeper than the 512 probes below. Re-`listen` with the smallest
        // backlog so saturation is a property of this test rather than of the
        // host kernel.
        let rc = unsafe { libc::listen(listener.as_raw_fd(), 0) };
        assert_eq!(
            rc,
            0,
            "shrinking the listen backlog: {}",
            std::io::Error::last_os_error()
        );
        let mut queued = Vec::new();
        let started = Instant::now();
        let error = loop {
            match connect_unix_deadline(&socket, Instant::now() + Duration::from_millis(25)) {
                Ok(fd) => queued.push(fd),
                Err(error) => break error,
            }
            assert!(queued.len() < 512, "listener backlog did not saturate");
        };
        assert!(matches!(
            error,
            SocketTransportError::ConnectTimeout | SocketTransportError::Connect(_)
        ));
        assert!(
            started.elapsed() < HANG_GUARD,
            "connect saturation probe hung past {HANG_GUARD:?}"
        );
    }

    #[test]
    fn connect_poll_expiry_is_typed_as_connect_timeout() {
        let error = super::classify_connect_wait(Ok(false)).expect_err("timeout");
        assert!(matches!(error, SocketTransportError::ConnectTimeout));
    }

    #[test]
    fn normal_listener_receives_exact_payload_once() {
        let dir = unique_socket_dir("exact");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(stream)
                .read_line(&mut line)
                .expect("read request");
            line
        });
        let payload = b"{\"type\":\"transport_exactly_once\"}\n";
        send_line_to_socket(&socket, payload, Duration::from_secs(1)).expect("send");
        assert_eq!(
            handle.join().expect("listener"),
            String::from_utf8_lossy(payload)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn connected_request_preserves_peer_pid_until_reply() {
        use std::os::fd::AsRawFd;
        let dir = unique_socket_dir("peer-pid");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = send_line_to_socket(&socket, b"{}\n", Duration::from_secs(1)).unwrap();
        // Deliberately accept after the complete frame has been sent: this was
        // ENOTCONN when the sender dropped its descriptor before reply polling.
        let (server, _) = listener.accept().unwrap();
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                server.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(pid as u32, std::process::id());
        drop(client);
    }
}

/// Best-effort wake of a running instance after a spawn-queue file write.
///
/// A fully idle Plexi produces zero frames and only drains the spawn-queue
/// during a frame, so without this nudge an outside-shell `plexi pane new`
/// hangs until the user touches the window. Connects to the channel
/// profile's `notify.sock` and sends a no-op `HostRequest::Wake`; the socket
/// listener requests a repaint, the resulting frame drains the queue.
///
/// All errors are ignored silently and intentionally: no instance running
/// means the queue is drained at next startup — the designed fallback.
pub(super) fn nudge_running_instance() {
    use crate::platform::ipc::{self, IpcStream};
    use std::io::Write;
    let path = ipc::endpoint_path();
    let Ok(mut stream) = IpcStream::connect(&path) else {
        return;
    };
    let Ok(payload) = serde_json::to_string(&plexi_protocol::HostRequest::Wake) else {
        return;
    };
    if stream.write_all(format!("{payload}\n").as_bytes()).is_ok() {
        log::debug!("cli: sent wake nudge to running instance at {path:?}");
    }
}

/// Park a spawn request in this channel's spawn queue for the running host to
/// drain, and tell the caller what was queued.
///
/// The one writer for the queue: it stamps `origin` and `queued_at_ms` onto the
/// payload, writes a collision-proof `{nanos}-{uuid}.json`, and nudges the host
/// awake. Callers gate on [`require_spawn_servicing_host`] first — never queue
/// into a channel with no host to drain it. `intent` names the command in the
/// queue record; `summary` is what the caller sees echoed back
/// ("open <type_id>").
pub(super) fn queue_spawn(
    mut payload: serde_json::Value,
    intent: &str,
    summary: &str,
) -> Result<std::path::PathBuf, i32> {
    let queue_dir = crate::config::config_dir().join("spawn-queue");
    if let Err(e) = std::fs::create_dir_all(&queue_dir) {
        log::warn!("queue_spawn: could not create {queue_dir:?}: {e}");
        eprintln!("error: could not create spawn queue: {e}");
        return Err(1);
    }

    let Some(fields) = payload.as_object_mut() else {
        log::error!("queue_spawn: '{intent}' payload is not a JSON object");
        eprintln!("error: could not write spawn request: payload is not a JSON object");
        return Err(1);
    };
    fields.insert(
        "origin".to_string(),
        serde_json::Value::String(intent.to_string()),
    );
    fields.insert("queued_at_ms".to_string(), spawn_queued_at_ms().into());

    // Nanosecond stamps alone collide when two spawns are queued in the same
    // instant, so every record carries a uuid as well.
    let nanos = crate::platform::clock::now_nanos();
    let file = queue_dir.join(format!("{nanos}-{}.json", uuid::Uuid::new_v4()));
    if let Err(e) = crate::platform::fs::atomic_write(&file, payload.to_string().as_bytes()) {
        log::warn!("queue_spawn: could not write {file:?}: {e}");
        eprintln!("error: could not write spawn request: {e}");
        return Err(1);
    }
    nudge_running_instance();
    log::info!("queue_spawn: queued '{intent}' as {file:?}");
    println!("queued: {summary}");
    println!("(running outside a Plexi pane — Plexi will pick this up within a second)");
    Ok(file)
}

/// Queue a spawn for a running host and wait for the host's launch result.
///
/// An outside-Plexi CLI has no command socket in its environment, but it can
/// still prove a host is servicing this channel and wake it through the notify
/// socket.  Giving that queued request a response file makes this path observe
/// the same typed launch error as an in-pane spawn instead of reporting a
/// misleading successful queue write.
pub(super) fn queue_spawn_and_wait(
    mut payload: serde_json::Value,
    intent: &str,
    summary: &str,
) -> Result<Option<String>, i32> {
    let response_file = crate::rpc::response_file("queued-spawn-response", "json");
    let mut receipt = queued_spawn::open_receipt(&response_file).map_err(|error| {
        log::warn!("queued spawn: {error}");
        eprintln!("error: {error}");
        1
    })?;
    let Some(fields) = payload.as_object_mut() else {
        log::error!("queue_spawn_and_wait: '{intent}' payload is not a JSON object");
        eprintln!("error: could not write spawn request: payload is not a JSON object");
        return Err(1);
    };
    fields.insert(
        "response_file".to_string(),
        serde_json::Value::String(response_file.clone()),
    );
    let queue_file = queue_spawn(payload, intent, summary)?;
    match queued_spawn::wait(
        &queue_file,
        &mut receipt,
        QUEUED_SPAWN_DEADLINE,
        PERSON_WAIT_BOUND,
    ) {
        queued_spawn::SpawnOutcome::Answered(reply) => Ok(Some(reply)),
        queued_spawn::SpawnOutcome::Pending => Ok(None),
        queued_spawn::SpawnOutcome::Cancelled(error)
        | queued_spawn::SpawnOutcome::Unanswered(error) => {
            log::warn!("queued spawn: {error}");
            eprintln!("error: {error}");
            Err(1)
        }
    }
}

/// Decode the definitive reply to an outside-pane queued spawn.
///
/// This is deliberately shared with the queue caller instead of treating a
/// queue-file write as success: the host may reject the plugin after it drains
/// the file (for example when the CPython bundle is unavailable). An error
/// carries its exit code: 2 for a host timeout, 1 otherwise.
pub(crate) fn queued_spawn_pane_id(content: &str) -> Result<u64, (String, i32)> {
    let content = match reply::HostReply::decode(Ok(content.to_owned())) {
        reply::HostReply::Payload(content) => content,
        reply::HostReply::Refused(refusal) => {
            return Err((refusal.coded_reason(), spawn_refusal_exit_code(&refusal)))
        }
        reply::HostReply::Transport(error) => return Err((error.to_string(), 1)),
    };
    serde_json::from_str::<serde_json::Value>(&content)
        .ok()
        .and_then(|reply| reply.get("pane_id").and_then(serde_json::Value::as_u64))
        .ok_or_else(|| (format!("spawn response carried no pane id: {content}"), 1))
}

/// A spawn the host ended at its own deadline (a held open nobody answered)
/// exits 2, like every wait verb; any other refusal exits 1.
pub(super) fn spawn_refusal_exit_code(refusal: &reply::Refusal) -> i32 {
    if refusal.timed_out {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod queued_spawn_tests {
    use super::queued_spawn_pane_id;

    #[test]
    fn queued_spawn_surfaces_host_launch_error() {
        assert_eq!(
            queued_spawn_pane_id(r#"{"error":"CPython WASM bundle unavailable"}"#),
            Err(("CPython WASM bundle unavailable".to_string(), 1))
        );
    }

    /// Stint 2034: a held open the host ended at its clock exits 2.
    #[test]
    fn a_held_open_that_timed_out_exits_two() {
        assert_eq!(
            queued_spawn_pane_id(
                r#"{"ok":false,"timeout":true,"error_code":"approval_timeout","error":"Did not open x: no answer in 2 minutes."}"#
            )
            .map_err(|(_, code)| code),
            Err(2)
        );
    }
}

pub(super) fn binary_in_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

// ── Public re-exports (preserve crate::cli::fn_name() call sites in main.rs) ──
pub use account::{account_login_cli, account_logout_cli, account_status_cli};
pub use agent::{
    agent_ask_cli, agent_create_cli, agent_done_cli, agent_flags_cli, agent_fleet_cli,
    agent_fleet_dismiss_cli, agent_history_cli, agent_hook_event_cli, agent_hook_install_cli,
    agent_hook_uninstall_cli, agent_list_cli, agent_new_chat_cli, agent_next_cli, agent_open_cli,
    agent_reopen_cli, agent_report_cli, agent_result_cli, agent_show_cli, agent_spawn_cli,
    agent_start_cli, agent_status_cli, agent_tool_cli, agent_wait_cli, AgentHarness,
};
pub use agents_api::{
    agent_team_dispatch, command_view_cancel_cli, command_view_cli, command_view_follow_cli,
    command_view_refused,
};
pub use ai::{ai_doctor_cli, ai_onboard_cli, ai_setup_cli};
pub use changes::{
    changes_accept_cli, changes_allow_cli, changes_preview_cli, changes_profile_cli,
    changes_propose_cli, changes_refresh_cli, changes_revert_cli,
};
pub use completions::{complete_open_cli, complete_run_cli, completions_cli};
pub use config_cli::{
    config_check, config_edit, config_get, config_list, config_reset, config_set,
};
pub(crate) use context_cli::ContextSpawnPlacement;
pub use context_cli::{
    context_current_cli, context_describe_cli, context_list_cli, context_new_cli, context_open_cli,
    context_push_cli, context_set_root_cli, context_sub_cli, context_zoom_cli,
    context_zoom_out_cli,
};
pub use demo::demo_cli;
pub use doctor::doctor_cli;
pub use events::{
    events_declare_cli, events_emit_cli, events_list_cli, events_mcp_config_cli,
    events_subscribe_cli, pane_lifecycle_follow_cli, pane_lifecycle_wait_cli, EmitArgs,
};
pub use host::{
    host_key_cli, host_log_cli, host_screenshot_cli, host_start_cli, host_status_cli, host_stop_cli,
};
pub use install::{
    install_cli, install_pack_cli, install_workspace_pack_cli, plexi_uninstall_cli, self_update_cli,
};
pub use ledger::ledger_summary_cli;
pub use list::{freeze_cli, parse_notify_choice};
pub use marketplace::{plugin_browse_cli, plugin_publish_cli, plugin_search_cli};
pub use notify::{dismiss_notify_cli, notify_cli, parse_notify_scope, NotifyCliArgs};
pub use open::{
    mcp_pane_title, open_cli, open_cli_by_name, open_mcp_by_name, pane_new_cli, parse_prefix,
    AgentBootRequest, OpenPrefix, PaneNewCliArgs,
};
pub(crate) use pane::PaneDragEndpoint;
pub use pane::{
    pane_capture_cli, pane_click_cli, pane_click_node_cli, pane_close_cli, pane_drag_cli,
    pane_drop_cli, pane_focus_cli, pane_heartbeat_cli, pane_info_cli, pane_key_cli,
    pane_layout_cli, pane_list_cli, pane_message_recv_cli, pane_message_send_cli,
    pane_result_read_cli, pane_self_cli, pane_send_cli, pane_set_title_cli, pane_slot_delete_cli,
    pane_slot_list_cli, pane_slot_read_cli, pane_slot_wait_cli, pane_slot_write_cli,
    current_pane_id, pane_state_cli, pane_status_cli, pane_tree_cli,
};
pub use permissions::permissions_cli;
pub use plugin::{
    assistant_permission_cli, assistant_send_cli, assistant_tool_cli, needs_you_api_cli,
    needs_you_cli, pane_action_cli, plugin_adopt, plugin_call_cli, plugin_info, plugin_init,
    plugin_inspect_cli, plugin_install_package, plugin_install_with_pin, plugin_list,
    plugin_package_cli, plugin_prune_cli, plugin_test_cli, plugin_tools_cli, plugin_uninstall,
    plugin_update_cli, view_list, view_render, InstallConfirm,
};
pub use plugin_check::plugin_check_cli;
pub use routine::{routine_add, routine_list, routine_remove, routine_run, routine_set_enabled};
#[cfg(test)]
pub(crate) use run::format_list_commands_for_root;
pub(crate) use run::{completed_steps_report, failed_step_report, prepare_step};
pub use run::{
    parse_step, run_command, run_list_commands, substitute_step_args, ParsedStep, StepRunReport,
};
#[cfg(test)]
pub use run::{run_command_for_root, run_command_for_root_from_pane};
pub use validate::validate_cli;
pub use workspace::{
    folder_secret_exec, folder_secret_grant, folder_secret_read, folder_secret_rm,
    folder_secret_set, workspace_clean_cli, workspace_init, workspace_secret_delete,
    workspace_secret_get, workspace_secret_list, workspace_secret_set,
};

#[cfg(test)]
mod resolve_user_commands_tests {
    use super::{ensure_commands_file, resolve_user_commands, UserCommandScope, COMMANDS_TEMPLATE};

    /// Build a workspace tempdir whose channel-scoped commands.toml holds `body`.
    fn workspace_with_commands(body: &str) -> (tempfile::TempDir, crate::config::TestChannelGuard) {
        let guard = crate::config::set_test_channel("test");
        let tmp = tempfile::tempdir().unwrap();
        let chan_dir = tmp.path().join(".plexi-test");
        std::fs::create_dir_all(&chan_dir).unwrap();
        std::fs::write(chan_dir.join("commands.toml"), body).unwrap();
        (tmp, guard)
    }

    #[test]
    fn workspace_commands_resolve_sorted_with_scope() {
        let (tmp, _g) = workspace_with_commands(
            r#"
[secrets]
required = ["GLOBAL_SECRET"]

[commands]
zeta = "echo z"
build = { run = "cargo build", description = "Build it", secrets = ["API_KEY"] }
"#,
        );
        let profile = tempfile::tempdir().unwrap();
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let cmds = resolve_user_commands(Some(tmp.path()));
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].name, "build");
        assert_eq!(cmds[0].description.as_deref(), Some("Build it"));
        assert_eq!(cmds[0].run.as_deref(), Some("cargo build"));
        assert_eq!(cmds[0].scope, UserCommandScope::Workspace);
        assert_eq!(cmds[0].secrets, vec!["GLOBAL_SECRET", "API_KEY"]);
        assert_eq!(cmds[1].name, "zeta");
        assert_eq!(cmds[1].secrets, vec!["GLOBAL_SECRET"]);
    }

    #[test]
    fn workspace_and_global_commands_merge_with_workspace_override() {
        // Done-When: global `foo` and workspace `bar` are both listed;
        // workspace `foo` overrides global `foo`.
        let (tmp, _g) = workspace_with_commands(
            r#"
[commands]
bar = { run = "echo ws-bar", description = "Workspace bar" }
foo = { run = "echo ws-foo", description = "Workspace foo override" }
"#,
        );
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(
            profile.path().join("commands.toml"),
            r#"
[commands]
foo = { run = "echo global-foo", description = "Global foo" }
global_cmd = "echo global-toml"
"#,
        )
        .unwrap();
        let scripts = profile.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        write_executable(&scripts.join("global-script"));
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());

        let cmds = resolve_user_commands(Some(tmp.path()));
        let names: Vec<(&str, UserCommandScope, Option<&str>)> = cmds
            .iter()
            .map(|c| (c.name.as_str(), c.scope, c.run.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("bar", UserCommandScope::Workspace, Some("echo ws-bar")),
                ("foo", UserCommandScope::Workspace, Some("echo ws-foo")),
                ("global-script", UserCommandScope::Global, None),
                (
                    "global_cmd",
                    UserCommandScope::Global,
                    Some("echo global-toml")
                ),
            ]
        );
    }

    #[test]
    fn ensure_commands_file_creates_template_when_missing() {
        let _g = crate::config::set_test_channel("test");
        let ws = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());

        let ws_path = ensure_commands_file(Some(ws.path()));
        assert_eq!(ws_path, ws.path().join(".plexi-test").join("commands.toml"));
        assert!(ws_path.is_file());
        assert_eq!(
            std::fs::read_to_string(&ws_path).unwrap(),
            COMMANDS_TEMPLATE
        );
        assert!(resolve_user_commands(Some(ws.path())).is_empty());

        let global_path = ensure_commands_file(None);
        assert_eq!(global_path, profile.path().join("commands.toml"));
        assert!(global_path.is_file());
        assert_eq!(
            std::fs::read_to_string(&global_path).unwrap(),
            COMMANDS_TEMPLATE
        );
    }

    #[test]
    fn hot_reload_rereads_file_each_call() {
        let (tmp, _g) = workspace_with_commands("[commands]\nfirst = \"echo 1\"\n");
        let profile = tempfile::tempdir().unwrap();
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let first = resolve_user_commands(Some(tmp.path()));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name, "first");

        std::fs::write(
            tmp.path().join(".plexi-test").join("commands.toml"),
            "[commands]\nfirst = \"echo 1\"\nsecond = \"echo 2\"\n",
        )
        .unwrap();
        let second = resolve_user_commands(Some(tmp.path()));
        assert_eq!(second.len(), 2);
        assert!(second.iter().any(|c| c.name == "second"));
    }

    #[test]
    fn global_scripts_when_no_commands_toml() {
        let _g = crate::config::set_test_channel("test");
        let tmp = tempfile::tempdir().unwrap(); // workspace root with no commands.toml
        let profile = tempfile::tempdir().unwrap();
        let scripts = profile.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        write_executable(&scripts.join("deploy"));
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());

        let cmds = resolve_user_commands(Some(tmp.path()));
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "deploy");
        assert_eq!(cmds[0].scope, UserCommandScope::Global);
        assert!(cmds[0].run.is_none());
    }

    #[test]
    fn unparseable_commands_toml_yields_no_commands() {
        // Present-but-broken commands.toml → empty, never silent global fallback.
        let (tmp, _g) = workspace_with_commands("this is = not valid toml [[[\n");
        let profile = tempfile::tempdir().unwrap();
        let scripts = profile.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        write_executable(&scripts.join("should-not-appear"));
        let _pg = crate::config::set_test_profile_dir(profile.path().to_path_buf());

        let cmds = resolve_user_commands(Some(tmp.path()));
        assert!(cmds.is_empty());
    }

    fn write_executable(path: &std::path::Path) {
        std::fs::write(path, "#!/bin/sh\necho hi\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }
}

#[cfg(test)]
mod spawn_gate_tests {
    use super::{channel_label_from, spawn_gate_error, spawn_socket_accepting};

    #[test]
    fn missing_socket_is_not_servicing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!spawn_socket_accepting(&tmp.path().join("notify.sock")));
    }

    #[test]
    fn bound_socket_is_servicing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notify.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(spawn_socket_accepting(&path));
    }

    #[test]
    fn gate_error_is_typed_and_names_channel_and_socket() {
        let msg = spawn_gate_error("alpha", std::path::Path::new("/tmp/x/notify.sock"));
        assert!(msg.contains("host not servicing pane spawns on channel alpha"));
        assert!(msg.contains("/tmp/x/notify.sock"));
        assert!(msg.contains("nothing was spawned"));
    }

    #[test]
    fn channel_label_derivation() {
        assert_eq!(channel_label_from(".plexi-alpha"), "alpha");
        assert_eq!(channel_label_from(".plexi-pr-2470"), "pr-2470");
        assert_eq!(channel_label_from(".plexi"), "default");
        assert_eq!(channel_label_from(""), "default");
    }
}

/// Run a host action and return its acknowledged result, including host errors.
pub fn host_action_cli(
    mut payload: serde_json::Value,
    identity: Option<(&str, Option<u64>, &str)>,
    mode: OutputMode,
) -> i32 {
    if let Some((field, explicit, env)) = identity {
        let id = explicit.or_else(|| std::env::var(env).ok()?.parse().ok());
        let Some(id) = id else {
            eprintln!("error: supply {field} explicitly outside a Plexi pane");
            return 1;
        };
        payload[field] = id.into();
    }
    match request(payload, "host-action", "host action", mode) {
        Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
            Ok(_) => {
                println!("{content}");
                0
            }
            Err(error) => {
                eprintln!("error: invalid host response: {error}");
                1
            }
        },
        Err(code) => code,
    }
}

#[cfg(test)]
mod parity_tests;

#[cfg(test)]
mod secret_socket_tests {
    use super::secret_socket_from;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_clean_stable_shell_finds_the_stable_host_and_routing_still_wins() {
        let home = Path::new("/home/someone");
        let fallback = secret_socket_from(None, None, || home.to_path_buf());
        assert_eq!(
            fallback,
            plexi_distribution::host_presence::endpoint_in(&home.join(".plexi"))
        );
        let routed = PathBuf::from("/elsewhere/notify.sock");
        assert_eq!(
            secret_socket_from(Some(routed.clone()), None, || unreachable!("routed")),
            routed
        );
    }
}
