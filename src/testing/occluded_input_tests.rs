//! Stints 2141 and 1573: input an agent injects reaches a host whose window
//! is hidden (occluded by another app, or minimized). eframe skips `ui` on a
//! hidden pass unless the app holds injected input, so every pass here is a
//! `hidden_frame`: a widget-driven surface must still take the input.

use super::*;

const MAX_PASSES: u32 = 8;

fn hidden_frames_until(
    h: &mut HostHarness,
    mut done: impl FnMut(&mut HostHarness) -> bool,
) -> bool {
    for _ in 0..MAX_PASSES {
        h.hidden_frame();
        if done(h) {
            return true;
        }
    }
    false
}



fn host_key(h: &mut HostHarness, key: &str) -> String {
    let token = crate::testing::reply::expect(&format!("host-key-{key}"));
    h.app.handle_request(HostRequest::HostKey {
            key: key.to_string(),
            response_file: token.clone(),
        },
    );
    token
}

/// Two test panes side by side, the second focused.
fn split_pair(h: &mut HostHarness) -> (PaneId, PaneId) {
    let first = h.add_test_pane();
    let second = h.add_test_pane();
    let win = &mut h.app.windows[0];
    let tiles = [first, second].map(|pane| win.tree.tiles.find_pane(&pane).expect("tile"));
    win.tree.root = Some(win.tree.tiles.insert_horizontal_tile(tiles.to_vec()));
    h.focus_pane(second);
    h.run_hidden_frames(2);
    (first, second)
}

fn two_panes_asking_to_close() -> HostHarness {
    let mut h = HostHarness::new();
    h.app.config.confirm_close = Some(true);
    split_pair(&mut h);
    h
}

#[test]
fn an_occluded_host_opens_and_cancels_close_confirm_by_host_key_in_order() {
    let mut h = two_panes_asking_to_close();
    let panes = h.app.windows[h.app.active_window].panes.len();

    // Two requests queued before any pass: each takes its own pass, in order,
    // so Esc reaches the dialog cmd+w opened rather than the pass before it.
    let close = host_key(&mut h, "cmd+w");
    let cancel = host_key(&mut h, "escape");
    assert!(
        !crate::testing::reply::answered(&close),
        "host key replied before any UI pass took it"
    );
    h.hidden_frame();
    assert!(h.app.pane_close_dialog.is_some(), "cmd+w asked nothing");
    assert_eq!(
        crate::testing::reply::json(&close),
        serde_json::json!({"ok": true})
    );
    assert!(
        !crate::testing::reply::answered(&cancel),
        "Esc shared cmd+w's pass"
    );
    assert!(hidden_frames_until(&mut h, |h| h
        .app
        .pane_close_dialog
        .is_none()));
    assert_eq!(
        crate::testing::reply::json(&cancel),
        serde_json::json!({"ok": true})
    );
    assert_eq!(h.app.windows[h.app.active_window].panes.len(), panes);
}

#[test]
fn an_expired_host_key_replies_an_error_and_never_runs_on_a_later_pass() {
    let mut h = two_panes_asking_to_close();
    let panes = h.app.windows[h.app.active_window].panes.len();
    let stale = host_key(&mut h, "cmd+shift+space");
    let fresh = host_key(&mut h, "cmd+w");
    // No pass ran before the first request's deadline.
    h.app.pending_host_keys[0].expires_at = std::time::Instant::now();

    h.run_hidden_frames(3);
    let error = crate::testing::reply::json(&stale)["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains("not delivered"), "stale reply: {error:?}");
    assert_eq!(
        h.app.windows[h.app.active_window].panes.len(),
        panes,
        "the expired cmd+shift+space ran late and opened a scratchpad"
    );
    assert!(
        h.app.pane_close_dialog.is_some(),
        "the live key after it did not run"
    );
    assert_eq!(
        crate::testing::reply::json(&fresh),
        serde_json::json!({"ok": true})
    );
}


/// The deadline runs from socket receipt, not from when `logic` drained the
/// request: a host stalled past it never runs a key its caller gave up on.
#[cfg(unix)]
#[test]
fn a_host_key_received_before_a_stall_past_its_deadline_never_runs() {
    use std::io::BufRead as _;
    let mut h = two_panes_asking_to_close();
    let token = format!("host-key-stalled-{}", uuid::Uuid::new_v4());
    let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    crate::rpc::ReplyRegistry::register_aged(
        &token,
        server,
        crate::app::pending_input::HOST_KEY_DEADLINE,
    );
    h.app.handle_request(HostRequest::HostKey {
            key: "cmd+w".to_string(),
            response_file: token,
        },
    );
    h.run_hidden_frames(2);
    assert!(
        h.app.pane_close_dialog.is_none(),
        "a key received a deadline ago ran once the stalled host drained it"
    );
    let mut reply = String::new();
    std::io::BufReader::new(client)
        .read_line(&mut reply)
        .unwrap();
    assert!(reply.contains("not delivered"), "reply: {reply:?}");
}

