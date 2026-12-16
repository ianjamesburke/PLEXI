//! App permission enforcement — PGAP v4 capability-based model.
//!
//! Permissions are keyed by `(plugin_id, workspace_root, capability)` triple and
//! persisted to `permissions.jsonl` (append-only, one decision per line).
//!
//! The v2 boolean-field model (`terminal_write`, `filesystem`, etc.) is replaced
//! by a `HashSet<Capability>`.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::convert::TryFrom;
use std::fmt;


// ── Capability enum ───────────────────────────────────────────────────────────

/// v3 capability set. Matches the strings in manifest.toml / Init handshake.
/// A variant's `Plugin availability:` doc line says which plugin runtimes can
/// use it; `tools/gen_manifest_docs.py` publishes it, and no line means every
/// runtime can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Read files within workspace_root.
    FsRead,
    /// Write files within workspace_root.
    FsWrite,
    /// Outbound HTTP(S) requests.
    NetHttp,
    /// Call SecretGet (scoped to workspace_root).
    /// Plugin availability: Not available to plugins yet.
    SecretsGet,
    /// Open typed pipes (JSON or binary mode).
    PipeOpen,
    /// Launch another plugin in a new pane.
    /// Plugin availability: WebAssembly plugins only, not yet Python plugins.
    SpawnView,
    /// Capture microphone audio via host broker.
    /// Plugin availability: Not available to plugins yet.
    AudioRecord,
    /// Play audio via host `rodio` broker.
    AudioPlayback,
    /// Render directly through the host WASM GPU surface.
    GpuRender,
    /// Decode and display video via host broker.
    /// Plugin availability: Not available to plugins yet.
    VideoPlayback,
    /// Set and cancel one-shot timers that fire PlexiEvent::Timer.
    Timer,
    /// Issue tier-routed LLM calls through the Plexi AI broker (`ai.query`).
    /// The host owns the API key and the cost ledger; plugins never see the key.
    /// Plugin availability: WebAssembly plugins; Python plugins while the `plugin_ai` experiment is on.
    AiQuery,
    /// Receive MIDI 1.0 byte streams from a connected hardware controller via
    /// the host CoreMIDI broker (#320). Per-port; the manifest declares the
    /// capability and the OpenMidiInput dispatch validates the gate.
    /// Plugin availability: Not available to plugins yet.
    MidiIn,
    /// Send MIDI 1.0 byte streams to a connected hardware destination via the
    /// host CoreMIDI broker (#320). Per-port; the SendMidi dispatch validates
    /// the gate.
    /// Plugin availability: Not available to plugins yet.
    MidiOut,
    /// Drive a linked terminal pane via the v3.5 Canvas Terminal Binding
    /// Primitives (`terminal.bindings`, #78). Covers all of:
    /// `RequestLinkedTerminal`, `RunInLinkedTerminal`, `InsertPathToken`,
    /// `RequestCommandPreview`, `OpenArtifact`. Single capability across
    /// the surface so a plugin's manifest declares one intent ("I drive a
    /// terminal") rather than enumerating each verb.
    /// Plugin availability: Not available to plugins yet.
    TerminalBindings,
    /// Show a native macOS file picker dialog (`fs.pick`, #514).
    /// Returns picked paths via `PlexiEvent::FilePicked`. Plugins without this
    /// capability receive `PlexiEvent::FilePickCancelled` immediately.
    FsPick,
    /// Spawn a new pane via DrawCommand::SpawnPane (#592).
    /// Plugin availability: Not available to plugins yet.
    PanesSpawn,
    /// Read pane metadata and state across the workspace (stint 0013/0014).
    /// Gates the PGAP path for `ListPanes`, `GetPaneInfo`, `GetPreviousPaneInfo`,
    /// `GetPaneState`, `CapturePane`, and `ListContexts` — the same host
    /// handlers `plexi pane list` / `plexi pane info` use over PLEXI_SOCKET.
    /// Plugin availability: Not available to plugins yet.
    PanesRead,
    /// Act on other panes (stint 0013/0014). Gates the PGAP path for
    /// `FocusPane`, `ClosePane`, `SendToPane`, `KeyPane`, `SetPaneTitle`,
    /// and `SendPaneAction` — the same host handlers the `plexi pane` CLI
    /// commands use over PLEXI_SOCKET.
    /// Plugin availability: Not available to plugins yet.
    PanesControl,
    /// Inspect and mutate other plugins' permission state (stint 0017). No
    /// host request checks it today: `SetPermission` was removed (stint 1272)
    /// and `ListPermissions` is ungated (removal tracked under stint 1285).
    /// Moving widening decisions to host-owned consent is stints 1264 and 1238.
    /// Plugin availability: Not available to plugins yet.
    PermissionsManage,
    /// Read the Plexi host channel log via the host-mediated `read_host_log`
    /// effect (stint 0444). The host owns path resolution — it tails its own
    /// `~/.plexi-<channel>/plexi.log` and returns the text — so the plugin never
    /// names or opens the file and the WASM sandbox mounts stay limited to the
    /// SDK and plugin dir. A Python plugin is asked for it at each use the
    /// person has not allowed (stint 1238).
    LogsRead,
    /// Connect to an MCP server the *user* configured in
    /// `<config_dir>/mcp_servers.toml` (stint 0382). Gates
    /// `Effect::McpConnect` / `McpSend` / `McpDisconnect`: the host spawns and
    /// owns the server process, the plugin speaks the MCP protocol over it.
    ///
    /// The plugin names a server by id only. Argv comes from user-owned config
    /// and never from the plugin, so this capability authorizes "talk to a server
    /// the user configured", never "run this command" — a plugin holding it
    /// cannot reach a binary the user has not already listed.
    McpClient,
    /// Request the typed one-shot CLI operations the plugin package declares in
    /// `[[cli_operation]]` (stint 1175). Manifest membership only allows the plugin
    /// to *ask*: every invocation is separately admitted by the permission
    /// monitor against the exact operation, workspace, package and executable.
    CliOperations,
    /// See the agent tree of the caller's own context and focus a live agent
    /// in it (stint 2200). Served only under the `follow_work` experiment; the
    /// host scopes every read to the caller's context and never sends to an
    /// agent. A Python plugin is asked for it at use.
    /// Plugin availability: Python plugins while the `follow_work` experiment is on.
    AgentsFollow,
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl Capability {
    /// Capabilities guarding the protocol media operations (audio playback,
    /// microphone capture and device listing, MIDI device listing/in/out,
    /// video decoder open/state/close). All sit behind the `media_io`
    /// release experiment.
    pub const MEDIA_IO: [Capability; 5] = [
        Self::AudioRecord,
        Self::AudioPlayback,
        Self::VideoPlayback,
        Self::MidiIn,
        Self::MidiOut,
    ];

    /// One-line human-readable description shown in the permission grant
    /// modal under the wire-format capability string.
    pub fn description(self) -> &'static str {
        match self {
            Self::FsRead => "Read files in this workspace",
            Self::FsWrite => "Write files in this workspace",
            Self::NetHttp => "Make outbound HTTP requests",
            Self::SecretsGet => "Read secrets scoped to this workspace",
            Self::PipeOpen => "Open data pipes to other panes",
            Self::SpawnView => "Launch another plugin in a new pane",
            Self::AudioRecord => "Capture microphone audio",
            Self::AudioPlayback => "Play audio",
            Self::GpuRender => "Render through the WASM GPU surface",
            Self::VideoPlayback => "Decode and display video",
            Self::Timer => "Schedule timers",
            Self::AiQuery => "Make AI calls through the Plexi broker",
            Self::MidiIn => "Receive input from MIDI devices",
            Self::MidiOut => "Send output to MIDI devices",
            Self::TerminalBindings => "Drive a linked terminal pane",
            Self::FsPick => "Show a native file picker",
            Self::PanesSpawn => "Open new panes in your workspace",
            Self::PanesRead => "See your open panes and read plugin or terminal pane state",
            Self::PanesControl => "Control your panes: focus, close, send input, and drive plugins",
            Self::PermissionsManage => "See and change what other plugins are allowed to do",
            Self::LogsRead => "Read the Plexi host log",
            Self::McpClient => "Talk to the MCP servers you have configured",
            Self::CliOperations => "Ask to run the approved command-line operations it declares",
            Self::AgentsFollow => "See the agents working in this context and jump to one",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FsRead => "fs.read",
            Self::FsWrite => "fs.write",
            Self::NetHttp => "net.http",
            Self::SecretsGet => "secrets.get",
            Self::PipeOpen => "pipe.open",
            Self::SpawnView => "spawn.plugin",
            Self::AudioRecord => "audio.record",
            Self::AudioPlayback => "audio.playback",
            Self::GpuRender => "gpu.render",
            Self::VideoPlayback => "video.playback",
            Self::Timer => "timer",
            Self::AiQuery => "ai.query",
            Self::MidiIn => "midi.in",
            Self::MidiOut => "midi.out",
            Self::TerminalBindings => "terminal.bindings",
            Self::FsPick => "fs.pick",
            Self::PanesSpawn => "panes.spawn",
            Self::PanesRead => "panes.read",
            Self::PanesControl => "panes.control",
            Self::PermissionsManage => "permissions.manage",
            Self::LogsRead => "logs.read",
            Self::McpClient => "mcp.client",
            Self::CliOperations => "cli.operations",
            Self::AgentsFollow => "agents.follow",
        }
    }

    /// Every capability variant. The single source of truth for "all known
    /// capabilities" — validators iterate this instead of hand-rolling string
    /// lists. `as_str` owns the wire spelling; parsing and manifest validation
    /// derive their accepted IDs from this list.
    pub const ALL: &'static [Capability] = &[
        Self::FsRead,
        Self::FsWrite,
        Self::NetHttp,
        Self::SecretsGet,
        Self::PipeOpen,
        Self::SpawnView,
        Self::AudioRecord,
        Self::AudioPlayback,
        Self::GpuRender,
        Self::VideoPlayback,
        Self::Timer,
        Self::AiQuery,
        Self::MidiIn,
        Self::MidiOut,
        Self::TerminalBindings,
        Self::FsPick,
        Self::PanesSpawn,
        Self::PanesRead,
        Self::PanesControl,
        Self::PermissionsManage,
        Self::LogsRead,
        Self::McpClient,
        Self::CliOperations,
        Self::AgentsFollow,
    ];

    /// All capability wire strings, derived from [`Capability::ALL`].
    pub fn all_str_values() -> Vec<&'static str> {
        Self::ALL.iter().map(|c| c.as_str()).collect()
    }

    /// Returns a human-readable description of why this capability cannot be
    /// satisfied by the current config, or `None` if it is satisfiable.
    /// Called before spawning any plugin process — if any declared capability
    /// returns `Some(...)`, the host shows an error tile instead of launching.
    pub fn config_missing_reason(&self, config: &crate::config::PlexiConfig) -> Option<String> {
        match self {
            Capability::AiQuery => {
                if config.ai.is_none() {
                    Some("ai.query requires [ai] config".to_string())
                } else {
                    None
                }
            }
            // All other capabilities are config-independent.
            _ => None,
        }
    }

    /// The experiment that must be on before the host serves this capability
    /// to a plugin of this runtime. Mirrors the runtime gates in
    /// `wasm_python` (cli.operations, mcp.client, Python ai.query) and
    /// `apply_media_release_gate`; install and `plugin check` read it to warn.
    pub fn experiment(self, python: bool) -> Option<crate::release::ReleaseFeature> {
        use crate::release::ReleaseFeature;
        match self {
            Self::CliOperations => Some(ReleaseFeature::CliOperations),
            Self::McpClient => Some(ReleaseFeature::McpClient),
            Self::AgentsFollow => Some(ReleaseFeature::FollowWork),
            Self::AiQuery if python => Some(ReleaseFeature::PluginAi),
            cap if Self::MEDIA_IO.contains(&cap) => Some(ReleaseFeature::MediaIo),
            _ => None,
        }
    }

    /// Returns true for capabilities that require explicit first-run user consent.
    /// These are withheld (treated as Yellow) when no stored decision exists,
    /// so the plugin must send a CapabilityRequest to trigger the consent modal.
    pub fn is_sensitive(self) -> bool {
        // List both groups explicitly so new capabilities require a consent decision.
        match self {
            Self::PanesSpawn
            | Self::PanesRead
            | Self::PanesControl
            | Self::PermissionsManage
            | Self::SpawnView
            | Self::AiQuery
            | Self::AudioRecord
            | Self::TerminalBindings
            | Self::FsWrite
            | Self::SecretsGet
            | Self::NetHttp => true,
            Self::FsRead
            | Self::PipeOpen
            | Self::AudioPlayback
            | Self::GpuRender
            | Self::VideoPlayback
            | Self::Timer
            | Self::MidiIn
            | Self::MidiOut
            | Self::FsPick
            | Self::LogsRead
            | Self::McpClient
            | Self::CliOperations
            | Self::AgentsFollow => false,
        }
    }
}

/// Error produced when a manifest or decision log names a capability that is not
/// in the `Capability` enum. This is the replacement for the old `From<&str>`
/// silent fallback to `FsRead`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownCapability(pub String);

impl fmt::Display for UnknownCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown capability: '{}'", self.0)
    }
}

impl std::error::Error for UnknownCapability {}

impl<'a> TryFrom<&'a str> for Capability {
    type Error = UnknownCapability;

    fn try_from(s: &'a str) -> Result<Self, Self::Error> {
        Self::ALL
            .iter()
            .copied()
            .find(|cap| cap.as_str() == s)
            .ok_or_else(|| UnknownCapability(s.to_string()))
    }
}

/// IDs owned by future host projections. Reservation never creates a grant.
pub const RESERVED_CAPABILITY_IDS: &[&str] = &["usage.read", "usage.refresh"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityId {
    Available,
    Reserved,
}

/// The manifest capability registry: existing runtime IDs plus reserved IDs.
/// All callers derive strings from the runtime enum rather than duplicate lists.
pub fn capability_ids() -> impl Iterator<Item = (&'static str, CapabilityId)> {
    Capability::ALL
        .iter()
        .map(|cap| (cap.as_str(), CapabilityId::Available))
        .chain(
            RESERVED_CAPABILITY_IDS
                .iter()
                .map(|id| (*id, CapabilityId::Reserved)),
        )
}

// ── PluginPermissions ────────────────────────────────────────────────────────────

/// Per-plugin, per-workspace permission set (v3).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PluginPermissions {
    /// Granted capabilities for this plugin in this workspace.
    pub capabilities: HashSet<Capability>,
    /// Permanently blocked capabilities — auto-denied without a modal.
    #[serde(default)]
    pub blocked: HashSet<Capability>,
    /// True when this is a built-in plugin; bypasses all capability checks.
    #[serde(default)]
    pub is_builtin: bool,
    /// Allowed HTTP hosts. Empty = unrestricted.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

impl PluginPermissions {
    /// Move every media-I/O capability out of the granted set and into
    /// `blocked`, so each protocol media operation (playback, capture, device
    /// listing, MIDI in/out, video decode) is auto-denied without a prompt.
    /// Returns the withheld capabilities. Release gating is additive: this
    /// never grants anything, and the remaining capability checks are untouched.
    pub fn withhold_media_io(&mut self) -> Vec<Capability> {
        let withheld: Vec<Capability> = Capability::MEDIA_IO
            .iter()
            .copied()
            .filter(|cap| self.capabilities.remove(cap))
            .collect();
        self.blocked.extend(Capability::MEDIA_IO.iter().copied());
        withheld
    }

    /// Full permissions for built-in first-party plugins — bypasses all checks.
    pub fn builtin() -> Self {
        Self {
            capabilities: HashSet::new(), // not needed — is_builtin bypasses checks
            blocked: HashSet::new(),
            is_builtin: true,
            allowed_hosts: vec![],
        }
    }

    /// Create a permissions set from a list of v3 capability strings.
    /// Unknown capability strings are logged and dropped — manifest loaders
    /// should validate with `parse_capability_strings` first and refuse to
    /// install a plugin that names an unknown capability.
    #[cfg(test)]
    pub fn from_capability_strings(strings: &[String]) -> Self {
        let mut capabilities = HashSet::new();
        for s in strings {
            match Capability::try_from(s.as_str()) {
                Ok(cap) => {
                    capabilities.insert(cap);
                }
                Err(e) => {
                    log::warn!("app_permissions: {e}; dropped");
                }
            }
        }
        Self {
            capabilities,
            blocked: HashSet::new(),
            is_builtin: false,
            allowed_hosts: vec![],
        }
    }
}

/// Parse a list of capability strings, returning an error on the first unknown
/// entry. Manifest loaders should call this before installing a plugin.
pub fn parse_capability_strings(
    strings: &[String],
) -> Result<HashSet<Capability>, UnknownCapability> {
    strings
        .iter()
        .map(|s| Capability::try_from(s.as_str()))
        .collect()
}

// ── PermissionCheck result ────────────────────────────────────────────────────

/// Result of a permission check.
#[derive(Debug)]
#[cfg(test)]
pub enum PermissionCheck {
    Allowed,
    Denied(String),
}

// ── v3 check API ──────────────────────────────────────────────────────────────

/// Check whether a specific capability is granted for a plugin+workspace pair.
#[cfg(test)]
pub fn check(perms: &PluginPermissions, cap: Capability) -> PermissionCheck {
    if perms.is_builtin {
        return PermissionCheck::Allowed;
    }
    if perms.capabilities.contains(&cap) {
        PermissionCheck::Allowed
    } else {
        PermissionCheck::Denied(format!(
            "App does not have the '{}' capability. Use CapabilityRequest to prompt the user.",
            cap
        ))
    }
}

/// Returns true if this capability is permanently blocked for this plugin.
/// Callers should check this before adding to pending_prompts — blocked
/// caps should be auto-denied without showing a modal.
#[cfg(test)]
pub fn is_blocked(perms: &PluginPermissions, cap: Capability) -> bool {
    !perms.is_builtin && perms.blocked.contains(&cap)
}


pub fn wasm_capability_requires_consent(capability_id: &str) -> bool {
    capability_id == "ai.query"
        || capability_id == "state:read-write"
        || capability_id == "pipe.open"
        || capability_id == "gpu.render"
        || capability_id == "audio.playback"
        || capability_id.starts_with("fs:read:")
        || capability_id.starts_with("fs:write:")
        || capability_id.starts_with("net:fetch:")
        || capability_id == "audio:record"
        || capability_id.starts_with("audio:record:")
        || capability_id == "spawn-child"
        || capability_id.starts_with("spawn-child:")
        || capability_id == "spawn.plugin"
        || capability_id == "clipboard.read"
        || capability_id == "clipboard.write"
        || capability_id == "notify"
        || capability_id == "open-pane"
        || capability_id.starts_with("open-pane:")
}

pub fn validate_wasm_capability_id(capability_id: &str) -> Result<(), String> {
    if capability_id == "ai.query"
        || capability_id == "state:read-write"
        || capability_id == "pipe.open"
        || capability_id == "gpu.render"
        || capability_id == "audio.playback"
        || capability_id.starts_with("fs:read:")
        || capability_id.starts_with("fs:write:")
        || capability_id.starts_with("net:fetch:")
        || capability_id == "audio:record"
        || capability_id.starts_with("audio:record:")
        || capability_id == "spawn-child"
        || capability_id.starts_with("spawn-child:")
        || capability_id == "spawn.plugin"
        || capability_id == "clipboard.read"
        || capability_id == "clipboard.write"
        || capability_id == "notify"
        || capability_id == "open-pane"
        || capability_id.starts_with("open-pane:")
    {
        Ok(())
    } else {
        Err(format!(
            "unknown raw WASM capability '{capability_id}' — expected ai.query, state:read-write, pipe.open, gpu.render, audio.playback, fs:read:<path>, fs:write:<path>, net:fetch:<host>, audio:record, spawn-child, spawn.plugin, clipboard.read, clipboard.write, notify, or open-pane"
        ))
    }
}

pub fn wasm_capability_description(capability_id: &str) -> &'static str {
    if capability_id == "ai.query" {
        "Make AI calls through the Plexi broker"
    } else if capability_id == "state:read-write" {
        "Read and write plugin state through the host store"
    } else if capability_id == "pipe.open" {
        "Open data pipes to other panes"
    } else if capability_id == "gpu.render" {
        "Render through the WASM GPU surface"
    } else if capability_id == "audio.playback" {
        "Play audio"
    } else if capability_id.starts_with("fs:read:") {
        "Read files at the scoped path"
    } else if capability_id.starts_with("fs:write:") {
        "Write files at the scoped path"
    } else if capability_id.starts_with("net:fetch:") {
        "Fetch from the scoped network host"
    } else if capability_id == "audio:record" || capability_id.starts_with("audio:record:") {
        "Capture microphone audio"
    } else if capability_id == "spawn-child" || capability_id.starts_with("spawn-child:") {
        "Spawn a child process"
    } else if capability_id == "spawn.plugin" {
        "Open another plugin in a pane"
    } else if capability_id == "clipboard.read" {
        "Read text from the clipboard"
    } else if capability_id == "clipboard.write" {
        "Write text to the clipboard"
    } else if capability_id == "notify" {
        "Post a host notification"
    } else if capability_id == "open-pane" || capability_id.starts_with("open-pane:") {
        "Open a new pane"
    } else {
        "Unknown WASM capability"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_all_round_trips() {
        // ALL must contain every variant exactly once, and each variant must
        // round-trip through as_str / try_from. A variant added to the enum
        // but not to ALL would silently weaken every ALL-derived validator.
        let mut seen = HashSet::new();
        for &cap in Capability::ALL {
            assert!(seen.insert(cap), "duplicate in Capability::ALL: {cap}");
            assert_eq!(
                Capability::try_from(cap.as_str()).expect("must round-trip"),
                cap
            );
        }
        assert_eq!(
            Capability::ALL.len(),
            24,
            "update Capability::ALL (and this count) when adding a variant"
        );
        assert_eq!(Capability::all_str_values().len(), Capability::ALL.len());
    }

    #[test]
    fn ai_query_capability_recognized() {
        // Manifest validator must accept "ai.query" and round-trip through
        // Capability::try_from / as_str without truncation or coercion.
        let parsed = Capability::try_from("ai.query").expect("ai.query must parse");
        assert_eq!(parsed, Capability::AiQuery);
        assert_eq!(parsed.as_str(), "ai.query");

        // Permissions parser must populate the granted set.
        let perms = PluginPermissions::from_capability_strings(&["ai.query".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::AiQuery),
            "ai.query must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::AiQuery),
            PermissionCheck::Allowed
        ));
    }

    #[test]
    fn logs_read_capability_recognized() {
        // The logs plugin declares `logs.read` to reach the host-mediated
        // `read_host_log` effect (stint 0444), so it must round-trip through
        // the manifest validator.
        let parsed = Capability::try_from("logs.read").expect("logs.read must parse");
        assert_eq!(parsed, Capability::LogsRead);
        assert_eq!(parsed.as_str(), "logs.read");

        let perms = PluginPermissions::from_capability_strings(&["logs.read".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::LogsRead),
            "logs.read must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::LogsRead),
            PermissionCheck::Allowed
        ));
    }

    #[test]
    fn terminal_bindings_capability_recognized() {
        // v3.5 #78. The single capability that gates all 5 binding primitives.
        let parsed =
            Capability::try_from("terminal.bindings").expect("terminal.bindings must parse");
        assert_eq!(parsed, Capability::TerminalBindings);
        assert_eq!(parsed.as_str(), "terminal.bindings");

        let perms = PluginPermissions::from_capability_strings(&["terminal.bindings".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::TerminalBindings),
            "terminal.bindings must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::TerminalBindings),
            PermissionCheck::Allowed
        ));

        let empty = PluginPermissions::from_capability_strings(&[]);
        match check(&empty, Capability::TerminalBindings) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("terminal.bindings"),
                    "denial reason must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => {
                panic!("must be denied without manifest declaration")
            }
        }
    }

    #[test]
    fn panes_spawn_capability_recognized() {
        let parsed = Capability::try_from("panes.spawn").expect("panes.spawn must parse");
        assert_eq!(parsed, Capability::PanesSpawn);
        assert_eq!(parsed.as_str(), "panes.spawn");
        let perms = PluginPermissions::from_capability_strings(&["panes.spawn".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::PanesSpawn),
            "panes.spawn must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::PanesSpawn),
            PermissionCheck::Allowed
        ));
        match check(
            &PluginPermissions::from_capability_strings(&[]),
            Capability::PanesSpawn,
        ) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("panes.spawn"),
                    "denial must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => panic!("must be denied without declaration"),
        }
    }

    #[test]
    fn panes_read_capability_recognized() {
        let parsed = Capability::try_from("panes.read").expect("panes.read must parse");
        assert_eq!(parsed, Capability::PanesRead);
        assert_eq!(parsed.as_str(), "panes.read");
        assert!(parsed.is_sensitive(), "panes.read must be sensitive");
        let perms = PluginPermissions::from_capability_strings(&["panes.read".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::PanesRead),
            "panes.read must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::PanesRead),
            PermissionCheck::Allowed
        ));
        match check(
            &PluginPermissions::from_capability_strings(&[]),
            Capability::PanesRead,
        ) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("panes.read"),
                    "denial must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => panic!("must be denied without declaration"),
        }
    }

    #[test]
    fn panes_control_capability_recognized() {
        let parsed = Capability::try_from("panes.control").expect("panes.control must parse");
        assert_eq!(parsed, Capability::PanesControl);
        assert_eq!(parsed.as_str(), "panes.control");
        assert!(parsed.is_sensitive(), "panes.control must be sensitive");
        let perms = PluginPermissions::from_capability_strings(&["panes.control".to_string()]);
        assert!(
            perms.capabilities.contains(&Capability::PanesControl),
            "panes.control must end up in granted capabilities"
        );
        assert!(matches!(
            check(&perms, Capability::PanesControl),
            PermissionCheck::Allowed
        ));
        match check(
            &PluginPermissions::from_capability_strings(&[]),
            Capability::PanesControl,
        ) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("panes.control"),
                    "denial must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => panic!("must be denied without declaration"),
        }
    }

    #[test]
    fn permissions_manage_capability_recognized() {
        let parsed =
            Capability::try_from("permissions.manage").expect("permissions.manage must parse");
        assert_eq!(parsed, Capability::PermissionsManage);
        assert_eq!(parsed.as_str(), "permissions.manage");
        assert!(
            parsed.is_sensitive(),
            "permissions.manage must be sensitive"
        );
        let perms = PluginPermissions::from_capability_strings(&["permissions.manage".to_string()]);
        assert!(perms.capabilities.contains(&Capability::PermissionsManage));
        assert!(matches!(
            check(&perms, Capability::PermissionsManage),
            PermissionCheck::Allowed
        ));
        match check(
            &PluginPermissions::from_capability_strings(&[]),
            Capability::PermissionsManage,
        ) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("permissions.manage"),
                    "denial must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => panic!("must be denied without declaration"),
        }
    }

    #[test]
    fn ai_query_denied_when_not_declared() {
        let perms = PluginPermissions::from_capability_strings(&[]);
        match check(&perms, Capability::AiQuery) {
            PermissionCheck::Denied(reason) => {
                assert!(
                    reason.contains("ai.query"),
                    "denial reason must name capability: {reason}"
                );
            }
            PermissionCheck::Allowed => panic!("must be denied without manifest declaration"),
        }
    }

    #[test]
    fn is_blocked_returns_true_for_blocked_cap() {
        let mut perms = PluginPermissions::default();
        perms.blocked.insert(Capability::NetHttp);
        assert!(is_blocked(&perms, Capability::NetHttp));
        assert!(!is_blocked(&perms, Capability::FsRead));
    }

    #[test]
    fn is_blocked_always_false_for_builtin() {
        let mut perms = PluginPermissions::builtin();
        perms.blocked.insert(Capability::NetHttp); // even if manually set
        assert!(!is_blocked(&perms, Capability::NetHttp));
    }

    #[test]
    fn wasm_capability_review_ids_validate_current_forms() {
        for capability_id in [
            "ai.query",
            "state:read-write",
            "pipe.open",
            "gpu.render",
            "audio.playback",
            "fs:read:{workspace}",
            "fs:write:/tmp/project",
            "net:fetch:api.github.com",
            "audio:record",
            "spawn-child",
            "spawn.plugin",
            "clipboard.read",
            "clipboard.write",
            "notify",
            "open-pane",
        ] {
            validate_wasm_capability_id(capability_id)
                .unwrap_or_else(|e| panic!("{capability_id} should validate: {e}"));
            assert_ne!(
                wasm_capability_description(capability_id),
                "Unknown WASM capability"
            );
            assert!(
                wasm_capability_requires_consent(capability_id),
                "{capability_id} should require explicit review"
            );
        }
    }

    #[test]
    fn wasm_capability_review_ids_reject_unknown_forms() {
        let err = validate_wasm_capability_id("net:dial:api.github.com").unwrap_err();
        assert!(err.contains("unknown raw WASM capability"));
    }
}
