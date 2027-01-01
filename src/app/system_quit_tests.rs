//! Stint 1538: Dock Quit, a quit Apple event, and logout, restart or
//! shutdown take the Cmd+Q decision. The requests are posted to the same
//! inbox `applicationShouldTerminate:` posts to, and serviced on hidden
//! (logic-only) passes, since the window may be hidden when they arrive.

use crate::app::quit::ExitReason;
use crate::platform::system_quit::{take_cancels, SystemQuitReason};
use crate::testing::HostHarness;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, Instant};









/// Ask for a restart the way `host restart` in a pane does and take it through
/// the coordinator handoff. Returns the coordinator's end of the connection.
#[cfg(unix)]
fn accept_restart(h: &mut HostHarness) -> std::os::unix::net::UnixStream {
    use std::io::{BufRead as _, BufReader, Write as _};
    let timeout = crate::testing::load_aware_timeout(Duration::from_secs(2));
    let token = "test/restart-handoff".to_string();
    let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    client.set_read_timeout(Some(timeout)).unwrap();
    assert!(crate::rpc::ReplyRegistry::register(token.clone(), server));
    h.inject_ipc(plexi_protocol::HostRequest::ShutdownForRestart {
        response_file: token,
    });
    h.hidden_frame();
    let mut client = BufReader::new(client);
    let mut accepted = String::new();
    client.read_line(&mut accepted).unwrap();
    let accepted: serde_json::Value = serde_json::from_str(&accepted).unwrap();
    assert_eq!(accepted["ok"], true);
    let mut client = client.into_inner();
    client.write_all(&crate::rpc::RESTART_READY).unwrap();
    let deadline = Instant::now() + timeout;
    while h.app.quit_coordinator.restart_handoff_pending() {
        assert!(
            Instant::now() < deadline,
            "restart handoff was not serviced"
        );
        h.hidden_frame();
        std::thread::yield_now();
    }
    client
}

/// A process standing in for the old host; closing its stdin ends it.
#[cfg(unix)]
fn stand_in_host() -> std::process::Child {
    std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

#[cfg(unix)]
fn coordinator_relaunches(
    pid: u32,
    stop: &std::os::unix::net::UnixStream,
    limit: Duration,
) -> bool {
    let mut relaunched = false;
    crate::cli::host::restart_after_stop(
        Path::new("/nonexistent/notify.sock"),
        Some(pid),
        Some(stop.try_clone().unwrap()),
        limit,
        || {
            relaunched = true;
            0
        },
    );
    relaunched
}


#[cfg(unix)]
#[test]
fn a_restart_nobody_cancels_relaunches_once_the_old_host_exits() {
    let mut h = HostHarness::new();
    let stop = accept_restart(&mut h);
    assert!(h.app.quit_coordinator.hide_requested());
    let mut host = stand_in_host();
    // A separate connection: this probe must not read what the host sent.
    let (idle, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(!coordinator_relaunches(host.id(), &idle, Duration::ZERO));
    // The next pass exits the process, which drops nothing in the host.
    drop(host.stdin.take());
    host.wait().unwrap();
    assert!(coordinator_relaunches(host.id(), &stop, Duration::ZERO));
}











fn post(h: &mut HostHarness, reason: SystemQuitReason) {
    take_cancels();
    h.app.system_quit.tx.send(reason).unwrap();
    h.hidden_frame();
}





/// Nothing unsaved: no prompt, no cancel; the coordinated quit is accepted
/// and its save and window hide run in the same hidden pass (the next pass
/// would exit the test process through `exit_host`).
#[test]
fn system_quit_with_nothing_unsaved_quits_without_asking() {
    for reason in [
        SystemQuitReason::Quit,
        SystemQuitReason::LogOut,
        SystemQuitReason::ShutDown,
    ] {
        let mut h = HostHarness::new();
        h.add_test_pane();
        post(&mut h, reason);
        assert_eq!(
            take_cancels(),
            0,
            "{reason:?}: the system request is not cancelled"
        );
        assert_eq!(
            h.app.quit_coordinator.reason(),
            Some(ExitReason::WindowClosed)
        );
        assert!(
            h.app.quit_coordinator.blocks_input(),
            "{reason:?}: exiting, not waiting"
        );
        assert!(h.app.system_quit.pending);
        assert!(h.app.focus_stack.is_empty(), "{reason:?}: no prompt");
    }
}
