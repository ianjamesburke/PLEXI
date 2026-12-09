//! Host agent runtime — Phase C of `docs/prm/agent-platform.md`
//! (`docs/prm/chess-agent-poc.md`).
//!
//! Agents are host-level permission actors (`ActorType::Agent`), defined by
//! files in the workspace:
//!
//! ```text
//! <workspace>/.plexi/agents/<id>/
//!   AGENT.md       — role prose, injected as the system prompt
//!   settings.toml  — identity, requested permissions, requested subscriptions
//! ```
//!
//! A workspace that still has definitions under `<workspace_channel_dir>/agents/`
//! is migrated once into `.plexi/agents/` on load. The copy does not grant
//! anything; host grant records stay the only authority.
//!
//! `settings.toml` *requests* behavior; only broker grant records (and the
//! agent's own posture for actor-tier allow/ask/deny) decide what the agent
//! may actually do:
//!
//! - **Event subscriptions** always require a persisted user `Allow` grant on
//!   `plugin_event_stream:<plugin_id>::<event>`. A denied/ungranted subscription
//!   means the agent never sees the events.
//! - **App tools** are gated per turn on `plugin_connector:plugin.<tool_name>`.
//!   The agent's `[permissions]` posture participates at the actor tiers, so
//!   read-only tools in `allow = [...]` work without a user grant, while
//!   `ask = [...]` tools need an explicit user grant record. Non-allowed
//!   tools are removed from the turn's tool snapshot — the model can comment
//!   but cannot call them.
//!
//! Turns run on worker threads (the LLM broker blocks on network); outcomes
//! land in the agent's transcript, which is the host-visible record of what
//! the agent said — the Phase D Assistant UI consumes this seam.

pub mod fleet;
pub mod memory;
pub mod runs;
pub(crate) mod source;
pub(crate) mod team;

#[cfg(test)]
use crate::broker::gate::TestGrantSeed;
use crate::broker::{
    ActorScope, ActorType, Decision, GrantDuration, PermissionPosture,
    PermissionRequest, TargetType,
};
use crate::host::plugin_timeline::{EventDelivery, PluginTimeline};
use crate::plexi_ai::broker::{AiBroker, AiBrokerRequest, ReasoningEffort};
use crate::plexi_ai::tool_dispatch::ToolDispatcher;
use plexi_protocol::{parse_enum, AiMessage, PayloadMode, TriggerMode};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

/// The built-in `default` agent's template, embedded at compile time.
///
/// Every other agent reads its prose from a persona file in its own directory;
/// the built-in one has no directory, so its definition ships beside this
/// module and is seeded into `<workspace>/.plexi/agents/default/` on first use
/// (`ensure_workspace_default_agent`) so the user owns and can edit the file.
/// The registry's built-in and the seeded copy parse the same template, so they
/// cannot drift.
pub const DEFAULT_AGENT_SETTINGS: &str = include_str!("default/settings.toml");
pub const DEFAULT_AGENT_PERSONA: &str = include_str!("default/persona.md");

/// The exact bytes of every `default` settings.toml a past Plexi seeded that
/// no longer loads. `persona.md` has never changed. Add the old bytes here
/// whenever a template change makes the previous seed fail to load.
const RETIRED_DEFAULT_AGENT_SETTINGS: [&str; 1] = [
    // Seeded from stint 1035 until #3549 removed `default_tier`.
    include_str!("default/settings.pre-2124.toml"),
];

/// The built-in `plugin-builder` agent's template. Never seeded: it stays the
/// compiled-in definition until a definition of the same id replaces it whole.
const PLUGIN_BUILDER_AGENT_SETTINGS: &str = include_str!("plugin-builder/settings.toml");
pub const PLUGIN_BUILDER_AGENT_PERSONA: &str = include_str!("plugin-builder/persona.md");

/// Every built-in agent's (settings, persona) template.
const BUILTIN_AGENT_TEMPLATES: [(&str, &str); 2] = [
    (DEFAULT_AGENT_SETTINGS, DEFAULT_AGENT_PERSONA),
    (PLUGIN_BUILDER_AGENT_SETTINGS, PLUGIN_BUILDER_AGENT_PERSONA),
];

/// Parse the embedded built-in agents. One is missing only if its compiled-in
/// template is invalid, which `every_builtin_agent_template_parses` keeps from
/// shipping.
fn builtin_agents() -> Vec<AgentDefinition> {
    BUILTIN_AGENT_TEMPLATES
        .iter()
        .filter_map(|(settings, persona)| {
            AgentDefinition::parse_from(persona, settings, AgentSource::BuiltIn, None)
                .inspect_err(|error| {
                    log::error!(
                        "assistant: embedded agent template is invalid: {error}; template:\n{settings}"
                    )
                })
                .ok()
        })
        .collect()
}

// ── Agent definition ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentSource {
    BuiltIn,
    User,
    Workspace,
}

impl AgentSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltIn => "built-in",
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }
}

/// One requested event subscription from `[[subscriptions]]` in
/// `settings.toml`. A request, not a grant — `AgentHost::attach` only
/// subscribes streams the broker allows.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSubscriptionRequest {
    pub app: String,
    pub events: Vec<String>,
    pub payload: PayloadMode,
    pub trigger: TriggerMode,
    /// What the future grant sheet should preselect (`allow` | `ask`).
    /// Informational — subscriptions always need a persisted user grant.
    pub default: Decision,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentHarnessConfig {
    pub cli: String,
    pub model: Option<String>,
    pub fallback: Option<String>,
    pub ephemeral: bool,
    pub result_schema: Option<serde_json::Value>,
    pub extensions: Vec<String>,
    pub flags: Vec<String>,
}

/// A loaded agent: `AGENT.md` prose + parsed `settings.toml`.
#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub id: String,
    pub display_name: String,
    /// The `[agents.<name>]` config entry this agent runs on (`[agent] agent`).
    /// `None` runs on `default`. Resolved against config at each turn.
    pub agent: Option<String>,
    /// `AGENT.md` contents — the system prompt.
    pub prompt: String,
    /// `[permissions]` posture — actor-tier allow/ask/deny lists.
    pub posture: PermissionPosture,
    pub subscriptions: Vec<AgentSubscriptionRequest>,
    pub source: AgentSource,
    pub path: Option<PathBuf>,
    pub description: String,
    pub effort: Option<ReasoningEffort>,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    pub hooks: Vec<String>,
    /// Default ledger client for this agent's runs. A per-run override wins.
    pub client: Option<String>,
    /// Default ledger kind. `None` means the run's own kind, or `output`.
    pub kind: Option<crate::plexi_ai::ledger::RunKind>,
    /// Optional `[harness]` configuration for CLI worker agents (`plexi agent spawn`).
    pub harness: Option<AgentHarnessConfig>,
    pub can_call: Vec<String>,
    pub can_handoff: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct SettingsToml {
    #[serde(default)]
    can_call: Vec<String>,
    #[serde(default)]
    can_handoff: Vec<String>,
    agent: AgentTable,
    #[serde(default)]
    harness: Option<HarnessTable>,
    #[serde(default)]
    permissions: Option<toml::Value>,
    #[serde(default)]
    subscriptions: Vec<SubscriptionTable>,
    /// Retired tier routes; only read to refuse them by name.
    #[serde(default)]
    models: Option<toml::Value>,
    #[serde(default)]
    tools: NameList,
    #[serde(default)]
    skills: NameList,
    #[serde(default)]
    hooks: NameList,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HarnessTable {
    #[serde(default)]
    can_call: Option<Vec<String>>,
    #[serde(default)]
    can_handoff: Option<Vec<String>>,
    cli: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    fallback: Option<String>,
    #[serde(default)]
    ephemeral: Option<bool>,
    #[serde(default)]
    result_schema: Option<serde_json::Value>,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default, alias = "args")]
    flags: Vec<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct NameList {
    #[serde(default)]
    enabled: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct AgentTable {
    id: String,
    display_name: String,
    #[serde(default)]
    agent: Option<String>,
    /// Retired; only read to refuse it by name.
    #[serde(default)]
    default_tier: Option<toml::Value>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct SubscriptionTable {
    // Permanent settings.toml spelling; agents keep their existing subscriptions.
    app: String,
    events: Vec<String>,
    payload: String,
    trigger: String,
    default: String,
}

/// `script` is a one-shot `/bin/sh -c` harness: allowed only as the explicit
/// `cli` type, never as a `fallback` that a missing agent binary could fall into.
fn parse_harness_cli_name(field: &str, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let script_ok = field == "cli" && trimmed == "script";
    if matches!(trimmed, "pi" | "claude" | "codex" | "agy") || script_ok {
        Ok(trimmed.to_string())
    } else if field == "cli" {
        Err(format!(
            "settings.toml: [harness] invalid {field} '{raw}' (expected one of: pi, claude, codex, agy, script)"
        ))
    } else {
        Err(format!(
            "settings.toml: [harness] invalid {field} '{raw}' (expected one of: pi, claude, codex, agy)"
        ))
    }
}

/// The canonical spelling used by definitions, lookup and saved memory identities.
pub(crate) fn validate_agent_id(id: &str) -> Result<(), String> {
    if id.starts_with("pane:") {
        return Err(format!("invalid agent name '{id}': reserved pane: prefix. Please rename the agent."));
    }
    if !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || id.len() > 64
        || id.ends_with('-')
        || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "invalid agent name '{id}': use 1–64 lowercase ASCII letters, digits or hyphens, starting with a letter and ending with a letter or digit"
        ));
    }
    Ok(())
}

impl AgentDefinition {
    /// Parse an agent from raw `AGENT.md` + `settings.toml` contents.
    /// Required fields fail fast with errors naming the field; nothing is
    /// silently defaulted.
    #[cfg(test)]
    pub fn parse(prompt: &str, settings_toml: &str) -> Result<Self, String> {
        Self::parse_from(prompt, settings_toml, AgentSource::Workspace, None)
    }

    fn parse_from(
        prompt: &str,
        settings_toml: &str,
        source: AgentSource,
        path: Option<PathBuf>,
    ) -> Result<Self, String> {
        if prompt.trim().is_empty() {
            return Err("AGENT.md must be non-empty — it is the agent's system prompt".to_string());
        }
        let settings: SettingsToml =
            toml::from_str(settings_toml).map_err(|e| format!("invalid settings.toml: {e}"))?;
        let directory = path.as_deref().unwrap_or_else(|| Path::new(""));
        validate_agent_id(&settings.agent.id).map_err(|error| {
            format!("{}: [agent] id: {error}", directory.join("settings.toml").display())
        })?;
        if settings.agent.display_name.trim().is_empty() {
            return Err("settings.toml: [agent] display_name must be non-empty".to_string());
        }
        let has_harness = settings.harness.is_some();
        if settings.agent.default_tier.is_some() {
            return Err(retired_route_error(
                "[agent] default_tier",
                "Replace the default_tier line with",
            ));
        }
        if settings.models.is_some() {
            return Err(retired_route_error(
                "[models]",
                "Delete the [models] tables and add under [agent]",
            ));
        }
        let agent_entry = match settings.agent.agent.as_deref().map(str::trim) {
            Some("") => {
                return Err(
                    "settings.toml: [agent] agent must be a non-empty entry name".to_string(),
                )
            }
            other => other.map(str::to_string),
        };
        let posture = if settings.permissions.is_some() || !has_harness {
            PermissionPosture::from_toml_str(settings_toml)
                .map_err(|e| format!("settings.toml: {e}"))?
        } else {
            PermissionPosture {
                default_posture: Decision::Ask,
                allow: Vec::new(),
                ask: Vec::new(),
                deny: Vec::new(),
            }
        };
        let can_call = settings
            .harness
            .as_ref()
            .and_then(|h| h.can_call.clone())
            .unwrap_or(settings.can_call);
        let can_handoff = settings
            .harness
            .as_ref()
            .and_then(|h| h.can_handoff.clone())
            .unwrap_or(settings.can_handoff);
        for (field, roles) in [("can_call", &can_call), ("can_handoff", &can_handoff)] {
            for role in roles {
                validate_agent_id(role)
                    .map_err(|error| format!("settings.toml: {field}: {error}"))?;
            }
        }
        let harness = match settings.harness {
            None => None,
            Some(h) => {
                let cli = parse_harness_cli_name("cli", &h.cli)?;
                let fallback = h
                    .fallback
                    .as_deref()
                    .map(|fb| parse_harness_cli_name("fallback", fb))
                    .transpose()?;
                let model = h
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let result_schema = match &h.result_schema {
                    None => None,
                    Some(serde_json::Value::String(spec)) => Some(
                        crate::host::pane_result::parse_schema_spec(spec, path.as_deref())
                            .map_err(|e| format!("settings.toml: [harness] result_schema: {e}"))?,
                    ),
                    Some(raw @ serde_json::Value::Object(_)) => Some(
                        crate::host::pane_result::normalize_schema_value(raw, path.as_deref())
                            .map_err(|e| format!("settings.toml: [harness] result_schema: {e}"))?,
                    ),
                    Some(_) => {
                        return Err(
                            "settings.toml: [harness] result_schema must be a JSON Schema table/object or a path/JSON string"
                                .to_string(),
                        )
                    }
                };
                let mut extensions = Vec::with_capacity(h.extensions.len());
                for (i, ext) in h.extensions.iter().enumerate() {
                    let trimmed = ext.trim();
                    if trimmed.is_empty() {
                        return Err(format!(
                            "settings.toml: [harness] extensions[{i}] must be non-empty"
                        ));
                    }
                    extensions.push(trimmed.to_string());
                }
                let mut flags = Vec::with_capacity(h.flags.len());
                for (i, flag) in h.flags.iter().enumerate() {
                    let trimmed = flag.trim();
                    if trimmed.is_empty() {
                        return Err(format!(
                            "settings.toml: [harness] flags[{i}] must be non-empty"
                        ));
                    }
                    flags.push(flag.clone());
                }
                if let Some(adapter) = crate::cli::agent::harness_adapter(&cli) {
                    crate::cli::agent::validate_custom_harness_flags(
                        adapter,
                        &flags,
                        model.as_deref(),
                    )
                    .map_err(|e| format!("settings.toml: [harness] {e}"))?;
                }
                if let Some(ref fb) = fallback {
                    if let Some(fb_adapter) = crate::cli::agent::harness_adapter(fb) {
                        crate::cli::agent::validate_custom_harness_flags(
                            fb_adapter,
                            &flags,
                            model.as_deref(),
                        )
                        .map_err(|e| format!("settings.toml: [harness] fallback '{fb}': {e}"))?;
                    }
                }
                Some(AgentHarnessConfig {
                    cli,
                    model,
                    fallback,
                    ephemeral: h.ephemeral.unwrap_or(false),
                    result_schema,
                    extensions,
                    flags,
                })
            }
        };
        let effort = settings
            .agent
            .effort
            .as_deref()
            .map(ReasoningEffort::parse)
            .transpose()
            .map_err(|e| format!("settings.toml: [agent] {e}"))?;
        let client = settings
            .agent
            .client
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let kind = settings
            .agent
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(crate::plexi_ai::ledger::RunKind::parse)
            .transpose()
            .map_err(|e| format!("settings.toml: [agent] {e}"))?;
        let mut subscriptions = Vec::with_capacity(settings.subscriptions.len());
        for (i, sub) in settings.subscriptions.iter().enumerate() {
            let ctx = |e: String| format!("settings.toml: [[subscriptions]] #{}: {e}", i + 1);
            if sub.app.trim().is_empty() {
                return Err(ctx("'app' must be non-empty".to_string()));
            }
            if sub.events.is_empty() {
                return Err(ctx("'events' must be non-empty".to_string()));
            }
            subscriptions.push(AgentSubscriptionRequest {
                app: sub.app.clone(),
                events: sub.events.clone(),
                payload: parse_enum::<PayloadMode>("payload", &sub.payload).map_err(ctx)?,
                trigger: parse_enum::<TriggerMode>("trigger", &sub.trigger).map_err(ctx)?,
                default: parse_enum::<Decision>("default", &sub.default).map_err(ctx)?,
            });
        }
        Ok(Self {
            id: settings.agent.id,
            display_name: settings.agent.display_name,
            agent: agent_entry,
            prompt: prompt.to_string(),
            posture,
            subscriptions,
            source,
            path,
            description: settings.agent.description,
            effort,
            tools: settings.tools.enabled,
            skills: settings.skills.enabled,
            hooks: settings.hooks.enabled,
            client,
            kind,
            harness,
            can_call,
            can_handoff,
        })
    }

    /// Load one agent directory (persona file + `settings.toml`) as belonging to
    /// `source` — the tier it was discovered in, which the caller knows and the
    /// files themselves do not record.
    pub fn load_dir(dir: &Path, source: AgentSource) -> Result<Self, String> {
        let prompt_path = agent_persona_path(dir).ok_or_else(|| {
            format!(
                "{} has no persona file — expected AGENT.md or persona.md (it is the agent's system prompt)",
                dir.display()
            )
        })?;
        let settings_path = dir.join("settings.toml");
        let prompt = std::fs::read_to_string(&prompt_path)
            .map_err(|e| format!("failed to read {}: {e}", prompt_path.display()))?;
        let settings = std::fs::read_to_string(&settings_path)
            .map_err(|e| format!("failed to read {}: {e}", settings_path.display()))?;
        Self::parse_from(&prompt, &settings, source, Some(dir.to_path_buf()))
    }
}

/// Why a removed tier key no longer loads, with the paste-ready `[agent]` line
/// and the `[agents.default]` config entry it names. The file is never rewritten.
fn retired_route_error(key: &str, action: &str) -> String {
    let entry = crate::config::DEFAULT_AGENT_ENTRY;
    format!(
        "settings.toml: {key} was removed; set `agent = \"<name>\"` to an [agents.<name>] config entry, or omit it for `default`. {action}:\nagent = \"{entry}\"\nIf {} has no [agents.{entry}] entry, add this to it:\n{}",
        crate::config::config_path().display(),
        crate::config::agent_snippet(entry)
    )
}

/// Local discovery projection. An empty interface list advertises no A2A server.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    name: String,
    description: String,
    skills: Vec<AgentCardSkill>,
    capabilities: serde_json::Value,
    supported_interfaces: Vec<serde_json::Value>,
    version: String,
    default_input_modes: Vec<String>,
    default_output_modes: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
struct AgentCardSkill {
    id: String,
    name: String,
    description: String,
    tags: Vec<String>,
}

impl AgentCard {
    pub fn from_definition(definition: &AgentDefinition) -> Self {
        Self {
            name: definition.id.clone(),
            description: definition.description.clone(),
            skills: definition
                .skills
                .iter()
                .map(|name| AgentCardSkill {
                    id: name.clone(),
                    name: name.clone(),
                    description: name.clone(),
                    tags: Vec::new(),
                })
                .collect(),
            capabilities: serde_json::json!({}),
            supported_interfaces: Vec::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            default_input_modes: vec!["text/plain".to_string()],
            default_output_modes: vec!["text/plain".to_string()],
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRegistry {
    active: BTreeMap<String, AgentDefinition>,
    shadowed: BTreeMap<String, Vec<AgentDefinition>>,
    failed: Vec<UnrecognisedAgentDir>,
}

impl AgentRegistry {
    pub fn load(profile_dir: &Path, workspace_root: &Path) -> Self {
        Self::load_with_optional_workspace(profile_dir, Some(workspace_root))
    }

    pub fn load_with_optional_workspace(profile_dir: &Path, workspace_root: Option<&Path>) -> Self {
        let builtin = builtin_agents();
        let user_dir = profile_dir.join("agents");
        let (user_agents, mut failed) = load_agents_dir(&user_dir, AgentSource::User);
        let (workspace_agents, workspace_failed) = workspace_root
            .map(load_workspace_agent_definitions)
            .unwrap_or_default();
        failed.extend(workspace_failed);
        log::info!(
            "assistant: agent registry sources built-in={} user={} workspace={}",
            builtin.len(),
            user_agents.len(),
            workspace_agents.len()
        );
        let mut definitions = builtin;
        definitions.extend(user_agents);
        definitions.extend(workspace_agents);
        let mut active = BTreeMap::new();
        let mut shadowed: BTreeMap<String, Vec<AgentDefinition>> = BTreeMap::new();
        for definition in definitions {
            if let Some(replaced) = active.insert(definition.id.clone(), definition) {
                shadowed
                    .entry(replaced.id.clone())
                    .or_default()
                    .push(replaced);
            }
        }
        let resolved_builtin: Vec<&str> = active
            .values()
            .filter(|definition: &&AgentDefinition| definition.source == AgentSource::BuiltIn)
            .map(|definition| definition.id.as_str())
            .collect();
        log::info!(
            "assistant: agent registry loaded {} active (built-in: {}), {} shadowed",
            active.len(),
            resolved_builtin.join(", "),
            shadowed.values().map(Vec::len).sum::<usize>()
        );
        Self {
            active,
            shadowed,
            failed,
        }
    }

    pub fn active(&self, id: &str) -> Option<&AgentDefinition> {
        self.active.get(id)
    }

    pub fn agents(&self) -> impl Iterator<Item = &AgentDefinition> {
        self.active.values()
    }
    pub fn shadowed(&self, id: &str) -> &[AgentDefinition] {
        self.shadowed.get(id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Definitions that did not load, user tier first, each with the reason.
    pub fn load_failures(&self) -> &[UnrecognisedAgentDir] {
        &self.failed
    }
}

/// An agent directory's persona file: `AGENT.md` (every agent written so far),
/// else `persona.md` (what the built-in default's template seeds).
fn agent_persona_path(dir: &Path) -> Option<PathBuf> {
    let agent_md = dir.join("AGENT.md");
    if agent_md.is_file() {
        return Some(agent_md);
    }
    let persona_md = dir.join("persona.md");
    persona_md.is_file().then_some(persona_md)
}

/// Write the built-in `default` into `<workspace>/.plexi/agents/default/` on
/// first use, as a definition the user owns, versions, and can edit.
///
/// A directory that already exists is left exactly as it is — a user's own
/// `default` always wins over the template. Partial-write cleanup only ever
/// removes the directory this call created.
pub fn ensure_workspace_default_agent(workspace_root: &Path) -> Result<PathBuf, String> {
    let parent = workspace_agents_dir(workspace_root);
    let dir = parent.join("default");
    if dir.exists() {
        return Ok(dir);
    }
    std::fs::create_dir_all(&parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    if let Err(error) = std::fs::create_dir(&dir) {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            // Another first use won the race; that definition is the user's now.
            return Ok(dir);
        }
        return Err(format!("create {}: {error}", dir.display()));
    }
    for (name, contents) in [
        ("settings.toml", DEFAULT_AGENT_SETTINGS),
        ("persona.md", DEFAULT_AGENT_PERSONA),
    ] {
        let path = dir.join(name);
        if let Err(error) = std::fs::write(&path, contents) {
            if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
                log::error!(
                    "agent definitions: failed to remove partial default agent {}: {cleanup}",
                    dir.display()
                );
            }
            return Err(format!("write {}: {error}", path.display()));
        }
    }
    log::info!(
        "agent definitions: seeded the workspace default agent at {}",
        dir.display()
    );
    Ok(dir)
}

/// Replace a workspace `default` that is byte-identical to a seed a past Plexi
/// wrote and can no longer load with the current seed. That file is Plexi's,
/// not the person's; a definition with any byte changed, or with an `AGENT.md`,
/// is theirs and is never touched.
fn replace_retired_default_seed(workspace_root: &Path) {
    let dir = workspace_agents_dir(workspace_root).join("default");
    let settings = dir.join("settings.toml");
    let bytes = match std::fs::read(&settings) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            log::error!("agent definitions: read {}: {error}", settings.display());
            return;
        }
    };
    if !RETIRED_DEFAULT_AGENT_SETTINGS
        .iter()
        .any(|seed| seed.as_bytes() == bytes)
    {
        return;
    }
    let persona = dir.join("persona.md");
    let persona_is_seed = agent_persona_path(&dir).as_deref() == Some(persona.as_path())
        && std::fs::read(&persona).is_ok_and(|p| p == DEFAULT_AGENT_PERSONA.as_bytes());
    if !persona_is_seed {
        return;
    }
    match crate::platform::fs::atomic_write(&settings, DEFAULT_AGENT_SETTINGS.as_bytes()) {
        Ok(()) => log::info!(
            "agent definitions: replaced Plexi's unmodified retired default seed at {} with the current seed",
            settings.display()
        ),
        Err(error) => log::error!(
            "agent definitions: could not replace the retired default seed: {error}"
        ),
    }
}

/// `<workspace>/.plexi/agents` — the only workspace agent-definition tier.
/// Channel profiles stay out of this path; skills already use the same
/// neutral `.plexi` root.
pub fn workspace_agents_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".plexi").join("agents")
}

/// Channel-scoped directory that held workspace agent definitions before they
/// moved to `.plexi/agents`. `None` when that path is already the canonical
/// directory (a `.plexi` channel).
pub fn legacy_workspace_agents_dir(workspace_root: &Path) -> Option<PathBuf> {
    let legacy = workspace_root
        .join(crate::config::workspace_channel_dir())
        .join("agents");
    if legacy == workspace_agents_dir(workspace_root) {
        None
    } else {
        Some(legacy)
    }
}

/// Read workspace definitions, migrating a legacy channel directory first,
/// with the definitions that failed to load.
pub fn load_workspace_agent_definitions(
    workspace_root: &Path,
) -> (Vec<AgentDefinition>, Vec<UnrecognisedAgentDir>) {
    migrate_legacy_workspace_agents(workspace_root);
    replace_retired_default_seed(workspace_root);
    load_agents_dir(
        &workspace_agents_dir(workspace_root),
        AgentSource::Workspace,
    )
}

/// Copy legacy workspace agent definitions into `.plexi/agents`, then remove
/// the old directory. A second call is a no-op. A definition that already
/// exists with different bytes is left in place and marked, never overwritten
/// and never given a new id. `grants.toml` is not copied: the file cannot
/// authorize anything.
pub fn migrate_legacy_workspace_agents(workspace_root: &Path) {
    let Some(legacy) = legacy_workspace_agents_dir(workspace_root) else {
        return;
    };
    if !legacy.is_dir() {
        return;
    }
    // Palette workers and host lookups can discover the same legacy tree
    // concurrently. Serialize the copy and cleanup inside this process.
    static MIGRATION_LOCK: Mutex<()> = Mutex::new(());
    let _migration = MIGRATION_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if !legacy.is_dir() {
        return;
    }
    let canonical = workspace_agents_dir(workspace_root);
    let entries = match std::fs::read_dir(&legacy) {
        Ok(entries) => entries,
        Err(error) => {
            log::error!(
                "agent definitions: failed to read legacy directory {}: {error}",
                legacy.display()
            );
            return;
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path.is_dir() && agent_persona_path(&path).is_some() {
                    if let Some(name) = entry.file_name().to_str() {
                        names.push(name.to_string());
                    }
                }
            }
            Err(error) => log::error!(
                "agent definitions: failed to read legacy entry in {}: {error}",
                legacy.display()
            ),
        }
    }
    names.sort();
    if names.is_empty() {
        log::info!(
            "agent definitions: legacy directory {} has no agent definitions",
            legacy.display()
        );
        return;
    }
    if let Err(error) = std::fs::create_dir_all(&canonical) {
        log::error!(
            "agent definitions: failed to create {}: {error}",
            canonical.display()
        );
        return;
    }
    for name in names {
        let src = legacy.join(&name);
        let dest = canonical.join(&name);
        let kept = src.join(".plexi-migration-kept");
        if kept.is_file() {
            log::info!(
                "agent definitions: collision for '{name}' already recorded; legacy left at {}",
                src.display()
            );
            continue;
        }
        if dest.exists() {
            if definition_files_match(&src, &dest) {
                match std::fs::remove_dir_all(&src) {
                    Ok(()) => log::info!(
                        "agent definitions: '{name}' already at {}; removed legacy {}",
                        dest.display(),
                        src.display()
                    ),
                    Err(error) => log::error!(
                        "agent definitions: '{name}' already migrated but legacy {} could not be removed: {error}",
                        src.display()
                    ),
                }
            } else {
                log::info!(
                    "agent definitions: collision migrating '{name}' — {} differs from {}; legacy kept",
                    dest.display(),
                    src.display()
                );
                if let Err(error) = std::fs::write(&kept, "divergent definition; not overwritten\n")
                {
                    log::error!(
                        "agent definitions: failed to mark legacy {} kept: {error}",
                        src.display()
                    );
                }
            }
            continue;
        }
        if let Err(error) = copy_tree_skipping_grants(&src, &dest) {
            log::error!(
                "agent definitions: failed to copy '{name}' from {} to {}: {error}",
                src.display(),
                dest.display()
            );
            if dest.exists() {
                if let Err(cleanup) = std::fs::remove_dir_all(&dest) {
                    log::error!(
                        "agent definitions: failed to remove partial copy {}: {cleanup}",
                        dest.display()
                    );
                }
            }
            continue;
        }
        append_migration_receipt(&canonical, &name);
        match std::fs::remove_dir_all(&src) {
            Ok(()) => log::info!(
                "agent definitions: migrated '{name}' from {} to {}",
                src.display(),
                dest.display()
            ),
            Err(error) => log::error!(
                "agent definitions: copied '{name}' to {} but failed to remove legacy {}: {error}",
                dest.display(),
                src.display()
            ),
        }
    }
}

fn definition_files_match(left: &Path, right: &Path) -> bool {
    for name in ["AGENT.md", "persona.md", "settings.toml"] {
        let a = left.join(name);
        let b = right.join(name);
        match (std::fs::read(&a), std::fs::read(&b)) {
            (Ok(left_bytes), Ok(right_bytes)) => {
                if left_bytes != right_bytes {
                    return false;
                }
            }
            (Err(left_error), Err(right_error))
                if left_error.kind() == std::io::ErrorKind::NotFound
                    && right_error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    true
}

fn copy_tree_skipping_grants(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|error| format!("create {}: {error}", dest.display()))?;
    let entries =
        std::fs::read_dir(src).map_err(|error| format!("read {}: {error}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read entry in {}: {error}", src.display()))?;
        let name = entry.file_name();
        if name == "grants.toml" || name == ".plexi-migration-kept" {
            log::info!(
                "agent definitions: not copying {} from {} — a definition file grants nothing",
                name.to_string_lossy(),
                src.display()
            );
            continue;
        }
        let from = entry.path();
        let to = dest.join(&name);
        if from.is_dir() {
            copy_tree_skipping_grants(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to)
                .map_err(|error| format!("copy {} to {}: {error}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn append_migration_receipt(canonical: &Path, name: &str) {
    let path = canonical.join(".migration-receipt");
    let prior = std::fs::read_to_string(&path).unwrap_or_default();
    let line = format!("migrated {name}\n");
    if prior
        .lines()
        .any(|existing| existing == format!("migrated {name}"))
    {
        return;
    }
    let mut next = prior;
    next.push_str(&line);
    if let Err(error) = std::fs::write(&path, next) {
        log::error!(
            "agent definitions: failed to write migration receipt {}: {error}",
            path.display()
        );
    }
}

/// Every agent directory under `dir`, in sorted path order, and the ones that
/// failed to load. A missing dir means no agents (not an error); a broken agent
/// dir is skipped so one bad agent cannot take down the rest, and returned with
/// its reason so callers can show it.
pub fn load_agents_dir(
    dir: &Path,
    source: AgentSource,
) -> (Vec<AgentDefinition>, Vec<UnrecognisedAgentDir>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new())
        }
        Err(error) => {
            log::error!(
                "assistant: failed to read {} agent directory {}: {error}",
                source.label(),
                dir.display()
            );
            return (Vec::new(), Vec::new());
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                // Agent dirs without settings.toml are pane agents (`plexi
                // agent add` installs AGENT.md + memory/ + logs/), not runtime
                // agents — say so rather than treating a legitimate layout as
                // an error.
                if !path.join("settings.toml").is_file() {
                    log::info!(
                        "assistant: {} has no settings.toml — not a runtime agent, skipping",
                        path.display()
                    );
                    continue;
                }
                paths.push(path);
            }
            Err(error) => log::error!(
                "assistant: failed to read entry in {} agent directory {}: {error}",
                source.label(),
                dir.display()
            ),
        }
    }
    paths.sort();
    let mut definitions = Vec::new();
    let mut failed = Vec::new();
    for path in paths {
        match AgentDefinition::load_dir(&path, source) {
            Ok(definition) => {
                log::info!(
                    "assistant: loaded {} agent '{}' ({}) from {}",
                    source.label(),
                    definition.id,
                    definition.display_name,
                    path.display()
                );
                definitions.push(definition);
            }
            Err(error) => {
                log::error!(
                    "assistant: agent registry skipped {} definition {}: {error}",
                    source.label(),
                    path.display()
                );
                failed.push(UnrecognisedAgentDir {
                    path,
                    issue: AgentDirIssue::InvalidDefinition { error },
                });
            }
        }
    }
    (definitions, failed)
}

// ── Agent directory scan ─────────────────────────────────────────────────────

/// Why a scanned agent directory will not be presented as a live agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentDirIssue {
    /// The card sits under the pre-rename filename. `head.json` was renamed to
    /// `agent.json` in code but never migrated on disk, so a legacy authority record was
    /// unreachable and looked exactly like a missing agent.
    LegacyAuthorityFilename {
        found: &'static str,
        expected: &'static str,
        migrated: bool,
    },
    /// The directory lacks a file an agent definition requires.
    MissingRequiredFile { missing: &'static str },
    /// The files are there but the definition does not load; `error` names
    /// the problem and, where there is one, the paste-ready fix.
    InvalidDefinition { error: String },
}

impl AgentDirIssue {
    /// One line naming the file that is missing or legacy.
    pub fn describe(&self) -> String {
        match self {
            Self::LegacyAuthorityFilename {
                found,
                expected,
                migrated,
            } => {
                if *migrated {
                    format!("legacy {found} - migrated to {expected}")
                } else {
                    format!("legacy {found} - could not be migrated to {expected}")
                }
            }
            Self::MissingRequiredFile { missing } => format!("missing {missing}"),
            Self::InvalidDefinition { error } => error.clone(),
        }
    }
}

/// One scanned directory the loader will not present as an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrecognisedAgentDir {
    pub path: PathBuf,
    pub issue: AgentDirIssue,
}

/// The authority file for a directory, renaming a legacy `head.json` in place.
///
/// The rename *is* the migration: reading `head.json` under its old name would
/// keep the old name alive forever, and skipping it is what made a real agent
/// invisible. A failed rename returns `None` so the caller reports it.
pub(crate) fn authority_file_migrating_legacy(dir: &Path) -> Option<PathBuf> {
    let canonical = dir.join("agent.json");
    if canonical.is_file() {
        return Some(canonical);
    }
    let legacy = dir.join("head.json");
    if !legacy.is_file() {
        return None;
    }
    match std::fs::rename(&legacy, &canonical) {
        Ok(()) => {
            log::info!(
                "agents: migrated legacy authority record {} to {}",
                legacy.display(),
                canonical.display()
            );
            Some(canonical)
        }
        Err(error) => {
            log::error!(
                "agents: could not migrate legacy authority record {} to {}: {error}",
                legacy.display(),
                canonical.display()
            );
            None
        }
    }
}

/// Classify one directory: `None` when it is a usable agent, `Some(issue)`
/// when it is not. Migrates a legacy authority record filename on the way.
fn classify_agent_dir(dir: &Path) -> Option<AgentDirIssue> {
    if dir.join("agent.json").is_file() {
        return None;
    }
    if dir.join("head.json").is_file() {
        let migrated = authority_file_migrating_legacy(dir).is_some();
        return Some(AgentDirIssue::LegacyAuthorityFilename {
            found: "head.json",
            expected: "agent.json",
            migrated,
        });
    }
    let has_persona = agent_persona_path(dir).is_some();
    if has_persona && dir.join("settings.toml").is_file() {
        return None;
    }
    let missing = if has_persona {
        "settings.toml"
    } else {
        "AGENT.md"
    };
    Some(AgentDirIssue::MissingRequiredFile { missing })
}

/// Classify one directory by path, naming the path that was scanned.
///
/// `None` when the directory does not exist or is a usable agent.
pub fn unrecognised_agent_dir(dir: &Path) -> Option<UnrecognisedAgentDir> {
    if !dir.is_dir() {
        return None;
    }
    classify_agent_dir(dir).map(|issue| {
        log::info!(
            "assistant: agent directory {} is unrecognised: {}",
            dir.display(),
            issue.describe()
        );
        UnrecognisedAgentDir {
            path: dir.to_path_buf(),
            issue,
        }
    })
}

/// Every directory under `root` that is not a usable agent, in sorted path
/// order, each with the reason it is not one. A missing root means no agents.
///
/// Never fails: a legitimate layout this build does not understand is reported,
/// not treated as an error.
pub fn scan_agent_dirs(root: &Path) -> Vec<UnrecognisedAgentDir> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            log::error!(
                "assistant: failed to read agent directory {}: {error}",
                root.display()
            );
            return Vec::new();
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) => log::error!(
                "assistant: failed to read entry in agent directory {}: {error}",
                root.display()
            ),
        }
    }
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| unrecognised_agent_dir(&path))
        .collect()
}

// ── Transcript ───────────────────────────────────────────────────────────────

/// One user-visible line in an agent's conversation record. The Phase D
/// Assistant UI renders this; until then it is surfaced via the host log.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptEntry {
    /// `"event"` (injected plugin event), `"agent"` (model text), or `"error"`.
    pub role: String,
    pub text: String,
    /// RFC 3339.
    pub created_at: String,
}

// ── AgentRuntime ─────────────────────────────────────────────────────────────

/// Outcome of one completed agent turn, sent back from the worker thread.
struct TurnOutcome {
    agent_id: String,
    text: Option<String>,
    error: Option<String>,
}

/// One attached agent: definition + broker-granted subscriptions + transcript.
pub struct AgentRuntime {
    pub def: AgentDefinition,
    /// Subscription ids created at attach time (broker-allowed only).
    pub subscription_ids: Vec<String>,
    /// Host-visible conversation record (Phase D Assistant UI seam).
    pub transcript: Vec<TranscriptEntry>,
    /// Turns currently running on worker threads.
    in_flight: usize,
}

impl AgentRuntime {
    fn push_transcript(&mut self, role: &str, text: String) {
        log::info!("{}", transcript_info_log_message(&self.def.id, role, &text));
        self.transcript.push(TranscriptEntry {
            role: role.to_string(),
            text,
            created_at: crate::host::event_log::now_timestamp(),
        });
    }
}

fn transcript_info_log_message(agent_id: &str, role: &str, text: &str) -> String {
    format!("agent[{agent_id}] {role}: len={}", text.chars().count())
}

// ── AgentHost ────────────────────────────────────────────────────────────────

/// Host-level registry of attached agents. Owned by `PlexiApp`, ticked once
/// per frame. Evaluates against the profile's one live grant store (the
/// permission monitor's) and holds the shared plugin timeline.
pub struct AgentHost {
    pub agents: Vec<AgentRuntime>,
    pub monitor: std::sync::Arc<crate::broker::gate::PermissionMonitor>,
    timeline: Arc<Mutex<PluginTimeline>>,
    ai_broker: Arc<dyn AiBroker>,
    workspace_root: PathBuf,
    /// The active host context this `AgentHost` last reloaded for — stint
    /// 0724 Phase C. `gated_dispatcher` resolves connector-tool reachability
    /// from this, never from `workspace_root` path-equality. `0` before the
    /// first `reload_workspace` call (matches no real context; `AgentHost`
    /// has no agents yet at that point, so `gated_dispatcher` is never
    /// exercised against it).
    ///
    /// NOTE: `AgentHost` itself remains a single active-context singleton
    /// (like `workspace_root`) — reloaded wholesale on every context
    /// transition rather than keyed per-context the way `RegistryViews`
    /// (Phase B) is. This mirrors the pre-Phase-B `PluginRegistry` bug class for
    /// agents specifically; fixing it is out of scope for Phase C and is
    /// flagged for a future stint.
    context_id: u64,
    outcome_tx: Sender<TurnOutcome>,
    outcome_rx: Receiver<TurnOutcome>,
}

impl AgentHost {
    /// Production constructor: grants from the channel config dir, the global
    /// shared timeline, and the live AI broker.
    pub fn new(
        timeline: Arc<Mutex<PluginTimeline>>,
        ai_broker: Arc<dyn AiBroker>,
        workspace_root: PathBuf,
    ) -> Self {
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        Self {
            agents: Vec::new(),
            monitor: crate::broker::gate::PermissionMonitor::ephemeral(),
            timeline,
            ai_broker,
            workspace_root,
            context_id: 0,
            outcome_tx,
            outcome_rx,
        }
    }

    /// Re-point the host at a (possibly different or newly active) workspace.
    /// Called from `apply_context_transition_effects` — the same choke point
    /// that rescans the plugin registry — so agents defined in a workspace that
    /// becomes active after boot are picked up. Detaches every current agent
    /// (removing its timeline subscriptions), keeps the live profile permission
    /// monitor, and attaches the new root's agents. `None` =
    /// no active workspace = no agents. `context_id` is the host-observed
    /// active context (`WorkspaceRouter::active().context_id` at the call
    /// site) — stored unconditionally so `gated_dispatcher`'s connector-tool
    /// reachability always reflects the context this reload is for, even
    /// when `workspace_root` resolves to `None`.
    pub fn reload_workspace(&mut self, workspace_root: Option<PathBuf>, context_id: u64) {
        self.context_id = context_id;
        if !self.agents.is_empty() {
            let mut timeline = self.timeline.lock().unwrap();
            for agent in &self.agents {
                for sub_id in &agent.subscription_ids {
                    timeline.remove_subscription(sub_id);
                }
            }
        }
        self.agents.clear();
        let Some(root) = workspace_root else {
            log::info!("agent: no active workspace — no agents attached");
            return;
        };
        self.workspace_root = root.clone();
        for def in load_workspace_agent_definitions(&root).0 {
            self.attach(def);
        }
        log::info!(
            "agent: workspace reload — {} agent(s) attached for {}",
            self.agents.len(),
            root.display()
        );
    }

    /// Attach an agent: register it as an `ActorType::Agent` actor and create
    /// broker-gated subscriptions for its requested event streams. Every
    /// event target (`plugin_event_stream:<plugin>::<event>`) must evaluate to a
    /// persisted user `Allow`; anything else (including posture-only allows)
    /// is refused — subscriptions always need an explicit user grant. The
    /// agent is attached either way; without subscriptions it sees nothing.
    pub fn attach(&mut self, def: AgentDefinition) {
        let Some(principal) = crate::broker::principal::Principal::agent(&def.id) else {
            log::info!("agent: refused reserved requester id");
            return;
        };
        let mut subscription_ids = Vec::new();
        for sub in &def.subscriptions {
            // Subscriptions deliberately admit WITHOUT the agent's own
            // posture: an agent must not self-grant event access from its
            // settings file. Only user/workspace/managed grants count. The
            // permit asks each member's question again at delivery (stint 1716).
            let coverage = match crate::host::event_subscriptions::admit_stream_members(
                &self.monitor,
                None,
                Some(&self.workspace_root),
                &sub.app,
                &principal,
                ActorScope::User,
                None,
                &sub.events,
                false,
            ) {
                Ok(coverage) => coverage,
                Err(decision) => {
                    log::info!(
                        "agent[{}]: subscription to '{}' not granted ({}) — skipping",
                        def.id,
                        sub.app,
                        decision.as_str()
                    );
                    continue;
                }
            };
            let permit = crate::broker::permit::mint_unbound(
                "agent-runtime",
                crate::broker::permit::DeliverEvents::target(ActorType::Agent, &def.id, &sub.app),
                coverage,
            );
            let subscription_id = format!("agent-sub-{}", uuid::Uuid::new_v4());
            self.timeline.lock().unwrap().add_subscription(
                crate::host::plugin_timeline::SubscriptionRecord {
                    subscription_id: subscription_id.clone(),
                    subscriber_type: ActorType::Agent,
                    subscriber_id: def.id.clone(),
                    plugin_id: sub.app.clone(),
                    event_names: sub.events.clone(),
                    payload_mode: sub.payload,
                    trigger_mode: sub.trigger,
                    resource_id: None,
                    duration: GrantDuration::Session,
                    // Viewer context for `evaluate_reach` (stint 0724 Phase
                    // D) — `AgentHost` itself remains a single
                    // active-context singleton (flagged in Phase C), so this
                    // is simply the context that reload last observed.
                    subscriber_context_id: self.context_id,
                    created_at: crate::host::event_log::now_timestamp(),
                    permit,
                },
            );
            subscription_ids.push(subscription_id);
        }
        log::info!(
            "agent: attached '{}' ({}) with {} subscription(s)",
            def.id,
            def.display_name,
            subscription_ids.len()
        );
        self.agents.push(AgentRuntime {
            def,
            subscription_ids,
            transcript: Vec::new(),
            in_flight: 0,
        });
    }

    /// Per-frame tick: collect finished turn outcomes, then consume queued
    /// event deliveries and trigger turns for conversation-mode events.
    pub fn tick(&mut self) {
        // 1. Drain completed turns into transcripts.
        while let Ok(outcome) = self.outcome_rx.try_recv() {
            let Some(agent) = self
                .agents
                .iter_mut()
                .find(|a| a.def.id == outcome.agent_id)
            else {
                log::warn!(
                    "agent: turn outcome for unknown agent '{}'",
                    outcome.agent_id
                );
                continue;
            };
            agent.in_flight = agent.in_flight.saturating_sub(1);
            if let Some(text) = outcome.text {
                agent.push_transcript("agent", text);
            }
            if let Some(error) = outcome.error {
                agent.push_transcript("error", error);
            }
        }

        // 2. Consume deliveries and trigger turns.
        if self.agents.is_empty() {
            return;
        }
        if self.timeline.lock().unwrap().pending_delivery_count() == 0 {
            return;
        }
        for i in 0..self.agents.len() {
            // An agent without granted subscriptions can have no deliveries.
            if self.agents[i].subscription_ids.is_empty() {
                continue;
            }
            let agent_id = self.agents[i].def.id.clone();
            let deliveries = self
                .timeline
                .lock()
                .unwrap()
                .take_deliveries_for(ActorType::Agent, &agent_id);
            if deliveries.is_empty() {
                continue;
            }
            self.handle_deliveries(i, deliveries);
        }
    }

    fn handle_deliveries(&mut self, agent_idx: usize, deliveries: Vec<EventDelivery>) {
        let mut conversation_events = Vec::new();
        // Broker identity this agent's tool calls carry (`ToolDispatcher`
        // caller id) — events it caused come back stamped with it.
        let self_id = format!("agent:{}", self.agents[agent_idx].def.id);
        for d in deliveries {
            let agent = &mut self.agents[agent_idx];
            // Never trigger an agent from its own actions: events it emitted
            // as the actor, or events a plugin emitted while servicing one of
            // its tool calls (`caused_by`). Without this, a move → move.played
            // → turn → move feedback loop plays the game against itself.
            let self_caused =
                d.actor_id == self_id || d.caused_by.as_deref() == Some(self_id.as_str());
            let line = format!(
                "[{}] {} {}{}",
                d.plugin_id,
                d.event,
                d.summary.as_deref().unwrap_or("(no summary)"),
                d.payload
                    .as_ref()
                    .map(|p| format!(" payload={p}"))
                    .unwrap_or_default(),
            );
            if !d.ready_to_emit() {
                continue;
            }
            if self_caused {
                log::info!(
                    "agent[{}]: delivery {} of '{}' is self-caused — recorded, no turn",
                    agent.def.id,
                    d.delivery_id,
                    d.event
                );
            }
            agent.push_transcript("event", line.clone());
            match d.trigger_mode {
                TriggerMode::Conversation if !self_caused => conversation_events.push(line),
                TriggerMode::Conversation => {}
                // Ambient workflows and ask-prompts are Phase D surface; the
                // event is recorded in the transcript either way.
                TriggerMode::Ambient | TriggerMode::Ask | TriggerMode::Never => {
                    log::info!(
                        "agent[{}]: trigger {:?} for '{}' recorded without a turn (Phase D)",
                        agent.def.id,
                        d.trigger_mode,
                        d.event
                    );
                }
            }
        }
        if conversation_events.is_empty() {
            return;
        }
        self.start_turn(agent_idx, conversation_events);
    }

    /// Build the broker-gated tool snapshot for an agent: tools visible in
    /// this workspace whose `plugin_connector:plugin.<tool_name>` target evaluates
    /// to `Allow` for the agent (user grants + the agent's posture tiers).
    fn gated_dispatcher(&self, agent: &AgentRuntime) -> ToolDispatcher {
        // Discovery does not authorize. Posture deny still hides a tool;
        // everything else stays visible and `dispatch_call` rechecks the monitor.
        let mut dispatcher = ToolDispatcher::from_registry(
            crate::plexi_ai::tool_dispatch::DispatchScope {
                caller_pane_id: 0,
                principal: crate::broker::principal::Principal::agent(format!("agent:{}", agent.def.id)).expect("namespaced agent id"),
                actor_scope: ActorScope::User,
                workspace_root: self.workspace_root.clone(),
                context_id: self.context_id,
                trust_origin: "host".to_string(),
                subject: crate::broker::permit::ToolSubject::Unbound(Some(agent.def.posture.clone())),
            },
            std::sync::Arc::clone(&self.monitor),
        );
        let denied: HashSet<String> = dispatcher
            .all_tools()
            .into_iter()
            .filter(|tool| {
                let req = PermissionRequest::new(
                    ActorType::Agent,
                    &agent.def.id,
                    TargetType::PluginConnector,
                    &tool.name,
                    Some(&self.workspace_root),
                );
                let decision = self.monitor.inspect(req, Some(&agent.def.posture)).decision;
                if decision == Decision::Deny {
                    log::info!(
                        "agent[{}]: tool '{}' withheld from turn (deny)",
                        agent.def.id,
                        tool.name
                    );
                }
                decision == Decision::Deny
            })
            .map(|tool| tool.name)
            .collect();
        if !denied.is_empty() {
            let allowed: HashSet<String> = dispatcher
                .all_tools()
                .into_iter()
                .map(|tool| tool.name)
                .filter(|name| !denied.contains(name))
                .collect();
            dispatcher.retain_allowed(&allowed);
        }
        dispatcher
    }

    fn start_turn(&mut self, agent_idx: usize, event_lines: Vec<String>) {
        let agent = &self.agents[agent_idx];
        let dispatcher = Arc::new(self.gated_dispatcher(agent));

        // Conversation history: prior transcript (events + agent replies)
        // followed by the new injected events as the user turn.
        let mut messages: Vec<AiMessage> = agent
            .transcript
            .iter()
            .filter(|e| e.role == "agent")
            .map(|e| AiMessage {
                role: "assistant".to_string(),
                content: e.text.clone(),
            })
            .collect();
        messages.push(AiMessage {
            role: "user".to_string(),
            content: format!("App events delivered to you:\n{}", event_lines.join("\n")),
        });

        let request = AiBrokerRequest {
            plugin_id: format!("agent:{}", agent.def.id),
            caller: crate::plexi_ai::spend::Caller::HostTurn,
            agent: agent.def.agent.clone(),
            reasoning_effort: agent.def.effort,
            system: agent.def.prompt.clone(),
            messages,
            tools: Vec::new(),
            workspace_root: Some(self.workspace_root.clone()),
            open_panes: crate::plexi_ai::broker::get_pane_snapshot(),
            tool_dispatcher: Some(dispatcher),
            cancel: crate::plexi_ai::CancelToken::new(),
            max_tool_iterations: None,
            client: agent.def.client.clone(),
            kind: agent.def.kind,
        };
        let agent_id = agent.def.id.clone();
        log::info!(
            "agent[{agent_id}]: starting conversation turn ({} event line(s)) client={:?} kind={}",
            event_lines.len(),
            request.client,
            request
                .kind
                .map(crate::plexi_ai::ledger::RunKind::as_str)
                .unwrap_or("output")
        );
        let broker = Arc::clone(&self.ai_broker);
        let outcome_tx = self.outcome_tx.clone();
        let spawn = std::thread::Builder::new()
            .name(format!("agent-turn-{agent_id}"))
            .spawn(move || {
                let resp = broker.dispatch(request, &mut |_| {});
                let _ = outcome_tx.send(TurnOutcome {
                    agent_id,
                    text: resp.content,
                    error: resp.error,
                });
            });
        match spawn {
            Ok(_) => self.agents[agent_idx].in_flight += 1,
            Err(e) => {
                let agent = &mut self.agents[agent_idx];
                let msg = format!("failed to spawn agent turn thread: {e}");
                log::error!("agent[{}]: {msg}", agent.def.id);
                agent.push_transcript("error", msg);
            }
        }
    }

    /// True while any agent has a turn running on a worker thread.
    pub fn turns_in_flight(&self) -> bool {
        self.agents.iter().any(|a| a.in_flight > 0)
    }

    /// Production constructor: grants from the channel config dir, the
    /// global shared timeline, and the live AI broker. Agents are NOT loaded
    /// here — `apply_context_transition_effects` runs at the end of every
    /// `PlexiApp` constructor and on every context change, and its
    /// `reload_workspace` call is the single owner of agent loading.
    pub fn production(
        ai_config: Option<crate::config::AiConfig>,
        agents: crate::config::AgentEntries,
    ) -> Self {
        let config_dir = crate::config::config_dir();
        // Host only (stint 1291). Outside the host this agent host starts with
        // no grants and a diskless monitor, so every call asks or is refused.
        // The config dir is an inert root that matches no pane's workspace —
        // replaced by the first `reload_workspace` with an active workspace.
        let mut host = Self::new(
            crate::host::plugin_timeline::global(),
            Arc::new(crate::plexi_ai::broker::LiveAiBroker::with_agents(
                ai_config, agents,
            )),
            config_dir.clone(),
        );
        match crate::broker::gate::PermissionMonitor::for_profile(&config_dir) {
            Ok(monitor) => host.monitor = monitor,
            Err(error) => log::error!("agent: production host keeps a diskless monitor: {error}"),
        }
        host
    }

    /// Inert constructor for `PlexiApp::new_for_test`: isolated timeline,
    /// empty grants, and a broker that fails fast if a turn is ever started.
    #[cfg(test)]
    pub fn inert() -> Self {
        Self::new(
            Arc::new(Mutex::new(PluginTimeline::default())),
            Arc::new(InertAiBroker),
            std::env::temp_dir(),
        )
    }

    /// Test constructor: isolated timeline + injected broker, no disk I/O.
    #[cfg(test)]
    pub fn new_for_test(
        timeline: Arc<Mutex<PluginTimeline>>,
        ai_broker: Arc<dyn AiBroker>,
        workspace_root: PathBuf,
    ) -> Self {
        Self::new(timeline, ai_broker, workspace_root)
    }
}

/// Broker for inert hosts: never queries a model, always errors.
#[cfg(test)]
struct InertAiBroker;

#[cfg(test)]
impl AiBroker for InertAiBroker {
    fn dispatch(
        &self,
        request: AiBrokerRequest,
        _on_delta: &mut dyn FnMut(crate::plexi_ai::turn_loop::TurnDelta<'_>),
    ) -> crate::plexi_ai::broker::AiBrokerResponse {
        log::warn!(
            "agent: InertAiBroker dispatch for '{}' — no AI broker in this context",
            request.plugin_id
        );
        crate::plexi_ai::broker::AiBrokerResponse::err("no AI broker in this context")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = r#"
[agent]
id = "chess-opponent"
display_name = "Chess Opponent"
agent = "deep"

[permissions]
default_posture = "review"

allow = [
  "app.chess.current_state",
  "app.chess.legal_moves",
]

ask = [
  "app.chess.make_move",
  "app.chess.undo_move",
]

[[subscriptions]]
app = "chess"
events = ["game.started", "turn.ready", "move.played", "move.undone", "game.ended"]
payload = "full"
trigger = "conversation"
default = "ask"
"#;

    /// Stint 1035: `default` must be a launchable agent, not the paused
    /// Assistant's `harness: None` persona.
    #[test]
    fn builtin_default_agent_is_a_launchable_pi_agent() {
        let _channel = crate::config::set_test_channel("alpha");
        let profile = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let registry = AgentRegistry::load(profile.path(), ws.path());

        let default = registry.active("default").expect("built-in default exists");
        assert_eq!(default.source, AgentSource::BuiltIn);
        assert_eq!(
            default.harness.as_ref().map(|h| h.cli.as_str()),
            Some("pi"),
            "the built-in default must launch on a harness"
        );
        assert_ne!(default.display_name, "Plexi Assistant");
        assert!(!default.prompt.contains("Plexi Assistant"));
        for def in registry.agents().chain(registry.shadowed("default")) {
            if def.id == "default" {
                assert!(
                    def.harness.is_some(),
                    "no entry named `default` may carry harness: None"
                );
            }
        }
    }

    /// The registry skips a template that does not parse, so a broken one
    /// would otherwise ship as a missing agent.
    #[test]
    fn every_builtin_agent_template_parses() {
        for (settings, persona) in BUILTIN_AGENT_TEMPLATES {
            AgentDefinition::parse_from(persona, settings, AgentSource::BuiltIn, None)
                .unwrap_or_else(|error| panic!("{error}\n{settings}"));
        }
    }

    #[test]
    fn builtin_plugin_builder_is_a_launchable_pi_agent() {
        let _channel = crate::config::set_test_channel("alpha");
        let profile = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let logs = crate::testing::test_log::capture();
        let registry = AgentRegistry::load(profile.path(), ws.path());

        let builder = registry
            .active("plugin-builder")
            .expect("built-in plugin-builder exists");
        assert_eq!(builder.source, AgentSource::BuiltIn);
        let harness = builder
            .harness
            .as_ref()
            .expect("plugin-builder has a harness");
        assert_eq!(harness.cli, "pi");
        assert_eq!(
            harness.model.as_deref(),
            Some("anthropic/claude-sonnet-5-5"),
            "unset, the model is whichever one Pi falls back to"
        );
        assert_eq!(builder.prompt, PLUGIN_BUILDER_AGENT_PERSONA);
        assert!(registry.shadowed("plugin-builder").is_empty());
        assert!(
            logs.lines()
                .iter()
                .any(|line| line.contains("(built-in: default, plugin-builder)")),
            "{:?}",
            logs.lines()
        );
    }

    /// A global definition replaces the built-in whole; a workspace one
    /// replaces both.
    #[test]
    fn plugin_builder_resolves_workspace_over_global_over_builtin() {
        let _channel = crate::config::set_test_channel("alpha");
        let profile = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let write_agent = |agents_dir: PathBuf, name: &str| {
            let dir = agents_dir.join("plugin-builder");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("AGENT.md"), format!("{name} prompt")).unwrap();
            std::fs::write(
                dir.join("settings.toml"),
                format!("[agent]\nid = \"plugin-builder\"\ndisplay_name = \"{name}\"\n\n[harness]\ncli = \"claude\"\n"),
            )
            .unwrap();
        };

        write_agent(profile.path().join("agents"), "Global");
        let logs = crate::testing::test_log::capture();
        let registry = AgentRegistry::load(profile.path(), ws.path());
        let builder = registry.active("plugin-builder").unwrap();
        assert_eq!(builder.source, AgentSource::User);
        assert_eq!(builder.prompt, "Global prompt");
        assert_eq!(
            builder.harness.as_ref().map(|h| h.cli.as_str()),
            Some("claude")
        );
        assert!(
            logs.lines()
                .iter()
                .any(|line| line.contains("(built-in: default)")),
            "a replaced built-in is not reported as resolved: {:?}",
            logs.lines()
        );

        write_agent(workspace_agents_dir(ws.path()), "Workspace");
        let registry = AgentRegistry::load(profile.path(), ws.path());
        let builder = registry.active("plugin-builder").unwrap();
        assert_eq!(builder.source, AgentSource::Workspace);
        assert_eq!(builder.prompt, "Workspace prompt");
        let shadowed: Vec<AgentSource> = registry
            .shadowed("plugin-builder")
            .iter()
            .map(|definition| definition.source)
            .collect();
        assert_eq!(shadowed, [AgentSource::BuiltIn, AgentSource::User]);
    }

    /// Stint 1035: first use seeds `<workspace>/.plexi/agents/default/` — a file
    /// the user owns, which a later first use must not overwrite.
    #[test]
    fn workspace_default_agent_seeds_once_and_stays_the_users_file() {
        let _channel = crate::config::set_test_channel("alpha");
        let ws = tempfile::tempdir().unwrap();

        let dir = ensure_workspace_default_agent(ws.path()).unwrap();
        assert_eq!(dir, workspace_agents_dir(ws.path()).join("default"));
        assert!(dir.join("settings.toml").is_file());
        assert!(dir.join("persona.md").is_file());

        let (definitions, _) = load_workspace_agent_definitions(ws.path());
        let default = definitions
            .iter()
            .find(|d| d.id == "default")
            .expect("the seeded default loads as a workspace agent");
        assert_eq!(default.source, AgentSource::Workspace);
        assert_eq!(default.harness.as_ref().map(|h| h.cli.as_str()), Some("pi"));

        std::fs::write(dir.join("persona.md"), "my own persona\n").unwrap();
        assert_eq!(ensure_workspace_default_agent(ws.path()).unwrap(), dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("persona.md")).unwrap(),
            "my own persona\n",
            "seeding must never overwrite the user's definition"
        );
    }

    /// Write a `default` definition exactly as a pre-#3549 Plexi seeded it.
    fn write_pre_2124_seed(ws: &Path) -> PathBuf {
        let dir = workspace_agents_dir(ws).join("default");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.toml"), RETIRED_DEFAULT_AGENT_SETTINGS[0]).unwrap();
        std::fs::write(dir.join("persona.md"), DEFAULT_AGENT_PERSONA).unwrap();
        dir
    }

    /// Stint 2157: Plexi's own unmodified pre-#3549 seed is not user content;
    /// it loads as the current seed instead of failing on `default_tier`.
    #[test]
    fn unmodified_retired_default_seed_loads_as_the_current_seed() {
        let _channel = crate::config::set_test_channel("alpha");
        let ws = tempfile::tempdir().unwrap();
        let dir = write_pre_2124_seed(ws.path());

        let (definitions, failed) = load_workspace_agent_definitions(ws.path());
        assert!(
            failed.is_empty(),
            "a replaced seed is not reported: {failed:?}"
        );
        let default = definitions
            .iter()
            .find(|d| d.id == "default")
            .expect("the retired seed is replaced and loads");
        assert_eq!(default.source, AgentSource::Workspace);
        assert_eq!(
            std::fs::read_to_string(dir.join("settings.toml")).unwrap(),
            DEFAULT_AGENT_SETTINGS
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("persona.md")).unwrap(),
            DEFAULT_AGENT_PERSONA
        );
    }

    /// Stint 2157: a retired seed a person edited, in settings or by adding an
    /// `AGENT.md`, is theirs: left byte-identical and still refused.
    #[test]
    fn edited_retired_default_seed_is_left_untouched_and_still_fails() {
        let _channel = crate::config::set_test_channel("alpha");
        let edited_settings = RETIRED_DEFAULT_AGENT_SETTINGS[0].replace("medium", "high");
        type Edit = fn(&Path, &str);
        let edits: [(&str, Edit); 3] = [
            ("settings.toml", |dir, settings| {
                std::fs::write(dir.join("settings.toml"), settings).unwrap()
            }),
            ("persona.md", |dir, _| {
                std::fs::write(dir.join("persona.md"), "my own persona\n").unwrap()
            }),
            ("AGENT.md", |dir, _| {
                std::fs::write(dir.join("AGENT.md"), "my own prompt\n").unwrap()
            }),
        ];
        for (file, edit) in edits {
            let ws = tempfile::tempdir().unwrap();
            let dir = write_pre_2124_seed(ws.path());
            edit(&dir, &edited_settings);
            let settings_before = std::fs::read(dir.join("settings.toml")).unwrap();
            let persona_before = std::fs::read(dir.join("persona.md")).unwrap();

            let (definitions, failed) = load_workspace_agent_definitions(ws.path());
            assert!(
                definitions.iter().all(|d| d.id != "default"),
                "edited {file}: the person's definition must still fail to load"
            );
            assert!(
                failed
                    .iter()
                    .any(|f| f.path == dir
                        && matches!(f.issue, AgentDirIssue::InvalidDefinition { .. })),
                "edited {file}: the load failure is reported: {failed:?}"
            );
            assert_eq!(
                std::fs::read(dir.join("settings.toml")).unwrap(),
                settings_before
            );
            assert_eq!(
                std::fs::read(dir.join("persona.md")).unwrap(),
                persona_before
            );
        }
    }

    /// Every stored retired seed is one Plexi can no longer load, so replacing
    /// it never discards a definition that works.
    #[test]
    fn every_retired_default_seed_fails_to_parse() {
        for seed in RETIRED_DEFAULT_AGENT_SETTINGS {
            assert_ne!(seed, DEFAULT_AGENT_SETTINGS);
            assert!(AgentDefinition::parse(DEFAULT_AGENT_PERSONA, seed).is_err());
        }
    }

    /// The seeded template's persona file name, which `load_dir` accepts
    /// alongside the older `AGENT.md`.
    #[test]
    fn persona_md_loads_when_agent_md_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("default");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("persona.md"), "persona from persona.md\n").unwrap();
        std::fs::write(
            dir.join("settings.toml"),
            "[agent]\nid = \"default\"\ndisplay_name = \"Default\"\n\n[harness]\ncli = \"pi\"\n",
        )
        .unwrap();

        let definition = AgentDefinition::load_dir(&dir, AgentSource::Workspace).unwrap();
        assert_eq!(definition.prompt, "persona from persona.md\n");
    }

    /// Stint 1036: a scan names every directory it will not present as an
    /// agent, and a legacy `head.json` is migrated rather than skipped.
    #[test]
    fn scan_reports_legacy_card_and_missing_required_file() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("lead-120cadfb");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("head.json"), "{\"id\":\"lead-120cadfb\"}").unwrap();
        let pane = root.path().join("writer");
        std::fs::create_dir_all(&pane).unwrap();
        std::fs::write(pane.join("AGENT.md"), "legacy-writer-marker\n").unwrap();

        let issues = scan_agent_dirs(root.path());
        assert_eq!(issues.len(), 2, "{issues:?}");
        let legacy_issue = issues
            .iter()
            .find(|i| i.path == legacy)
            .expect("legacy dir");
        assert!(
            legacy_issue.issue.describe().contains("head.json")
                && legacy_issue.issue.describe().contains("agent.json"),
            "{}",
            legacy_issue.issue.describe()
        );
        assert!(
            legacy.join("agent.json").is_file() && !legacy.join("head.json").exists(),
            "a rename that lands as a data migration"
        );
        let pane_issue = issues
            .iter()
            .find(|i| i.path == pane)
            .expect("AGENT.md-only dir");
        assert!(
            pane_issue.issue.describe().contains("settings.toml"),
            "{}",
            pane_issue.issue.describe()
        );
    }

    /// Stint 1036: a legacy filename and a missing required file are distinct
    /// reasons, not one "unrecognised" bucket.
    #[test]
    fn scan_distinguishes_a_legacy_filename_from_a_missing_required_file() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("head.json"), "{}").unwrap();
        let incomplete = root.path().join("incomplete");
        std::fs::create_dir_all(&incomplete).unwrap();
        std::fs::write(incomplete.join("AGENT.md"), "prose\n").unwrap();

        let issues = scan_agent_dirs(root.path());
        let legacy_issue = issues.iter().find(|i| i.path == legacy).unwrap();
        let incomplete_issue = issues.iter().find(|i| i.path == incomplete).unwrap();
        assert!(matches!(
            legacy_issue.issue,
            AgentDirIssue::LegacyAuthorityFilename { .. }
        ));
        assert!(matches!(
            incomplete_issue.issue,
            AgentDirIssue::MissingRequiredFile { .. }
        ));
    }

    /// Stint 1036: a legitimate layout is not an error, so a complete
    /// definition and a root that does not exist report nothing.
    #[test]
    fn scan_reports_nothing_for_a_complete_definition_or_a_missing_root() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("good");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("AGENT.md"), "prose\n").unwrap();
        std::fs::write(
            good.join("settings.toml"),
            "[agent]\nid = \"good\"\ndisplay_name = \"Good\"\n",
        )
        .unwrap();
        assert_eq!(scan_agent_dirs(root.path()), Vec::new());
        assert_eq!(scan_agent_dirs(&root.path().join("absent")), Vec::new());
    }

    #[test]
    fn transcript_info_log_omits_turn_text() {
        let sentinel = "SENTINEL_SECRET_DO_NOT_LOG";
        let message = transcript_info_log_message("reviewer", "agent", sentinel);
        assert!(!message.contains(sentinel), "{message}");
        assert_eq!(message, "agent[reviewer] agent: len=26");
    }

    #[test]
    fn transcript_logging_never_emits_raw_turns_at_trace_level() {
        let source = include_str!("mod.rs");
        let implementation = source
            .split("impl AgentRuntime {")
            .nth(1)
            .unwrap()
            .split("fn transcript_info_log_message")
            .next()
            .unwrap();
        assert!(!implementation.contains("log::trace!"));
    }

    #[test]
    #[ignore = "requires-pty"]
    fn logging_sentinel_stays_out_of_log_and_session_trace() {
        const SENTINEL: &str = "SENTINEL_SECRET_0948_DO_NOT_LEAK";
        const CHILD: &str = "PLEXI_0948_SENTINEL_PROFILE";
        if let Some(profile) = std::env::var_os(CHILD) {
            let profile = std::path::PathBuf::from(profile);
            let _guard = crate::config::set_test_profile_dir(profile.clone());
            crate::platform::logging::init(log::LevelFilter::Trace, 30, false);
            let def = AgentDefinition::parse(
                "prompt",
                "[agent]\nid='audit'\ndisplay_name='Audit'\n[permissions]\ndefault_posture='ask'\n",
            )
            .unwrap();
            let mut runtime = AgentRuntime {
                def,
                subscription_ids: vec![],
                transcript: vec![],
                in_flight: 0,
            };
            runtime.push_transcript("user", SENTINEL.to_string());
            let mut harness = crate::testing::HostHarness::new();
            let terminal = harness.add_focused_terminal();
            let sender = harness.app.windows[0]
                .panes
                .iter()
                .find_map(|(&id, pane)| pane.as_view().map(|_| id))
                .unwrap();
            harness.app.windows[0]
                .panes
                .get_mut(&sender)
                .unwrap()
                .as_view_mut()
                .unwrap()
                .linked_pane_id = Some(terminal);
            harness.terminal_backend(terminal).enable_input_tap();
            harness.app.dispatch_run_in_linked_terminal(
                sender,
                terminal,
                SENTINEL.to_string(),
                true,
            );
            assert_eq!(
                harness.terminal_backend(terminal).take_input_tap(),
                format!("{SENTINEL}\n").as_bytes()
            );
            harness
                .app
                .handle_pane_ipc_request(crate::broker::caller::RequestOrigin::HostSystem, plexi_protocol::HostRequest::SendToPane {
                    generated_operation_id: false,
                    pane_id: terminal,
                    text: SENTINEL.to_string(),
                    submit: false,
                    paste: false,
                    response_file: None,
                    operation_id: None,
                });
            assert_eq!(
                harness.terminal_backend(terminal).take_input_tap(),
                SENTINEL.as_bytes()
            );
            use crate::workspace::secrets::SecretStore;
            let workspace = tempfile::tempdir().unwrap();
            let config = workspace
                .path()
                .join(crate::config::workspace_channel_dir());
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(config.join("workspace.toml"), "id='audit'\n").unwrap();
            std::fs::write(
                config.join("secrets.toml"),
                "fallback=true\n[terminal.env]\ninject=['SERVICE_TOKEN']\n",
            )
            .unwrap();
            let store = crate::workspace::secrets::InMemoryKeychain::new();
            store.set("plexi:audit:SERVICE_TOKEN", SENTINEL).unwrap();
            let monitor = crate::broker::gate::PermissionMonitor::for_profile(&profile).unwrap();
            monitor.allow_secret_folder_for_test(workspace.path(), "audit");
            crate::workspace::secrets::seal_terminal_env_for_test(&monitor, workspace.path());
            let crate::workspace::secrets::TerminalEnv::Resolved(injected) =
                crate::workspace::secrets::resolve_terminal_env(
                    &monitor,
                    workspace.path(),
                    &store,
                )
                .unwrap()
            else {
                panic!("approved workspace resolves");
            };
            assert_eq!(
                injected.get("SERVICE_TOKEN").map(|v| v.as_str()),
                Some(SENTINEL)
            );
            let mut env = std::collections::HashMap::from([(
                "PLEXI_PERMISSION_MAC".to_string(),
                SENTINEL.to_string(),
            )]);
            crate::broker::seal::scrub_pane_env(&mut env, true);
            assert!(!env.contains_key("PLEXI_PERMISSION_MAC"));
            crate::host::flight_recorder::adopt_session(&profile, "sess-sentinel");
            crate::host::flight_recorder::record_in(
                &profile,
                "tool_call_requested",
                None,
                Some(42),
                None,
                serde_json::json!({"input": {"text": SENTINEL}}),
            );
            crate::host::flight_recorder::record_in(
                &profile,
                "tool_call_completed",
                None,
                Some(42),
                None,
                serde_json::json!({"output": {"value": SENTINEL}, "error": SENTINEL}),
            );
            crate::host::flight_recorder::record_in(
                &profile,
                "timeline_event",
                None,
                Some(42),
                None,
                serde_json::json!({"summary": SENTINEL, "payload": {"text": SENTINEL}, "rollback_token": SENTINEL}),
            );
            for args in [
                vec!["plexi", "pane", "send", "42", SENTINEL],
                vec!["plexi", "pane", "submit", "42", SENTINEL],
                vec!["plexi", "agent", "ask", "--pane-id", "42", SENTINEL],
                vec!["plexi", "secret", "set", "SERVICE_TOKEN", SENTINEL],
                vec!["plexi", "pane", "new", "--env", &format!("KEY={SENTINEL}")],
            ] {
                let argv: Vec<String> = args.into_iter().map(str::to_string).collect();
                crate::host::flight_recorder::handle_cli_trace(
                    &profile,
                    &serde_json::json!({
                        "id": uuid::Uuid::new_v4().to_string(), "phase": "exit", "exit_code": 0,
                        // A sender's claim to have redacted changes nothing.
                        "pane_id": 42, "redacted": true, "argv": argv
                    }),
                )
                .unwrap();
            }
            // Frames from a client that did not redact them, carrying invalid
            // and repeated selectors, and this process's own front end on the
            // same argv: neither the trace nor the log may hold the values.
            for args in [
                vec!["plexi", "--profile", SENTINEL, "host", "stop"],
                vec!["plexi", "--profile", "one", "host", "stop", "--profile", SENTINEL],
                vec!["plexi", "pane", "send", SENTINEL],
            ] {
                let argv: Vec<String> = args.into_iter().map(str::to_string).collect();
                crate::host::flight_recorder::handle_cli_trace(
                    &profile,
                    &serde_json::json!({
                        "id": uuid::Uuid::new_v4().to_string(), "phase": "exit", "exit_code": 2,
                        "pane_id": 42, "argv": argv
                    }),
                )
                .unwrap();
                let os: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
                assert!(matches!(
                    crate::cli::front::parse(&os).outcome,
                    crate::cli::front::Outcome::UsageError(_)
                ));
            }
            // argv that is not a list of strings, and a line that is not
            // JSON at all: the diagnostics name a kind and a size only.
            let wrong_type = serde_json::json!({
                "id": uuid::Uuid::new_v4().to_string(), "phase": "exit", "exit_code": 0,
                "argv": SENTINEL,
            });
            assert!(crate::host::flight_recorder::handle_cli_trace(&profile, &wrong_type).is_err());
            let wake = std::sync::Arc::new(crate::app::ui_mailbox::EguiWake::new(
                egui::Context::default(),
            ));
            let (mailbox, _receiver) =
                crate::app::ui_mailbox::UiMailbox::channel(wake, "sentinel_test");
            for line in [
                wrong_type.to_string(),
                format!("{{\"type\":\"cli_trace\",\"argv\":[\"{SENTINEL}\""),
            ] {
                crate::app::handle_socket_line_in(&profile, &line, &mailbox, None, &mut Vec::new());
            }
            log::logger().flush();
            let log = std::fs::read_to_string(profile.join("plexi.log")).unwrap();
            let trace =
                std::fs::read_to_string(profile.join("sessions/sess-sentinel.jsonl")).unwrap();
            assert!(!log.contains(SENTINEL), "sentinel leaked to log");
            assert!(!trace.contains(SENTINEL), "sentinel leaked to session");
            assert!(log.contains(&format!("len={}", SENTINEL.chars().count())));
            assert!(log.contains(&format!("payload_len={}", SENTINEL.chars().count() + 1)));
            // The host records traced calls without values; an argv the
            // grammar rejects is the fixed label.
            assert!(trace.contains("<unparsed>"));
            return;
        }
        let profile = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agent::tests::logging_sentinel_stays_out_of_log_and_session_trace",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, profile.path())
            .env_remove("PLEXI_TRACE_CAPTURE_CONTENT")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn script_harness_is_allowed_as_an_explicit_cli_but_never_as_a_fallback() {
        let base = "[agent]\nid='s'\ndisplay_name='S'\n[harness]\n";
        let def = AgentDefinition::parse("Run it.", &format!("{base}cli='script'")).unwrap();
        assert_eq!(def.harness.unwrap().cli, "script");
        let err = AgentDefinition::parse("Run it.", &format!("{base}cli='pi'\nfallback='script'"))
            .unwrap_err();
        assert!(err.contains("invalid fallback 'script'"), "{err}");
        let err = AgentDefinition::parse("Run it.", &format!("{base}cli='bash'")).unwrap_err();
        assert!(
            err.contains("expected one of: pi, claude, codex, agy, script"),
            "{err}"
        );
    }

    #[test]
    fn agent_tool_permissions_accept_harness_and_top_level() {
        for settings in [
            "can_call = ['tester']\ncan_handoff = ['writer']\n[agent]\nid='lead'\ndisplay_name='Lead'\n[harness]\ncli='pi'",
            "[agent]\nid='lead'\ndisplay_name='Lead'\n[harness]\ncli='pi'\ncan_call=['tester']\ncan_handoff=['writer']",
        ] {
            let def = AgentDefinition::parse("Lead.", settings).unwrap();
            assert_eq!(def.can_call, vec!["tester"]);
            assert_eq!(def.can_handoff, vec!["writer"]);
        }
    }

    #[test]
    fn spec_settings_example_parses() {
        let def = AgentDefinition::parse("You are a chess opponent.", SETTINGS)
            .expect("spec settings.toml must parse");
        assert_eq!(def.id, "chess-opponent");
        assert_eq!(def.display_name, "Chess Opponent");
        assert_eq!(def.agent.as_deref(), Some("deep"));
        assert_eq!(def.posture.default_posture, Decision::Ask);
        assert_eq!(def.posture.allow.len(), 2);
        assert_eq!(def.posture.ask.len(), 2);
        assert_eq!(def.subscriptions.len(), 1);
        let sub = &def.subscriptions[0];
        assert_eq!(sub.app, "chess");
        assert_eq!(sub.events.len(), 5);
        assert_eq!(sub.payload, PayloadMode::Full);
        assert_eq!(sub.trigger, TriggerMode::Conversation);
        assert_eq!(sub.default, Decision::Ask);
        assert!(def.client.is_none());
        assert!(def.kind.is_none());
    }

    #[test]
    fn run_tags_default_when_absent_and_parse_when_set() {
        let tagged = SETTINGS.replace(
            "agent = \"deep\"\n",
            "agent = \"deep\"\nclient = \"narrative\"\nkind = \"system\"\n",
        );
        let def = AgentDefinition::parse("You are a helper.", &tagged).expect("tagged settings");
        assert_eq!(def.client.as_deref(), Some("narrative"));
        assert_eq!(def.kind, Some(crate::plexi_ai::ledger::RunKind::System));

        let bad = SETTINGS.replace("agent = \"deep\"\n", "agent = \"deep\"\nkind = \"nope\"\n");
        let err = AgentDefinition::parse("p", &bad).unwrap_err();
        assert!(err.contains("kind"), "{err}");
    }

    #[test]
    fn required_fields_fail_fast() {
        // Empty prompt.
        let err = AgentDefinition::parse("  ", SETTINGS).unwrap_err();
        assert!(err.contains("AGENT.md"), "{err}");

        // Missing [agent] table.
        let err =
            AgentDefinition::parse("p", "[permissions]\ndefault_posture = \"ask\"\n").unwrap_err();
        assert!(err.contains("settings.toml"), "{err}");

        // Retired tier keys are refused by name.
        let tiered = SETTINGS.replace("agent = \"deep\"", "default_tier = \"medium\"");
        let err = AgentDefinition::parse("p", &tiered).unwrap_err();
        assert!(err.contains("[agent] default_tier was removed"), "{err}");
        assert!(err.contains("agent = \"<name>\""), "{err}");
        let routed = format!("{SETTINGS}\n[models.high]\nprovider = \"p\"\nmodel = \"m\"\n");
        let err = AgentDefinition::parse("p", &routed).unwrap_err();
        assert!(err.contains("[models] was removed"), "{err}");
        let empty = SETTINGS.replace("agent = \"deep\"", "agent = \" \"");
        let err = AgentDefinition::parse("p", &empty).unwrap_err();
        assert!(
            err.contains("[agent] agent must be a non-empty entry name"),
            "{err}"
        );

        // Missing [permissions] table — no silent default posture.
        let no_perms = r#"
[agent]
id = "a"
display_name = "A"
"#;
        assert!(AgentDefinition::parse("p", no_perms).is_err());

        // Bad subscription trigger.
        let bad_trigger = SETTINGS.replace("trigger = \"conversation\"", "trigger = \"sometimes\"");
        let err = AgentDefinition::parse("p", &bad_trigger).unwrap_err();
        assert!(err.contains("sometimes"), "{err}");

        // Empty subscription events.
        let bad_events = SETTINGS.replace(
            "events = [\"game.started\", \"turn.ready\", \"move.played\", \"move.undone\", \"game.ended\"]",
            "events = []",
        );
        let err = AgentDefinition::parse("p", &bad_events).unwrap_err();
        assert!(err.contains("events"), "{err}");
    }

    #[test]
    fn reserved_pane_agent_definition_names_file_id_and_fix() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.toml");
        std::fs::write(dir.path().join("AGENT.md"), "Named agent").unwrap();
        std::fs::write(&file, SETTINGS.replace("chess-opponent", "pane:7")).unwrap();
        let error = AgentDefinition::load_dir(dir.path(), AgentSource::Workspace).unwrap_err();
        for expected in ["pane:7", file.to_str().unwrap(), "rename the agent"] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(crate::broker::principal::Principal::agent("pane:7").is_none());
    }

    #[test]
    fn load_dir_reads_agent_files_and_load_workspace_skips_broken() {
        let ws = tempfile::tempdir().unwrap();
        let agents_dir = workspace_agents_dir(ws.path());
        let good = agents_dir.join("chess-opponent");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("AGENT.md"), "You are a chess opponent.").unwrap();
        std::fs::write(good.join("settings.toml"), SETTINGS).unwrap();
        let broken = agents_dir.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("AGENT.md"), "prose").unwrap();
        std::fs::write(broken.join("settings.toml"), "not toml ][[").unwrap();

        let def = AgentDefinition::load_dir(&good, AgentSource::Workspace)
            .expect("good agent dir must load");
        assert_eq!(def.id, "chess-opponent");
        assert!(AgentDefinition::load_dir(&broken, AgentSource::Workspace).is_err());

        let (agents, _) = load_agents_dir(&agents_dir, AgentSource::Workspace);
        assert_eq!(agents.len(), 1, "broken agent must be skipped, not fatal");
        assert_eq!(agents[0].id, "chess-opponent");

        // No agents dir at all → empty, not an error.
        let empty_ws = tempfile::tempdir().unwrap();
        let (agents, failed) =
            load_agents_dir(&workspace_agents_dir(empty_ws.path()), AgentSource::Workspace);
        assert!(agents.is_empty() && failed.is_empty());
    }

    /// A row that is live only on the broker's clock tells the monitor query
    /// apart from a direct store read.
    #[test]
    fn agent_tool_discovery_asks_the_monitor() {
        use crate::broker::{Decision, GrantDuration, GrantRecord, GrantSource, TargetType};
        use crate::plexi_ai::tool_dispatch::{self, PluginEventSender};

        const PANE: u64 = 1238001;
        const TOOL: &str = "discovery.agent_probe";
        let ws = tempfile::tempdir().unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        tool_dispatch::register(
            PANE,
            tool_dispatch::ViewInstanceKey::detached(),
            "test-app".to_string(),
            vec![plexi_protocol::AiTool {
                name: TOOL.to_string(),
                description: "probe".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: serde_json::json!({"type": "object"}),
                timeout_ms: Some(2_000),
                read_only: false,
            }],
            PluginEventSender::Channel(tx),
            crate::host::scope::ScopeOrigin {
                context_id: PANE,
                context_root: ws.path().to_path_buf(),
                window_id: PANE,
                pane_id: PANE,
                plugin_id: None,
            },
        );
        let mut host = AgentHost::new_for_test(
            Arc::new(Mutex::new(PluginTimeline::default())),
            Arc::new(InertAiBroker),
            ws.path().to_path_buf(),
        );
        host.context_id = PANE;
        host.attach(AgentDefinition::parse("prompt", SETTINGS).unwrap());
        host.monitor.seed_grants_for_test(
            [GrantRecord {
                actor: crate::broker::principal::Principal::agent("chess-opponent")
                    .unwrap()
                    .into(),
                workspace_root: Some(crate::platform::path::canonical_or_self(ws.path())),
                target_type: TargetType::PluginConnector,
                target_id: TOOL.to_string(),
                decision: Decision::Deny,
                duration: GrantDuration::Always,
                source: GrantSource::User,
                expires_at: Some(1_000),
                ..GrantRecord::unbound()
            }],
            TestGrantSeed::Live,
        );
        let visible = |now| {
            host.monitor.set_now_for_test(now);
            host.gated_dispatcher(&host.agents[0])
                .all_tools()
                .iter()
                .any(|tool| tool.name == TOOL)
        };
        let (live, expired) = (visible(500), visible(1_500));
        tool_dispatch::unregister(PANE);
        assert!(
            !live,
            "a denial live on the broker clock withholds the tool"
        );
        assert!(expired, "the denial is what withheld it");
    }

    /// Context transitions must reload agents: a host built before the
    /// workspace became active picks its agents up on the next transition,
    /// and switching away detaches them and removes their subscriptions.
    #[test]
    fn reload_workspace_attaches_and_detaches_agents() {
        use crate::broker::{ActorScope, GrantDuration, GrantRecord, GrantSource};

        let ws = tempfile::tempdir().unwrap();
        let agent_dir = ws
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("agents")
            .join("chess-opponent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("AGENT.md"), "You are a chess opponent.").unwrap();
        std::fs::write(agent_dir.join("settings.toml"), SETTINGS).unwrap();

        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        // Host built with NO workspace — the boot-before-workspace case.
        let mut host = AgentHost::new_for_test(
            timeline.clone(),
            Arc::new(InertAiBroker),
            std::env::temp_dir(),
        );
        // Persisted user grants for every requested stream so the
        // subscription attaches.
        for event in [
            "game.started",
            "turn.ready",
            "move.played",
            "move.undone",
            "game.ended",
        ] {
            host.monitor.seed_grants_for_test(
                [GrantRecord::event_stream_allow(
                    &crate::broker::principal::Principal::agent("chess-opponent").unwrap(),
                    ActorScope::User,
                    &format!("chess::{event}"),
                    ws.path(),
                    GrantDuration::Always,
                    GrantSource::User,
                    None,
                )],
                TestGrantSeed::Live,
            );
        }
        assert!(host.agents.is_empty());

        // Workspace becomes active → agent attaches with its subscription.
        host.reload_workspace(Some(ws.path().to_path_buf()), 1);
        assert_eq!(host.agents.len(), 1);
        assert_eq!(host.agents[0].subscription_ids.len(), 1);
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);

        // Reload onto the same workspace must not duplicate.
        host.reload_workspace(Some(ws.path().to_path_buf()), 1);
        assert_eq!(host.agents.len(), 1);
        assert_eq!(timeline.lock().unwrap().subscriptions().len(), 1);

        // Switching to no workspace detaches and removes subscriptions.
        host.reload_workspace(None, 1);
        assert!(host.agents.is_empty());
        assert!(timeline.lock().unwrap().subscriptions().is_empty());
    }

    /// Stint 1716: a workspace agent's subscription rests on the grants that
    /// allowed it. Revoking one through the profile monitor withholds the
    /// delivery already queued for the agent.
    #[test]
    fn revoking_an_agent_stream_grant_withholds_its_queued_delivery() {
        use crate::broker::{ActorScope, ActorType, GrantDuration, GrantRecord, GrantSource};
        use crate::host::plugin_timeline::EmittedEvent;
        use plexi_protocol::{EventStreamDecl, PluginEventActor};

        let ws = tempfile::tempdir().unwrap();
        let agent_dir = ws
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("agents")
            .join("chess-opponent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("AGENT.md"), "You are a chess opponent.").unwrap();
        std::fs::write(agent_dir.join("settings.toml"), SETTINGS).unwrap();
        let events = [
            "game.started",
            "turn.ready",
            "move.played",
            "move.undone",
            "game.ended",
        ];
        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        timeline
            .lock()
            .unwrap()
            .declare_streams(
                1,
                "chess",
                events
                    .iter()
                    .map(|name| EventStreamDecl {
                        name: name.to_string(),
                        schema: serde_json::json!({"type": "object"}),
                        description: None,
                    })
                    .collect(),
            )
            .unwrap();
        let mut host = AgentHost::new_for_test(
            timeline.clone(),
            Arc::new(InertAiBroker),
            std::env::temp_dir(),
        );
        let mut played = None;
        for event in events {
            let grant = GrantRecord::event_stream_allow(
                &crate::broker::principal::Principal::agent("chess-opponent").unwrap(),
                ActorScope::User,
                &format!("chess::{event}"),
                ws.path(),
                GrantDuration::Always,
                GrantSource::User,
                None,
            );
            if event == "move.played" {
                played = Some(grant.grant_id.clone());
            }
            host.monitor.seed_grants_for_test([grant], TestGrantSeed::Live);
        }
        host.reload_workspace(Some(ws.path().to_path_buf()), 1);
        assert_eq!(host.agents[0].subscription_ids.len(), 1);
        let emit = || {
            timeline
                .lock()
                .unwrap()
                .record_event(
                    1,
                    "chess",
                    7,
                    EmittedEvent {
                        event: "move.played".into(),
                        actor: PluginEventActor::User,
                        actor_id: None,
                        caused_by: None,
                        summary: "e4".into(),
                        resource_id: "game-1".into(),
                        resource_scope: None,
                        revision_after: "1".into(),
                        payload: None,
                        state_ref: None,
                        revision_before: None,
                        rollback_token: None,
                        changed_resources: vec![],
                        suggested_trigger: None,
                    },
                )
                .unwrap();
        };
        let drain = || {
            timeline
                .lock()
                .unwrap()
                .take_deliveries_for(ActorType::Agent, "chess-opponent")
                .len()
        };
        emit();
        assert_eq!(drain(), 1, "positive control");
        emit();
        assert!(host.monitor.revoke_grant_id(&played.unwrap()).unwrap());
        assert_eq!(drain(), 0, "the queued delivery is withheld");
    }

    /// A scope allow that has not reached disk must survive a workspace
    /// reload. The profile monitor is the store `agents.list` admits against.
    #[test]
    fn reload_workspace_keeps_unsaved_scope_allows() {
        use crate::broker::gate::{Admission, AdmitRequest, PermissionMonitor};
        use crate::broker::{
            ActorScope, Decision, GrantDuration, GrantRecord, GrantSource, TargetType,
        };

        let profile = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        let mut host =
            AgentHost::new_for_test(timeline, Arc::new(InertAiBroker), ws.path().to_path_buf());
        host.monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let binding = crate::broker::ExactBinding {
            agent_run: None,
            actor: crate::broker::principal::Principal::agent("agent:lead").unwrap().into(),
            actor_scope: ActorScope::Workspace,
            trust_origin: "host".to_string(),
            workspace_root: ws.path().to_path_buf(),
            target_type: TargetType::HostTool,
            target_id: "agents.list".to_string(),
            resource_scope: crate::broker::ResourceScope::Workspace,
            resource_id: None,
            args_fingerprint: "scope".to_string(),
            session_id: None,
            package_id: "agents".to_string(),
            instance_id: Some(0),
            context_id: Some(0),
            call_id: String::new(),
            operation_id: String::new(),
        };
        let mut record = GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Always,
            GrantSource::User,
            "grant_scope",
        );
        record.args_unbound = true;
        host.monitor.seed_grants_for_test([record], TestGrantSeed::Live);

        host.reload_workspace(Some(ws.path().to_path_buf()), 1);

        let admission = host.monitor.admit(AdmitRequest {
            call_id: "call_list",
            tool: "agents.list",
            input_json: "{}",
            principal: &crate::broker::principal::Principal::agent("agent:lead").expect("named agent"),
            actor_scope: ActorScope::Workspace,
            trust_origin: "host",
            workspace_root: ws.path(),
            context_id: 0,
            package_id: "agents",
            instance_id: 0,
            target_type: TargetType::HostTool,
        });
        assert!(
            matches!(admission, Admission::Proceed { .. }),
            "scope allow was dropped by workspace reload"
        );
    }

    /// Self-caused deliveries (the agent as actor, or events a plugin emitted
    /// while servicing the agent's tool call) must never trigger a turn —
    /// otherwise an agent that moves causes `move.played`/`turn.ready` which
    /// trigger it again, and it plays the game against itself.
    #[test]
    fn self_caused_deliveries_do_not_trigger_turns() {
        use crate::host::plugin_timeline::EventDelivery;
        use plexi_protocol::PluginEventActor;

        let timeline = Arc::new(Mutex::new(PluginTimeline::default()));
        let mut host =
            AgentHost::new_for_test(timeline, Arc::new(InertAiBroker), std::env::temp_dir());
        host.attach(AgentDefinition::parse("prose", SETTINGS).unwrap());
        assert_eq!(host.agents[0].in_flight, 0);

        let delivery =
            |id: u64, actor: PluginEventActor, actor_id: &str, caused_by: Option<&str>| {
                EventDelivery {
                    delivery_id: id,
                    subscription_id: "sub-1".to_string(),
                    subscriber_type: ActorType::Agent,
                    subscriber_id: "chess-opponent".to_string(),
                    trigger_mode: TriggerMode::Conversation,
                    plugin_id: "chess".to_string(),
                    event: "turn.ready".to_string(),
                    event_id: id,
                    resource_id: "game-1".to_string(),
                    actor,
                    actor_id: actor_id.to_string(),
                    caused_by: caused_by.map(str::to_string),
                    summary: Some("black to move".to_string()),
                    payload: None,
                    state_ref: None,
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                    permit: crate::broker::permit::delivery_fixture(
                        ActorType::Agent,
                        "chess-opponent",
                        "chess",
                        &["turn.ready".to_string()],
                    ),
                }
            };

        // Agent's own move (actor_id matches its caller identity): no turn.
        host.handle_deliveries(
            0,
            vec![delivery(
                1,
                PluginEventActor::Agent,
                "agent:chess-opponent",
                None,
            )],
        );
        assert_eq!(host.agents[0].in_flight, 0, "own action must not trigger");

        // App-emitted event caused by the agent's tool call: no turn.
        host.handle_deliveries(
            0,
            vec![delivery(
                2,
                PluginEventActor::Plugin,
                "chess",
                Some("agent:chess-opponent"),
            )],
        );
        assert_eq!(
            host.agents[0].in_flight, 0,
            "caused-by-self must not trigger"
        );

        // Both still land in the transcript as event lines.
        assert_eq!(host.agents[0].transcript.len(), 2);

        // A user-caused event triggers a turn.
        host.handle_deliveries(0, vec![delivery(3, PluginEventActor::User, "chess", None)]);
        assert_eq!(host.agents[0].in_flight, 1, "user event must trigger");
    }

    /// Stint 2153: a definition the registry cannot load is kept with its
    /// path, the reason and a paste-ready fix, never only logged; valid
    /// agents beside it still load.
    #[test]
    fn registry_keeps_each_load_failure_with_path_reason_and_fix() {
        let profile = tempfile::tempdir().unwrap();
        let agents = profile.path().join("agents");
        let write = |name: &str, settings: &str| {
            let dir = agents.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("AGENT.md"), "prompt").unwrap();
            std::fs::write(dir.join("settings.toml"), settings).unwrap();
            dir
        };
        write("chess-opponent", SETTINGS);
        let tiered = write(
            "tiered",
            &SETTINGS
                .replace("chess-opponent", "tiered")
                .replace("agent = \"deep\"", "default_tier = \"medium\""),
        );
        let broken = write("broken", "not toml ][[");

        let registry = AgentRegistry::load_with_optional_workspace(profile.path(), None);
        assert!(registry.active("chess-opponent").is_some());
        assert!(registry.active("tiered").is_none());
        let failures = registry.load_failures();
        let paths: Vec<&Path> = failures.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [broken.as_path(), tiered.as_path()]);
        let tiered_error = failures[1].issue.describe();
        assert!(
            tiered_error.contains("[agent] default_tier was removed"),
            "{tiered_error}"
        );
        assert!(
            tiered_error.contains("\nagent = \"default\"\n"),
            "{tiered_error}"
        );
        assert!(
            tiered_error.contains(&crate::config::agent_snippet("default")),
            "{tiered_error}"
        );
        assert!(
            failures[0].issue.describe().contains("invalid settings.toml"),
            "{}",
            failures[0].issue.describe()
        );
    }

    #[test]
    fn registry_precedence_keeps_shadowed_definitions_visible() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let write_agent = |root: &Path, name: &str| {
            let dir = root.join("agents").join("default");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("AGENT.md"), format!("{name} prompt")).unwrap();
            std::fs::write(
                dir.join("settings.toml"),
                format!(
                    "[agent]\nid = \"default\"\ndisplay_name = \"{name}\"\n\n[permissions]\ndefault_posture = \"ask\"\n"
                ),
            )
            .unwrap();
        };
        write_agent(profile.path(), "User");
        let workspace_channel = workspace
            .path()
            .join(crate::config::workspace_channel_dir());
        write_agent(&workspace_channel, "Workspace");

        let registry = AgentRegistry::load(profile.path(), workspace.path());
        assert_eq!(
            registry.active("default").unwrap().display_name,
            "Workspace"
        );
        assert_eq!(
            registry.active("default").unwrap().source,
            AgentSource::Workspace
        );
        assert_eq!(registry.shadowed("default").len(), 2);
        assert_eq!(registry.shadowed("default")[0].source, AgentSource::BuiltIn);
        assert_eq!(registry.shadowed("default")[1].source, AgentSource::User);
    }

    #[test]
    fn discovery_card_projects_skills_without_authority() {
        let mut definition = builtin_agents().remove(0);
        definition.skills = vec!["research".to_string()];
        definition.can_call = vec!["private-child".to_string()];
        let card = serde_json::to_value(AgentCard::from_definition(&definition)).unwrap();
        assert_eq!(card["skills"][0]["id"], "research");
        assert_eq!(card["skills"][0]["name"], "research");
        assert!(card["skills"][0]["description"].is_string());
        assert!(card["skills"][0]["tags"].is_array());
        assert!(card.get("grants").is_none());
        assert!(card.get("can_call").is_none());
        assert_eq!(card["supportedInterfaces"], serde_json::json!([]));
    }

    #[test]
    fn definition_parses_routes_effort_tools_skills_and_hooks() {
        let settings = r#"
[agent]
id = "writer"
display_name = "Writer"
description = "Writes clearly"
agent = "deep"
effort = "medium"
[permissions]
default_posture = "ask"
[tools]
enabled = ["docs.read"]
[skills]
enabled = ["human-writing"]
[hooks]
enabled = ["before-turn"]
"#;
        let definition = AgentDefinition::parse("Write.", settings).unwrap();
        assert_eq!(definition.description, "Writes clearly");
        assert_eq!(definition.effort, Some(ReasoningEffort::Medium));
        assert_eq!(definition.tools, vec!["docs.read"]);
        assert_eq!(definition.skills, vec!["human-writing"]);
        assert_eq!(definition.hooks, vec!["before-turn"]);
        assert_eq!(definition.agent.as_deref(), Some("deep"));
    }

    fn write_definition(dir: &Path, id: &str, prompt: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("AGENT.md"), prompt).unwrap();
        std::fs::write(
            dir.join("settings.toml"),
            format!(
                "[agent]\nid = \"{id}\"\ndisplay_name = \"{id}\"\n\n[permissions]\ndefault_posture = \"ask\"\nallow = [\"chess.play\"]\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn fresh_install_reads_and_writes_only_dot_plexi_agents() {
        let _channel = crate::config::set_test_channel("alpha");
        let ws = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let empty = AgentRegistry::load(profile.path(), ws.path());
        assert!(empty.active("writer").is_none());
        assert!(legacy_workspace_agents_dir(ws.path())
            .unwrap()
            .starts_with(ws.path().join(".plexi-alpha")));
        assert!(!legacy_workspace_agents_dir(ws.path()).unwrap().exists());

        let dir = workspace_agents_dir(ws.path()).join("writer");
        assert_eq!(
            workspace_agents_dir(ws.path()),
            ws.path().join(".plexi").join("agents")
        );
        write_definition(&dir, "writer", "fresh prompt");
        let decoy = ws.path().join("agents").join("decoy");
        write_definition(&decoy, "decoy", "not a workspace agent");

        let registry = AgentRegistry::load(profile.path(), ws.path());
        let writer = registry
            .active("writer")
            .expect("canonical definition loads");
        assert_eq!(writer.source, AgentSource::Workspace);
        assert_eq!(writer.prompt, "fresh prompt");
        assert_eq!(writer.path.as_deref(), Some(dir.as_path()));
        assert!(
            registry.active("decoy").is_none(),
            "root agents/ is not a tier"
        );
        assert!(!legacy_workspace_agents_dir(ws.path()).unwrap().exists());
        assert!(!writer.posture.allow.is_empty());
        assert!(
            crate::broker::gate::PermissionMonitor::open_profile(profile.path())
                .unwrap()
                .grant_store()
                .records()
                .is_empty()
        );
    }

    #[test]
    fn legacy_channel_agents_migrate_once_without_granting() {
        let _channel = crate::config::set_test_channel("alpha");
        let ws = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let legacy = legacy_workspace_agents_dir(ws.path())
            .unwrap()
            .join("writer");
        write_definition(&legacy, "writer", "legacy prompt");
        std::fs::write(legacy.join("grants.toml"), "decision = \"allow\"\n").unwrap();

        let registry = AgentRegistry::load(profile.path(), ws.path());
        let writer = registry
            .active("writer")
            .expect("migrated definition loads");
        assert_eq!(writer.prompt, "legacy prompt");
        assert_eq!(writer.source, AgentSource::Workspace);
        let canonical = workspace_agents_dir(ws.path()).join("writer");
        assert_eq!(writer.path.as_deref(), Some(canonical.as_path()));
        assert!(canonical.join("AGENT.md").is_file());
        assert!(canonical.join("settings.toml").is_file());
        assert!(
            !canonical.join("grants.toml").exists(),
            "a copied definition must not carry a grant file"
        );
        assert!(
            !legacy.exists(),
            "legacy directory is removed after the copy"
        );
        let receipt =
            std::fs::read_to_string(workspace_agents_dir(ws.path()).join(".migration-receipt"))
                .unwrap();
        assert_eq!(
            receipt
                .lines()
                .filter(|line| *line == "migrated writer")
                .count(),
            1
        );
        assert!(
            crate::broker::gate::PermissionMonitor::open_profile(profile.path())
                .unwrap()
                .grant_store()
                .records()
                .is_empty(),
            "settings allow lists and leftover grant files do not authorize"
        );

        let again = AgentRegistry::load(profile.path(), ws.path());
        assert_eq!(again.active("writer").unwrap().prompt, "legacy prompt");
        let receipt_again =
            std::fs::read_to_string(workspace_agents_dir(ws.path()).join(".migration-receipt"))
                .unwrap();
        assert_eq!(
            receipt, receipt_again,
            "a second load must not rewrite the receipt"
        );
    }

    #[test]
    fn migration_rerun_keeps_a_divergent_definition_and_its_id() {
        let _channel = crate::config::set_test_channel("alpha");
        let ws = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let legacy = legacy_workspace_agents_dir(ws.path())
            .unwrap()
            .join("writer");
        write_definition(&legacy, "writer", "legacy prompt");
        let canonical = workspace_agents_dir(ws.path()).join("writer");
        write_definition(&canonical, "writer", "canonical prompt");

        AgentRegistry::load(profile.path(), ws.path());
        assert_eq!(
            std::fs::read_to_string(canonical.join("AGENT.md")).unwrap(),
            "canonical prompt"
        );
        assert!(legacy.join(".plexi-migration-kept").is_file());
        assert_eq!(
            AgentRegistry::load(profile.path(), ws.path())
                .active("writer")
                .unwrap()
                .id,
            "writer"
        );

        std::fs::write(legacy.join("AGENT.md"), "changed again").unwrap();
        AgentRegistry::load(profile.path(), ws.path());
        assert_eq!(
            std::fs::read_to_string(canonical.join("AGENT.md")).unwrap(),
            "canonical prompt"
        );
        assert_eq!(
            std::fs::read_to_string(legacy.join("AGENT.md")).unwrap(),
            "changed again"
        );
        assert_eq!(
            AgentRegistry::load(profile.path(), ws.path())
                .agents()
                .filter(|agent| agent.id == "writer")
                .count(),
            1
        );
    }

    #[test]
    fn harness_table_parses_and_validates_fields() {
        let settings = r#"
[agent]
id = "researcher"
display_name = "Researcher"
description = "Reads the codebase and returns findings"

[harness]
cli = "pi"
model = "openrouter/~z-ai/glm-flash-latest"
fallback = "claude"
ephemeral = true
result_schema = '{"type":"object","required":["answer"],"properties":{"answer":{"type":"string"}}}'
"#;
        let def = AgentDefinition::parse("You are a researcher.", settings)
            .expect("valid [harness] settings must parse without an entry name or [permissions]");
        assert_eq!(def.id, "researcher");
        assert_eq!(def.agent, None, "no entry name runs on default");
        let h = def.harness.expect("harness must be present");
        assert_eq!(h.cli, "pi");
        assert_eq!(
            h.model.as_deref(),
            Some("openrouter/~z-ai/glm-flash-latest")
        );
        assert_eq!(h.fallback.as_deref(), Some("claude"));
        assert!(h.ephemeral);
        let schema = h.result_schema.expect("result_schema must be present");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], serde_json::json!(["answer"]));
        assert!(h.extensions.is_empty());

        // Optional extensions list inside [harness] parses and trims entries.
        let with_extensions = r#"
[agent]
id = "researcher"
display_name = "Researcher"

[harness]
cli = "pi"
extensions = ["/tmp/ext-a.ts", "builtin:plan-mode"]
"#;
        let def_ext = AgentDefinition::parse("Persona.", with_extensions).unwrap();
        assert_eq!(
            def_ext.harness.unwrap().extensions,
            vec!["/tmp/ext-a.ts".to_string(), "builtin:plan-mode".to_string()]
        );

        // Empty extension path in [harness] extensions is rejected.
        let empty_ext = r#"
[agent]
id = "researcher"
display_name = "Researcher"

[harness]
cli = "pi"
extensions = ["   "]
"#;
        let err = AgentDefinition::parse("Persona.", empty_ext).unwrap_err();
        assert!(err.contains("extensions[0]"), "{err}");

        // Unknown key inside [harness] fails naming the key.
        let unknown_key = r#"
[agent]
id = "researcher"
display_name = "Researcher"

[harness]
cli = "pi"
bogus_key = "nope"
"#;
        let err = AgentDefinition::parse("Persona.", unknown_key).unwrap_err();
        assert!(
            err.contains("bogus_key"),
            "unknown key error must name the key: {err}"
        );

        // Missing cli inside [harness] fails naming cli.
        let missing_cli = r#"
[agent]
id = "researcher"
display_name = "Researcher"

[harness]
model = "sonnet"
"#;
        let err = AgentDefinition::parse("Persona.", missing_cli).unwrap_err();
        assert!(
            err.contains("cli"),
            "missing cli error must name cli: {err}"
        );

        // Invalid cli inside [harness] fails naming cli.
        let bad_cli = r#"
[agent]
id = "researcher"
display_name = "Researcher"

[harness]
cli = "cursor"
"#;
        let err = AgentDefinition::parse("Persona.", bad_cli).unwrap_err();
        assert!(err.contains("cli") && err.contains("cursor"), "{err}");

        // Without [harness] or an entry name, the agent runs on `default`.
        let no_harness_no_entry = r#"
[agent]
id = "assistant-only"
display_name = "Assistant Only"

[permissions]
default_posture = "ask"
"#;
        let def = AgentDefinition::parse("Persona.", no_harness_no_entry).unwrap();
        assert_eq!(def.agent, None);
    }

    #[test]
    fn harness_result_schema_supports_inline_table_and_relative_file() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("auditor");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("AGENT.md"), "Audit carefully.").unwrap();
        std::fs::write(
            agent_dir.join("schema.json"),
            r#"{"type":"object","required":["verdict"],"properties":{"verdict":{"type":"string"}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("settings.toml"),
            r#"
[agent]
id = "auditor"
display_name = "Auditor"

[harness]
cli = "claude"
result_schema = "schema.json"
"#,
        )
        .unwrap();

        let def = AgentDefinition::load_dir(&agent_dir, AgentSource::Workspace)
            .expect("relative schema.json in agent dir must load");
        let schema = def
            .harness
            .as_ref()
            .and_then(|h| h.result_schema.as_ref())
            .expect("schema resolved");
        assert_eq!(schema["required"], serde_json::json!(["verdict"]));

        // Inline TOML table for result_schema also parses.
        let inline_table = r#"
[agent]
id = "auditor"
display_name = "Auditor"

[harness]
cli = "codex"
result_schema = { type = "object", required = ["ok"], properties = { ok = { type = "boolean" } } }
"#;
        let def2 = AgentDefinition::parse("Audit.", inline_table)
            .expect("inline TOML result_schema table must parse");
        let schema2 = def2
            .harness
            .and_then(|h| h.result_schema)
            .expect("schema present");
        assert_eq!(schema2["required"], serde_json::json!(["ok"]));
    }

    #[test]
    fn harness_flags_parsing_alias_and_validation() {
        // flags = [...] parsed
        let toml_flags = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
flags = ["--verbose", "--permission-mode", "plan"]
"#;
        let def = AgentDefinition::parse("Test.", toml_flags).expect("valid flags should parse");
        let harness = def.harness.expect("harness present");
        assert_eq!(
            harness.flags,
            vec!["--verbose", "--permission-mode", "plan"]
        );

        // args = [...] alias parsed
        let toml_args = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
args = ["--verbose"]
"#;
        let def_args =
            AgentDefinition::parse("Test.", toml_args).expect("valid args alias should parse");
        assert_eq!(def_args.harness.unwrap().flags, vec!["--verbose"]);

        // non-array flags must fail deserialization
        let toml_str_flag = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
flags = "--verbose"
"#;
        assert!(AgentDefinition::parse("Test.", toml_str_flag).is_err());

        // injection metacharacter must fail validation
        let toml_injection = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
flags = ["--verbose; rm -rf /"]
"#;
        let err = AgentDefinition::parse("Test.", toml_injection).unwrap_err();
        assert!(err.contains("forbidden shell operator"), "error was: {err}");

        // reserved security override must fail validation
        let toml_security = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
flags = ["--dangerously-skip-permissions"]
"#;
        let err = AgentDefinition::parse("Test.", toml_security).unwrap_err();
        assert!(
            err.contains("reserved security override"),
            "error was: {err}"
        );

        // fallback harness flags validated against fallback CLI
        let toml_fallback_invalid = r#"
[agent]
id = "tester"
display_name = "Tester"

[harness]
cli = "claude"
flags = ["--theme", "dark"]
fallback = "codex"
"#;
        let err = AgentDefinition::parse("Test.", toml_fallback_invalid).unwrap_err();
        assert!(
            err.contains("does not support flag '--theme'"),
            "fallback validation must fail: {err}"
        );
    }

    #[test]
    fn definition_parser_rejects_aliases_and_accepts_default() {
        let parse = |id: &str| AgentDefinition::parse(
            "Persona",
            &format!("[agent]\nid = {id:?}\ndisplay_name = 'Writer'\n[harness]\ncli = 'claude'\n"),
        );
        assert_eq!(parse("default").unwrap().id, "default");
        for alias in ["writer/", "./writer", " writer", "writer-", "Writer", "a_b"] {
            let err = parse(alias).expect_err("definition id must be canonical");
            assert!(err.contains(alias), "{err}");
        }
    }
}
