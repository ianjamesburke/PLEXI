//! Host-facing package identity and installed runtime discovery.
use std::path::PathBuf;

pub fn build_info() -> serde_json::Value {
    serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "version_text": version_text(), "tag": build_tag(), "build_id": env!("PLEXI_BUILD_ID"), "source_commit": env!("PLEXI_SOURCE_COMMIT"), "test_channel": option_env!("PLEXI_BUILD_TEST_CHANNEL") })
}
/// The version every UI and CLI surface shows: this binary's compiled tag (or
/// crate version) and short commit, e.g. `0.4.2 (abc1234)`. Profile markers
/// such as `installed_tag` never feed it.
pub fn version_text() -> &'static str {
    env!("PLEXI_VERSION_TEXT")
}
/// The same rendering for an installed generation; its build id starts with
/// the full source commit.
pub fn generation_version_text(tag: &str, build_id: &str) -> String {
    let version = Some(tag.trim_start_matches('v'))
        .filter(|t| !t.is_empty())
        .unwrap_or("unknown");
    let commit = build_id
        .get(..7)
        .filter(|c| !c.contains('-'))
        .unwrap_or("unknown");
    format!("{version} ({commit})")
}
pub fn build_tag() -> String {
    let tag = env!("PLEXI_BUILD_TAG");
    if tag.is_empty() {
        format!("v{}", env!("CARGO_PKG_VERSION"))
    } else {
        tag.into()
    }
}
/// This build's package resources, resolved once and held open for the
/// process lifetime: the receipt stops naming a build two installs later, and
/// the installer's prune keeps a generation a live process holds (stint 2049).
static OWN_RESOURCES: std::sync::OnceLock<Option<(PathBuf, std::fs::File)>> =
    std::sync::OnceLock::new();

pub fn resources() -> Result<Option<PathBuf>, String> {
    held_resources(&OWN_RESOURCES, || {
        let exe = std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))?;
        plexi_distribution::transaction::package_for_executable(&exe, env!("PLEXI_BUILD_ID"))
            .and_then(|p| p.map(|p| p.resources()).transpose())
            .map_err(|e| e.to_string())
    })
}

/// Windows opens a folder only when asked for backup semantics.
fn open_dir(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
    );
    options.open(path)
}

/// The first successful resolution wins and its directory stays open; a
/// failure is logged and retried on the next call.
fn held_resources(
    held: &std::sync::OnceLock<Option<(PathBuf, std::fs::File)>>,
    resolve: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    if let Some(own) = held.get() {
        return Ok(own.as_ref().map(|(path, _)| path.clone()));
    }
    let opened = resolve()
        .and_then(|resources| {
            resources
                .map(|path| {
                    open_dir(&path)
                        .map(|dir| (path.clone(), dir))
                        .map_err(|e| format!("hold package resources {}: {e}", path.display()))
                })
                .transpose()
        })
        .inspect_err(|error| {
            log::warn!(
                "distribution: build {} cannot use its own package: {error}",
                env!("PLEXI_BUILD_ID")
            )
        })?;
    let own = held.get_or_init(|| opened);
    if let Some((path, _)) = own {
        log::info!("distribution: holding package resources {}", path.display());
    }
    Ok(own.as_ref().map(|(path, _)| path.clone()))
}
pub fn installed() -> Result<Option<plexi_distribution::transaction::Receipt>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))?;
    if let Some(receipt) = plexi_distribution::transaction::installed_for_executable(&exe)
        .map_err(|e| e.to_string())?
    {
        return Ok(Some(receipt));
    }
    let channel = crate::config::build_channel().unwrap_or_else(|| "stable".into());
    plexi_distribution::transaction::find_installation(&channel).map_err(|e| e.to_string())
}
pub fn check_runtime() -> Result<(), String> {
    resources()?
        .map(drop)
        .ok_or_else(|| "this executable is not inside a distribution package".into())
}

#[cfg(test)]
mod tests {
    /// Stint 2049: a host whose build the receipt stopped naming lost its own
    /// package. Resolved once, it keeps it, and holds it where the installer's
    /// prune sees it.
    #[test]
    fn own_resources_outlive_the_receipt_naming_the_build() {
        let tmp = tempfile::tempdir().unwrap();
        let resources = tmp.path().canonicalize().unwrap().join("Resources");
        std::fs::create_dir(&resources).unwrap();
        let held = std::sync::OnceLock::new();
        let gone = || Err("build old is no longer installed".to_string());

        assert!(super::held_resources(&held, gone).is_err());
        assert!(held.get().is_none(), "a failure is retried, not cached");
        assert_eq!(
            super::held_resources(&held, || Ok(Some(resources.clone()))).unwrap(),
            Some(resources.clone())
        );
        assert_eq!(
            super::held_resources(&held, gone).unwrap(),
            Some(resources.clone())
        );
        // Elsewhere the prune cannot see this, and so removes nothing.
        #[cfg(target_os = "macos")]
        assert!(
            plexi_distribution::transaction::paths_in_use()
                .unwrap()
                .iter()
                .any(|p| p.canonicalize().is_ok_and(|p| p == resources)),
            "the prune must see this process holding its package"
        );
    }


    #[test]
    fn version_text_is_compiled_build_info() {
        use clap::CommandFactory;
        let text = super::version_text();
        assert!(
            text.ends_with(&format!("({})", env!("PLEXI_SHORT_COMMIT"))),
            "{text}"
        );
        let tag = env!("PLEXI_BUILD_TAG").trim_start_matches('v');
        assert!(text.starts_with(if tag.is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            tag
        }));
        assert_eq!(crate::cli::args::Cli::command().get_version(), Some(text));
        assert_eq!(super::build_info()["version_text"], text);
    }

}
