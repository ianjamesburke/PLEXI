//! Where each agent CLI keeps its user config. Each one relocates its whole
//! config with one variable (Claude Code `CLAUDE_CONFIG_DIR`, Codex
//! `CODEX_HOME`, Pi `PI_CODING_AGENT_DIR`). Plexi's skill and hook installers
//! and its session lookups take the root from here and nowhere else.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentConfig {
    Claude,
    Codex,
    Pi,
}

impl AgentConfig {
    /// The variable the agent CLI reads to relocate its config.
    pub const fn variable(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
            Self::Pi => "PI_CODING_AGENT_DIR",
        }
    }

    const fn default_dir(self) -> &'static str {
        match self {
            Self::Claude => ".claude",
            Self::Codex => ".codex",
            Self::Pi => ".pi/agent",
        }
    }

    /// `value`, the variable's value, when set and non-empty, else the default
    /// under `home`. A relative value is an error: the agent CLI would resolve
    /// it against its own working directory, which Plexi cannot know.
    pub fn resolve(self, value: Option<&str>, home: &Path) -> Result<PathBuf, String> {
        match value.filter(|value| !value.is_empty()) {
            Some(value) if Path::new(value).is_absolute() => Ok(PathBuf::from(value)),
            Some(value) => Err(format!(
                "{} is set to the relative path `{value}`; set it to an absolute path or unset it",
                self.variable()
            )),
            None => Ok(home.join(self.default_dir())),
        }
    }

    /// The root for this process's environment.
    pub fn root(self) -> Result<PathBuf, String> {
        let value = crate::host::env::var(self.variable());
        let home = dirs::home_dir().ok_or_else(|| {
            log::error!("agent_config: home directory is unknown");
            "the home directory is unknown; set HOME".to_string()
        })?;
        let root = self.resolve(value.as_deref(), &home).inspect_err(|error| {
            log::error!("agent_config: {error}");
        })?;
        let source = if value.is_some_and(|value| !value.is_empty()) {
            self.variable()
        } else {
            "default"
        };
        log::info!(
            "agent_config: {self:?} root={} source={source}",
            root.display()
        );
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::AgentConfig;
    use std::path::Path;

    #[test]
    fn unset_or_empty_variable_keeps_todays_root() {
        let home = Path::new("/home/me");
        for (agent, dir) in [
            (AgentConfig::Claude, "/home/me/.claude"),
            (AgentConfig::Codex, "/home/me/.codex"),
            (AgentConfig::Pi, "/home/me/.pi/agent"),
        ] {
            assert_eq!(agent.resolve(None, home).unwrap(), Path::new(dir));
            assert_eq!(agent.resolve(Some(""), home).unwrap(), Path::new(dir));
        }
    }

    #[test]
    fn an_absolute_variable_wins_and_a_relative_one_is_an_error_naming_it() {
        let home = Path::new("/home/me");
        assert_eq!(
            AgentConfig::Claude
                .resolve(Some("/home/me/.claude-ce"), home)
                .unwrap(),
            Path::new("/home/me/.claude-ce")
        );
        assert_eq!(
            AgentConfig::Codex.resolve(Some("/x/codex"), home).unwrap(),
            Path::new("/x/codex")
        );
        let error = AgentConfig::Claude
            .resolve(Some("~/.claude-ce"), home)
            .unwrap_err();
        assert!(error.contains("CLAUDE_CONFIG_DIR"), "{error}");
        let error = AgentConfig::Codex.resolve(Some("codex"), home).unwrap_err();
        assert!(error.contains("CODEX_HOME"), "{error}");
    }
}
