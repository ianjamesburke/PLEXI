//! The profile format version: one gate for every breaking change to saved
//! profile data (stint 2204). A breaking change appends an entry to
//! [`FORMATS`] instead of adding migration or compatibility code. A profile
//! stamped older than [`PROFILE_FORMAT`] refuses to start and names
//! moving the old files aside; nothing is migrated and nothing is partly loaded.
//! Config (`config_version`) and secrets are versioned elsewhere and never reset.
use std::path::Path;

/// One saved-data format: the version, what changed, and the profile-relative
/// paths a clean start moves aside.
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
/// the clean start.
const STAMP_FILE: &str = "profile-format";

/// Why a profile cannot start under this binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatRefusal {
    /// Saved data from an older format; moving it aside starts clean.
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
    /// The stamp file itself cannot be read; a reset would delete data and still fail.
    Inaccessible { path: String, reason: String },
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
                "This profile's saved data is format {found}; Plexi {version} needs format {needed} ({needed}: {changed}). {reset}"
            ),
            Self::Newer {
                found,
                needed,
                reset,
            } => write!(
                f,
                "This profile's saved data is format {found}, newer than Plexi {version} reads (format {needed}). Open it with a newer Plexi to keep your data. {reset}"
            ),
            Self::Unreadable { path, reason } => write!(
                f,
                "The profile format stamp {path} cannot be read ({reason}). {}",
                start_clean(Path::new(path).parent().unwrap_or(Path::new("")))
            ),
            Self::Inaccessible { path, reason } => write!(
                f,
                "The profile format stamp {path} cannot be read ({reason}). Fix the file or its permissions, then start Plexi again. Saved data is untouched."
            ),
        }
    }
}

/// How to start with an empty workspace. The old one is moved, never deleted.
fn start_clean(dir: &Path) -> String {
    format!(
        "To start with an empty workspace, move {} and {} somewhere else. Your settings stay.",
        dir.join("workspaces").display(),
        dir.join(STAMP_FILE).display()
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
        // Non-UTF-8 bytes are bad contents, which a reset does fix.
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            Err(FormatRefusal::Unreadable {
                path: path.display().to_string(),
                reason: error.to_string(),
            })
        }
        Err(error) => Err(FormatRefusal::Inaccessible {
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
            reset: start_clean(dir),
        },
        Some(found) => FormatRefusal::Newer {
            found,
            needed,
            reset: start_clean(dir),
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
            "workspaces",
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
    fn a_newer_stamp_points_at_a_newer_plexi() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STAMP_FILE), "2\n").unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("format 2, newer than"), "{refusal}");
        assert!(refusal.contains("workspaces"), "{refusal}");
        assert!(
            refusal.contains("Open it with a newer Plexi"),
            "{refusal}"
        );
        assert!(!refusal.contains("Some("), "{refusal}");
    }


    #[test]
    fn a_non_utf8_stamp_names_the_reset() {
        let dir = profile_with_layout();
        std::fs::write(dir.path().join(STAMP_FILE), [0xff, 0xfe]).unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("workspaces"), "{refusal}");
    }

    #[test]
    fn a_stamp_that_cannot_be_opened_never_suggests_a_reset() {
        let dir = profile_with_layout();
        std::fs::create_dir(dir.path().join(STAMP_FILE)).unwrap();
        let refusal = gate_against(dir.path(), TWO).unwrap_err().to_string();
        assert!(refusal.contains("cannot be read"), "{refusal}");
        assert!(refusal.contains("Saved data is untouched"), "{refusal}");
        assert!(!refusal.contains("reset"), "{refusal}");
    }



}
