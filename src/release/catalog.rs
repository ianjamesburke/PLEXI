//! Shared experiment command ownership for the host and documentation generators.

/// A clap path owned by an experiment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatePath {
    /// The subcommand at this path, and everything below it.
    Sub(&'static [&'static str]),
    /// The argument with this id on the subcommand at this path.
    Arg(&'static [&'static str], &'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ReleaseFeature {
    Assistant,
    AssistantTranscript,
    AiSetup,
    AgentsDashboard,
    ChangeSets,
    Ledger,
    CloudAccount,
    WasmApps,
    TreeAtlas,
    Marketplace,
    Daw,
    MediaIo,
    Accessibility,
    McpClient,
    CliOperations,
    Routines,
    AgentMesh,
    PluginAi,
    AgentChildren,
    FollowWork,
}

impl ReleaseFeature {
    pub const ALL: &'static [ReleaseFeature] = &[
        Self::Assistant,
        Self::AssistantTranscript,
        Self::AiSetup,
        Self::AgentsDashboard,
        Self::ChangeSets,
        Self::Ledger,
        Self::CloudAccount,
        Self::WasmApps,
        Self::TreeAtlas,
        Self::Marketplace,
        Self::Daw,
        Self::MediaIo,
        Self::Accessibility,
        Self::McpClient,
        Self::CliOperations,
        Self::Routines,
        Self::AgentMesh,
        Self::PluginAi,
        Self::AgentChildren,
        Self::FollowWork,
    ];

    /// The `[experiments]` config key and the name used by `plexi experiments`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Assistant => "assistant",
            Self::AssistantTranscript => "assistant_transcript",
            Self::AiSetup => "ai_setup",
            Self::AgentsDashboard => "command_view",
            Self::ChangeSets => "change_sets",
            Self::Ledger => "ledger",
            Self::CloudAccount => "cloud_account",
            Self::WasmApps => "wasm_apps",
            Self::TreeAtlas => "tree_atlas",
            Self::Marketplace => "marketplace",
            Self::Daw => "daw",
            Self::MediaIo => "media_io",
            Self::Accessibility => "accessibility",
            Self::McpClient => "mcp_client",
            Self::CliOperations => "cli_operations",
            Self::Routines => "routines",
            Self::AgentMesh => "agent_mesh",
            Self::PluginAi => "plugin_ai",
            Self::AgentChildren => "agent_children",
            Self::FollowWork => "follow_work",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|f| f.key() == key)
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Assistant => "Host AI assistant pane and the `assistant` commands",
            Self::AssistantTranscript => "Select and copy across Assistant messages and gaps",
            Self::AiSetup => "Guided AI backend setup (`ai setup`, `ai onboard`)",
            Self::AgentsDashboard => "Agent runs dashboard pane and `agents-dashboard`",
            Self::ChangeSets => "Preview and accept agent edits (`changes`)",
            Self::Ledger => "Token and cost summary (`ledger`)",
            Self::CloudAccount => "Optional cloud account and history retention",
            Self::WasmApps => "Native Rust/WASM plugins and the GPU canvas",
            Self::TreeAtlas => "Context tree overview at root with Cmd+Escape",
            Self::Marketplace => "App marketplace: browse, search, publish",
            Self::Daw => "DAW engine proof of concept",
            Self::MediaIo => "Audio and video player panes",
            Self::Accessibility => "AccessKit accessibility tree",
            Self::McpClient => "MCP client: host MCP config and `view open --mcp`",
            Self::CliOperations => "Approved typed CLI operations for sandboxed plugins",
            Self::Routines => "Scheduled commands (`routine`)",
            Self::AgentMesh => "Agent roles, spawning, teams and fleet control (`agent` beyond status hooks and worker completion)",
            Self::PluginAi => "AI calls from Python plugins (`ai.query`)",
            Self::FollowWork => "Follow the work by outcome, handoff and agent in the current context",
            Self::AgentChildren => "An agent spawned from a pane opens as that pane's child, not a split beside it",
        }
    }

    /// True when changing this experiment requires `plexi host restart`.
    /// AgentMesh reads current global config at each admission; pure CLI gates
    /// read it on each invocation.
    pub fn requires_restart(self) -> bool {
        !matches!(
            self,
            Self::AiSetup | Self::Ledger | Self::AgentMesh | Self::AssistantTranscript
        )
    }

    /// The clap paths this experiment owns. Empty for runtime-only surfaces
    /// that have no command of their own.
    pub fn owned_paths(self) -> &'static [GatePath] {
        use GatePath::{Arg, Sub};
        match self {
            Self::Assistant => &[Sub(&["assistant"])],
            Self::AiSetup => &[Sub(&["ai", "setup"]), Sub(&["ai", "onboard"])],
            Self::AgentsDashboard => &[Sub(&["agents-dashboard"])],
            Self::ChangeSets => &[Sub(&["changes"])],
            Self::Ledger => &[Sub(&["ledger"])],
            Self::CloudAccount => &[Sub(&["account"])],
            Self::Marketplace => &[
                Sub(&["plugin", "publish"]),
                Sub(&["plugin", "browse"]),
                Sub(&["plugin", "search"]),
            ],
            Self::McpClient => &[
                Sub(&["events", "mcp-config"]),
                Arg(&["view", "open"], "mcp"),
            ],
            Self::Routines => &[Sub(&["routine"])],
            Self::FollowWork => &[
                Sub(&["agent", "tree"]),
                Arg(&["agent", "spawn"], "work_ref"),
            ],
            Self::AgentMesh => &[
                Sub(&["agent", "create"]),
                Sub(&["agent", "flags"]),
                Sub(&["agent", "fleet"]),
                Sub(&["agent", "history"]),
                Sub(&["agent", "new-chat"]),
                Sub(&["agent", "next"]),
                Sub(&["agent", "open"]),
                Sub(&["agent", "reopen"]),
                Sub(&["agent", "result"]),
                Sub(&["agent", "spawn"]),
                Sub(&["agent", "start"]),
                Sub(&["agent", "team"]),
                Sub(&["agent", "wait"]),
            ],
            Self::AssistantTranscript
            | Self::CliOperations
            | Self::WasmApps
            | Self::TreeAtlas
            | Self::Daw
            | Self::MediaIo
            | Self::Accessibility
            | Self::PluginAi
            | Self::AgentChildren => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn agent_mesh_gate_does_not_require_restart() {
        assert!(!super::ReleaseFeature::AgentMesh.requires_restart());
    }
}
