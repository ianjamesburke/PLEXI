//! `plexi update` and `plexi uninstall`.

use crate::cli::release_resolver;
use std::io::{self, Write};
use std::path::Path;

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
                    "Delete settings and saved workspaces in {} too? [y/N]: ",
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
                let mut remove = crate::host::env::command(helper);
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
    match std::fs::remove_dir_all(profile) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove profile {}: {error}", profile.display())),
    }
    log::info!("uninstall: deleted channel profile {}", profile.display());
    Ok(())
}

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


}
