//! Help, version and shell completions never run profile initialization
//! (stint 1604). The installer generates completions with the
//! new binary while an older Plexi may still own the profile; a profile whose
//! initialization would fail must not stop it.

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

const PROFILE: &str = "t1604";

fn run(home: &Path, args: &[&str]) -> Output {
    fixture_command(home, Path::new(common::plexi_binary()))
        .args(["--profile", PROFILE])
        .args(args)
        .output()
        .unwrap()
}

fn fixture_command(home: &Path, executable: &Path) -> Command {
    let mut command = Command::new(executable);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PLEXI_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(home)
        .env("HOME", home)
        .stdin(Stdio::null());
    command
}

#[test]
fn source_tree_binary_requires_an_explicit_non_channel_profile() {
    let home = tempfile::tempdir().unwrap();
    let executable = Path::new(common::plexi_binary());
    for profile in [
        &[][..],
        &["--profile", "default"],
        &["--profile", "BeTa"],
        &["--profile", "pr-1604"],
        &["--profile", "rc-010"],
    ] {
        let output = fixture_command(home.path(), executable)
            .args(profile)
            .args(["host", "status"])
            .env("PLEXI_CHANNEL", "beta")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{profile:?} opened a standing profile"
        );
        assert!(
            stderr.contains("cargo-built executable requires"),
            "{stderr}"
        );
    }
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
    let named = run(home.path(), &["host", "status"]);
    assert!(named.status.success(), "{named:?}");
    let endpoint = if cfg!(windows) {
        format!(r"\\.\pipe\plexi-{PROFILE}-")
    } else {
        format!(".plexi-{PROFILE}/notify.sock")
    };
    assert!(
        String::from_utf8_lossy(&named.stdout).contains(&endpoint),
        "{named:?}"
    );
}

#[cfg(unix)]
#[test]
fn executable_outside_cargo_output_can_use_its_channel_profile() {
    let home = tempfile::tempdir().unwrap();
    let executable = home.path().join("plexi-alpha");
    std::fs::copy(common::plexi_binary(), &executable).unwrap();
    let output = fixture_command(home.path(), &executable)
        .args(["host", "status"])
        .env("PLEXI_CHANNEL", "beta")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(".plexi-alpha/notify.sock"),
        "{output:?}"
    );
}

/// A profile that still holds the pre-0.5 `apps/` folder, which profile
/// initialization refuses.
fn broken_profile(home: &Path) -> std::path::PathBuf {
    let profile = home.join(format!(".plexi-{PROFILE}"));
    std::fs::create_dir_all(profile.join("apps/mine")).unwrap();
    profile
}

#[test]
fn help_version_and_completions_never_initialize_the_profile() {
    let home = tempfile::tempdir().unwrap();
    let profile = broken_profile(home.path());
    let commands: &[&[&str]] = &[
        &["completions", "zsh"],
        &["completions", "bash"],
        &["completions", "fish"],
        &["--version"],
        &["help"],
        &["help", "pane"],
        &["pane", "--help"],
    ];
    for args in commands {
        let output = run(home.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(!output.stdout.is_empty(), "{args:?} printed nothing");
        assert!(!stderr.contains("apps"), "{args:?}: {stderr}");
    }
    assert!(
        !profile.join("initialization.lock").exists(),
        "profile initialization was attempted"
    );
    assert!(!profile.join("sdk").exists(), "profile was initialized");
    assert!(profile.join("apps/mine").is_dir());
}

/// Completions read nothing from the profile: an unreadable profile directory
/// changes neither the exit status nor a byte of the output.
#[cfg(unix)]
#[test]
fn completions_are_identical_with_an_unreadable_profile() {
    use std::os::unix::fs::PermissionsExt;
    let clean = tempfile::tempdir().unwrap();
    let expected = run(clean.path(), &["completions", "zsh"]);
    assert!(expected.status.success());

    let home = tempfile::tempdir().unwrap();
    let profile = broken_profile(home.path());
    std::fs::write(profile.join("config.toml"), "[experiments]\nbogus = true\n").unwrap();
    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o000)).unwrap();
    let output = run(home.path(), &["completions", "zsh"]);
    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, expected.stdout);
}
