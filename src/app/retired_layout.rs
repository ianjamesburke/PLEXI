//! The plugin layout from before Plexi 0.5 (`apps/`, `apps.toml`), whose
//! converter was deleted (stint 1314). It is a load error that names the path
//! and the fix; nothing here moves, rewrites or deletes a file.
use std::path::{Path, PathBuf};

/// The last stable release that converts the old layout.
const LAST_CONVERTER: &str = "Plexi 0.5.2";

/// A config root that still holds the old layout, or that could not be
/// checked for it. The text is shown in a window and on stderr, so it carries
/// no Markdown and no file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetiredLayout {
    pub(crate) path: PathBuf,
    pub(crate) reason: String,
    pub(crate) fix: String,
}

impl std::fmt::Display for RetiredLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} fix: {}",
            self.path.display(),
            self.reason,
            self.fix
        )
    }
}

impl std::error::Error for RetiredLayout {}

impl From<RetiredLayout> for String {
    fn from(error: RetiredLayout) -> Self {
        error.to_string()
    }
}

/// Refuse a config root (a profile, or a workspace's channel folder) that
/// still holds the old plugin layout.
pub(crate) fn check(root: &Path) -> Result<(), RetiredLayout> {
    find(root).inspect_err(|error| log::error!("retired_layout: refused {error}"))
}

fn find(root: &Path) -> Result<(), RetiredLayout> {
    let convert = format!(
        "Open this profile or workspace once with {LAST_CONVERTER}, which converts it, then update again"
    );
    let apps = root.join("apps");
    let plugins = root.join("plugins");
    let journal = root.join("migration-plugin-v2");
    if present(&apps)? {
        // The converter refuses a root that it already converted or that
        // already holds plugins/.
        let fix = if present(&plugins)? || present(&journal)? {
            format!(
                "Move the plugins you want into {} with a schema_version = 2 manifest, move {} out of {}, then try again.",
                plugins.display(),
                apps.display(),
                root.display()
            )
        } else {
            format!(
                "{convert}; or move {} out of {} and reinstall its plugins.",
                apps.display(),
                root.display()
            )
        };
        return Err(RetiredLayout {
            path: apps,
            reason: "This is the plugin folder from before Plexi 0.5, which this Plexi no longer reads or converts.".into(),
            fix,
        });
    }
    let pack = root.join("apps.toml");
    if present(&pack)? {
        let plugins_toml = root.join("plugins.toml");
        let fix = if present(&plugins_toml)? {
            format!(
                "Move whichever of {} or {} you do not want out of {}, then try again.",
                pack.display(),
                plugins_toml.display(),
                root.display()
            )
        } else {
            format!("{convert}; or rename it to plugins.toml, set schema_version = 2 and rename each [[app]] entry to [[plugin]].")
        };
        return Err(RetiredLayout {
            path: pack,
            reason: "This is the plugin list from before Plexi 0.5, which this Plexi no longer reads or converts.".into(),
            fix,
        });
    }
    // A conversion that stopped after moving the originals here and before
    // publishing plugins/. Without its receipt the plugins are not in use.
    let originals = journal.join("apps");
    if present(&originals)? && !present(&journal.join("complete"))? {
        return Err(RetiredLayout {
            path: originals,
            reason: "An earlier Plexi stopped while converting these plugins, and this Plexi cannot finish it.".into(),
            fix: format!("{convert}; or move it out of {} and reinstall its plugins.", root.display()),
        });
    }
    Ok(())
}

/// Whether anything, a dangling link included, is at `path`.
fn present(path: &Path) -> Result<bool, RetiredLayout> {
    use std::io::ErrorKind;
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => Err(RetiredLayout {
            path: path.to_path_buf(),
            reason: format!("Plexi cannot check for a plugin layout from before 0.5: {error}."),
            fix: "Make the folder that holds it readable, then try again.".into(),
        }),
    }
}

/// [`check`] the config root that owns a saved launch path inside an `apps`
/// folder. Only the current channel's root counts, never a repository source
/// folder named `apps` or another channel's.
pub(crate) fn check_launch_root(path: &Path) -> Result<(), RetiredLayout> {
    let channel = crate::config::workspace_channel_dir();
    for ancestor in path.ancestors().skip(1) {
        if ancestor.file_name().is_some_and(|name| name == "apps") {
            if let Some(root) = ancestor.parent() {
                if root
                    .file_name()
                    .is_some_and(|name| name == channel.as_str())
                {
                    check(root)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each old shape names its own path and a fix that applies to it.
    #[test]
    fn every_old_shape_names_its_path_and_a_fix_that_works_for_it() {
        let cases: &[(&[&str], &str, &str)] = &[
            (&["apps/notes/"], "apps", "Plexi 0.5.2"),
            // An empty folder is the old layout too, as it was to the converter.
            (&["apps/"], "apps", "Plexi 0.5.2"),
            (&["apps/notes/", "plugins/"], "apps", "schema_version = 2"),
            (
                &["apps/notes/", "migration-plugin-v2/complete"],
                "apps",
                "schema_version = 2",
            ),
            (&["apps.toml"], "apps.toml", "[[plugin]]"),
            (
                &["apps.toml", "plugins.toml"],
                "apps.toml",
                "you do not want",
            ),
            (
                &["migration-plugin-v2/apps/notes/"],
                "migration-plugin-v2/apps",
                "Plexi 0.5.2",
            ),
        ];
        for (layout, path, fix) in cases {
            let root = tempfile::tempdir().unwrap();
            for entry in *layout {
                let at = root.path().join(entry);
                if entry.ends_with('/') {
                    std::fs::create_dir_all(&at).unwrap();
                } else {
                    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                    std::fs::write(&at, "").unwrap();
                }
            }
            let error = check(root.path()).expect_err(path);
            assert_eq!(error.path, root.path().join(path), "{layout:?}");
            assert!(error.fix.contains(fix), "{layout:?}: {}", error.fix);
            let line = error.to_string();
            assert!(line.contains(&error.path.display().to_string()), "{line}");
            assert!(line.contains(&format!("fix: {}", error.fix)), "{line}");
        }
    }

    /// A converted root keeps its backup and receipt and loads; a folder named
    /// `apps` in a source checkout is not a config root.
    #[test]
    fn a_converted_root_and_a_source_folder_are_not_refused() {
        let root = tempfile::tempdir().unwrap();
        check(&root.path().join("absent")).unwrap();
        for dir in ["plugins/notes", "migration-plugin-v2/apps/notes"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        std::fs::write(root.path().join("migration-plugin-v2/complete"), "").unwrap();
        std::fs::write(root.path().join("plugins.toml"), "").unwrap();
        check(root.path()).unwrap();

        let source = root.path().join("apps/source");
        std::fs::create_dir_all(&source).unwrap();
        check_launch_root(&source).unwrap();
        let legacy = root
            .path()
            .join(crate::config::workspace_channel_dir())
            .join("apps/notes");
        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(
            check_launch_root(&legacy).unwrap_err().path,
            legacy.parent().unwrap()
        );
    }

    /// A dangling `apps` link and a folder that cannot be read are refused.
    #[test]
    fn a_dangling_link_and_an_unreadable_root_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(root.path().join("gone"), root.path().join("apps")).unwrap();
        assert_eq!(
            check(root.path()).unwrap_err().path,
            root.path().join("apps")
        );
        let locked = root.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let outcome = check(&locked);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(outcome.unwrap_err().fix.contains("readable"));
    }
}
