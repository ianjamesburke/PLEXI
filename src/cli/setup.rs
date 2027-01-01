use serde::Serialize;
use std::path::{Path, PathBuf};

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// Everything shim and shell setup read from the machine: the user's home,
/// the XDG data dir, and the managed installation receipt. Production
/// resolves it once from the process; tests build it directly so no test
/// mutates process-global environment.
pub struct SetupEnv {
    home: Option<PathBuf>,
    receipt: Option<plexi_distribution::transaction::Receipt>,
    #[cfg(unix)]
    dirs: plexi_distribution::transaction::UserDirs,
}

impl SetupEnv {
    fn from_process() -> Self {
        let receipt = match crate::distribution::installed() {
            Ok(receipt) => receipt,
            Err(error) => {
                log::error!("cli_setup: installation receipt failed: {error}");
                None
            }
        };
        Self {
            home: user_home_dir(),
            receipt,
            #[cfg(unix)]
            dirs: plexi_distribution::transaction::UserDirs::from_env(),
        }
    }
}

#[cfg(unix)]
fn quote_shell(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// CLI name for the running build variant (e.g. `plexi`, `plexi-alpha`).
pub fn cli_name() -> String {
    if let Some(channel) = crate::config::build_channel() {
        return plexi_distribution::release::command_name(&channel);
    }
    crate::config::current_exe_basename()
}


#[cfg(test)]
fn install_command_for(channel: &str, windows: bool) -> String {
    if windows {
        format!(
            "& ([scriptblock]::Create((irm https://plexiapp.com/install.ps1))) -Channel {channel} -InstallOnly"
        )
    } else {
        format!(
            "curl -fsSL https://plexiapp.com/install | bash -s -- --channel {channel} --install-only"
        )
    }
}


#[derive(Debug, Clone, Serialize)]
pub struct CliSetupReport {
    pub cli_name: String,
    pub shim_path: PathBuf,
    pub dropin_completions: Vec<PathBuf>,
    pub path_modified: bool,
    pub modified_rc_files: Vec<PathBuf>,
}

/// Silently self-heal the local CLI shim (`~/.local/bin/<cli_name>`) and
/// user-local drop-in completions (`XDG_DATA_HOME/fish/vendor_completions.d`,
/// `XDG_DATA_HOME/bash-completion/completions`, and managed zsh shell
/// integration) without touching any user dotfiles (`.zshrc`/`.bashrc`/`.profile`).
pub fn ensure_local_shim() -> Result<PathBuf, String> {
    ensure_local_shim_in(&SetupEnv::from_process())
}

fn ensure_local_shim_in(env: &SetupEnv) -> Result<PathBuf, String> {
    let cli = cli_name();
    let _ = crate::host::shell::ensure_shell_integration();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let (launcher, script, channel) = match &env.receipt {
            Some(receipt) => {
                let name = plexi_distribution::release::command_name(&receipt.channel);
                let installer = receipt.active.path.join("plexi-installer");
                let script = format!(
                    "#!/bin/sh\nexec {} launch --receipt {} -- \"$@\"\n",
                    quote_shell(&installer),
                    quote_shell(&receipt.root)
                );
                (receipt.bin_dir.join(&name), script, receipt.channel.clone())
            }
            _ => {
                let home = env
                    .home
                    .clone()
                    .ok_or_else(|| "cannot resolve user home directory".to_string())?;
                let exe = std::env::current_exe()
                    .map_err(|e| format!("resolve current executable: {e}"))?;
                let script = format!("#!/bin/sh\nexec {} \"$@\"\n", quote_shell(&exe));
                let channel = crate::config::build_channel().unwrap_or_else(|| "stable".into());
                (home.join(".local/bin").join(&cli), script, channel)
            }
        };
        if !launcher.exists() && !launcher.is_symlink() {
            if let Some(parent) = launcher.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            std::fs::write(&launcher, script.as_bytes())
                .map_err(|e| format!("write shim {}: {e}", launcher.display()))?;
            let _ = std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755));
            log::info!(
                "cli_setup: self-healed local shim at {}",
                launcher.display()
            );
        }
        if !channel.starts_with("pr-") {
            let name = plexi_distribution::release::command_name(&channel);
            for shell in ["fish", "bash", "zsh"] {
                for dropin in plexi_distribution::transaction::dropin_completion_paths(
                    &name, shell, &env.dirs,
                ) {
                    if !dropin.exists() && !dropin.is_symlink() {
                        if let Ok(bytes) = crate::cli::completions::render_completions(shell, &name)
                        {
                            if let Some(parent) = dropin.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(&dropin, bytes);
                        }
                    }
                }
            }
        }
        Ok(launcher)
    }
    #[cfg(not(unix))]
    {
        if let Some(receipt) = &env.receipt {
            let name = format!(
                "{}.exe",
                plexi_distribution::release::command_name(&receipt.channel)
            );
            return Ok(receipt.bin_dir.join(name));
        }
        let home = env
            .home
            .clone()
            .ok_or_else(|| "cannot resolve user home directory".to_string())?;
        Ok(home.join(".local/bin").join(&cli))
    }
}

/// Explicitly set up the CLI shim, drop-in completions, and (when `modify_path`
/// is true) shell rc files (`.zshrc`, `.bashrc`, `.profile`, `config.fish`).
pub fn setup_external_shell(modify_path: bool) -> Result<CliSetupReport, String> {
    setup_external_shell_in(&SetupEnv::from_process(), modify_path)
}

fn setup_external_shell_in(env: &SetupEnv, modify_path: bool) -> Result<CliSetupReport, String> {
    let cli = cli_name();
    let shim_path = ensure_local_shim_in(env)?;
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix fills it"))]
    let mut dropin_completions = Vec::new();
    #[cfg(unix)]
    {
        let channel = crate::config::build_channel().unwrap_or_else(|| "stable".into());
        if !channel.starts_with("pr-") {
            let name = plexi_distribution::release::command_name(&channel);
            for shell in ["fish", "bash", "zsh"] {
                for dropin in plexi_distribution::transaction::dropin_completion_paths(
                    &name, shell, &env.dirs,
                ) {
                    if let Ok(bytes) = crate::cli::completions::render_completions(shell, &name) {
                        if let Some(parent) = dropin.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if !dropin.is_symlink() && std::fs::write(&dropin, bytes).is_ok() {
                            dropin_completions.push(dropin);
                        }
                    }
                }
            }
        }
    }
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix fills it"))]
    let mut modified_rc_files = Vec::new();
    #[cfg(unix)]
    if modify_path {
        if let Some(receipt) = &env.receipt {
            let updated = plexi_distribution::transaction::register_path(&receipt.root)
                .map_err(|e| e.to_string())?;
            for edit in updated.path_edits {
                if !modified_rc_files.contains(&edit.path) {
                    modified_rc_files.push(edit.path);
                }
            }
        } else {
            let home = env
                .home
                .clone()
                .ok_or_else(|| "cannot resolve user home directory".to_string())?;
            let bin_dir = shim_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local/bin"));
            let marker = format!("# Plexi command path: {}", bin_dir.display());
            let block = format!(
                "\n{marker}\nexport PATH={}:\"$PATH\"\n# End Plexi command path\n",
                quote_shell(&bin_dir)
            );
            for rc in [
                home.join(".profile"),
                home.join(".zprofile"),
                home.join(".zshrc"),
                home.join(".bashrc"),
            ] {
                let mut existing = std::fs::read_to_string(&rc).unwrap_or_default();
                if !existing.contains(&marker) {
                    existing.push_str(&block);
                    if std::fs::write(&rc, existing).is_ok() {
                        modified_rc_files.push(rc);
                    }
                }
            }
        }
    }
    Ok(CliSetupReport {
        cli_name: cli,
        shim_path,
        dropin_completions,
        path_modified: modify_path,
        modified_rc_files,
    })
}

pub fn run_cli_setup(modify_path: bool, json: bool) -> i32 {
    match setup_external_shell(modify_path) {
        Ok(report) => {
            if json {
                if let Ok(s) = serde_json::to_string_pretty(&report) {
                    println!("{s}");
                }
            } else {
                println!(
                    "Installed `{}` launcher at {}",
                    report.cli_name,
                    report.shim_path.display()
                );
                for comp in &report.dropin_completions {
                    println!("Installed completion at {}", comp.display());
                }
                if report.path_modified {
                    if report.modified_rc_files.is_empty() {
                        println!("Shell PATH configuration is already up to date.");
                    } else {
                        for rc in &report.modified_rc_files {
                            println!("Updated shell profile {}", rc.display());
                        }
                        println!("Open a new terminal window to refresh PATH.");
                    }
                } else {
                    println!(
                        "Shell dotfiles were not modified (pass `--modify-path` to add {} to ~/.zshrc / ~/.bashrc).",
                        report
                            .shim_path
                            .parent()
                            .unwrap_or_else(|| Path::new("~/.local/bin"))
                            .display()
                    );
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}


#[cfg(test)]
mod tests {
    #[test]
    fn install_instructions_preserve_channel_and_do_not_launch_again() {
        for channel in ["stable", "beta", "alpha"] {
            let unix = super::install_command_for(channel, false);
            assert!(unix.contains(&format!("--channel {channel} --install-only")));
            assert!(unix.contains("| bash -s --"));
            let windows = super::install_command_for(channel, true);
            assert!(windows.contains("install.ps1"));
            assert!(windows.ends_with(&format!("-Channel {channel} -InstallOnly")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_local_shim_and_explicit_setup_respect_zero_dotfile_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_data = tmp.path().join("xdg_data");
        let profile = tmp.path().join("profile");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        std::fs::create_dir_all(&profile).unwrap();

        let _profile_guard = crate::config::set_test_profile_dir(profile.clone());
        let _channel_guard = crate::config::set_test_channel("alpha");

        let env = super::SetupEnv {
            home: Some(home.clone()),
            receipt: None,
            dirs: plexi_distribution::transaction::UserDirs {
                home: Some(home.clone()),
                xdg_data: Some(xdg_data.clone()),
            },
        };

        // 1. Self-heal shim + drop-in completions must NOT touch .zshrc/.bashrc/.profile.
        let shim = super::ensure_local_shim_in(&env).expect("ensure_local_shim");
        assert!(shim.is_file(), "local shim must be created at {shim:?}");
        assert!(
            xdg_data
                .join("fish/vendor_completions.d/plexi-alpha.fish")
                .is_file()
        );
        assert!(
            xdg_data
                .join("bash-completion/completions/plexi-alpha")
                .is_file()
        );
        assert!(
            profile
                .join("shell-integration/zsh/completions/_plexi-alpha")
                .is_file()
        );
        assert!(!home.join(".zshrc").exists());
        assert!(!home.join(".bashrc").exists());
        assert!(!home.join(".profile").exists());

        // 2. Explicit setup with modify_path=false keeps dotfiles untouched.
        let report_no_rc =
            super::setup_external_shell_in(&env, false).expect("setup without rc edits");
        assert!(!report_no_rc.path_modified);
        assert!(report_no_rc.modified_rc_files.is_empty());
        assert!(!home.join(".zshrc").exists());

        // 3. Explicit setup with modify_path=true writes the command path block to dotfiles.
        let report_rc = super::setup_external_shell_in(&env, true).expect("setup with rc edits");
        assert!(report_rc.path_modified);
        assert!(!report_rc.modified_rc_files.is_empty());
        let zshrc = std::fs::read_to_string(home.join(".zshrc")).expect("zshrc written");
        assert!(zshrc.contains("# Plexi command path:"));
    }
}
