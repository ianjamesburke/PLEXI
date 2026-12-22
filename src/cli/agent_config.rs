//! Where each agent CLI keeps its user config. Each one relocates its whole
//! config with one variable (Claude Code `CLAUDE_CONFIG_DIR`, Codex
//! `CODEX_HOME`, Pi `PI_CODING_AGENT_DIR`). Plexi's skill and hook installers
//! and its session lookups take the root from here and nowhere else.

use std::path::{Path, PathBuf};

/// Moves Pi's sessions folder alone, ahead of `sessions` under its config root.
const PI_SESSION_DIR: &str = "PI_CODING_AGENT_SESSION_DIR";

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
        Ok(self
            .relocated(self.variable(), value, home)?
            .unwrap_or_else(|| home.join(self.default_dir())))
    }

    /// The absolute path `variable` is set to, or None when it is unset or empty.
    fn relocated(
        self,
        variable: &str,
        value: Option<&str>,
        home: &Path,
    ) -> Result<Option<PathBuf>, String> {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let path = match Path::new(value).strip_prefix("~") {
            // Only Pi expands `~` itself (`expandTildePath` in its config.ts).
            Ok(rest) if self == Self::Pi => home.join(rest),
            _ => PathBuf::from(value),
        };
        if path.is_absolute() {
            return Ok(Some(path));
        }
        Err(format!(
            "{variable} is set to the relative path `{value}`; set it to an absolute path or unset it"
        ))
    }

    /// The root for this process's environment.
    pub fn root(self) -> Result<PathBuf, String> {
        let value = crate::host::env::var(self.variable());
        let home = home_dir()?;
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

    /// Where Pi keeps session transcripts for this process's environment: one
    /// folder per working directory by default, all in one folder when
    /// `PI_CODING_AGENT_SESSION_DIR` is set.
    pub fn pi_sessions_dir() -> Result<PathBuf, String> {
        let value = crate::host::env::var(PI_SESSION_DIR);
        let relocated = Self::Pi
            .relocated(PI_SESSION_DIR, value.as_deref(), &home_dir()?)
            .inspect_err(|error| log::error!("agent_config: {error}"))?;
        let Some(dir) = relocated else {
            return Ok(Self::Pi.root()?.join("sessions"));
        };
        log::info!(
            "agent_config: Pi sessions={} source={PI_SESSION_DIR}",
            dir.display()
        );
        Ok(dir)
    }
}

fn home_dir() -> Result<PathBuf, String> {
    dirs::home_dir().ok_or_else(|| {
        log::error!("agent_config: home directory is unknown");
        "the home directory is unknown; set HOME".to_string()
    })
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

    #[test]
    fn only_pi_expands_a_leading_tilde() {
        let home = Path::new("/home/me");
        for (value, dir) in [
            ("~", "/home/me"),
            ("~/x", "/home/me/x"),
            ("~//x", "/home/me/x"),
        ] {
            assert_eq!(
                AgentConfig::Pi.resolve(Some(value), home).unwrap(),
                Path::new(dir)
            );
            assert!(AgentConfig::Claude.resolve(Some(value), home).is_err());
            assert!(AgentConfig::Codex.resolve(Some(value), home).is_err());
        }
        for relative in ["x", "~other/x", "./~/x"] {
            let error = AgentConfig::Pi.resolve(Some(relative), home).unwrap_err();
            assert!(error.contains("PI_CODING_AGENT_DIR"), "{error}");
        }
    }
}
