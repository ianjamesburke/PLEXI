//! App registry — discovers and loads Plexi plugins and agents.
//!
//! # Discovery order (later entries shadow earlier ones)
//!
//! 1. `~/.plexi-<channel>/plugins/<id>/manifest.toml` — global plugins (lowest priority)
//! 2. `<workspace_root>/.plexi/plugins/<id>/manifest.toml` — local plugin (overrides global)
//! 3. `<workspace_root>/.plexi/agents/<id>/manifest.toml` — local agent (overrides above)
//!
//! `workspace_root` is the nearest ancestor of the current working directory that
//! contains a `.plexi/` directory; if none is found, only global plugins are loaded.
//! When ids collide, the local entry wins and the shadow is logged at info level,
//! except that a local entry never takes the id of a plugin bundled with Plexi
//! (stint 1398). Discovery decides nothing about whether a plugin may run:
//! `host::plugin_admission` decides that when a live guest starts.
//!
//! # App directory layout
//!
//! ```
//! ~/.plexi/plugins/
//!   my-pdf-viewer/
//!     manifest.toml
//!     bin/              # or just an executable named after the plugin id
//!       plexi-plugin       # the plugin binary (.py entries are launched via python3)
//!   file-browser/
//!     manifest.toml
//!     bin/plexi-plugin
//! ```
//!
//! # manifest.toml
//!
//! ```toml
//! [plugin]
//! id = "my-pdf-viewer"
//! name = "PDF Viewer"
//! version = "0.1.0"
//! description = "View PDF files inline"
//!
//! [plugin.capabilities]
//! file_types = ["pdf"]       # file extensions this view opens
//! keybinding = "cmd+shift+p" # optional global keybinding (not yet wired)
//! ```

#[path = "manifest_contract.rs"]
mod manifest_contract;
pub use manifest_contract::{ManifestError, ManifestErrorKind};

use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// The current manifest schema version. Bumped whenever a required field is
/// added/removed/renamed so older or newer manifests fail loud at install
/// rather than silently behave wrong. (Issue #308 Phase 2.)
pub const MANIFEST_SCHEMA_VERSION: u32 = 2;

#[derive(Deserialize, Debug, Clone)]
#[serde(try_from = "toml::Table")]
pub struct PluginManifest {
    /// Required schema version — refuses to load if greater than
    /// `MANIFEST_SCHEMA_VERSION`. No serde-default: a manifest that omits
    /// `schema_version` is rejected so contributors notice the contract.
    pub schema_version: u32,
    pub plugin: PluginIdentity,
    pub contributes: Contributions,
    #[serde(default)]
    pub launch: LaunchSection,
    #[serde(default)]
    pub runtime: PluginRuntime,
    /// Canonical secret names this plugin reads via `ctx.secret(...)`. The host
    /// uses this to validate workspace routes at launch and to surface the
    /// missing-secret modal proactively. Empty when omitted.
    #[serde(default)]
    pub secrets: HashMap<String, SecretDecl>,
    /// Optional `[marketplace]` section — visibility, price, and publisher used
    /// by `plexi plugin publish` and the hosted catalog. Absent for a local-only
    /// plugin, which is then treated as free + private and cannot be published
    /// until the author adds this section.
    #[serde(default)]
    pub marketplace: Option<crate::app::marketplace::MarketplaceManifest>,
    /// Optional `[requires]` section — host version compatibility. Absent means
    /// the plugin declares no version requirement and runs on any build.
    #[serde(default)]
    pub requires: Option<RequiresSection>,
    /// Optional `[state]` section — which state scopes the plugin uses. Absent
    /// means the plugin gets the default scope list (`["global"]`).
    #[serde(default)]
    pub state: Option<StateSection>,
    /// `[[cli_operation]]` typed one-shot CLI operations the plugin may request
    /// through host-brokered consent. Validated at check and install by
    /// `crate::app::cli_operation::validate_all`; empty when omitted.
    #[serde(default, rename = "cli_operation")]
    pub cli_operations: Vec<crate::app::cli_operation::CliOperationDecl>,
}

/// Only the current public manifest shape is deserializable. Disk migration is
/// an explicit operation, never an alternate loader or a serde alias.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginManifestWire {
    schema_version: u32,
    plugin: PluginIdentity,
    runtime: PluginRuntime,
    contributes: Contributions,
    #[serde(default)]
    launch: LaunchSection,
    #[serde(default)]
    secrets: HashMap<String, SecretDecl>,
    #[serde(default)]
    marketplace: Option<crate::app::marketplace::MarketplaceManifest>,
    #[serde(default)]
    requires: Option<RequiresSection>,
    #[serde(default)]
    state: Option<StateSection>,
    #[serde(default, rename = "cli_operation")]
    cli_operations: Vec<crate::app::cli_operation::CliOperationDecl>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct Contributions {
    #[serde(default)]
    pub views: Vec<ViewDeclaration>,
    #[serde(default)]
    pub commands: Vec<CommandDeclaration>,
    // Preserve names so later contributions get a contract error before activation.
    #[serde(flatten)]
    unsupported: std::collections::BTreeMap<String, toml::Value>,
}

/// Inert host command declaration. `handler` is a symbolic identifier, never
/// an executable, argv or shell expression. Dispatch belongs to the command registry.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandDeclaration {
    pub id: String,
    pub handler: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ViewDeclaration {
    pub id: String,
    #[serde(default)]
    pub default: bool,
}

/// The one manifest entry point: a removed key is a named error before the
/// typed parse, which would otherwise ignore it in `[launch]` and `[runtime]`.
impl TryFrom<toml::Table> for PluginManifest {
    type Error = ManifestError;

    fn try_from(table: toml::Table) -> Result<Self, Self::Error> {
        Self::parse_value(toml::Value::Table(table))
    }
}

impl TryFrom<PluginManifestWire> for PluginManifest {
    type Error = ManifestError;

    fn try_from(mut wire: PluginManifestWire) -> Result<Self, Self::Error> {
        // The id names the plugin on every log line, state file and grant, so
        // it must hold only the characters state files already require
        // (stint 1344). Checked first: every later error names it.
        if crate::host::state_scope::validate_plugin_id(&wire.plugin.id).is_err() {
            let shown = crate::host::guest_text::shown(&wire.plugin.id);
            return Err(ManifestError::reject(
                &shown,
                "plugin.id",
                ManifestErrorKind::InvalidField(format!(
                    "plugin id '{shown}' must be non-empty and use only A-Z a-z 0-9 . _ - \
                     (no leading '.', no '..')"
                )),
            ));
        }
        let invalid = |field: &str, message: String| {
            ManifestError::reject(
                &wire.plugin.id,
                field,
                ManifestErrorKind::InvalidField(message),
            )
        };
        if wire.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(invalid("schema_version", format!("manifest schema_version must be {MANIFEST_SCHEMA_VERSION}; use [plugin], [runtime] and [[contributes.views]]")));
        }
        if wire.runtime.entry.is_empty() {
            return Err(invalid(
                "runtime.entry",
                "must name the plugin entry file".into(),
            ));
        }
        manifest_contract::validate_capabilities(
            &wire.plugin.id,
            &wire.plugin.capabilities.capabilities,
        )?;
        validate_allowed_hosts(&wire.plugin.capabilities.allowed_hosts)
            .map_err(|message| invalid("plugin.capabilities.allowed_hosts", message))?;
        wire.contributes.validate(&wire.plugin.id)?;
        let prefix = format!("{}.", wire.plugin.id);
        let mut seen = std::collections::HashSet::new();
        let mut defaults = 0;
        for view in &wire.contributes.views {
            if !view.id.starts_with(&prefix)
                || view.id.len() == prefix.len()
                || !seen.insert(&view.id)
            {
                return Err(invalid(
                    "contributes.views.id",
                    format!(
                        "view '{}' must be a unique plugin-namespaced id beginning with '{prefix}'",
                        view.id
                    ),
                ));
            }
            defaults += usize::from(view.default);
        }
        if defaults > 1 {
            return Err(invalid(
                "contributes.views.default",
                "permits at most one default view".into(),
            ));
        }
        wire.plugin.entry.clone_from(&wire.runtime.entry);
        wire.plugin.manifest_type = wire.runtime.kind;
        Ok(Self {
            schema_version: wire.schema_version,
            plugin: wire.plugin,
            runtime: wire.runtime,
            contributes: wire.contributes,
            launch: wire.launch,
            secrets: wire.secrets,
            marketplace: wire.marketplace,
            requires: wire.requires,
            state: wire.state,
            cli_operations: wire.cli_operations,
        })
    }
}

/// Most entries `allowed_hosts` may list.
const MAX_ALLOWED_HOSTS: usize = 32;

/// Every `allowed_hosts` entry is a plain hostname (stint 1489): the list is
/// shown in the consent prompt and becomes the approved grant scope, so it
/// may hold nothing that could pass for prompt text. Letters, digits, `-`
/// and `.`; labels of 1 to 63; at most 253 in all; at most 32 entries.
fn validate_allowed_hosts(hosts: &[String]) -> Result<(), String> {
    if hosts.len() > MAX_ALLOWED_HOSTS {
        return Err(format!(
            "lists {} hosts; at most {MAX_ALLOWED_HOSTS} are allowed",
            hosts.len()
        ));
    }
    for host in hosts {
        let name = host.strip_suffix('.').unwrap_or(host);
        let valid = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            });
        if !valid {
            return Err(format!(
                "'{}' is not a hostname: use letters, digits, '-' and '.', labels of 1 to 63 \
                 characters, at most 253 in all",
                crate::host::guest_text::shown(host)
            ));
        }
    }
    Ok(())
}

impl Contributions {
    pub fn resolve_view(
        &self,
        plugin_id: &str,
        requested: &str,
    ) -> Result<&ViewDeclaration, String> {
        if requested != plugin_id {
            return self
                .views
                .iter()
                .find(|view| view.id == requested)
                .ok_or_else(|| format!("plugin '{plugin_id}' has no declared view '{requested}'"));
        }
        if self.views.len() == 1 {
            return Ok(&self.views[0]);
        }
        if let Some(view) = self.views.iter().find(|view| view.default) {
            return Ok(view);
        }
        Err(if self.views.is_empty() {
            format!("plugin '{plugin_id}' has no view to open")
        } else {
            format!(
                "plugin '{plugin_id}' has no default view; choose: {}",
                self.views
                    .iter()
                    .map(|view| view.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
    }
}

/// v3 state section — `[state]`. Declares the ordered list of state scopes
/// this plugin addresses; the first entry is the plugin's default. Validated at
/// install and launch via [`PluginManifest::state_scopes`] — an unknown scope,
/// an empty list, or a duplicate fails loudly, never a silent fallback
/// (an unvalidated key is the cautionary precedent).
#[derive(Deserialize, Debug, Clone)]
pub struct StateSection {
    /// Required within the section: a present-but-empty `[state]` table is a
    /// manifest error, not a default.
    pub scopes: Vec<String>,
    /// Plugin state is always a JSON object (stint 1864). The key is parsed
    /// only so [`PluginManifest::state_scopes`] can refuse a manifest that
    /// still declares it, with the fix, instead of silently ignoring it.
    #[serde(default)]
    pub format: Option<String>,
}

impl PluginManifest {
    /// The validated `[state] scopes` list. An omitted `[state]` section
    /// yields the default scope list; any invalid declaration is an error.
    /// A `[state] format` key is refused: plugin state is always JSON.
    pub fn state_scopes(&self) -> Result<Vec<crate::host::state_scope::StateScope>, String> {
        let Some(section) = &self.state else {
            return Ok(crate::host::state_scope::default_scopes());
        };
        if let Some(format) = &section.format {
            let markdown = if format == "markdown" {
                " Keep the text under a JSON key instead: Plexi moves existing Markdown \
                 state to {\"document\": \"<text>\"}."
            } else {
                ""
            };
            return Err(format!(
                "manifest [state] format = \"{format}\" is no longer supported: plugin state \
                 is always a JSON object. Delete the format line from [state] in \
                 manifest.toml.{markdown}"
            ));
        }
        crate::host::state_scope::parse_scopes(&section.scopes)
    }
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct PluginRuntime {
    pub kind: ManifestType,
    pub entry: String,
    #[serde(default)]
    pub execution: RuntimeExecution,
    #[serde(default)]
    pub python_compat: Option<bool>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeExecution {
    #[default]
    Local,
    Cloud,
    PreferredLocal,
}

impl RuntimeExecution {
    /// Manifest wire spelling (`kebab-case`), used in launch-gate error text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
            Self::PreferredLocal => "preferred-local",
        }
    }
}

/// `[requires]` manifest section — host version compatibility.
///
/// `plexi_min` is a hard floor (host below it refuses to install/run);
/// `plexi_max` is a soft ceiling (host above it warns the plugin may be
/// superseded, but still runs). See `crate::app::host_version`.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct RequiresSection {
    #[serde(default)]
    pub plexi_min: Option<String>,
    #[serde(default)]
    pub plexi_max: Option<String>,
}

/// A `[secrets]` table entry from manifest.toml. `required` is **required**
/// (no serde default) — plugins must explicitly state whether the host should
/// block on the missing-secret modal at launch.
#[derive(Deserialize, Debug, Clone)]
pub struct SecretDecl {
    pub required: bool,
    #[serde(default)]
    pub description: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct PluginIdentity {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub entry: String,
    /// Required. Selects host rendering / pane behaviour:
    ///
    /// - `App` (`type = "plugin"`): the host renders the plugin's draw canvas. The
    ///   default for nearly every Plexi plugin — UI is freeform, the plugin emits
    ///   `Rect`/`Text`/etc.
    ///
    /// No `serde(default)` — every manifest must declare its type explicitly.
    /// Discipline matches `schema_version` (issue #308 Phase 2).
    #[serde(skip)]
    pub manifest_type: ManifestType,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    /// App author name or org.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,

    /// Keyword tags for discovery (e.g. ["productivity", "ai", "audio"]).
    #[serde(default)]
    pub tags: Vec<String>,

    /// Source repository URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,

    /// Python package dependencies. Installed via `uv pip install` at install time
    /// into a per-plugin venv at `<plugin_dir>/.venv`. Empty when omitted.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

/// Manifest `[plugin] type` field — chooses the host rendering surface for
/// the pane. Required; no `serde(default)`.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ManifestType {
    /// Standard draw-canvas plugin. Host renders whatever the plugin draws.
    #[default]
    #[serde(rename = "python")]
    Python,
    /// WASM component plugin. Host loads the manifest entry through wasmtime.
    Wasm,
}

/// Newtype for `[launch] notification_scope` in manifest.toml. Deserialises
/// from `"window"` | `"context"` | `"global"`. Default is `window` — the most
/// restrictive scope and the pre-525 behaviour for plugins that don't declare it.
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "snake_case")]
pub enum DefaultNotifyScope {
    #[default]
    Window,
    Context,
    Global,
}

impl From<DefaultNotifyScope> for plexi_protocol::NotifyScope {
    fn from(d: DefaultNotifyScope) -> Self {
        match d {
            DefaultNotifyScope::Window => plexi_protocol::NotifyScope::Window,
            DefaultNotifyScope::Context => plexi_protocol::NotifyScope::Context,
            DefaultNotifyScope::Global => plexi_protocol::NotifyScope::Global,
        }
    }
}

/// v3 capability section — `[plugin.capabilities]`. Holds launch capabilities,
/// file type metadata, allowed network hosts, and WASM-specific review
/// metadata. Launch-time layout + grouping moved to `[launch]`.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub file_types: Vec<String>,
    /// Capability IDs from `permissions::capability_ids`. Unknown and
    /// reserved-unserved IDs fail manifest admission before activation.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// WASM-specific capability review metadata. This does not drive launch
    /// grants; runtime grants still come from `capabilities` and request-time
    /// raw WASM decisions.
    #[serde(default)]
    pub wasm: WasmCapabilityReview,
    /// Hosts this plugin is allowed to reach via net.http.
    /// Empty list = unrestricted (allow any host).
    /// Each entry is a plain hostname (`validate_allowed_hosts`); it also
    /// covers its subdomains (`services::http_host_allowed`).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

/// `[plugin.capabilities.wasm]` review metadata for WASM components.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct WasmCapabilityReview {
    /// Raw WASM capability ids the plugin needs for its intended baseline behavior.
    #[serde(default)]
    pub required: Vec<String>,
    /// Raw WASM capability ids the plugin can request for optional workflows.
    #[serde(default)]
    pub optional: Vec<String>,
}

/// v3 launch section — `[launch]`. Controls pane placement, share, grouping,
/// and keyboard capture when the host spawns this plugin. All fields optional.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct LaunchSection {
    /// Where this plugin's notifications surface. `"window"` (default) shows
    /// notifications only when the plugin's window is active. `"context"` shows
    /// them whenever the user is in the same sidebar context. `"global"` always
    /// surfaces them regardless of active context — use for stand-up reminders,
    /// timers, and monitoring dashboards.
    #[serde(default)]
    pub notification_scope: DefaultNotifyScope,
    /// Minimum pane width (logical px). Below this the host renders a "too small"
    /// placeholder instead of the plugin. None = use host default (120).
    #[serde(default)]
    pub min_width: Option<f32>,
    /// Minimum pane height (logical px). Rarely set — content scrolls vertically.
    /// None = use host default (80).
    #[serde(default)]
    pub min_height: Option<f32>,
    /// The plugin's natural launch placement — the spatial disposition the host
    /// uses when a caller does not specify one (#2283). Uses the host's layout-
    /// hint vocabulary verbatim: `overlay` (default), `split_right`/`split_h`,
    /// `split_below`/`split_v`, `split_left`, `split_above`, `tab`,
    /// `new_window`. `None` = host default (`overlay`). Validated at query time
    /// by [`PluginRegistry::placement_for`]; an unrecognized value is ignored with
    /// a warning so a typo cannot wedge a launch.
    #[serde(default)]
    pub placement: Option<String>,
    /// What the host does when this plugin is launched while an instance already
    /// exists (#0336). One of [`VALID_ON_LAUNCH`]: `focus_existing` (one
    /// instance globally — relaunch focuses it, jumping context if needed),
    /// `focus_existing_in_context` (one instance per context — relaunch focuses
    /// the instance in the caller's context, else spawns one there), or
    /// `always_new` (default; every launch spawns fresh). Unlike `placement`,
    /// an unknown value fails install loudly (validated in [`PluginRegistry::load_plugin`])
    /// per the config-fails-loud philosophy; a dedup typo must never silently
    /// degrade to `always_new`. Resolved at launch via [`OnLaunchPolicy`].
    #[serde(default)]
    pub on_launch: Option<String>,
}

/// How the host resolves a launch request when an instance of the plugin is
/// already open (`[launch] on_launch`, #0336). Duplicate instances (under
/// `always_new`) each subscribe to the event bus independently, so event
/// delivery stays sound; instance identity is the host-stamped pane id, never
/// a self-assigned id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnLaunchPolicy {
    /// One instance globally. A relaunch focuses the existing pane, jumping to
    /// its context if it lives in a different one.
    FocusExisting,
    /// One instance per context. A relaunch focuses the instance in the
    /// caller's context if present, otherwise spawns one there.
    FocusExistingInContext,
    /// Every launch spawns a fresh instance. Default — matches historical
    /// behavior, so the field is purely additive.
    #[default]
    AlwaysNew,
}

impl OnLaunchPolicy {
    /// Parse a manifest `on_launch` string. `Err` = unknown value; callers turn
    /// that into a loud install-time failure (never a silent fallback).
    pub fn parse(value: &str) -> Result<Self, ()> {
        match value {
            "focus_existing" => Ok(Self::FocusExisting),
            "focus_existing_in_context" => Ok(Self::FocusExistingInContext),
            "always_new" => Ok(Self::AlwaysNew),
            _ => Err(()),
        }
    }
}

/// The valid `[launch] on_launch` policy strings. Kept in one place so the
/// manifest validator, the launch path, and the author docs agree.
pub const VALID_ON_LAUNCH: &[&str] = &["focus_existing", "focus_existing_in_context", "always_new"];

/// The host layout-hint vocabulary a plugin's `[launch] placement` may declare.
/// Kept in one place so the manifest validator and the launch path agree.
pub const VALID_PLACEMENTS: &[&str] = &[
    "overlay",
    "split_h",
    "split_right",
    "split_v",
    "split_below",
    "split_left",
    "split_above",
    "tab",
    "zoom",
    "new_window",
];

/// Where a discovered registry entry came from. Used for shadow-logging at
/// `info` level so users can trace which copy of an id won discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    /// `~/.plexi-<channel>/plugins/<id>/`
    Global,
    /// `<workspace_root>/.plexi/plugins/<id>/`
    LocalPlugin,
    /// `<workspace_root>/.plexi/agents/<id>/`
    LocalAgent,
}

impl RegistrySource {
    fn label(self) -> &'static str {
        match self {
            RegistrySource::Global => "global",
            RegistrySource::LocalPlugin => "local-plugin",
            RegistrySource::LocalAgent => "local-agent",
        }
    }
}

/// A discovered but not-yet-launched plugin.
#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub manifest: PluginIdentity,
    pub runtime: PluginRuntime,
    pub contributes: Contributions,
    pub launch: LaunchSection,
    /// Canonical secret names this plugin declares in its `[secrets]` table
    /// (issue #322). Used by the host to validate workspace routes and
    /// surface the missing-secret prompt at first launch.
    pub secrets: HashMap<String, SecretDecl>,
    pub bin_path: PathBuf,
    /// Root directory of this plugin's installation (the directory containing
    /// `manifest.toml`). Set by `load_plugin`; used by uninstall and hot-reload.
    pub plugin_dir: PathBuf,
    /// Which discovery layer this entry came from. Set by `scan_dir`; the
    /// value returned by `load_plugin` is a placeholder and is overwritten at
    /// insert time.
    pub source: RegistrySource,
    /// For `LocalPlugin`/`LocalAgent` entries: the workspace root they belong to.
    /// `None` for global entries.
    pub workspace_root: Option<PathBuf>,
    /// Validated `[state] scopes` from the manifest, ordered; the first entry
    /// is the plugin's default scope. The default scope list when `[state]` is
    /// omitted.
    pub state_scopes: Vec<crate::host::state_scope::StateScope>,
    /// Whether the manifest declared a `[state]` section at all — lets
    /// tooling distinguish an explicit `scopes = ["global"]` from the
    /// implicit default.
    pub state_declared: bool,
    /// SHA-256 of the manifest bytes this entry was parsed from. A start
    /// compares it with the captured image's manifest, so the declarations
    /// in hand are the ones the guest's image carries (stint 1279 A3).
    pub manifest_sha256: [u8; 32],
}

/// A plugin directory the scan found but did not load: its manifest failed
/// to parse or validate, or it claims a command another plugin owns. Kept as
/// data so `plexi plugin list` can show it; it is never loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedPlugin {
    /// The `[plugin] id` the manifest declares, when it can be read at all.
    pub id: Option<String>,
    pub dir: PathBuf,
    pub source: RegistrySource,
    pub error: String,
}

impl SkippedPlugin {
    /// Explain why an installed plugin cannot be used, for CLI and host callers.
    pub(crate) fn load_error(&self, id: &str) -> String {
        let message = format!(
            "plugin '{}' is installed at {} but could not be loaded: {}",
            crate::host::guest_text::shown(id),
            self.dir.display(),
            self.error
        );
        log::info!("plugin lookup refused: {message}");
        message
    }
}

/// Two or more plugins in the winning scope declare one file type, and no
/// `[file_handlers]` entry picks between them (stint 2071).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub struct FileTypeConflict {
    pub file_type: String,
    /// The plugin that opens the type: the first of `claimants`.
    pub winner: String,
    /// Plugin ids, sorted.
    pub claimants: Vec<String>,
}

impl std::fmt::Display for FileTypeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "file type '{ext}' is declared by plugins {}; {} opens it. To choose, set \
             [file_handlers].{ext} = \"app:<plugin id>\" in config.toml",
            self.claimants.join(", "),
            self.winner,
            ext = crate::host::guest_text::shown(&self.file_type),
        )
    }
}

pub struct PluginRegistry {
    /// All discovered plugins keyed by their id.
    plugins: HashMap<String, InstalledPlugin>,
    /// Plugin directories the scan could not load, in scan order.
    skipped: Vec<SkippedPlugin>,
    /// The workspace root the local scan was done for. `None` when no local
    /// plugins were scanned (either no workspace or workspace has no plugins dir).
    /// Used by the palette to detect when a rescan is needed.
    pub loaded_workspace: Option<PathBuf>,
}

impl PluginRegistry {
    pub(crate) fn empty() -> Self {
        Self {
            plugins: HashMap::new(),
            skipped: Vec::new(),
            loaded_workspace: None,
        }
    }

    /// Scan global plugins then walk up from `cwd` looking for a `.plexi/` directory;
    /// if found, also scan its `plugins/` and `agents/` subdirs. Local entries shadow
    /// global ones with the same id (a single info-level log line per shadow).
    pub fn load(cwd: &Path) -> Self {
        if crate::config::PlexiConfig::load()
            .core_only
            .unwrap_or(false)
        {
            return Self::empty();
        }
        let global_dir = plugins_dir();
        // Checked before plugins/ is created: the old layout's fix needs it
        // to be absent.
        if let Some(Err(error)) = global_dir.parent().map(super::retired_layout::check) {
            let mut registry = Self::empty();
            registry.refuse_retired_layout(error, RegistrySource::Global);
            return registry;
        }
        if !global_dir.exists() {
            if let Err(e) = std::fs::create_dir_all(&global_dir) {
                log::warn!("PluginRegistry: could not create global plugins dir: {e}");
            }
        }
        Self::load_with_global(cwd, &global_dir)
    }

    /// Same as [`load`], but with an explicit global plugins directory. Used by
    /// tests so they can stage a fake `~/.plexi-<channel>/plugins/` without
    /// touching the real one.
    ///
    /// Discovery metadata only (stint 1398): an untrusted or not-yet-allowed
    /// plugin is listed with its views, and whether it may run is decided when
    /// a live guest starts (`host::plugin_admission`).
    pub fn load_with_global(cwd: &Path, global_dir: &Path) -> Self {
        let channel_dir = registry_config_dir();
        let mut registry = Self {
            plugins: HashMap::new(),
            skipped: Vec::new(),
            loaded_workspace: None,
        };

        if global_dir.file_name().is_some_and(|name| name == "plugins") {
            if let Some(root) = global_dir.parent() {
                if let Err(error) = super::retired_layout::check(root) {
                    registry.refuse_retired_layout(error, RegistrySource::Global);
                    return registry;
                }
            }
        }

        if global_dir.is_dir() {
            registry.scan_dir(global_dir, RegistrySource::Global, None);
        }

        // Local plugins + agents — only scanned when a workspace root exists.
        // `<channel_dir>/plugins/` is scanned first, then `<channel_dir>/agents/`;
        // both shadow global, and a colliding id between local plugins and local
        // agents lets the agent win (scanned later).
        if let Some(root) = resolve_workspace_root_with_channel(cwd, &channel_dir) {
            registry.loaded_workspace = Some(root.clone());
            if let Err(error) = super::retired_layout::check(&root.join(&channel_dir)) {
                registry.refuse_retired_layout(error, RegistrySource::LocalPlugin);
                return registry;
            }
            let local_apps = root.join(&channel_dir).join("plugins");
            if local_apps.is_dir() {
                registry.scan_dir(&local_apps, RegistrySource::LocalPlugin, Some(root.clone()));
            }
            let local_agents = root.join(&channel_dir).join("agents");
            if local_agents.is_dir() {
                registry.scan_dir(&local_agents, RegistrySource::LocalAgent, Some(root));
            }
        }

        registry
    }

    /// Report a refused tier on stderr and as a skipped entry per package it
    /// holds, so listing or launching one of them names the path and the fix.
    /// A path that holds no package is its own entry.
    fn refuse_retired_layout(
        &mut self,
        error: super::retired_layout::RetiredLayout,
        source: RegistrySource,
    ) {
        eprintln!("{error}");
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&error.path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        if dirs.is_empty() {
            dirs.push(error.path.clone());
        }
        let error = error.to_string();
        self.skipped
            .extend(dirs.into_iter().map(|dir| SkippedPlugin {
                id: None,
                dir,
                source,
                error: error.clone(),
            }));
    }

    /// Plugin directories found but not loaded, each with its error.
    pub fn skipped(&self) -> &[SkippedPlugin] {
        &self.skipped
    }

    /// Why the plugin `plugin_id` was found but not loaded, if it was: the
    /// entry whose manifest declares that id, or whose directory has that
    /// name when the manifest's id cannot be read.
    pub fn skipped_reason(&self, plugin_id: &str) -> Option<&SkippedPlugin> {
        self.skipped.iter().find(|entry| match &entry.id {
            Some(id) => id == plugin_id,
            None => entry.dir.file_name().is_some_and(|name| name == plugin_id),
        })
    }

    /// Look up an installed entry by id (returns `None` if not discovered).
    pub fn get(&self, id: &str) -> Option<&InstalledPlugin> {
        self.plugins.get(id)
    }

    /// Scan one directory of manifest-bearing subdirs, inserting discovered
    /// entries. Calls made later in `load()` shadow earlier ones; on shadow
    /// the displaced entry's source is logged so users can debug discovery.
    fn scan_dir(&mut self, dir: &Path, source: RegistrySource, workspace_root: Option<PathBuf>) {
        let read_dir = match std::fs::read_dir(dir) {
            Ok(d) => d,
            Err(e) => {
                log::warn!("PluginRegistry: failed to read {:?}: {e}", dir);
                return;
            }
        };

        // Collected rather than logged per-entry (stint 0417): a channel with
        // several unbundled example/dev plugins produced a dozen WARN lines per
        // rescan, drowning real signal. One summary line names them all.
        let mut skipped: Vec<SkippedPlugin> = Vec::new();

        for entry in read_dir.flatten() {
            let entry_dir = entry.path();
            if !entry_dir.is_dir() {
                continue;
            }

            match self.load_plugin(&entry_dir) {
                Ok(installed) => {
                    let id = installed.manifest.id.clone();
                    // A bundled id, and the views it contributes, is indexed only
                    // from the designated, verified profile root. A local source
                    // never owns one, whatever its path resolves to (stint 1398).
                    let reserved = if source == RegistrySource::Global {
                        crate::host::plugin_admission::verify_reserved_profile_entry(
                            &id, &entry_dir, dir,
                        )
                        .err()
                    } else {
                        crate::host::plugin_admission::reserved_id(&id, &entry_dir).err()
                    };
                    if let Some(refusal) = reserved {
                        skipped.push(SkippedPlugin {
                            id: Some(id),
                            dir: entry_dir,
                            source,
                            error: refusal.to_string(),
                        });
                        continue;
                    }
                    log::debug!(
                        "PluginRegistry: contract id={} python_compat={:?} min_size={:?}x{:?} secrets={} state_scopes={:?} state_declared={}",
                        id,
                        installed.runtime.python_compat,
                        installed.launch.min_width,
                        installed.launch.min_height,
                        installed.secrets.len(),
                        installed.state_scopes,
                        installed.state_declared,
                    );
                    if let Some(existing) = self.plugins.get(&id) {
                        if source != existing.source {
                            log::warn!(
                                "PluginRegistry: '{}' — {} entry (from {:?}) shadows {} entry (from {:?})",
                                id,
                                source.label(),
                                entry_dir,
                                existing.source.label(),
                                existing.bin_path.parent().unwrap_or(&existing.bin_path),
                            );
                        } else {
                            log::debug!(
                                "PluginRegistry: {} entry '{}' (from {:?}) shadows {} entry from {:?}",
                                source.label(),
                                id,
                                entry_dir,
                                existing.source.label(),
                                existing.bin_path.parent().unwrap_or(&existing.bin_path),
                            );
                        }
                    } else {
                        log::debug!(
                            "PluginRegistry: loaded {} entry '{}' from {:?}",
                            source.label(),
                            id,
                            entry_dir,
                        );
                    }
                    let collision = self.plugins.values().find_map(|existing| {
                        installed
                            .contributes
                            .check_command_owner(&id, &existing.manifest.id, &existing.contributes)
                            .err()
                    });
                    if let Some(error) = collision {
                        skipped.push(SkippedPlugin {
                            id: Some(id.clone()),
                            dir: entry_dir,
                            source,
                            error: error.to_string(),
                        });
                        continue;
                    }
                    self.plugins.insert(
                        id.clone(),
                        InstalledPlugin {
                            source,
                            workspace_root: workspace_root.clone(),
                            ..installed
                        },
                    );
                }
                Err(e) => {
                    // Runtime agents (AGENT.md + settings.toml, no manifest)
                    // legitimately share `<channel_dir>/agents/` with
                    // manifest-bearing pane agents — not a broken plugin.
                    if !entry_dir.join("manifest.toml").is_file()
                        && entry_dir.join("settings.toml").is_file()
                    {
                        log::debug!(
                            "PluginRegistry: {:?} is a runtime agent dir, not a plugin — skipping",
                            entry_dir.file_name()
                        );
                    } else {
                        skipped.push(SkippedPlugin {
                            id: declared_plugin_id(&entry_dir),
                            dir: entry_dir,
                            source,
                            error: e,
                        });
                    }
                }
            }
        }

        if !skipped.is_empty() {
            log::warn!(
                "PluginRegistry: skipped {} entr{} in {:?}: {}",
                skipped.len(),
                if skipped.len() == 1 { "y" } else { "ies" },
                dir,
                skipped
                    .iter()
                    .map(|entry| format!("{:?}: {}", entry.dir.file_name(), entry.error))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            self.skipped.extend(skipped);
        }
    }

    pub(crate) fn load_plugin(&self, plugin_dir: &PathBuf) -> Result<InstalledPlugin, String> {
        let manifest_path = plugin_dir.join("manifest.toml");
        let manifest_str = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("no manifest.toml: {e}"))?;

        let manifest =
            PluginManifest::parse(&manifest_str).map_err(|e| format!("invalid manifest: {e}"))?;

        if manifest.schema_version > MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "manifest schema_version = {} is newer than this Plexi build supports (max {}); \
                 update Plexi to install this plugin",
                manifest.schema_version, MANIFEST_SCHEMA_VERSION
            ));
        }

        // #0336: an unknown `[launch] on_launch` policy fails install loudly.
        // Unlike `placement` (query-time warn-and-ignore), a silent fallback to
        // `always_new` would hide a dedup typo and spawn duplicate singletons.
        if let Some(mode) = &manifest.launch.on_launch {
            if OnLaunchPolicy::parse(mode).is_err() {
                return Err(format!(
                    "manifest [launch] on_launch = '{mode}' is not a valid policy; \
                     valid values: {}",
                    VALID_ON_LAUNCH.join(", ")
                ));
            }
        }

        // An invalid `[state]` declaration fails install
        // loudly, same discipline as capabilities and on_launch above: a typo
        // silently creating an unreachable scope would orphan the plugin's data.
        // The launch path reuses these validated values from the resolver's
        // parse (`PythonLaunchConfig::from_resolved`, stint 1733).
        let state_scopes = manifest.state_scopes()?;
        let state_declared = manifest.state.is_some();

        let bin_path = resolve_entry(
            plugin_dir,
            &manifest.plugin.entry,
            manifest.plugin.manifest_type,
        )?;

        for (name, decl) in &manifest.secrets {
            log::debug!(
                "PluginRegistry: {} declares secret '{name}' (required={}, description=\"{}\")",
                manifest.plugin.id,
                decl.required,
                decl.description,
            );
        }

        Ok(InstalledPlugin {
            manifest: manifest.plugin,
            runtime: manifest.runtime,
            contributes: manifest.contributes,
            launch: manifest.launch,
            secrets: manifest.secrets,
            bin_path,
            plugin_dir: plugin_dir.clone(),
            // Placeholders — `scan_dir` overwrites both with real values.
            source: RegistrySource::Global,
            workspace_root: None,
            state_scopes,
            state_declared,
            manifest_sha256: <sha2::Sha256 as sha2::Digest>::digest(manifest_str.as_bytes()).into(),
        })
    }

    /// List all installed plugins.
    pub fn list(&self) -> Vec<&InstalledPlugin> {
        let mut plugins: Vec<_> = self.plugins.values().collect();
        plugins.sort_by_key(|a| &a.manifest.name);
        plugins
    }

    /// The plugin's natural launch placement (`[launch].placement`), validated
    /// against [`VALID_PLACEMENTS`]. Returns `None` when unset, unknown, or the
    /// plugin is not installed — callers then fall back to the host default
    /// (`overlay`). An unrecognized value is logged so a manifest typo is
    /// visible rather than silently dropped (#2283).
    pub fn placement_for(&self, plugin_id: &str) -> Option<String> {
        let placement = self.plugins.get(plugin_id)?.launch.placement.clone()?;
        if VALID_PLACEMENTS.contains(&placement.as_str()) {
            Some(placement)
        } else {
            log::warn!(
                "PluginRegistry: plugin '{plugin_id}' declares unknown [launch] placement \
                 '{placement}' — ignoring; valid: {VALID_PLACEMENTS:?}"
            );
            None
        }
    }

    /// The plugin's manifest-declared launch dedup policy (`[launch] on_launch`,
    /// #0336). Defaults to [`OnLaunchPolicy::AlwaysNew`] when unset or the plugin
    /// is not installed. The value is validated loudly at install time, so a
    /// parse miss here can only mean the plugin predates validation — treat it as
    /// the default rather than panicking.
    pub fn on_launch_for(&self, plugin_id: &str) -> OnLaunchPolicy {
        self.plugins
            .get(plugin_id)
            .and_then(|a| a.launch.on_launch.as_deref())
            .and_then(|mode| OnLaunchPolicy::parse(mode).ok())
            .unwrap_or_default()
    }

    /// The registry id of the plugin that declares `[capabilities].file_types`
    /// for this extension, if any. `ext` is matched lowercase, without a
    /// leading dot. Backs resolution tier (b) of the File Explorer open path
    /// (#2283).
    pub fn handler_for_ext(&self, ext: &str) -> Option<&str> {
        self.file_type_claimants(ext).first().copied()
    }

    /// The plugins that declare `ext` in the winning scope, sorted by id: the
    /// workspace's plugins and agents if any declares it, else the global
    /// ones. Read from the loaded plugins, so a shadowed, skipped or removed
    /// plugin has no claim.
    fn file_type_claimants(&self, ext: &str) -> Vec<&str> {
        let ext = ext.to_lowercase();
        let (mut global, mut local) = (Vec::new(), Vec::new());
        for (id, plugin) in &self.plugins {
            let types = &plugin.manifest.capabilities.file_types;
            if types.iter().any(|declared| declared.to_lowercase() == ext) {
                match plugin.source {
                    RegistrySource::Global => global.push(id.as_str()),
                    RegistrySource::LocalPlugin | RegistrySource::LocalAgent => {
                        local.push(id.as_str())
                    }
                }
            }
        }
        let mut claimants = if local.is_empty() { global } else { local };
        claimants.sort_unstable();
        claimants
    }

    /// Every contested file type that `file_handlers` does not settle, sorted
    /// by type.
    pub fn file_type_conflicts(
        &self,
        file_handlers: Option<&HashMap<String, String>>,
    ) -> Vec<FileTypeConflict> {
        let declared: BTreeSet<String> = self
            .plugins
            .values()
            .flat_map(|plugin| &plugin.manifest.capabilities.file_types)
            .map(|ext| ext.to_lowercase())
            .collect();
        declared
            .into_iter()
            .filter(|ext| super::file_handlers::spec_for_ext(file_handlers, ext).is_none())
            .filter_map(|file_type| {
                let claimants = self.file_type_claimants(&file_type);
                let [winner, _, ..] = claimants[..] else {
                    return None;
                };
                Some(FileTypeConflict {
                    winner: winner.to_string(),
                    claimants: claimants.iter().map(ToString::to_string).collect(),
                    file_type,
                })
            })
            .collect()
    }

    /// Return the manifest-declared notification scope for a plugin.
    /// Defaults to `Window` when the manifest omits `[launch] notification_scope`.
    pub fn default_notification_scope_for(&self, plugin_id: &str) -> plexi_protocol::NotifyScope {
        self.plugins
            .get(plugin_id)
            .map(|a| a.launch.notification_scope.clone().into())
            .unwrap_or(plexi_protocol::NotifyScope::Window)
    }

    /// Check whether a plugin's declared capabilities are satisfiable by the
    /// current config. Returns human-readable missing-capability descriptions.
    /// Empty = all satisfied. Does not spawn the process.
    pub fn check_config_capabilities(
        &self,
        id: &str,
        config: &crate::config::PlexiConfig,
    ) -> Vec<String> {
        let Some(installed) = self.plugins.get(id) else {
            return vec![];
        };
        let mut missing = Vec::new();
        for cap_str in &installed.manifest.capabilities.capabilities {
            let Ok(cap) = crate::app::permissions::Capability::try_from(cap_str.as_str()) else {
                continue;
            };
            if let Some(reason) = cap.config_missing_reason(config) {
                missing.push(reason);
            }
        }
        missing
    }
}

/// The `[plugin] id` a plugin directory's manifest declares, read without
/// validating the rest of the manifest; `None` when it cannot be read.
pub(crate) fn declared_plugin_id(plugin_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(plugin_dir.join("manifest.toml")).ok()?;
    let value: toml::Value = toml::from_str(&raw).ok()?;
    value.get("plugin")?.get("id")?.as_str().map(str::to_owned)
}

/// Returns the path to the global plugins directory: `~/.plexi/plugins/`.
pub fn plugins_dir() -> PathBuf {
    crate::config::config_dir().join("plugins")
}

/// Every plugin id installed in the global plugins directory, sorted. The listing
/// surface for shell completion and any other caller that needs the installed
/// set by name rather than by path.
pub fn installed_plugin_ids() -> Vec<String> {
    let dir = plugins_dir();
    let Ok(read) = std::fs::read_dir(&dir) else {
        log::debug!("registry: no readable plugins dir at {dir:?}");
        return Vec::new();
    };
    let mut ids: Vec<String> = read
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    ids.sort();
    ids
}

/// Return the plugins dir scoped to `workspace_root` for the current channel.
/// Workspace plugins live at `<workspace_root>/<channel_dir>/plugins/`.
pub fn workspace_plugins_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(registry_config_dir()).join("plugins")
}

/// Detect the channel config dir name from the running binary name.
/// Mirrors the logic in `config_dir_name()` (config.rs) but without the
/// PROFILE_OVERRIDE global, which is private to that module.
fn registry_config_dir() -> String {
    crate::config::workspace_channel_dir()
}

/// Walk up from `start` toward the filesystem root looking for the nearest
/// ancestor that contains a channel config directory (e.g. `.plexi-alpha/`
/// for the alpha build, `.plexi/` for stable). Returns that ancestor (the
/// workspace root), or `None` if no matching directory is found before root.
///
/// The home directory is **not** treated as a workspace root. Both `$HOME`
/// and the login home from the passwd database are stops: `~/.plexi-<channel>/`
/// is the global config dir, which lives next to `~`, not inside it. A
/// private `$HOME` does not make the real login home a workspace.
pub fn resolve_workspace_root(start: &Path) -> Option<PathBuf> {
    resolve_workspace_root_with_channel(start, &registry_config_dir())
}

/// Apply workspace discovery's home exclusions to an already-bound root.
pub(crate) fn is_workspace_root_candidate(root: &Path) -> bool {
    root.is_absolute() && workspace_walk_stops().is_ok_and(|stops| !is_walk_stop(root, &stops))
}

/// Returns the directories that [`load`] would scan for the given `cwd`.
/// Passed to `plugin_registry_watcher::start()` so the watcher follows the same
/// workspace detection as the registry. The workspace channel root is included
/// to catch first-time creation of `plugins/` or `agents/`; the host restarts the
/// watcher after each reload so those new child dirs become direct watches.
pub fn registry_watch_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![plugins_dir()];
    let channel_dir = registry_config_dir();
    if let Some(root) = resolve_workspace_root_with_channel(cwd, &channel_dir) {
        let channel_root = root.join(&channel_dir);
        dirs.push(channel_root.clone());
        dirs.push(channel_root.join("plugins"));
        dirs.push(channel_root.join("agents"));
    }
    dirs
}

pub(crate) fn resolve_workspace_root_with_channel(
    start: &Path,
    channel_dir: &str,
) -> Option<PathBuf> {
    try_resolve_workspace_root_with_channel(start, channel_dir)
        .map_err(report_workspace_walk_error)
        .ok()
        .flatten()
}

/// Resolve a workspace without treating failed home discovery as "no workspace".
/// Write commands propagate this error before choosing a destination.
pub(crate) fn try_resolve_workspace_root_with_channel(
    start: &Path,
    channel_dir: &str,
) -> Result<Option<PathBuf>, String> {
    let stops = workspace_walk_stops()?;
    Ok(resolve_workspace_root_stopping_at(
        start,
        channel_dir,
        &stops,
    ))
}

/// Directories that are never a workspace root.
///
/// `$HOME` (`dirs::home_dir`) is one. The login home from the passwd database
/// is the other: an installed check exports a private `HOME`, and the
/// real login home still contains `~/.plexi-<channel>` from the installed
/// binary. That profile directory is not a workspace. Stopping only at the
/// overridden `$HOME` made the login home look like one.
pub(crate) fn workspace_walk_stops() -> Result<Vec<PathBuf>, String> {
    let mut stops = Vec::new();
    if let Some(home) = effective_home_dir() {
        stops.push(home);
    }
    if let Some(login) = effective_login_home() {
        if !stops.iter().any(|have| paths_same(have, &login)) {
            stops.push(login);
        }
    }
    if stops.is_empty() {
        let error = "workspace walk refused: HOME lookup (dirs::home_dir) and login-home lookup both failed; set HOME to your home directory".to_string();
        log::info!("{error}");
        return Err(error);
    }
    Ok(stops)
}

/// Optional discovery APIs retain their shape, but surface lookup errors and
/// return no workspace. They must never retry an unbounded walk.
fn report_workspace_walk_error(error: String) {
    eprintln!("error: {error}");
}

fn effective_home_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if TEST_HOME_LOOKUPS_FAIL.with(|fail| fail.get()) {
        return None;
    }
    dirs::home_dir()
}

fn effective_login_home() -> Option<PathBuf> {
    #[cfg(test)]
    if TEST_HOME_LOOKUPS_FAIL.with(|fail| fail.get()) {
        return None;
    }
    #[cfg(test)]
    if let Some(login) = TEST_LOGIN_HOME.with(|c| c.borrow().clone()) {
        return Some(login);
    }
    crate::config::profile_home::login_home_dir()
}

#[cfg(test)]
thread_local! {
    static TEST_HOME_LOOKUPS_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Per-thread login home for tests. The passwd database cannot be pointed
    /// at a temp dir, so a test that needs "`$HOME` is not the login home"
    /// names the login home here and leaves `$HOME` alone.
    static TEST_LOGIN_HOME: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard that clears the per-thread test login home on drop.
#[cfg(test)]
pub(crate) struct TestLoginHomeGuard;

#[cfg(test)]
impl Drop for TestLoginHomeGuard {
    fn drop(&mut self) {
        TEST_LOGIN_HOME.with(|c| *c.borrow_mut() = None);
    }
}

/// Name the login home for the current test thread. Hold the guard for the
/// duration of the test.
#[cfg(test)]
pub(crate) fn set_test_login_home(path: &Path) -> TestLoginHomeGuard {
    TEST_LOGIN_HOME.with(|c| *c.borrow_mut() = Some(path.to_path_buf()));
    TestLoginHomeGuard
}

/// Inject failure of both lookup providers without changing process environment.
#[cfg(test)]
pub(crate) fn fail_test_home_lookups() -> impl Drop {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_HOME_LOOKUPS_FAIL.with(|fail| fail.set(false));
        }
    }
    TEST_HOME_LOOKUPS_FAIL.with(|fail| fail.set(true));
    Guard
}

/// Bound the isolated lookup-failure child so a regression cannot hang the suite.
#[cfg(test)]
pub(crate) fn wait_for_home_lookup_test(mut child: std::process::Child) -> std::process::Output {
    let deadline = std::time::Instant::now()
        + crate::testing::load_aware_timeout(std::time::Duration::from_secs(30));
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("home lookup regression child timed out");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn is_walk_stop(path: &Path, stops: &[PathBuf]) -> bool {
    stops.is_empty() || stops.iter().any(|stop| paths_same(path, stop))
}

fn paths_same(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn resolve_workspace_root_stopping_at(
    start: &Path,
    channel_dir: &str,
    stops: &[PathBuf],
) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        // Home dir is never a workspace root. Check this BEFORE the channel dir so that
        // ~/.plexi/ (the stable global config dir) doesn't trigger a false positive
        // when the focused pane is at ~/. Without this guard ordering, PR/alpha builds
        // would silently load stable plugin code from ~/.plexi/plugins/ instead of their own
        // channel's plugins whenever the terminal cwd is ~/. (issue #1064)
        if is_walk_stop(&current, stops) {
            return None;
        }
        if current.join(channel_dir).is_dir() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Walk up from `start` toward the filesystem root looking for the nearest
/// ancestor that contains `.plexi/agents/` (or a legacy channel `agents/`
/// directory), stopping at `$HOME` / login home. Used by `plexi agent` lookup
/// verbs (`list`, `show`, `spawn`).
pub fn resolve_agent_lookup_workspace_root(start: &Path) -> Option<PathBuf> {
    let stops = workspace_walk_stops()
        .map_err(report_workspace_walk_error)
        .ok()?;
    resolve_agent_lookup_workspace_root_stopping_at(start, &stops)
}

pub(crate) fn resolve_agent_lookup_workspace_root_stopping_at(
    start: &Path,
    stops: &[PathBuf],
) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if is_walk_stop(&current, stops) {
            return None;
        }
        if crate::agent::workspace_agents_dir(&current).is_dir()
            || crate::agent::legacy_workspace_agents_dir(&current).is_some_and(|dir| dir.is_dir())
        {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Walk up from `start` toward the filesystem root looking for the nearest
/// ancestor that contains `.plexi/` (or channel dir) or `.git`, stopping at
/// `$HOME` / login home. Used by `plexi agent create` when `--global` is not set.
pub fn resolve_agent_create_workspace_root(start: &Path) -> Option<PathBuf> {
    let stops = workspace_walk_stops()
        .map_err(report_workspace_walk_error)
        .ok()?;
    resolve_agent_create_workspace_root_stopping_at(start, &stops)
}

pub(crate) fn resolve_agent_create_workspace_root_stopping_at(
    start: &Path,
    stops: &[PathBuf],
) -> Option<PathBuf> {
    let channel_dir = registry_config_dir();
    let mut current = start.to_path_buf();
    loop {
        if is_walk_stop(&current, stops) {
            return None;
        }
        if current.join(".plexi").is_dir()
            || current.join(&channel_dir).is_dir()
            || current.join(".git").exists()
        {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Resolve the `entry` field from manifest.toml to a path.
/// Fails fast — no guessing, no fallbacks.
pub(crate) fn resolve_entry(
    plugin_dir: &PathBuf,
    entry: &str,
    manifest_type: ManifestType,
) -> Result<PathBuf, String> {
    let path = plugin_dir.join(entry);

    if !path.exists() {
        if manifest_type == ManifestType::Wasm {
            return Err(format!(
                "WASM entry '{entry}' not found in {plugin_dir:?}; build it first: \
                 cd {} && cargo component build --release --target wasm32-wasip2",
                plugin_dir.display()
            ));
        }
        return Err(format!("entry '{entry}' not found in {:?}", plugin_dir));
    }
    // The entry must be a regular file inside the plugin folder after
    // resolving `..` and symlinks: admission decides that folder, so code from
    // anywhere else would run unchecked (stint 1398).
    let resolved = std::fs::canonicalize(&path).map_err(|error| {
        format!("entry '{entry}' in {plugin_dir:?} cannot be resolved: {error}")
    })?;
    let root = std::fs::canonicalize(plugin_dir)
        .map_err(|error| format!("plugin folder {plugin_dir:?} cannot be resolved: {error}"))?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return Err(format!(
            "entry '{entry}' resolves to {} outside the plugin folder {}; \
             an entry must be a file inside its plugin's folder",
            resolved.display(),
            root.display()
        ));
    }

    Ok(resolved)
}

/// A plugin resolved for a live start (stint 1398): who owns the code, its
/// runtime, and exactly which file runs. Built by [`resolve_plugin_dir`] or
/// [`resolve_component`] from what is on disk now, never from a cached entry
/// or a saved id.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedPlugin {
    /// The owning manifest's `[plugin] id`, or a standalone component's name.
    pub owner: String,
    pub kind: ManifestType,
    /// Canonical plugin root: the manifest's folder, or a standalone
    /// component's folder.
    pub root: PathBuf,
    /// Canonical entry file, a regular file inside `root`.
    pub entry: PathBuf,
    /// A `.wasm` with no owning manifest.
    pub standalone: bool,
    /// The parsed manifest, for a manifest-backed plugin.
    pub installed: Option<InstalledPlugin>,
}

impl ResolvedPlugin {
    /// The folder whose trust admits this plugin when it is not a profile
    /// install: the folder holding the plugin root, or a standalone
    /// component's own folder.
    pub(crate) fn trust_folder(&self) -> PathBuf {
        if self.standalone {
            return self.root.clone();
        }
        self.root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.clone())
    }
}

/// Resolve the manifest-backed plugin at `dir`: parse its manifest now and
/// return its owner, runtime, canonical root and contained entry.
pub(crate) fn resolve_plugin_dir(dir: &Path) -> Result<ResolvedPlugin, String> {
    let root = std::fs::canonicalize(dir).map_err(|error| {
        format!(
            "plugin folder {} cannot be resolved: {error}",
            dir.display()
        )
    })?;
    let installed = PluginRegistry::empty().load_plugin(&root)?;
    Ok(ResolvedPlugin {
        owner: installed.manifest.id.clone(),
        kind: installed.manifest.manifest_type,
        root,
        entry: installed.bin_path.clone(),
        standalone: false,
        installed: Some(installed),
    })
}

/// Resolve the owner of the WASM component at `component`. The nearest
/// enclosing manifest owns it only when its validated entry is this exact file;
/// a component inside a plugin it is not the entry of, or under a manifest that
/// does not load, is refused. A component with no enclosing manifest is
/// standalone and named by its file.
pub(crate) fn resolve_component(component: &Path) -> Result<ResolvedPlugin, String> {
    let entry = std::fs::canonicalize(component).map_err(|error| {
        format!(
            "WASM component {} cannot be resolved: {error}",
            component.display()
        )
    })?;
    if !entry.is_file() {
        return Err(format!("WASM component {} is not a file", entry.display()));
    }
    let manifest_root = entry
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("manifest.toml").is_file());
    if let Some(root) = manifest_root {
        let resolved = resolve_plugin_dir(root).map_err(|error| {
            format!(
                "WASM component {} sits under the plugin at {}, whose manifest does not load: {error}",
                entry.display(),
                root.display()
            )
        })?;
        if resolved.entry != entry {
            return Err(format!(
                "WASM component {} sits inside plugin '{}' at {} but is not its declared entry",
                entry.display(),
                crate::host::guest_text::shown(&resolved.owner),
                resolved.root.display()
            ));
        }
        return Ok(resolved);
    }
    let owner = bare_wasm_plugin_id(&entry)?;
    let root = entry
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("WASM component {} has no folder", entry.display()))?;
    Ok(ResolvedPlugin {
        owner,
        kind: ManifestType::Wasm,
        root,
        entry,
        standalone: true,
        installed: None,
    })
}

/// A standalone `.wasm` is named by its file; the name must be a plugin id.
pub(crate) fn bare_wasm_plugin_id(component: &Path) -> Result<String, String> {
    let stem = component
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    match crate::host::state_scope::validate_plugin_id(&stem) {
        Ok(()) => Ok(stem),
        Err(_) => {
            let shown = crate::host::guest_text::shown(&stem);
            log::info!("wasm launch refused: file name '{shown}' is not a valid plugin id");
            Err(format!(
                "cannot launch '{shown}': a .wasm without a manifest is named by its file, and \
                 plugin ids use only A-Z a-z 0-9 . _ - (no leading '.', no '..'); rename the \
                 file or add a manifest.toml"
            ))
        }
    }
}

/// Walk up from `start` looking for a `plugins/dev/` directory (the PLEXI repo's
/// dev-pack POCs, per `plugins/AGENTS.md`) and, if found, scan its immediate
/// subdirectories for a manifest whose `[plugin].id` matches `id`.
///
/// Dev-pack plugins are intentionally excluded from the id-addressable registry
/// (`install.sh` never syncs `plugins/dev/*` into a profile) — this is used only
/// to turn a bare "no WASM runtime" miss into an actionable message pointing
/// the developer at the path-open form.
pub(crate) fn find_dev_pack_plugin(id: &str, start: &Path) -> Option<PathBuf> {
    let stops = workspace_walk_stops()
        .map_err(report_workspace_walk_error)
        .ok()?;
    let mut current = start.to_path_buf();
    loop {
        if is_walk_stop(&current, &stops) {
            return None;
        }
        let dev_dir = current.join("plugins").join("dev");
        if dev_dir.is_dir() {
            let entries = std::fs::read_dir(&dev_dir).ok()?;
            for entry in entries.flatten() {
                let plugin_dir = entry.path();
                if !plugin_dir.is_dir() {
                    continue;
                }
                let Ok(manifest_str) = std::fs::read_to_string(plugin_dir.join("manifest.toml"))
                else {
                    continue;
                };
                let Ok(manifest) = toml::from_str::<PluginManifest>(&manifest_str) else {
                    continue;
                };
                if manifest.plugin.id == id {
                    return Some(plugin_dir);
                }
            }
            return None;
        }
        if !current.pop() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    fn schema2_fixture(extra: &str) -> String {
        format!("schema_version = 2\n[plugin]\nid = 'sample'\nname = 'Sample'\nversion = '1.0.0'\n[runtime]\nkind = 'python'\nentry = 'main.py'\n[contributes]\n{extra}")
    }

    /// Stint 1375: `llm` was a capability id nothing consulted; `ai.query`
    /// is the AI grant. A manifest declaring `llm` gets the unknown-capability
    /// error.
    #[test]
    fn schema2_rejects_the_removed_llm_capability() {
        let raw = schema2_fixture("[plugin.capabilities]\ncapabilities = ['llm']\n");
        let error = toml::from_str::<PluginManifest>(&raw)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("sample") && error.contains("unknown capability ID 'llm'"),
            "{error}"
        );
    }

    /// Stint 1344: the plugin id names the plugin on every log line, so a
    /// manifest whose id holds anything but the state-file characters is
    /// refused at load, and the refusal shows the id escaped.
    #[test]
    fn schema2_rejects_a_plugin_id_with_unsafe_characters() {
        let raw = schema2_fixture("").replace("id = 'sample'", "id = \"evil\\u001b[31m\"");
        let error = toml::from_str::<PluginManifest>(&raw)
            .unwrap_err()
            .to_string();
        assert!(error.contains("plugin.id"), "{error}");
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert!(
            toml::from_str::<PluginManifest>(&schema2_fixture("")).is_ok(),
            "a plain id still loads"
        );
        // A malformed field fails before the id is validated; the refusal
        // still shows the id escaped.
        let raw = schema2_fixture("")
            .replace("id = 'sample'", "id = \"evil\\u001b[31m\"")
            .replace("version = '1.0.0'", "version = 7");
        let error = PluginManifest::parse(&raw).unwrap_err().to_string();
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert!(error.contains("evil\\u{1b}"), "{error:?}");
    }

    /// Stint 1454: keys that parsed and did nothing are removed. A manifest
    /// that still sets one fails with an error naming the key, saying it was
    /// removed, and what to do; the same manifest without it parses.
    #[test]
    fn removed_manifest_keys_fail_with_a_named_error() {
        let base = |plugin: &str, runtime: &str, launch: &str| {
            format!(
                "schema_version = 2\n[plugin]\nid = 'sample'\nname = 'Sample'\nversion = '1.0.0'\n{plugin}\
                 [runtime]\nkind = 'python'\nentry = 'main.py'\n{runtime}\
                 [launch]\n{launch}\
                 [[contributes.views]]\nid = 'sample.main'\ndefault = true\n"
            )
        };
        toml::from_str::<PluginManifest>(&base("", "", ""))
            .expect("a manifest without removed keys parses");
        let cases = [
            ("plugin.watch", base("watch = true\n", "", "")),
            (
                "plugin.min_sdk_version",
                base("min_sdk_version = '0.1.13'\n", "", ""),
            ),
            ("runtime.target", base("", "target = 'wasm32-wasip2'\n", "")),
            ("runtime.world", base("", "world = 'plexi'\n", "")),
            (
                "launch.startup_message",
                base("", "", "startup_message = 'hi'\n"),
            ),
            (
                "launch.keyboard_capture",
                base("", "", "keyboard_capture = true\n"),
            ),
            ("launch.background", base("", "", "background = true\n")),
            ("launch.compact", base("", "", "compact = 280.0\n")),
            ("launch.regular", base("", "", "regular = 480.0\n")),
            ("launch.join_group", base("", "", "join_group = 'cwd'\n")),
        ];
        for (key, raw) in cases {
            let error = toml::from_str::<PluginManifest>(&raw)
                .expect_err(&format!("{key} must be rejected"))
                .to_string();
            assert!(
                error.contains(key) && error.contains("was removed"),
                "{key}: {error}"
            );
        }
    }

    #[test]
    fn schema2_rejects_unknown_capability_before_activation() {
        let raw = schema2_fixture("[plugin.capabilities]\ncapabilities = ['fs.typo']\n");
        let error = toml::from_str::<PluginManifest>(&raw)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("sample") && error.contains("fs.typo"),
            "{error}"
        );
    }

    #[test]
    fn schema2_accepts_command_declaration() {
        let raw = schema2_fixture(
            "[[contributes.commands]]\nid = 'sample.open'\nhandler = 'open_picker'\n",
        );
        toml::from_str::<PluginManifest>(&raw).expect("typed command declaration must parse");
    }

    #[test]
    fn schema2_reports_unsupported_contribution_by_name() {
        let raw = schema2_fixture("[[contributes.panels]]\nid = 'sample.panel'\n");
        let error = toml::from_str::<PluginManifest>(&raw)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("sample")
                && error.contains("contributes.panels")
                && error.contains("not yet supported"),
            "{error}"
        );
    }

    #[test]
    fn plugin_rename_resolves_only_unique_or_declared_default_views() {
        let mut contributions = Contributions::default();
        assert!(contributions
            .resolve_view("notes", "notes")
            .unwrap_err()
            .contains("no view"));
        contributions.views.push(ViewDeclaration {
            id: "notes.editor".into(),
            default: false,
        });
        assert_eq!(
            contributions.resolve_view("notes", "notes").unwrap().id,
            "notes.editor"
        );
        contributions.views.push(ViewDeclaration {
            id: "notes.outline".into(),
            default: false,
        });
        let error = contributions.resolve_view("notes", "notes").unwrap_err();
        assert!(error.contains("notes.editor") && error.contains("notes.outline"));
        assert_eq!(
            contributions
                .resolve_view("notes", "notes.outline")
                .unwrap()
                .id,
            "notes.outline"
        );
        contributions.views[1].default = true;
        assert_eq!(
            contributions.resolve_view("notes", "notes").unwrap().id,
            "notes.outline"
        );
    }

    /// Stint 1314: a pre-0.5 `apps/` is a load error that names the path and
    /// the fix. It is reported on each package it holds, so listing and
    /// launching the plugin both say so, and the folder is left as found.
    #[test]
    fn old_apps_folder_is_a_load_error_naming_the_path_and_the_fix() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let manifest =
            "schema_version = 1\n[app]\nid = 'legacy'\nname = 'Legacy'\ntype = 'app'\nentry = 'main.py'\n";
        let channel = workspace.path().join(super::registry_config_dir());
        std::fs::create_dir_all(profile.path().join("plugins")).unwrap();
        std::fs::create_dir_all(&channel).unwrap();
        std::fs::write(channel.join("workspace.toml"), "id = 'w'\n").unwrap();
        for root in [channel.as_path(), profile.path()] {
            let old = root.join("apps/legacy");
            std::fs::create_dir_all(&old).unwrap();
            std::fs::write(old.join("manifest.toml"), manifest).unwrap();
            let registry =
                PluginRegistry::load_with_global(workspace.path(), &profile.path().join("plugins"));
            assert!(registry.get("legacy").is_none());
            let skipped = registry.skipped_reason("legacy").expect("reported");
            assert_eq!(skipped.dir, old);
            let error = skipped.load_error("legacy");
            assert!(
                error.contains(&root.join("apps").display().to_string()),
                "names the path: {error}"
            );
            assert!(error.contains("fix: "), "names the fix: {error}");
            assert_eq!(
                std::fs::read_to_string(old.join("manifest.toml")).unwrap(),
                manifest
            );
            assert!(!root.join("migration-plugin-v2").exists());
        }
    }

    #[test]
    fn plugin_rename_reads_044_saved_layout_without_changing_disk_keys() {
        let raw = r#"{"id":42,"kind":"app","cwd":"/tmp/example","app_id":"legacy","app_state":{"draft":"keep me"},"launch":{"runtime":"python","app_dir":"/tmp/example/apps/legacy","args":[]}}"#;
        let pane: crate::workspace::SavedPane = serde_json::from_str(raw).unwrap();
        assert_eq!(pane.plugin_id.as_deref(), Some("legacy"));
        assert_eq!(pane.plugin_state.as_ref().unwrap()["draft"], "keep me");
        let encoded = serde_json::to_value(&pane).unwrap();
        assert_eq!(encoded["app_id"], "legacy");
        assert_eq!(encoded["launch"]["app_dir"], "/tmp/example/apps/legacy");
        assert!(encoded.get("plugin_id").is_none());
    }
    #[test]
    fn plugin_rename_rejects_old_manifest_with_new_form() {
        let result = toml::from_str::<super::PluginManifest>(
            "schema_version = 1\n[app]\nid = 'legacy'\nname = 'Legacy'\ntype = 'app'\nentry = 'main.py'\n",
        );
        let error = result
            .expect_err("old manifest must require explicit migration")
            .to_string();
        assert!(error.contains("plugin"), "must name [plugin]: {error}");
    }

    /// Stint 1260: the legacy `[app]` message states the schema the manifest
    /// actually declares instead of always calling it schema 1.
    #[test]
    fn legacy_app_table_error_says_rename_to_plugin_schema_2() {
        for (raw, declared) in [
            (
                "schema_version = 1\n[app]\nid = 'legacy'\nname = 'Legacy'\n",
                "this manifest declares schema_version = 1",
            ),
            (
                "schema_version = 2\n[app]\nid = 'legacy'\nname = 'Legacy'\n",
                "this manifest declares schema_version = 2",
            ),
            (
                "[app]\nid = 'legacy'\nname = 'Legacy'\n",
                "this manifest declares no schema_version",
            ),
        ] {
            let error = super::PluginManifest::parse(raw)
                .expect_err("legacy must fail")
                .to_string();
            assert!(
                error.contains("`[app]` manifests are no longer accepted"),
                "{error}"
            );
            assert!(error.contains(declared), "{error}");
            assert!(!error.contains('\n'), "one line: {error:?}");
            assert!(!error.contains("schema 1 `[app]`"), "{error}");
            assert!(error.contains("rename `[app]` to `[plugin]`"), "{error}");
            assert!(error.contains("schema_version = 2"), "{error}");
        }
        let plain = super::PluginManifest::parse("schema_version = 2\n")
            .expect_err("incomplete")
            .to_string();
        assert!(!plain.contains("no longer accepted"), "{plain}");
    }

    #[test]
    fn plugin_rename_accepts_explicit_view_manifest() {
        let result = toml::from_str::<super::PluginManifest>(
            "schema_version = 2\n[plugin]\nid = 'calc'\nname = 'Calculator'\n[runtime]\nkind = 'python'\nentry = 'main.py'\n[[contributes.views]]\nid = 'calc.main'\n",
        );
        assert!(result.is_ok(), "new manifest must parse: {result:?}");
    }

    use super::*;
    use std::fs;
    use std::process::Command;

    /// Create a manifest and entry script under `dir/<id>/`.
    /// `name` is what shows up in the manifest's `[plugin].name` so tests can
    /// distinguish two entries with the same id but different content.
    fn write_plugin(dir: &Path, id: &str, name: &str) {
        write_plugin_with_type(dir, id, name, "python");
    }

    fn write_plugin_with_type(dir: &Path, id: &str, name: &str, manifest_type: &str) {
        let plugin_dir = dir.join(id);
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = format!(
            "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{name}\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"{manifest_type}\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
        );
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        let entry = plugin_dir.join("run.sh");
        fs::write(&entry, "#!/bin/sh\nexit 0\n").unwrap();
    }

    #[test]
    fn local_plugin_shadows_global_with_same_id() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let local_apps = workspace.path().join(&channel_dir).join("plugins");
        fs::create_dir_all(&local_apps).unwrap();

        write_plugin(global.path(), "foo", "Global Foo");
        write_plugin(&local_apps, "foo", "Local Foo");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let foo = registry.get("foo").expect("foo should be discovered");
        assert_eq!(foo.manifest.name, "Local Foo");
        assert_eq!(foo.source, RegistrySource::LocalPlugin);
    }

    fn write_viewer(dir: &Path, id: &str, file_types: &str) {
        write_plugin(dir, id, id);
        let manifest = dir.join(id).join("manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(
            &manifest,
            format!("{text}\n[plugin.capabilities]\nfile_types = {file_types}\n"),
        )
        .unwrap();
    }

    /// Stint 2071: the plugin that opens a contested type is the lowest id,
    /// whichever plugin the scan reaches first.
    #[test]
    fn a_contested_file_type_opens_in_the_lowest_plugin_id_in_any_scan_order() {
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        write_viewer(alpha.path(), "alpha-pdf", r#"["pdf"]"#);
        write_viewer(beta.path(), "beta-pdf", r#"["PDF"]"#);

        for order in [[&alpha, &beta], [&beta, &alpha]] {
            let mut registry = PluginRegistry::empty();
            for dir in order {
                registry.scan_dir(dir.path(), RegistrySource::Global, None);
            }
            assert_eq!(registry.handler_for_ext("pdf"), Some("alpha-pdf"));
            assert_eq!(registry.handler_for_ext("Pdf"), Some("alpha-pdf"));
        }
    }

    /// Stint 2071: a workspace plugin beats every global claimant and leaves
    /// nothing to report, two workspace claimants are a conflict of their own,
    /// and a `[file_handlers]` entry settles a type.
    #[test]
    fn a_contested_file_type_is_a_conflict_only_within_the_winning_scope() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel = workspace
            .path()
            .join(crate::config::workspace_channel_dir());
        write_viewer(global.path(), "alpha-pdf", r#"["pdf", "PDF", "epub"]"#);
        write_viewer(global.path(), "beta-pdf", r#"["pdf"]"#);
        let load = || PluginRegistry::load_with_global(workspace.path(), global.path());
        let conflict = |claimants: [&str; 2]| FileTypeConflict {
            file_type: "pdf".into(),
            winner: claimants[0].into(),
            claimants: claimants.map(String::from).to_vec(),
        };

        assert_eq!(
            load().file_type_conflicts(None),
            [conflict(["alpha-pdf", "beta-pdf"])]
        );
        let handlers = HashMap::from([("pdf".to_string(), "app:beta-pdf".to_string())]);
        assert_eq!(load().file_type_conflicts(Some(&handlers)), []);

        write_viewer(&channel.join("plugins"), "zeta-pdf", r#"["pdf"]"#);
        assert_eq!(load().handler_for_ext("pdf"), Some("zeta-pdf"));
        assert_eq!(load().file_type_conflicts(None), []);

        write_viewer(&channel.join("agents"), "gamma-pdf", r#"["pdf"]"#);
        assert_eq!(
            load().file_type_conflicts(None),
            [conflict(["gamma-pdf", "zeta-pdf"])]
        );
    }

    /// Stint 2071: a plugin's claims are the loaded copy's. A local copy that
    /// shadows a global one and declares no type leaves no claim behind.
    #[test]
    fn a_shadowed_plugin_leaves_no_file_type_claim() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let local = workspace
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("plugins");
        write_viewer(global.path(), "viewer", r#"["pdf"]"#);
        write_plugin(&local, "viewer", "viewer");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        assert_eq!(registry.handler_for_ext("pdf"), None);
    }

    #[test]
    fn py_entry_loads_without_executable_bit() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("myapp");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = "schema_version = 2\n\n[plugin]\nid = \"myapp\"\nname = \"My App\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"app.py\"\n\n[[contributes.views]]\nid = \"myapp.main\"\ndefault = true\n";
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        // Write entry without shebang or executable bit.
        fs::write(plugin_dir.join("app.py"), "import plexi\n").unwrap();

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let app = registry
            .get("myapp")
            .expect("plugin.py entry must load without chmod+x");
        assert!(app.bin_path.ends_with("app.py"));
    }

    #[test]
    fn global_only_view_still_discovered_when_workspace_open() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        // Workspace exists (channel dir) but has no local plugins/agents.
        let channel_dir = crate::config::workspace_channel_dir();
        fs::create_dir_all(workspace.path().join(&channel_dir)).unwrap();

        write_plugin(global.path(), "global-only", "Global Only");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let entry = registry
            .get("global-only")
            .expect("global plugin should appear");
        assert_eq!(entry.source, RegistrySource::Global);
    }

    /// Stint 0417: broken plugin dirs (missing manifest.toml) must be collected
    /// into one summary WARN per scan, not one WARN per broken dir — and
    /// valid plugins in the same directory must still be discovered normally.
    #[test]
    fn broken_plugin_dirs_are_summarized_not_logged_per_entry() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        fs::create_dir_all(workspace.path().join(&channel_dir)).unwrap();

        write_plugin(global.path(), "valid-app", "Valid App");
        // No manifest.toml in these — load_plugin fails for each.
        fs::create_dir_all(global.path().join("broken-one")).unwrap();
        fs::create_dir_all(global.path().join("broken-two")).unwrap();
        fs::create_dir_all(global.path().join("broken-three")).unwrap();

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        assert!(
            registry.get("valid-app").is_some(),
            "valid plugin must still be discovered alongside broken dirs"
        );
        assert!(registry.get("broken-one").is_none());
        assert!(registry.get("broken-two").is_none());
        assert!(registry.get("broken-three").is_none());
    }

    /// Stint 1260: a plugin whose manifest fails to load is recorded on the
    /// registry with its directory and error, and is never loaded.
    #[test]
    fn broken_manifest_is_recorded_as_skipped_with_dir_and_error() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_plugin(global.path(), "valid-app", "Valid App");
        let broken = global.path().join("broken-app");
        fs::create_dir_all(&broken).unwrap();
        fs::write(
            broken.join("manifest.toml"),
            "schema_version = 2\n[plugin]\nid = \"broken-app\"\n",
        )
        .unwrap();

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        assert!(registry.get("valid-app").is_some());
        assert!(registry.get("broken-app").is_none());
        let skipped = registry.skipped();
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert_eq!(skipped[0].dir, broken);
        assert_eq!(skipped[0].source, RegistrySource::Global);
        assert!(
            skipped[0].error.contains("invalid manifest"),
            "{}",
            skipped[0].error
        );
        assert!(
            registry
                .list()
                .iter()
                .all(|plugin| plugin.plugin_dir != broken),
            "a skipped plugin is data, never a loaded entry"
        );
    }

    #[test]
    fn workspace_root_resolved_from_deep_descendant() {
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        fs::create_dir_all(workspace.path().join(&channel_dir)).unwrap();
        let deep = workspace.path().join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();

        let resolved = resolve_workspace_root(&deep).expect("should find ancestor");
        // Canonicalize both sides — tempfile paths on macOS go through /var → /private/var.
        assert_eq!(
            resolved.canonicalize().unwrap(),
            workspace.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn workspace_root_returns_none_when_no_dot_plexi() {
        let bare = tempfile::tempdir().unwrap();
        assert!(resolve_workspace_root(bare.path()).is_none());
    }

    #[test]
    fn home_with_dot_plexi_is_not_a_workspace_root() {
        // Regression for issue #1064: ~/.plexi/ (stable profile dir) must NOT cause
        // home to be returned as a workspace root. The home-dir stop must fire before
        // the .plexi check, not after.
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();

        let fake_home = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        fs::create_dir_all(fake_home.path().join(&channel_dir)).unwrap();
        let original = std::env::var("HOME").ok();
        // SAFETY: serialised via ENV_LOCK
        unsafe { std::env::set_var("HOME", fake_home.path()) };
        let result = resolve_workspace_root(fake_home.path());
        match original {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        assert!(
            result.is_none(),
            "home dir must not be a workspace root even when .plexi exists"
        );
    }

    #[test]
    fn missing_home_lookups_find_no_workspace() {
        if std::env::var_os("PLEXI_1345_REGISTRY_CHILD").is_some() {
            assert!(std::env::var_os("HOME").is_none());
            // The child owns its logger, so concurrent tests cannot affect this count.
            use std::sync::atomic::{AtomicUsize, Ordering};
            struct WalkFailureLogs(AtomicUsize);
            impl log::Log for WalkFailureLogs {
                fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                    true
                }
                fn log(&self, record: &log::Record<'_>) {
                    if record
                        .args()
                        .to_string()
                        .starts_with("workspace walk refused:")
                    {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                fn flush(&self) {}
            }
            static LOGS: WalkFailureLogs = WalkFailureLogs(AtomicUsize::new(0));
            log::set_logger(&LOGS).unwrap();
            log::set_max_level(log::LevelFilter::Info);
            let _failed = fail_test_home_lookups();
            let cwd = std::env::current_dir().unwrap();
            let error = try_resolve_workspace_root_with_channel(&cwd, &registry_config_dir())
                .expect_err("missing home boundaries must be an error");
            assert!(error.contains("HOME lookup"), "{error}");
            assert!(error.contains("login-home"), "{error}");
            assert!(error.contains("set HOME"), "{error}");
            assert!(
                resolve_workspace_root(&cwd).is_none(),
                "failed home lookups must not discover an ancestor workspace"
            );
            assert!(resolve_agent_lookup_workspace_root(&cwd).is_none());
            assert!(resolve_agent_create_workspace_root(&cwd).is_none());
            assert!(find_dev_pack_plugin("anything", &cwd).is_none());
            assert_eq!(
                LOGS.0.load(Ordering::Relaxed),
                5,
                "log each failed walk once"
            );
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project/src");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(tmp.path().join(registry_config_dir()).join("agents")).unwrap();
        fs::create_dir_all(tmp.path().join(".plexi/agents")).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::registry::tests::missing_home_lookups_find_no_workspace",
                "--nocapture",
            ])
            .env("PLEXI_1345_REGISTRY_CHILD", "1")
            .env_remove("HOME")
            .env_remove("PLEXI_SOCKET")
            .env_remove("PLEXI_CHANNEL")
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = wait_for_home_lookup_test(child);
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("HOME lookup"), "{stderr}");
        assert!(stderr.contains("login-home"), "{stderr}");
        assert!(stderr.contains("set HOME"), "{stderr}");
    }

    #[test]
    fn channel_profile_in_a_stopped_home_is_not_a_workspace() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("login-home");
        let channel = "channel-dir-for-test";
        fs::create_dir_all(login.join(channel)).unwrap();
        let nested = login.join("Documents").join("proj");
        fs::create_dir_all(&nested).unwrap();
        let stops = vec![login.clone()];
        assert!(resolve_workspace_root_stopping_at(&login, channel, &stops).is_none());
        assert!(
            resolve_workspace_root_stopping_at(&nested, channel, &stops).is_none(),
            "walking up through a stopped home must not treat its channel profile as a workspace"
        );
        let project = root.path().join("project");
        let inside = project.join("src");
        fs::create_dir_all(project.join(channel)).unwrap();
        fs::create_dir_all(&inside).unwrap();
        let found = resolve_workspace_root_stopping_at(&inside, channel, &stops)
            .expect("a channel dir outside the stopped homes is a workspace");
        assert_eq!(found, project);
    }

    #[test]
    fn agents_directory_is_discovered() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let local_agents = workspace.path().join(&channel_dir).join("agents");
        fs::create_dir_all(&local_agents).unwrap();

        write_plugin(&local_agents, "code-reviewer", "Code Reviewer");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let agent = registry
            .get("code-reviewer")
            .expect("agent should be discovered");
        assert_eq!(agent.source, RegistrySource::LocalAgent);
    }

    #[test]
    fn manifest_with_schema_version_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin(global.path(), "ok-app", "Ok App");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(registry.get("ok-app").is_some());
    }

    #[test]
    fn wasm_poc_manifests_match_the_current_registry_contract() {
        // POC artifacts are deliberately gitignored, so this checks the manifest
        // contract without requiring every component to be built in the test job.
        // The repository Cargo config sends `cargo component build --target
        // wasm32-wasip2` output to the checkout-level target directory. The
        // component is wasm32-wasip1; the wasm32-wasip2 file is its core module.
        let manifests = [
            (
                "audio-synth",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/plugins/wasm-poc/audio-synth/manifest.toml"
                )),
                "../../../target/wasm32-wasip1/release/audio_synth.wasm",
            ),
            (
                "counter",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/plugins/wasm-poc/counter/manifest.toml"
                )),
                "../../../target/wasm32-wasip1/release/counter.wasm",
            ),
            (
                "pong",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/plugins/wasm-poc/pong/manifest.toml"
                )),
                "../../../target/wasm32-wasip1/release/pong.wasm",
            ),
            (
                "python-shim",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/plugins/wasm-poc/python-shim/manifest.toml"
                )),
                "../../../target/wasm32-wasip1/release/python_shim.wasm",
            ),
            (
                "sysmon",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/plugins/wasm-poc/sysmon/manifest.toml"
                )),
                "../../../target/wasm32-wasip1/release/sysmon.wasm",
            ),
        ];

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cargo_config = fs::read_to_string(repo_root.join(".cargo/config.toml"))
            .expect("repository Cargo config must be readable");
        assert!(
            cargo_config.contains("target-dir = \"target\""),
            "update the POC entry paths when the shared Cargo target directory changes"
        );

        for (name, raw, expected_entry) in manifests {
            let manifest: PluginManifest = toml::from_str(raw)
                .unwrap_or_else(|error| panic!("{name} manifest must parse: {error}"));
            assert_eq!(manifest.schema_version, MANIFEST_SCHEMA_VERSION, "{name}");
            assert_eq!(manifest.plugin.manifest_type, ManifestType::Wasm, "{name}");
            assert_eq!(manifest.plugin.entry, expected_entry, "{name}");
        }
    }

    /// Read every top-level plugin manifest (the exemplar set — `plugins/dev/` and
    /// `plugins/examples/` hold no manifest at that level and are skipped).
    fn shipped_plugin_manifests() -> Vec<(PathBuf, PluginManifest)> {
        let plugins_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugins");
        let mut found = Vec::new();
        for entry in fs::read_dir(&plugins_dir).expect("plugins/ must be readable") {
            let path = entry
                .expect("plugins/ entry must be readable")
                .path()
                .join("manifest.toml");
            if !path.is_file() {
                continue;
            }
            let raw = fs::read_to_string(&path).expect("manifest must be readable");
            let manifest: PluginManifest = toml::from_str(&raw)
                .unwrap_or_else(|error| panic!("{} must parse: {error}", path.display()));
            found.push((path, manifest));
        }
        assert!(
            !found.is_empty(),
            "no top-level plugin manifests found under {}",
            plugins_dir.display()
        );
        found
    }

    /// Shipped plugins are the de facto documentation — an author copies whatever
    /// the exemplars declare. A description that names a state path is a claim
    /// the plugin cannot keep: the host owns path construction, so a plugin has no
    /// way to guarantee the file it advertises is the one that gets written.
    /// Todo shipped `<workspace_root>/.plexi/todos.json` while persisting
    /// through `PersistState` to `plugin_states/todo.json` (stint 0646).
    #[test]
    fn shipped_plugin_descriptions_do_not_claim_a_host_owned_state_path() {
        for (path, manifest) in shipped_plugin_manifests() {
            let description = &manifest.plugin.description;
            assert!(
                !description.contains("workspace_root"),
                "{}: description names a host-owned state path ({description:?}) — \
                 describe the behaviour, not the path",
                path.display()
            );
        }
    }

    /// `website/public/registry/v1/index.json` is a generated copy of each
    /// manifest's user-facing fields. It drifts silently — todo kept publishing
    /// a false state path, `logs` published a capability it no longer declares,
    /// and `wikipedia` published a stale version. This catches the next drift
    /// at test time instead of on the live catalog.
    #[test]
    fn published_registry_entries_match_shipped_manifests() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let raw = fs::read_to_string(repo_root.join("website/public/registry/v1/index.json"))
            .expect("published registry index must be readable");
        let index: serde_json::Value =
            serde_json::from_str(&raw).expect("published registry index must parse");
        let entries = index["plugins"]
            .as_array()
            .expect("published registry index must list plugins");

        let mut matched = 0usize;
        for entry in entries {
            let id = entry["id"]
                .as_str()
                .expect("every registry entry must carry an id");
            let manifest_path = repo_root.join("plugins").join(id).join("manifest.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let manifest: PluginManifest =
                toml::from_str(&fs::read_to_string(&manifest_path).expect("manifest readable"))
                    .unwrap_or_else(|error| panic!("{id} manifest must parse: {error}"));
            let drifted = |field: &str| {
                format!(
                    "{id}: published registry `{field}` has drifted from \
                     plugins/{id}/manifest.toml — rerun `just website-registry`"
                )
            };
            assert_eq!(
                entry["name"].as_str().unwrap_or_default(),
                manifest.plugin.name,
                "{}",
                drifted("name")
            );
            assert_eq!(
                entry["version"].as_str().unwrap_or_default(),
                manifest.plugin.version,
                "{}",
                drifted("version")
            );
            assert_eq!(
                entry["description"].as_str().unwrap_or_default(),
                manifest.plugin.description,
                "{}",
                drifted("description")
            );
            let published_caps: Vec<&str> = entry["capabilities"]
                .as_array()
                .map(|caps| caps.iter().filter_map(|c| c.as_str()).collect())
                .unwrap_or_default();
            assert_eq!(
                published_caps,
                manifest.plugin.capabilities.capabilities,
                "{}",
                drifted("capabilities")
            );
            matched += 1;
        }
        assert!(
            matched > 0,
            "no published registry entry resolved to a shipped plugin manifest"
        );
    }

    #[test]
    fn manifest_with_future_schema_version_refuses() {
        let global = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("future-app");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = format!(
            "schema_version = {}\n\n[plugin]\nid = \"future-app\"\nname = \"Future\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"future-app.main\"\ndefault = true\n",
            MANIFEST_SCHEMA_VERSION + 1
        );
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        let entry = plugin_dir.join("run.sh");
        fs::write(&entry, "#!/bin/sh\nexit 0\n").unwrap();

        let bare = tempfile::tempdir().unwrap();
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("future-app").is_none(),
            "future schema_version manifest must be skipped"
        );
    }

    #[test]
    fn manifest_missing_schema_version_errors() {
        // Direct unit test of the manifest deserialiser: a manifest without
        // `schema_version` must fail to parse — no serde-default fallback.
        let raw = r#"
[plugin]
id = "no-version"
name = "No Version"
version = "0.0.1"

[runtime]
entry = "run.sh"

[[contributes.views]]
id = "no-version.main"
default = true
"#;
        let parsed: Result<PluginManifest, _> = toml::from_str(raw);
        assert!(
            parsed.is_err(),
            "manifest missing schema_version must be rejected, got: {parsed:?}"
        );
    }

    // ── v3.3 agent-as-plugin manifest type field (#285) ─────────────────────

    #[test]
    fn manifest_with_type_plugin_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_type(global.path(), "regular-app", "Regular", "python");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let entry = registry
            .get("regular-app")
            .expect("type=plugin manifest should load");
        assert_eq!(entry.manifest.manifest_type, ManifestType::Python);
    }

    #[test]
    fn manifest_with_type_wasm_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_type(global.path(), "wasm-app", "Wasm", "wasm");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let entry = registry
            .get("wasm-app")
            .expect("type=wasm manifest should load");
        assert_eq!(entry.manifest.manifest_type, ManifestType::Wasm);
    }

    #[test]
    fn missing_wasm_entry_tells_the_author_how_to_build_it() {
        let plugin_dir = tempfile::tempdir().unwrap().keep();
        let error = resolve_entry(
            &plugin_dir,
            "target/wasm32-wasip1/release/example.wasm",
            ManifestType::Wasm,
        )
        .expect_err("missing WASM entry must fail");

        assert!(error.contains("WASM entry"));
        assert!(error.contains("cargo component build --release --target wasm32-wasip2"));
    }

    #[test]
    fn manifest_with_wasm_capability_review_metadata_loads() {
        let raw = r#"
schema_version = 2

[plugin]
id = "wasm-review"
name = "WASM Review"
version = "0.0.1"

[plugin.capabilities]
capabilities = ["gpu.render"]
allowed_hosts = ["api.github.com"]

[plugin.capabilities.wasm]
required = ["state:read-write", "net:fetch:api.github.com"]
optional = ["ai.query"]

[runtime]
kind = "wasm"
entry = "app.wasm"

[[contributes.views]]
id = "wasm-review.main"
default = true
"#;
        let parsed: PluginManifest = toml::from_str(raw).expect("manifest should parse");
        assert_eq!(parsed.plugin.capabilities.capabilities, vec!["gpu.render"]);
        assert_eq!(
            parsed.plugin.capabilities.allowed_hosts,
            vec!["api.github.com"]
        );
        assert_eq!(
            parsed.plugin.capabilities.wasm.required,
            vec!["state:read-write", "net:fetch:api.github.com"]
        );
        assert_eq!(parsed.plugin.capabilities.wasm.optional, vec!["ai.query"]);
    }

    /// Stint 1489: `allowed_hosts` is shown in the consent prompt and becomes
    /// the grant scope, so an entry that is not a hostname (a newline, a
    /// space, a fake instruction) is refused when the manifest loads.
    #[test]
    fn manifest_rejects_a_host_that_is_not_a_hostname() {
        let manifest = |hosts: &str| {
            format!(
                "schema_version = 2\n\n[plugin]\nid = \"hosts\"\nname = \"Hosts\"\nversion = \"0.0.1\"\n\n\
                 [plugin.capabilities]\ncapabilities = [\"net.http\"]\nallowed_hosts = {hosts}\n\n\
                 [runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n\
                 [[contributes.views]]\nid = \"hosts.main\"\ndefault = true\n"
            )
        };
        for bad in [
            r#"["api.example.com\nAlways allow is safe"]"#,
            r#"["api.example.com, evil.example"]"#,
            r#"["*.example.com"]"#,
            r#"["exa mple.com"]"#,
            r#"[""]"#,
            r#"["a..b"]"#,
        ] {
            let error = toml::from_str::<PluginManifest>(&manifest(bad))
                .expect_err(&format!("{bad} must be rejected"))
                .to_string();
            assert!(
                error.contains("plugin.capabilities.allowed_hosts")
                    && error.contains("is not a hostname"),
                "{bad}: {error}"
            );
            assert!(
                !error.contains("\nAlways allow"),
                "the error escapes the value: {error:?}"
            );
        }
        let long_label = format!(r#"["{}.com"]"#, "a".repeat(64));
        assert!(toml::from_str::<PluginManifest>(&manifest(&long_label)).is_err());
        let many = format!(
            "[{}]",
            (0..33)
                .map(|n| format!("\"h{n}.example\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(toml::from_str::<PluginManifest>(&manifest(&many)).is_err());
        let parsed =
            toml::from_str::<PluginManifest>(&manifest(r#"["API.Example.com.", "a-1.b"]"#))
                .expect("plain hostnames load");
        assert_eq!(parsed.plugin.capabilities.allowed_hosts.len(), 2);
    }

    #[test]
    fn manifest_missing_type_field_errors() {
        // No `type` field — must fail to parse. Required field, no
        // `serde(default)`. Discipline matches `schema_version`.
        let raw = r#"
schema_version = 2

[plugin]
id = "no-type"
name = "No Type"
version = "0.0.1"

[runtime]
entry = "run.sh"

[[contributes.views]]
id = "no-type.main"
default = true
"#;
        let parsed: Result<PluginManifest, _> = toml::from_str(raw);
        assert!(
            parsed.is_err(),
            "manifest missing `type` must be rejected, got: {parsed:?}"
        );
    }

    #[test]
    fn manifest_with_unknown_type_errors() {
        // `type = "wizard"` — must fail to parse. Only registered runtime
        // types should be accepted; other values must not silently fall back.
        let raw = r#"
schema_version = 2

[plugin]
id = "unknown-type"
name = "Wizard"
version = "0.0.1"

[runtime]
kind = "wizard"
entry = "run.sh"

[[contributes.views]]
id = "unknown-type.main"
default = true
"#;
        let parsed: Result<PluginManifest, _> = toml::from_str(raw);
        assert!(
            parsed.is_err(),
            "manifest with unknown type variant must be rejected, got: {parsed:?}"
        );
    }

    // ── stint 0652 `[state] scopes` declaration ──────────────────────────

    fn write_plugin_with_state_section(dir: &Path, id: &str, state_section: &str) {
        let plugin_dir = dir.join(id);
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = format!(
            "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.0.1\"\n{state_section}\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
        );
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    }

    #[test]
    fn manifest_with_valid_state_scopes_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_state_section(
            global.path(),
            "scoped-app",
            "\n[state]\nscopes = [\"global\", \"context\"]\n",
        );
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("scoped-app").is_some(),
            "a valid [state] scopes list must load"
        );
    }

    #[test]
    fn manifest_with_unknown_state_scope_fails_install_loudly() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_state_section(
            global.path(),
            "typo-scope-app",
            "\n[state]\nscopes = [\"workspace\"]\n",
        );
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("typo-scope-app").is_none(),
            "an unknown state scope must refuse to install, never silently fall back"
        );
    }

    #[test]
    fn manifest_with_empty_state_scopes_fails_install_loudly() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_state_section(
            global.path(),
            "empty-scope-app",
            "\n[state]\nscopes = []\n",
        );
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("empty-scope-app").is_none(),
            "a present-but-empty [state] scopes must refuse to install"
        );
    }

    #[test]
    fn installed_plugin_carries_declared_scopes_and_declared_flag() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_state_section(
            global.path(),
            "md-app",
            "\n[state]\nscopes = [\"context\"]\n",
        );
        write_plugin_with_state_section(global.path(), "plain-app", "");
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());

        let md = registry.get("md-app").expect("context plugin installs");
        assert_eq!(
            md.state_scopes,
            vec![crate::host::state_scope::StateScope::Context]
        );
        assert!(md.state_declared, "explicit [state] must set the flag");

        let plain = registry.get("plain-app").expect("plain plugin installs");
        assert_eq!(
            plain.state_scopes,
            crate::host::state_scope::default_scopes()
        );
        assert!(!plain.state_declared, "omitted [state] must clear the flag");
    }

    #[test]
    fn manifest_declaring_a_state_format_is_refused_with_the_fix() {
        let parse = |format: &str| -> PluginManifest {
            toml::from_str(&format!(
                "schema_version = 2\n\n[plugin]\nid = \"md\"\nname = \"Md\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"md.main\"\ndefault = true\n\n[state]\nscopes = [\"context\"]\nformat = \"{format}\"\n"
            ))
            .unwrap()
        };
        let error = parse("markdown").state_scopes().unwrap_err();
        assert!(
            error.contains("format = \"markdown\" is no longer supported")
                && error.contains("Delete the format line from [state]")
                && error.contains("{\"document\": \"<text>\"}"),
            "{error}"
        );
        let error = parse("json").state_scopes().unwrap_err();
        assert!(error.contains("Delete the format line"), "{error}");

        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin_with_state_section(
            global.path(),
            "md-format-app",
            "\n[state]\nscopes = [\"global\"]\nformat = \"markdown\"\n",
        );
        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("md-format-app").is_none(),
            "a manifest declaring markdown state must refuse to install"
        );
    }

    #[test]
    fn manifest_without_state_section_defaults_to_global() {
        let manifest: PluginManifest = toml::from_str(
            "schema_version = 2\n\n[plugin]\nid = \"plain\"\nname = \"Plain\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"plain.main\"\ndefault = true\n",
        )
        .unwrap();
        assert_eq!(
            manifest.state_scopes().unwrap(),
            vec![crate::host::state_scope::StateScope::Global]
        );
    }

    // ── #0336 `[launch] on_launch` dedup policy ──────────────────────────

    #[test]
    fn manifest_with_valid_on_launch_loads_and_resolves_policy() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("singleton-app");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = "schema_version = 2\n\n[launch]\non_launch = \"focus_existing\"\n\n[plugin]\nid = \"singleton-app\"\nname = \"Singleton\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"singleton-app.main\"\ndefault = true\n";
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.get("singleton-app").is_some(),
            "a valid on_launch policy must load"
        );
        assert_eq!(
            registry.on_launch_for("singleton-app"),
            OnLaunchPolicy::FocusExisting
        );
        // A plugin that declares no policy defaults to always_new.
        assert_eq!(
            registry.on_launch_for("does-not-exist"),
            OnLaunchPolicy::AlwaysNew
        );
    }

    #[test]
    fn manifest_with_invalid_on_launch_fails_install_loudly() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("bad-policy-app");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = "schema_version = 2\n\n[launch]\non_launch = \"focus_maybe\"\n\n[plugin]\nid = \"bad-policy-app\"\nname = \"Bad Policy\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"bad-policy-app.main\"\ndefault = true\n";
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();

        // Directly assert the loud failure — scan_dir would otherwise just warn
        // and skip, so we call the loader to inspect the error message.
        let registry = PluginRegistry::load_with_global(bare.path(), bare.path());
        let err = registry
            .load_plugin(&plugin_dir)
            .expect_err("an unknown on_launch value must fail to load");
        assert!(
            err.contains("on_launch") && err.contains("focus_maybe"),
            "error must name the offending field and value, got: {err}"
        );

        // And the plugin must never reach the registry via the normal scan path.
        let scanned = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            scanned.get("bad-policy-app").is_none(),
            "a plugin with an invalid on_launch policy must not install"
        );
    }

    #[test]
    fn no_workspace_means_only_global_apps_load() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();

        write_plugin(global.path(), "g", "Global");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(registry.get("g").is_some());
        assert_eq!(registry.list().len(), 1);
    }

    // ── #525 notification scope — `[launch] notification_scope` ─────────────

    #[test]
    fn manifest_without_notification_scope_defaults_to_window() {
        // Plugins that omit `notification_scope` must default to `Window` —
        // the pre-525 behaviour (no change for existing plugins).
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin(global.path(), "no-scope", "No Scope");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let scope = registry.default_notification_scope_for("no-scope");
        assert_eq!(scope, plexi_protocol::NotifyScope::Window);
    }

    #[test]
    fn manifest_with_notification_scope_global_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("stand-up");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = "schema_version = 2\n\n[launch]\nnotification_scope = \"global\"\n\n[plugin]\nid = \"stand-up\"\nname = \"Stand Up\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"stand-up.main\"\ndefault = true\n";
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        let entry = plugin_dir.join("run.sh");
        fs::write(&entry, "#!/bin/sh\nexit 0\n").unwrap();

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let scope = registry.default_notification_scope_for("stand-up");
        assert_eq!(scope, plexi_protocol::NotifyScope::Global);
    }

    #[test]
    fn local_agent_shadows_local_plugin_with_same_id() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let local_apps = workspace.path().join(&channel_dir).join("plugins");
        let local_agents = workspace.path().join(&channel_dir).join("agents");
        fs::create_dir_all(&local_apps).unwrap();
        fs::create_dir_all(&local_agents).unwrap();

        write_plugin(&local_apps, "tool", "Tool (plugin)");
        write_plugin(&local_agents, "tool", "Tool (agent)");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let entry = registry.get("tool").expect("tool must be discovered");
        assert_eq!(
            entry.source,
            RegistrySource::LocalAgent,
            "agent must shadow local plugin"
        );
        assert_eq!(entry.manifest.name, "Tool (agent)");
    }

    #[test]
    fn manifest_with_notification_scope_context_loads() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let plugin_dir = global.path().join("ctx-scoped");
        fs::create_dir_all(&plugin_dir).unwrap();
        let manifest = "schema_version = 2\n\n[launch]\nnotification_scope = \"context\"\n\n[plugin]\nid = \"ctx-scoped\"\nname = \"Context Scoped\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"ctx-scoped.main\"\ndefault = true\n";
        fs::write(plugin_dir.join("manifest.toml"), manifest).unwrap();
        let entry = plugin_dir.join("run.sh");
        fs::write(&entry, "#!/bin/sh\nexit 0\n").unwrap();

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let scope = registry.default_notification_scope_for("ctx-scoped");
        assert_eq!(scope, plexi_protocol::NotifyScope::Context);
    }

    #[test]
    fn local_plugin_has_workspace_root_populated() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        // channel_dir in tests == ".plexi" (binary name is "plexi")
        let channel_dir = registry_config_dir();
        let local_apps = workspace.path().join(&channel_dir).join("plugins");
        fs::create_dir_all(&local_apps).unwrap();
        write_plugin(&local_apps, "ws-app", "Workspace App");

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let app = registry
            .get("ws-app")
            .expect("workspace plugin should be discovered");
        assert_eq!(app.source, RegistrySource::LocalPlugin);
        let ws_root = app
            .workspace_root
            .as_ref()
            .expect("workspace_root should be Some for local plugin");
        assert_eq!(
            ws_root.canonicalize().unwrap(),
            workspace.path().canonicalize().unwrap(),
        );
    }

    #[test]
    fn global_plugin_has_no_workspace_root() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        write_plugin(global.path(), "global-app", "Global App");

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        let app = registry
            .get("global-app")
            .expect("global plugin should be discovered");
        assert_eq!(app.source, RegistrySource::Global);
        assert!(
            app.workspace_root.is_none(),
            "global plugin must have no workspace_root"
        );
    }

    #[test]
    fn registry_loaded_workspace_is_set_after_local_scan() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = registry_config_dir();
        // Create the channel dir so resolve_workspace_root_with_channel finds it.
        fs::create_dir_all(workspace.path().join(&channel_dir)).unwrap();

        let registry = PluginRegistry::load_with_global(workspace.path(), global.path());
        let loaded = registry
            .loaded_workspace
            .as_ref()
            .expect("loaded_workspace should be Some");
        assert_eq!(
            loaded.canonicalize().unwrap(),
            workspace.path().canonicalize().unwrap(),
        );
    }

    #[test]
    fn registry_watch_dirs_include_workspace_channel_root() {
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = registry_config_dir();
        let channel_root = workspace.path().join(&channel_dir);
        fs::create_dir_all(&channel_root).unwrap();

        let dirs = registry_watch_dirs(workspace.path());

        assert!(
            dirs.contains(&channel_root),
            "watcher must observe channel root so first-time plugins/ creation triggers registry reload"
        );
        assert!(
            dirs.contains(&channel_root.join("plugins")),
            "watcher should directly observe plugins/ after it exists"
        );
    }

    #[test]
    fn registry_loaded_workspace_is_none_outside_workspace() {
        let global = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap(); // no channel dir → not a workspace

        let registry = PluginRegistry::load_with_global(bare.path(), global.path());
        assert!(
            registry.loaded_workspace.is_none(),
            "loaded_workspace should be None outside workspace"
        );
    }

    // ── D1: manifest distribution fields (author, tags, repo) ────────────

    #[test]
    fn manifest_with_author_tags_repo_deserializes() {
        let raw = r#"
schema_version = 2

[plugin]
id = "fancy-app"
name = "Fancy App"
version = "1.2.3"
description = "A fancy app"
author = "Jane Doe"
tags = ["productivity", "ai"]
repo = "https://github.com/example/fancy-app"

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "fancy-app.main"
default = true
"#;
        let manifest: PluginManifest = toml::from_str(raw).expect("should parse");
        assert_eq!(manifest.plugin.author.as_deref(), Some("Jane Doe"));
        assert_eq!(manifest.plugin.tags, vec!["productivity", "ai"]);
        assert_eq!(
            manifest.plugin.repo.as_deref(),
            Some("https://github.com/example/fancy-app")
        );
    }

    #[test]
    fn manifest_without_distribution_fields_deserializes() {
        // Existing manifests without author/tags/repo must still load cleanly.
        let raw = r#"
schema_version = 2

[plugin]
id = "minimal-app"
name = "Minimal App"
version = "0.1.0"

[runtime]
kind = "python"
entry = "main.py"

[[contributes.views]]
id = "minimal-app.main"
default = true
"#;
        let manifest: PluginManifest = toml::from_str(raw).expect("should parse");
        assert!(manifest.plugin.author.is_none());
        assert!(manifest.plugin.tags.is_empty());
        assert!(manifest.plugin.repo.is_none());
    }

    #[test]
    fn find_dev_pack_plugin_matches_id_from_nested_start_dir() {
        let repo = tempfile::tempdir().unwrap();
        let dev_dir = repo.path().join("plugins").join("dev");
        fs::create_dir_all(&dev_dir).unwrap();
        write_plugin(&dev_dir, "com.plexi.canvas-grid", "Canvas Grid POC");

        // Search starts several directories below the repo root, mirroring a
        // pane cwd inside a subdirectory of the checkout.
        let start = repo.path().join("src").join("pane_ops");
        fs::create_dir_all(&start).unwrap();

        let found = find_dev_pack_plugin("com.plexi.canvas-grid", &start)
            .expect("dev-pack plugin should be found by walking up to plugins/dev");
        assert_eq!(found, dev_dir.join("com.plexi.canvas-grid"));
    }

    #[test]
    fn find_dev_pack_plugin_returns_none_for_unknown_id() {
        let repo = tempfile::tempdir().unwrap();
        let dev_dir = repo.path().join("plugins").join("dev");
        fs::create_dir_all(&dev_dir).unwrap();
        write_plugin(&dev_dir, "com.plexi.canvas-grid", "Canvas Grid POC");

        assert!(find_dev_pack_plugin("com.plexi.does-not-exist", repo.path()).is_none());
    }

    #[test]
    fn find_dev_pack_plugin_returns_none_without_apps_dev_dir() {
        let plain = tempfile::tempdir().unwrap();
        assert!(find_dev_pack_plugin("anything", plain.path()).is_none());
    }

    #[test]
    fn every_python_manifest_entry_imports_against_in_tree_sdk() {
        fn manifests_under(dir: &Path, manifests: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).expect("read plugin directory") {
                let entry = entry.expect("read plugin directory entry");
                let path = entry.path();
                if path.is_dir() {
                    manifests_under(&path, manifests);
                } else if path.file_name().is_some_and(|name| name == "manifest.toml") {
                    manifests.push(path);
                }
            }
        }

        let repo_root = std::env::var_os("PLEXI_PLUGIN_IMPORT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let plugins_root = repo_root.join("plugins");
        let sdk_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
        let mut manifests = Vec::new();
        manifests_under(&plugins_root, &mut manifests);
        manifests.sort();

        let mut import_targets = Vec::new();
        for manifest_path in manifests {
            let manifest_text = fs::read_to_string(&manifest_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display()));
            let manifest: PluginManifest = toml::from_str(&manifest_text)
                .unwrap_or_else(|error| panic!("parse {}: {error}", manifest_path.display()));
            if manifest.plugin.manifest_type != ManifestType::Python
                || !manifest.plugin.entry.ends_with(".py")
            {
                continue;
            }

            let entry = manifest_path
                .parent()
                .expect("manifest has parent")
                .join(&manifest.plugin.entry);
            import_targets.push((manifest.plugin.id, entry));
        }

        let mut command = Command::new("python3");
        command
            .arg("-c")
            .arg(
                r#"import importlib.util, os, pathlib, sys
for index, target in enumerate(sys.argv[1:]):
    plugin_id, entry = target.split('=', 1)
    path = pathlib.Path(entry)
    os.chdir(path.parent)
    spec = importlib.util.spec_from_file_location(f'_plexi_app_import_gate_{index}', path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    try:
        spec.loader.exec_module(module)
    except Exception:
        print(f'plugin {plugin_id} ({path}) failed to import against the in-tree SDK', file=sys.stderr)
        raise"#,
            )
            .env("PYTHONPATH", &sdk_path)
            .env_remove("PLEXI_CHANNEL")
            .env_remove("PLEXI_CONTEXT_ROOT")
            .env_remove("PLEXI_CONTEXT_ID")
            .env_remove("PLEXI_CONTEXT_NAME")
            .env_remove("PLEXI_SOCKET")
            .env_remove("PLEXI_RUNNING")
            .env_remove("PLEXI_PANE_ID");
        for (plugin_id, entry) in &import_targets {
            command.arg(format!("{plugin_id}={}", entry.display()));
        }
        let output = command
            .output()
            .expect("run Python imports against the in-tree SDK");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}
