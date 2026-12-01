//! Where a launched agent's definition came from (stint 1891). A relaunch
//! reads the definition from here, so a later definition of the same name in
//! another tier never supplies its flags or persona.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{AgentDefinition, AgentSource};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DefinitionSource {
    /// The person's own definition, or the built-in one behind it.
    Global,
    WorkspaceRoot(#[serde(deserialize_with = "super::memory::decode_workspace_root")] PathBuf),
    /// The launch was composed outside a definition (a team ballot), so no
    /// definition reproduces it.
    Unbound,
}

impl DefinitionSource {
    /// The source of `definition`, resolved against `canonical_workspace`.
    pub(crate) fn of(
        definition: &AgentDefinition,
        canonical_workspace: Option<PathBuf>,
    ) -> Result<Self, String> {
        match definition.source {
            AgentSource::User | AgentSource::BuiltIn => Ok(Self::Global),
            AgentSource::Workspace => {
                canonical_workspace.map(Self::WorkspaceRoot).ok_or_else(|| {
                    format!(
                        "agent '{}' is a workspace definition with no resolved workspace",
                        definition.id
                    )
                })
            }
        }
    }

    /// What a saved record establishes: its own source, the one its Claude
    /// memory binding attests, or that a team composed it. `None` for a record
    /// written before sources were kept.
    pub(crate) fn recorded(
        source: Option<&Self>,
        memory: Option<&super::memory::ClaudeMemoryIdentity>,
        spawned_by: Option<&str>,
    ) -> Option<Self> {
        use crate::broker::pane_authority::Spawner;
        source
            .cloned()
            .or_else(|| memory.map(super::memory::ClaudeMemoryIdentity::source))
            .or_else(|| {
                matches!(Spawner::parse(spawned_by), Spawner::Team(_)).then_some(Self::Unbound)
            })
    }
}
