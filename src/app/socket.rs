//! The host's request socket: one JSON `HostRequest` line per connection,
//! queued for the UI thread, answered on the same connection.
//!
//! The socket belongs to the user's profile directory and answers any process
//! of that user, as a tmux server does.

use super::{quit, ui_mailbox::UiMailbox};
use crate::platform::ipc::{self, IpcListener, IpcStream};
use plexi_protocol::HostRequest;
use std::io::{BufRead, BufReader, Write as _};

pub(super) fn spawn_listener(mailbox: UiMailbox<HostRequest>) {
    let path = ipc::endpoint_path();
    ipc::remove_stale_endpoint(&path);
    let listener = match IpcListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            log::error!("pane_ipc: failed to bind {path:?}: {error}");
            return;
        }
    };
    log::info!("pane_ipc: listening on {path:?}");
    // Teardown removes exactly this socket, so it has to know which one it is.
    quit::record_notify_socket(&path);
    std::thread::spawn(move || serve(listener, mailbox));
}

/// Accept connections for the life of the host, one thread each.
pub(crate) fn serve(listener: IpcListener, mailbox: UiMailbox<HostRequest>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let mailbox = mailbox.clone();
                std::thread::spawn(move || handle_connection(stream, &mailbox));
            }
            // A Windows named-pipe instance can fail to replenish for a
            // moment. The listener stays live, so keep accepting.
            Err(error) => log::warn!("pane_ipc: accept failed, retrying: {error}"),
        }
    }
}

fn handle_connection(stream: IpcStream, mailbox: &UiMailbox<HostRequest>) {
    let mut reply = match stream.try_clone() {
        Ok(reply) => reply,
        Err(error) => {
            log::warn!("pane_ipc: try_clone failed: {error}");
            return;
        }
    };
    // One request, then the read side is left alone: on a Windows pipe a
    // pending read blocks every write, so a second read would hold the reply.
    match read_frame(&mut BufReader::new(stream)) {
        Ok(Some(line)) if line.trim().is_empty() => {}
        Ok(Some(line)) => handle_line(&line, mailbox, &mut reply),
        Ok(None) => {}
        Err(error) => log::debug!("pane_ipc: socket read ended: {error}"),
    }
}

/// Read one complete newline-delimited request. EOF without a newline is an
/// incomplete write, even when its bytes happen to form valid JSON, and is
/// never dispatched.
fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        log::warn!("pane_ipc: discarded a partial request of {bytes} bytes");
        return Ok(None);
    }
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(Some(line))
}

fn handle_line(line: &str, mailbox: &UiMailbox<HostRequest>, stream: &mut IpcStream) {
    let token = crate::rpc::extract_response_file_token(line);
    let request = match serde_json::from_str::<HostRequest>(line) {
        Ok(request) => request,
        Err(error) => {
            // Kind and position only: the request can carry user data.
            log::warn!(
                "pane_ipc: parse error {:?} at line {} column {} in a {}-byte request",
                error.classify(),
                error.line(),
                error.column(),
                line.len()
            );
            // A caller waiting on a reply gets the reason, not a timeout.
            if token.is_some() {
                let error = error.to_string();
                // The list of every known request name buries the reason.
                let reason = error.split(", expected one of").next().unwrap_or(&error);
                refuse(
                    stream,
                    "invalid_request",
                    &format!(
                        "this Plexi host ({}) could not read the request ({reason}); the CLI and \
                         host versions differ, so use the plexi-<channel> CLI that matches this host",
                        crate::distribution::version_text()
                    ),
                );
            }
            return;
        }
    };
    if let Some(token) = &token {
        let Ok(reply_stream) = stream.try_clone() else {
            refuse(
                stream,
                "reply_connection_unavailable",
                "could not retain the reply connection; request was not dispatched",
            );
            return;
        };
        if !crate::rpc::ReplyRegistry::register(token.clone(), reply_stream) {
            refuse(
                stream,
                "duplicate_reply_registration",
                "a reply is already pending for this correlation label",
            );
            return;
        }
    }
    if mailbox.send(request).is_err() {
        if let Some(token) = &token {
            crate::rpc::ReplyRegistry::remove(token);
        }
    }
}

fn refuse(stream: &mut IpcStream, code: &str, message: &str) {
    log::info!("pane_ipc: refused request outcome={code}");
    let reply = serde_json::json!({"ok": false, "error_code": code, "error": message});
    if let Err(error) = stream.write_all(reply.to_string().as_bytes()) {
        log::warn!("pane_ipc: could not report {code}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::read_frame;

    #[test]
    fn a_partial_request_is_never_dispatched() {
        let mut reader = std::io::Cursor::new(b"{\"type\":\"wake\"}\r\n{\"type\":\"wake\"}");
        assert_eq!(
            read_frame(&mut reader).unwrap().as_deref(),
            Some("{\"type\":\"wake\"}")
        );
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }
}
