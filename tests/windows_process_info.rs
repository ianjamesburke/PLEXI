//! The Windows half of `platform::process`, which decides who a command's
//! caller is. Isolated from the host suite's Unix-only tests.
//! Run: cargo test --test windows_process_info
#![cfg(windows)]
#[path = "../src/platform/process.rs"]
mod process;

use process::process_info;
use std::process::{Child, Command, Stdio};

/// A process that stays up until it is killed.
fn sleeper() -> Child {
    Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn ping")
}

#[test]
fn a_child_reads_this_process_as_its_parent_and_a_stable_start() {
    let mut child = sleeper();
    let first = process_info(child.id()).expect("child readable");
    let second = process_info(child.id()).expect("child readable");
    let own = process_info(std::process::id()).expect("own process readable");
    assert_eq!(first, second);
    assert_eq!(first.ppid, std::process::id());
    assert_ne!(first.start, own.start);
    child.kill().expect("kill");
    child.wait().expect("reap");
    // `child` still holds the handle, which keeps an exited process readable.
    assert!(process_info(child.id()).is_none(), "an exited pid reads nothing");
}

#[test]
fn an_orphan_reads_no_parent() {
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Start-Process ping -ArgumentList '-n','30','127.0.0.1' -WindowStyle Hidden -PassThru).Id",
        ])
        .output()
        .expect("run powershell");
    let pid: u32 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("grandchild pid");
    let info = process_info(pid).expect("grandchild readable");
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
    assert_eq!(info.ppid, 0, "its parent powershell has exited");
}
