use super::plugin::{is_bare_id, is_github_shorthand};
use super::print_tip;
use crate::cli::release_resolver;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub fn install_cli(spec: &str, assume_yes: bool) -> i32 {
    use crate::cli::marketplace::InstallPlan;
    let (source_str, git_ref) = crate::cli::install_host::split_source_and_ref(spec);
    if let Err(refusal) = admit_install_spec(&source_str) {
        eprintln!("error: {refusal}");
        return 1;
    }
    let resolved = if is_bare_id(&source_str) {
        // A bare id resolves only through the hosted marketplace catalog. A
        // free/licensed plugin installs from its CDN artifact (or a declared github
        // source); a paid plugin with no license is blocked; an unknown id or an
        // unreachable registry is a hard error. There is no legacy fallback.
        match crate::cli::marketplace::plan_install(&source_str) {
            InstallPlan::Package {
                path,
                reviewed_native,
                source_metadata,
            } => {
                if reviewed_native {
                    return crate::cli::plugin::plugin_install_marketplace_package(
                        &path.to_string_lossy(),
                        None,
                        crate::cli::InstallConfirm::Interactive,
                        assume_yes,
                        Some(source_metadata),
                    );
                }
                return crate::cli::plugin::plugin_install_package(
                    &path.to_string_lossy(),
                    None,
                    crate::cli::InstallConfirm::Interactive,
                    assume_yes,
                );
            }
            InstallPlan::Source(spec) => spec,
            InstallPlan::Blocked => return 1,
            InstallPlan::NotFound => {
                eprintln!(
                    "error: no plugin '{source_str}' in the marketplace — run `plexi plugin search {source_str}` or `plexi plugin browse`"
                );
                return 1;
            }
            InstallPlan::Unreachable => {
                eprintln!(
                    "error: could not reach the marketplace to resolve '{source_str}'. \
                     Check your connection, or install from an explicit source (github:owner/repo)."
                );
                return 1;
            }
        }
    } else if is_github_shorthand(&source_str) {
        let prefixed = format!("github:{source_str}");
        log::info!("install: bare shorthand '{source_str}' → {prefixed}");
        prefixed
    } else {
        source_str
    };
    let source = match crate::app::packs::parse_source_spec(&resolved) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let target_root = crate::app::registry::plugins_dir();
    let cloner = crate::cli::install_host::GitCloner::default();
    let repaired = match &source {
        crate::app::packs::SourceSpec::Local(name) => {
            crate::cli::install_host::repair_changed_bundled(name, &target_root)
        }
        crate::app::packs::SourceSpec::Git(_) => None,
    };
    let result = match repaired {
        Some(outcome) => Ok(outcome),
        None => crate::cli::install_host::install_one(
            &cloner,
            &source,
            git_ref.as_deref(),
            &target_root,
        ),
    };
    match result {
        Ok(outcome) => match outcome.status {
            crate::cli::install_host::InstallStatus::Installed(path) => {
                println!("installed '{}' at {}", outcome.id, path.display());
                print_tip(&format!(
                    "open your plugin with `plexi view open {}`.",
                    outcome.id
                ));
                0
            }
            crate::cli::install_host::InstallStatus::Refreshed(path) => {
                println!("refreshed '{}' at {}", outcome.id, path.display());
                0
            }
            crate::cli::install_host::InstallStatus::AlreadyAtVersion => {
                println!("already at requested version");
                0
            }
            crate::cli::install_host::InstallStatus::SkippedOtherVersion {
                installed,
                requested,
            } => {
                eprintln!(
                    "'{}' already installed at {installed} (requested {requested}); \
                     uninstall first or use `plexi update plugins`",
                    outcome.id
                );
                1
            }
            crate::cli::install_host::InstallStatus::Failed(msg) => {
                eprintln!("error: {msg}");
                1
            }
        },
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// Admit a `plugin install <spec>` source before anything is resolved or
/// fetched (stint 1398): `local:<name>` is bundled; a bare id goes to the
/// marketplace; everything else is a git source.
pub(crate) fn admit_install_spec(
    source_str: &str,
) -> Result<(), crate::host::plugin_admission::Refusal> {
    use crate::host::plugin_admission::{admit_install_source, InstallSource};
    match crate::app::packs::parse_source_spec(source_str) {
        Ok(crate::app::packs::SourceSpec::Local(name)) => {
            admit_install_source(InstallSource::Bundled(&name))
        }
        _ if is_bare_id(source_str) => admit_install_source(InstallSource::Marketplace(source_str)),
        _ => admit_install_source(InstallSource::Git(source_str)),
    }
}

/// `plexi install --pack <path|core>` — apply a whole pack file.
/// `refresh_local`: re-extract already-installed `local:` plugins from the
/// embedded tree (see `install_host::apply_pack`).
pub fn install_pack_cli(spec: &str, refresh_local: bool) -> i32 {
    let pack = if spec == "core" {
        match crate::app::packs::Pack::from_toml_str(crate::cli::install_host::CORE_PACK_TOML) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("error: bundled core pack invalid: {e}");
                return 1;
            }
        }
    } else {
        match crate::app::packs::Pack::from_path(std::path::Path::new(spec)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    };
    let target_root = crate::app::registry::plugins_dir();
    if let Err(e) = std::fs::create_dir_all(&target_root) {
        eprintln!("error: create plugins dir {}: {e}", target_root.display());
        return 1;
    }
    let cloner = crate::cli::install_host::GitCloner::default();
    let outcomes =
        crate::cli::install_host::apply_pack(&cloner, &pack, &target_root, refresh_local);
    let mut any_failed = false;
    for o in &outcomes {
        match &o.status {
            crate::cli::install_host::InstallStatus::Installed(p) => {
                println!("  installed  {:30} → {}", o.id, p.display());
            }
            crate::cli::install_host::InstallStatus::Refreshed(p) => {
                println!("  refreshed  {:30} → {}", o.id, p.display());
            }
            crate::cli::install_host::InstallStatus::AlreadyAtVersion => {
                println!("  up-to-date {:30}", o.id);
            }
            crate::cli::install_host::InstallStatus::SkippedOtherVersion {
                installed,
                requested,
            } => {
                println!(
                    "  skipped    {:30} (installed {installed}, requested {requested})",
                    o.id
                );
            }
            crate::cli::install_host::InstallStatus::Failed(msg) => {
                eprintln!("  FAILED     {:30} {msg}", o.id);
                any_failed = true;
            }
        }
    }
    if any_failed {
        1
    } else {
        0
    }
}

/// Workspace root the no-arg `plexi plugin install` applies `plugins.toml` from.
fn workspace_pack_root(cwd: &Path) -> Result<Option<PathBuf>, String> {
    // The registry's walk stops at `$HOME` and at the login home, so a
    // redirected `HOME` never makes the installed profile dir a workspace
    // (stint 1337).
    let root = crate::app::registry::try_resolve_workspace_root_with_channel(
        cwd,
        &crate::config::workspace_channel_dir(),
    )?;
    log::info!(
        "cli: install_workspace_pack workspace walk from {} found {:?}",
        cwd.display(),
        root.as_ref().map(|r| r.display().to_string())
    );
    Ok(root)
}

/// `plexi install` with no args — detect `<channel_dir>/plugins.toml` and apply it.
///
/// Walks up from CWD looking for the channel dir (workspace marker), reads
/// `plugins.toml` from it, and installs declared plugins into the workspace-scoped
/// channel plugins dir (`<workspace_root>/<channel_dir>/plugins/`).
pub fn install_workspace_pack_cli() -> i32 {
    log::info!("cli: install_workspace_pack (no-args flow)");
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let channel_dir = crate::config::workspace_channel_dir();

    let workspace_root = match workspace_pack_root(&cwd) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("error: {error}");
            return 1;
        }
    };

    let Some(root) = workspace_root else {
        eprintln!(
            "Usage: plexi plugin install <source-spec>[@ref] | plexi plugin install --pack <path|core>"
        );
        eprintln!("  In a workspace (directory with {channel_dir}/), `plexi plugin install` applies the manifest.");
        eprintln!("  Run `plexi workspace init` to initialize a workspace here.");
        return 1;
    };

    let plugins_toml = root.join(&channel_dir).join("plugins.toml");
    if let Err(error) = crate::app::retired_layout::check(&root.join(&channel_dir)) {
        eprintln!("{error}");
        return 1;
    }
    if !plugins_toml.exists() {
        eprintln!(
            "no {channel_dir}/plugins.toml found in workspace at {}",
            root.display()
        );
        eprintln!("  Declare plugin dependencies there, then re-run `plexi plugin install`.");
        eprintln!(
            "  Usage: plexi plugin install <source-spec>[@ref] | plexi plugin install --pack <path|core>"
        );
        return 1;
    }

    log::info!(
        "install_workspace_pack:cli: applying {}",
        plugins_toml.display()
    );
    println!("Applying workspace manifest {}...", plugins_toml.display());

    let cloner = crate::cli::install_host::GitCloner::default();
    let outcomes = match crate::cli::install_host::apply_workspace_pack(&root, &cloner) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    if outcomes.is_empty() {
        println!("No plugins declared in {channel_dir}/plugins.toml.");
        return 0;
    }

    let mut any_failed = false;
    for o in &outcomes {
        match &o.status {
            crate::cli::install_host::InstallStatus::Installed(p) => {
                println!("  installed  {:30} → {}", o.id, p.display());
            }
            crate::cli::install_host::InstallStatus::Refreshed(p) => {
                println!("  refreshed  {:30} → {}", o.id, p.display());
            }
            crate::cli::install_host::InstallStatus::AlreadyAtVersion => {
                println!("  up-to-date {:30}", o.id);
            }
            crate::cli::install_host::InstallStatus::SkippedOtherVersion {
                installed,
                requested,
            } => {
                println!(
                    "  skipped    {:30} (installed {installed}, requested {requested})",
                    o.id
                );
            }
            crate::cli::install_host::InstallStatus::Failed(msg) => {
                eprintln!("  FAILED     {:30} {msg}", o.id);
                any_failed = true;
            }
        }
    }
    if any_failed {
        1
    } else {
        0
    }
}

pub fn plexi_uninstall_cli(keep_data: bool, mut delete_data: bool, assume_yes: bool) -> i32 {
    let result = (|| -> Result<(), String> {
        let receipt = crate::distribution::installed()?.ok_or_else(|| "No managed installation receipt found. No files were removed. Reinstall through the current installer to migrate this legacy installation.".to_string())?;
        let target = super::host::host_target()?;
        let profile = target.dir().to_path_buf();
        let home = crate::config::profile_home()?;
        delete_data = match data_choice(
            keep_data,
            delete_data,
            assume_yes,
            pr_installation_owns_profile(&receipt.channel, &profile, &home),
            target.is_named(),
        ) {
            DataChoice::Delete => true,
            DataChoice::Retain => false,
            DataChoice::RetainNamed => {
                eprintln!(
                    "{} is a named profile; its data is kept. Pass --delete-data to delete it.",
                    profile.display()
                );
                false
            }
            DataChoice::Ask => {
                eprint!(
                    "Delete saved data and integrity credentials in {} too? [y/N]: ",
                    profile.display()
                );
                io::stderr()
                    .flush()
                    .map_err(|e| format!("write data choice: {e}"))?;
                let mut answer = String::new();
                io::stdin()
                    .read_line(&mut answer)
                    .map_err(|e| format!("read data choice: {e}"))?;
                matches!(answer.trim(), "y" | "Y" | "yes")
            }
        };
        println!(
            "Remove Plexi channel {} from {}. User data in {} will be {}.",
            receipt.channel,
            receipt.root.display(),
            profile.display(),
            if delete_data {
                "permanently deleted"
            } else {
                "retained"
            }
        );
        if !assume_yes {
            eprint!("Continue? [y/N]: ");
            io::stderr()
                .flush()
                .map_err(|e| format!("write confirmation: {e}"))?;
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .map_err(|e| format!("read confirmation: {e}"))?;
            if !matches!(answer.trim(), "y" | "Y" | "yes") {
                return Err("Uninstall cancelled.".into());
            }
        }
        super::host::stop_for_uninstall(&target)?;
        remove_then_delete_data(&profile, delete_data, || {
            #[cfg(not(windows))]
            {
                let left = plexi_distribution::transaction::uninstall(&receipt.root)
                    .map_err(|e| e.to_string())?;
                if let Some(notice) = plexi_distribution::transaction::left_in_place_notice(&left) {
                    eprintln!("{notice}");
                }
            }
            #[cfg(windows)]
            {
                let helper = std::env::temp_dir()
                    .join(format!("plexi-uninstall-{}.exe", uuid::Uuid::new_v4()));
                std::fs::copy(receipt.active.path.join("plexi-installer.exe"), &helper)
                    .map_err(|e| format!("stage removal helper: {e}"))?;
                let log = std::fs::File::create(receipt.root.join("uninstall.log"))
                    .map_err(|e| format!("create uninstall log: {e}"))?;
                let stderr = log
                    .try_clone()
                    .map_err(|e| format!("clone uninstall log: {e}"))?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "detached: the removal helper must outlive this CLI to delete its files"
                )]
                let mut remove = std::process::Command::new(helper);
                remove
                    .arg("remove")
                    .arg("--receipt")
                    .arg(&receipt.root)
                    .arg("--wait-pid")
                    .arg(std::process::id().to_string())
                    .stdin(std::process::Stdio::null())
                    .stdout(log)
                    .stderr(stderr)
                    .spawn()
                    .map_err(|e| format!("schedule uninstall: {e}"))?;
                println!(
                    "Removal will finish after this command exits; details: {}",
                    receipt.root.join("uninstall.log").display()
                );
            }
            Ok(())
        })?;
        log::info!(
            "uninstall: managed removal requested for {}",
            receipt.channel
        );
        Ok(())
    })();
    match result {
        Ok(()) => {
            println!(
                "User data {}.",
                if delete_data { "deleted" } else { "retained" }
            );
            0
        }
        Err(error) => {
            log::error!("uninstall: {error}");
            eprintln!("error: {error}");
            1
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DataChoice {
    Delete,
    Retain,
    /// A persistent named profile without `--delete-data`: never deleted,
    /// and never offered by prompt.
    RetainNamed,
    Ask,
}

/// What uninstall does with the target profile's data. Flags decide first; a
/// PR build's own profile is deleted by default; a persistent profile named
/// through `--profile` is deleted only with `--delete-data`.
fn data_choice(
    keep_data: bool,
    delete_data: bool,
    assume_yes: bool,
    pr_owned: bool,
    named: bool,
) -> DataChoice {
    if keep_data {
        DataChoice::Retain
    } else if delete_data || pr_owned {
        DataChoice::Delete
    } else if named {
        DataChoice::RetainNamed
    } else if assume_yes {
        DataChoice::Retain
    } else {
        DataChoice::Ask
    }
}

/// A PR build's own profile (`~/.plexi-pr-<N>`) is disposable test state and
/// is deleted by default. Any other profile, including a persistent one a PR
/// build addresses through `--profile`, is deleted only by explicit choice.
fn pr_installation_owns_profile(channel: &str, profile: &Path, home: &Path) -> bool {
    channel.starts_with("pr-")
        && profile == home.join(plexi_distribution::host_presence::profile_dir_name(channel))
}

/// Runs the uninstall step, then deletes channel data only if it succeeded, so
/// a failed uninstall never leaves an install with its data already gone.
fn remove_then_delete_data(
    profile: &Path,
    delete_data: bool,
    uninstall: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    uninstall()?;
    if delete_data {
        remove_channel_data(profile)?;
        log::info!(
            "uninstall: channel data removed after uninstall step succeeded: {}",
            profile.display()
        );
    }
    Ok(())
}

fn remove_channel_data(profile: &Path) -> Result<(), String> {
    super::host::ensure_real_profile_dir(profile)?;
    crate::broker::seal::remove_profile_credentials(profile)?;
    match std::fs::remove_dir_all(profile) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove profile {}: {error}", profile.display())),
    }
    log::info!("uninstall: deleted channel profile {}", profile.display());
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdateTarget {
    pub id: String,
    pub plugin_dir: PathBuf,
}

fn update_target_from_installed(
    app: &crate::app::registry::InstalledPlugin,
) -> Option<UpdateTarget> {
    match app.source {
        crate::app::registry::RegistrySource::Global
        | crate::app::registry::RegistrySource::LocalPlugin => Some(UpdateTarget {
            id: app.manifest.id.clone(),
            plugin_dir: app.plugin_dir.clone(),
        }),
        crate::app::registry::RegistrySource::LocalAgent => None,
    }
}

pub(crate) fn resolve_update_targets(
    maybe_id: Option<&str>,
    cwd: &Path,
    global_apps_dir: &Path,
) -> Result<Vec<UpdateTarget>, String> {
    let registry = crate::app::registry::PluginRegistry::load_with_global(cwd, global_apps_dir);
    if let Some(id) = maybe_id {
        let app = registry
            .get(id)
            .ok_or_else(|| format!("plugin '{id}' not installed — run `plexi plugin list`"))?;
        return update_target_from_installed(app)
            .map(|target| vec![target])
            .ok_or_else(|| format!("'{id}' is not an installed plugin"));
    }
    Ok(registry
        .list()
        .into_iter()
        .filter_map(update_target_from_installed)
        .collect())
}

/// `plexi plugin update [<id>]` — git-pull one installed plugin, or all visible plugins.
/// `plexi update plugins [<id>]` is a compatibility alias for the same path.
/// Plugins that aren't git checkouts (e.g. bundled core entries) are skipped.
pub fn update_cli(maybe_id: Option<&str>) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let global_apps_dir = crate::app::registry::plugins_dir();
    let cloner = crate::cli::install_host::GitCloner::default();
    let targets = match resolve_update_targets(maybe_id, &cwd, &global_apps_dir) {
        Ok(targets) => targets,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if targets.is_empty() {
        println!("no plugins installed");
        return 0;
    }
    log::info!(
        "app_update: resolved {} target(s) from cwd={}",
        targets.len(),
        cwd.display()
    );
    let mut any_failed = false;
    for target in targets {
        match crate::cli::install_host::update_plugin_dir(&cloner, &target.id, &target.plugin_dir) {
            Ok(()) => println!("  updated  {}", target.id),
            Err(e) if e.contains("not a git checkout") => {
                println!("  skipped  {} (not a git checkout)", target.id);
            }
            Err(e) => {
                eprintln!("  FAILED   {}: {e}", target.id);
                any_failed = true;
            }
        }
    }
    if any_failed {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    fn write_plugin(apps_root: &Path, id: &str, name: &str) -> PathBuf {
        let plugin_dir = apps_root.join(id);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            format!(
                "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
            ),
        )
        .unwrap();
        std::fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        plugin_dir
    }

    #[test]
    fn update_target_for_id_resolves_workspace_plugin_before_global() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let workspace_apps = workspace.path().join(&channel_dir).join("plugins");
        std::fs::create_dir_all(&workspace_apps).unwrap();

        write_plugin(global.path(), "tool", "Global Tool");
        let local_dir = write_plugin(&workspace_apps, "tool", "Workspace Tool");

        let targets = resolve_update_targets(Some("tool"), workspace.path(), global.path())
            .expect("workspace plugin should resolve");

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "tool");
        assert_eq!(targets[0].plugin_dir, local_dir);
    }

    #[test]
    fn update_targets_include_global_and_current_workspace_apps() {
        let global = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        let workspace_apps = workspace.path().join(&channel_dir).join("plugins");
        std::fs::create_dir_all(&workspace_apps).unwrap();

        let global_dir = write_plugin(global.path(), "global-tool", "Global Tool");
        let local_dir = write_plugin(&workspace_apps, "local-tool", "Local Tool");

        let targets = resolve_update_targets(None, workspace.path(), global.path())
            .expect("all update targets should resolve");

        assert_eq!(targets.len(), 2);
        assert!(targets.iter().any(|target| target.plugin_dir == global_dir));
        assert!(targets.iter().any(|target| target.plugin_dir == local_dir));
    }
}

/// Core update logic, callable from both the CLI and the GUI one-click button.
///
/// `from_gui` — when `true`, the caller is the changelog modal running inside the
/// live Plexi process.  The function skips the `PLEXI_RUNNING` env-var check and
/// uses the relaunch-script path unconditionally (the plugin *is* running).
/// When `false` (CLI), the env-var check is used instead.
///
/// Returns `Ok(human_readable_message)` on success and `Err(error_message)` on
/// failure so callers can surface the outcome appropriately.
/// CLI-only self-update: download and install a signed-channel release asset.
/// The GUI uses the same asset installer in the background, then restarts.
fn run_self_update() -> Result<String, String> {
    let binary_name = crate::config::current_exe_basename();
    let binary_name = binary_name.as_str();

    let build_channel = crate::config::build_channel();
    super::updater::channel_checks_for_updates(build_channel.as_deref())
        .map_err(|reason| format!("error: {reason}"))?;
    let suffix = build_channel
        .as_deref()
        .map(|c| format!("-{c}"))
        .unwrap_or_default();
    let channel = build_channel.unwrap_or_else(|| "main".to_string());

    log::info!("cli: self-update channel={channel} suffix={suffix}");

    let update_channel = release_resolver::UpdateChannel::from_binary_name(binary_name);
    log::info!(
        "cli: self-update input channel={channel} update_channel={update_channel:?} install_target={channel}"
    );

    let current_version_raw = crate::distribution::installed()?
        .map(|receipt| receipt.active.tag)
        .unwrap_or_else(crate::distribution::build_tag);
    println!("Checking for updates...");
    println!("Current: {current_version_raw}");

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build();

    let current_tag = release_resolver::ReleaseTag::parse(&current_version_raw)
        .ok_or_else(|| format!("error: could not parse current version {current_version_raw}"))?;
    let selected = match release_resolver::resolve_latest(&agent, update_channel, &current_tag)
        .map_err(|e| format!("error: {e}"))?
    {
        Some(t) => t,
        None => return Ok(format!("Already up to date ({current_version_raw}).")),
    };
    let tag_name = selected.raw.clone();
    let latest_version = tag_name.trim_start_matches('v').to_string();
    log::info!("cli: self-update selected tag={tag_name} install_target_channel={channel}");
    println!("Latest:  {tag_name}");

    println!("Downloading v{latest_version} release asset...");
    run_binary_asset_install(&channel, &tag_name)?;

    Ok(format!(
        "Installed v{latest_version}. Restart Plexi to apply."
    ))
}

/// Prefer the platform installer that downloads the release zip/tarball.
/// Never falls back to a cargo source build from this path (BIN-07).
pub(crate) fn run_binary_asset_install(channel: &str, tag_name: &str) -> Result<(), String> {
    use plexi_distribution::{package::Package, release, transaction};
    let channel = release::normalized_channel(channel);
    if !release::accepts(channel, tag_name, tag_name.contains('-')) {
        return Err(format!("release {tag_name} is not accepted by {channel}"));
    }
    let current = crate::distribution::installed()?;
    let expected_build = current.as_ref().map(|r| r.active.build_id.clone());
    let temp = tempfile::tempdir().map_err(|e| format!("stage update: {e}"))?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .build();
    let platform = release::platform().map_err(|e| e.to_string())?;
    release::download_package(
        &agent,
        release::DOWNLOAD_URL,
        tag_name,
        &platform,
        channel,
        temp.path(),
    )
    .map_err(|e| e.to_string())?;
    let package = Package::load(&temp.path().join("package")).map_err(|e| e.to_string())?;
    if package.manifest.tag != tag_name {
        return Err("downloaded package tag differs from requested update".into());
    }
    let options = match current {
        Some(r) => transaction::InstallOptions {
            modify_path: !r.path_edits.is_empty(),
            channel: r.channel,
            root: r.root,
            bin_dir: r.bin_dir,
            applications_dir: r.applications_dir,
        },
        None => transaction::InstallOptions::for_channel(channel).map_err(|e| e.to_string())?,
    };
    let receipt = match expected_build {
        Some(expected) => transaction::update(&package, options, &expected),
        None => transaction::install(&package, options),
    }
    .map_err(|e| e.to_string())?;
    log::info!(
        "update: verified installed build={} tag={}",
        receipt.active.build_id,
        receipt.active.tag
    );
    Ok(())
}

/// `plexi update` — thin CLI wrapper around `run_self_update`.
pub fn self_update_cli(rollback: bool) -> i32 {
    let result = if rollback {
        crate::distribution::installed()
            .and_then(|r| r.ok_or_else(|| "no managed installation".to_string()))
            .and_then(|r| {
                plexi_distribution::transaction::rollback(&r.root).map_err(|e| e.to_string())
            })
            .map(|r| format!("Restored {}. Restart Plexi to apply.", r.active.tag))
    } else {
        run_self_update()
    };
    match result {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    }
}

#[cfg(test)]
mod uninstall_data_tests {
    #[test]
    fn uninstall_data_removes_only_selected_profile_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("alpha");
        let other = root.path().join("beta");
        std::fs::create_dir_all(profile.join("host")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(profile.join("config.toml"), "fixture").unwrap();
        std::fs::write(other.join("config.toml"), "keep").unwrap();
        super::remove_channel_data(&profile).unwrap();
        super::remove_channel_data(&profile).unwrap();
        assert!(!profile.exists());
        assert_eq!(
            std::fs::read_to_string(other.join("config.toml")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_data_refuses_profile_and_host_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("beta");
        std::fs::create_dir(&other).unwrap();
        let profile = root.path().join("alpha");
        std::os::unix::fs::symlink(&other, &profile).unwrap();
        assert!(super::remove_channel_data(&profile).is_err());
        std::fs::remove_file(&profile).unwrap();
        std::fs::create_dir(&profile).unwrap();
        std::os::unix::fs::symlink(&other, profile.join("host")).unwrap();
        assert!(super::remove_channel_data(&profile).is_err());
        assert!(other.exists());
    }

    #[test]
    fn uninstall_data_survives_failed_transaction() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("alpha");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.toml"), "fixture").unwrap();
        let err =
            super::remove_then_delete_data(&profile, true, || Err("boom".to_string())).unwrap_err();
        assert_eq!(err, "boom");
        assert!(
            profile.join("config.toml").exists(),
            "data must survive a failed uninstall"
        );
    }

    #[test]
    fn uninstall_data_removed_after_successful_transaction() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("alpha");
        std::fs::create_dir_all(&profile).unwrap();
        let ran = std::cell::Cell::new(false);
        super::remove_then_delete_data(&profile, true, || {
            assert!(profile.exists(), "transaction runs before data removal");
            ran.set(true);
            Ok(())
        })
        .unwrap();
        assert!(ran.get());
        assert!(!profile.exists());
    }

    /// Round 6: a PR build deletes only its own profile by default; a
    /// persistent profile it addresses through `--profile` needs
    /// `--delete-data`.
    #[test]
    fn a_pr_uninstall_owns_only_its_own_profile() {
        let home = std::path::Path::new("/home/u");
        let owns = |channel: &str, dir: &str| {
            super::pr_installation_owns_profile(channel, &home.join(dir), home)
        };
        assert!(owns("pr-3267", ".plexi-pr-3267"));
        assert!(!owns("pr-3267", ".plexi-team"));
        assert!(!owns("pr-3267", ".plexi-pr-3268"));
        assert!(!owns("alpha", ".plexi-alpha"));
    }

    /// Round 7: a persistent named profile is never deleted, or offered for
    /// deletion, without `--delete-data`.
    #[test]
    fn a_named_profile_needs_delete_data() {
        use super::{data_choice, DataChoice};
        for assume_yes in [false, true] {
            assert_eq!(
                data_choice(false, false, assume_yes, false, true),
                DataChoice::RetainNamed
            );
            assert_eq!(
                data_choice(false, true, assume_yes, false, true),
                DataChoice::Delete
            );
        }
        assert_eq!(
            data_choice(false, false, false, false, false),
            DataChoice::Ask
        );
        assert_eq!(
            data_choice(false, false, true, false, false),
            DataChoice::Retain
        );
        assert_eq!(
            data_choice(false, false, true, true, true),
            DataChoice::Delete
        );
        assert_eq!(
            data_choice(true, false, false, true, true),
            DataChoice::Retain
        );
    }

    #[test]
    fn uninstall_keep_data_never_deletes() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("alpha");
        std::fs::create_dir_all(&profile).unwrap();
        super::remove_then_delete_data(&profile, false, || Ok(())).unwrap();
        assert!(profile.exists());
    }

    #[test]
    fn uninstall_data_flags_conflict_and_keep_is_default() {
        use clap::Parser;
        assert!(crate::cli::args::Cli::try_parse_from([
            "plexi",
            "uninstall",
            "--keep-data",
            "--delete-data"
        ])
        .is_err());
        let args = crate::cli::args::Cli::try_parse_from(["plexi", "uninstall", "--yes"]).unwrap();
        assert!(matches!(
            args.command,
            Some(crate::cli::args::Commands::Uninstall {
                delete_data: false,
                ..
            })
        ));
    }
}

#[cfg(test)]
mod workspace_pack_root_tests {
    use super::workspace_pack_root;

    /// Stint 1337: with `$HOME` redirected away from the login home, the no-arg
    /// `plugin install` must not apply a `plugins.toml` from the login home's
    /// installed profile dir.
    #[test]
    fn no_arg_install_does_not_treat_the_login_home_profile_as_a_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let login_home = tmp.path().join("login-home");
        let cwd = login_home.join("projects").join("demo");
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(login_home.join(&channel_dir)).unwrap();
        let _login = crate::app::registry::set_test_login_home(&login_home);

        assert_eq!(
            workspace_pack_root(&cwd).unwrap(),
            None,
            "the login home's profile dir is not a workspace"
        );
    }

    #[test]
    fn no_arg_install_finds_a_workspace_under_the_login_home() {
        let tmp = tempfile::tempdir().unwrap();
        let login_home = tmp.path().join("login-home");
        let workspace = login_home.join("projects").join("demo");
        let cwd = workspace.join("src");
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(workspace.join(&channel_dir)).unwrap();
        std::fs::create_dir_all(login_home.join(&channel_dir)).unwrap();
        let _login = crate::app::registry::set_test_login_home(&login_home);

        assert_eq!(workspace_pack_root(&cwd).unwrap(), Some(workspace));
    }
}
