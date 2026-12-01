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
    /// No definition loaded, so it started on the harness's base flags.
    Unbound,
    /// The caller composed the whole command. Like a chat launched by hand, it
    /// resumes with nothing added.
    Raw,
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

    /// What a saved record establishes: its own source, or the one its Claude
    /// memory binding attests. `None` for a record written before sources.
    pub(crate) fn recorded(
        source: Option<&Self>,
        memory: Option<&super::memory::ClaudeMemoryIdentity>,
    ) -> Option<Self> {
        source
            .cloned()
            .or_else(|| memory.map(super::memory::ClaudeMemoryIdentity::source))
    }
}
