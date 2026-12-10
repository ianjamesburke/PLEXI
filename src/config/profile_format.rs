//! The profile format version: one gate for every breaking change to saved
//! profile data (stint 2204). A breaking change appends an entry to
//! [`FORMATS`] instead of adding migration or compatibility code. A profile
//! stamped older than [`PROFILE_FORMAT`] refuses to start and names
//! `profile reset --data`; nothing is migrated and nothing is partly loaded.
//! Config (`config_version`) and secrets are versioned elsewhere and never reset.
use std::path::Path;

/// One saved-data format: the version, what changed, and the profile-relative
/// paths `profile reset --data` clears to reach it.
pub(crate) struct ProfileFormat {
    pub(crate) version: u32,
    pub(crate) changed: &'static str,
    pub(crate) resets: &'static [&'static str],
}

/// Every format, oldest first, versions counting up from 0. A profile with no
/// stamp but with saved data is format 0.
const FORMATS: &[ProfileFormat] = &[
    ProfileFormat {
        version: 0,
        changed: "first stamped format; saved data as of stint 2204",
        resets: &["workspaces"],
    },
    ProfileFormat {
        version: 1,
        changed: "agent children are tabs of their parent's tile; saved hidden child contexts are gone (stint 2199)",
        resets: &["workspaces"],
    },
];

/// The format this binary reads and writes.
pub const PROFILE_FORMAT: u32 = FORMATS[FORMATS.len() - 1].version;

/// The stamp file in the channel profile, written only by the host and by
/// `profile reset --data`.
const STAMP_FILE: &str = "profile-format";

/// Why a profile cannot start under this binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatRefusal {
    /// Saved data from an older format; the reset command starts it clean.
    Older {
        found: u32,
        needed: u32,
        changed: &'static str,
        reset: String,
    },
    /// Saved data from a newer Plexi than this one.
    Newer {
        found: u32,
        needed: u32,
        reset: String,
    },
    /// The stamp exists but cannot be read as a format number.
    Unreadable { path: String, reason: String },
}

impl std::fmt::Display for FormatRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let version = env!("CARGO_PKG_VERSION");
        match self {
            Self::Older {
                found,
                needed,
                changed,
                reset,
            } => write!(
                f,
                "This profile's saved data is format {found}; Plexi {version} needs format {needed} ({needed}: {changed}). Run `{reset}` to start clean; config and secrets are kept."
            ),
            Self::Newer {
                found,
                needed,
                reset,
            } => write!(
                f,
                "This profile's saved data is format {found}, newer than Plexi {version} reads (format {needed}). Open it with a newer Plexi, or run `{reset}` to start clean; config and secrets are kept."
            ),
            Self::Unreadable { path, reason } => write!(
                f,
                "The profile format stamp {path} cannot be read ({reason}). Fix or remove the file; config and secrets are kept."
            ),
        }
    }
}

/// The reset command for the profile this process addresses.
fn reset_command() -> String {
    let profile = super::explicit_profile()
        .map(|name| format!(" --profile {name}"))
        .unwrap_or_default();
    format!(
        "{}{profile} profile reset --data",
        crate::cli::setup::cli_name()
    )
}

fn saved_data_present(dir: &Path, formats: &[ProfileFormat]) -> bool {
    formats
        .iter()
        .flat_map(|format| format.resets)
        .any(|path| dir.join(path).symlink_metadata().is_ok())
}

/// The profile's format, or `None` for a fresh profile: no stamp and no saved data.
fn stamped_format(dir: &Path, formats: &[ProfileFormat]) -> Result<Option<u32>, FormatRefusal> {
    let path = dir.join(STAMP_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => text
            .trim()
            .parse()
            .map(Some)
            .map_err(|error| FormatRefusal::Unreadable {
                path: path.display().to_string(),
                reason: format!("{error}"),
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(saved_data_present(dir, formats).then_some(0))
        }
        Err(error) => Err(FormatRefusal::Unreadable {
            path: path.display().to_string(),
            reason: error.to_string(),
        }),
    }
}

/// Read-only: whether this binary may start on the profile in `dir`.
pub fn check(dir: &Path) -> Result<(), FormatRefusal> {
    check_against(dir, FORMATS).map(drop)
}

/// `Ok(true)` when the profile needs the current stamp written.
fn check_against(dir: &Path, formats: &[ProfileFormat]) -> Result<bool, FormatRefusal> {
    let needed = formats[formats.len() - 1].version;
    let found = stamped_format(dir, formats)?;
    let refusal = match found {
        None => return Ok(true),
        Some(found) if found == needed => {
            return Ok(std::fs::read_to_string(dir.join(STAMP_FILE)).is_err())
        }
        Some(found) if found < needed => FormatRefusal::Older {
            found,
            needed,
            changed: formats[formats.len() - 1].changed,
            reset: reset_command(),
        },
        Some(found) => FormatRefusal::Newer {
            found,
            needed,
            reset: reset_command(),
        },
    };
    log::info!(
        "profile_format: refused profile {} found={found:?} needed={needed}: {refusal}",
        dir.display()
    );
    Err(refusal)
}

/// The host's start gate, run under the initialization lock: refuse an older
/// or newer profile, otherwise stamp the current format if it is missing.
pub fn gate_host_start(dir: &Path) -> Result<(), super::ProfileInitError> {
    gate_against(dir, FORMATS)?;
    log::info!("profile_format: host start admitted format={PROFILE_FORMAT}");
    Ok(())
}

fn gate_against(dir: &Path, formats: &[ProfileFormat]) -> Result<(), super::ProfileInitError> {
    if check_against(dir, formats).map_err(super::ProfileInitError::Format)? {
        write_stamp(dir, formats[formats.len() - 1].version)?;
    }
    Ok(())
}

fn write_stamp(dir: &Path, version: u32) -> Result<(), String> {
    let path = dir.join(STAMP_FILE);
    std::fs::write(&path, format!("{version}\n"))
        .map_err(|error| format!("write profile format stamp {}: {error}", path.display()))?;
    log::info!("profile_format: stamped {} format={version}", dir.display());
    Ok(())
}

/// What `profile reset --data` removed.
#[derive(Debug, PartialEq, Eq)]
pub struct ResetReport {
    pub format: u32,
    pub removed: Vec<String>,
}

/// `profile reset --data`: refuse while a host may be running on the
/// profile, then clear every path a format lists and stamp the current format.
pub fn reset_data() -> Result<ResetReport, String> {
    let dir = super::config_dir();
    let _lock = super::open_initialization_lock(&dir, super::PROFILE_INITIALIZATION_LOCK_TIMEOUT)
        .map_err(|error| error.to_string())?;
    if let Some(host) = super::foreign_host(&dir) {
        return Err(format!(
            "a Plexi host may be running on {} ({host}); quit it, then run the reset again",
            dir.display()
        ));
    }
    reset_against(&dir, FORMATS)
}

fn reset_against(dir: &Path, formats: &[ProfileFormat]) -> Result<ResetReport, String> {
    let mut removed = Vec::new();
    for relative in formats.iter().flat_map(|format| format.resets) {
        let path = dir.join(relative);
        // symlink_metadata: a link is removed itself, never followed.
        let result = match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
        };
        result.map_err(|error| format!("remove {}: {error}", path.display()))?;
        removed.push((*relative).to_string());
    }
    let format = formats[formats.len() - 1].version;
    write_stamp(dir, format)?;
    log::info!(
        "profile_format: reset {} removed={removed:?} format={format}",
        dir.display()
    );
    Ok(ResetReport { format, removed })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &[ProfileFormat] = &[
        ProfileFormat {
            version: 0,
            changed: "baseline",
            resets: &["workspaces"],
        },
        ProfileFormat {
            version: 1,
            changed: "children as tabs",
            resets: &["workspaces"],
        },
    ];

    fn profile_with_layout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("workspaces")).unwrap();
        std::fs::write(dir.path().join("workspaces/default.json"), "{}").unwrap();
        dir
    }

    #[test]
    fn formats_count_up_from_zero_and_each_resets_something() {
        for (index, format) in FORMATS.iter().enumerate() {
            assert_eq!(format.version as usize, index);
            assert!(!format.resets.is_empty() && !format.changed.is_empty());
        }
        assert_eq!(PROFILE_FORMAT, FORMATS.last().unwrap().version);
    }

    #[test]
    fn an_older_profile_refuses_naming_both_versions_and_the_reset_then_starts_after_it() {
        let dir = profile_with_layout();
        std::fs::write(dir.path().join(STAMP_FILE), "0\n").unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        for expected in [
            "format 0",
            "needs format 1",
            "(1: children as tabs)",
            "profile reset --data",
            "config and secrets are kept",
        ] {
            assert!(refusal.contains(expected), "{expected}: {refusal}");
        }
        assert!(
            dir.path().join("workspaces/default.json").exists(),
            "refusal touches nothing"
        );

        let report = reset_against(dir.path(), TWO).unwrap();
        assert_eq!(report.format, 1);
        assert!(!dir.path().join("workspaces").exists());
        gate_against(dir.path(), TWO).expect("starts after the reset");
    }

    #[test]
    fn an_unstamped_profile_with_saved_data_is_format_zero() {
        let dir = profile_with_layout();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("saved data is format 0"), "{refusal}");
        // Under the shipped list, format 0 is current: stamped silently.
        gate_against(dir.path(), &TWO[..1]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STAMP_FILE)).unwrap(),
            "0\n"
        );
    }

    /// Stint 2199: layouts saved before children became tabs are not read;
    /// a format-0 profile with a saved layout refuses with the reset.
    #[test]
    fn a_format_zero_profile_with_a_saved_layout_refuses_this_binary() {
        assert_eq!(PROFILE_FORMAT, 1);
        let dir = profile_with_layout();
        std::fs::write(dir.path().join(STAMP_FILE), "0\n").unwrap();
        let refusal = check(dir.path()).unwrap_err().to_string();
        for expected in [
            "saved data is format 0",
            "needs format 1",
            "agent children are tabs",
            "profile reset --data",
        ] {
            assert!(refusal.contains(expected), "{expected}: {refusal}");
        }
        assert!(dir.path().join("workspaces/default.json").exists());
    }

    #[test]
    fn a_fresh_profile_is_stamped_at_first_start() {
        let dir = tempfile::tempdir().unwrap();
        gate_against(dir.path(), TWO).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STAMP_FILE)).unwrap(),
            "1\n"
        );
    }

    #[test]
    fn a_newer_or_unreadable_stamp_refuses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STAMP_FILE), "2\n").unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("format 2, newer than"), "{refusal}");
        std::fs::write(dir.path().join(STAMP_FILE), "two\n").unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("cannot be read"), "{refusal}");
    }

    #[test]
    fn config_and_secrets_survive_the_reset() {
        let dir = profile_with_layout();
        let kept = [
            "config.toml",
            "secrets-index.json",
            "mcp_servers.toml",
            "grants.toml",
        ];
        for file in kept {
            std::fs::write(dir.path().join(file), file).unwrap();
        }
        let report = reset_against(dir.path(), TWO).unwrap();
        assert_eq!(report.removed, vec!["workspaces".to_string()]);
        for file in kept {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(file)).unwrap(),
                file
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_reset_removes_a_symlink_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("workspaces")).unwrap();
        reset_against(dir.path(), TWO).unwrap();
        assert!(outside.path().join("keep").exists());
        assert!(dir.path().join("workspaces").symlink_metadata().is_err());
    }
}
