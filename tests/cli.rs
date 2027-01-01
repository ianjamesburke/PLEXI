//! The command line at the binary boundary: exit codes, streams, and that
//! nothing but a host launch creates a profile.

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn plexi(home: &Path) -> Command {
    let mut command = Command::new(common::plexi_binary());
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

fn run(home: &Path, args: &[&str]) -> Output {
    plexi(home).args(args).output().unwrap()
}

fn is_empty(home: &Path) -> bool {
    std::fs::read_dir(home).unwrap().next().is_none()
}

#[test]
fn help_and_version_print_to_stdout_and_exit_zero() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["--version"], &["pane", "--help"], &["help", "config"]] {
        let output = run(home.path(), args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(!output.stdout.is_empty(), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
    assert!(is_empty(home.path()), "no profile was created");
}

#[test]
fn a_usage_error_explains_itself_on_stderr_and_exits_two() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["pane", "fly"][..], &["pane", "send"], &["--nope"]] {
        let output = run(home.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
    assert!(is_empty(home.path()), "no profile was created");
}

#[test]
fn a_command_without_a_running_plexi_fails_and_says_so() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["--profile", "absent", "pane", "list"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("not running"), "{stderr}");
}

/// `plexi completions zsh | head -1` ends quietly.
#[cfg(unix)]
#[test]
fn a_closed_stdout_ends_the_command_by_sigpipe() {
    use std::os::unix::process::ExitStatusExt;
    let home = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = plexi(home.path())
        .args(["completions", "zsh"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(13), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
