//! Replies to requests a test sends without the command socket.
//!
//! [`expect`] registers one end of a connected stream as the caller waiting on
//! a token, exactly as the socket listener does, and keeps the other end to
//! read. The host answers through the production `rpc::write_response`.
//! Registrations live until the test's thread ends.

use std::cell::RefCell;
use std::collections::HashMap;
use crate::platform::ipc::IpcStream;

struct Expected {
    stream: IpcStream,
    /// Everything received so far.
    seen: Vec<u8>,
}

thread_local! {
    static REPLIES: RefCell<HashMap<String, Expected>> = RefCell::new(HashMap::new());
}

/// Register a waiting caller and return the token to send as `response_file`.
pub(crate) fn expect(name: &str) -> String {
    let token = format!("test/{name}-{}", uuid::Uuid::new_v4());
    let (ours, hosts) = IpcStream::pair().expect("a stream pair");
    #[cfg(unix)]
    ours.set_nonblocking(true).expect("a nonblocking stream");
    assert!(crate::rpc::ReplyRegistry::register(token.as_str(), hosts));
    let expected = Expected {
        stream: ours,
        seen: Vec::new(),
    };
    REPLIES.with(|replies| replies.borrow_mut().insert(token.clone(), expected));
    token
}

/// The reply to `token` once the host has written it, left in place.
pub(crate) fn peek(token: &str) -> Option<Vec<u8>> {
    REPLIES.with(|replies| {
        let mut replies = replies.borrow_mut();
        let expected = replies
            .get_mut(token)
            .unwrap_or_else(|| panic!("no reply registered for {token}"));
        // Nothing to read yet is `WouldBlock`; what arrived is kept either way.
        #[cfg(unix)]
        let _ = std::io::Read::read_to_end(&mut expected.stream, &mut expected.seen);
        #[cfg(windows)]
        expected.stream.read_arrived(&mut expected.seen);
        (!expected.seen.is_empty()).then(|| expected.seen.clone())
    })
}


/// Whether the host has answered `token`.
pub(crate) fn answered(token: &str) -> bool {
    peek(token).is_some()
}

/// The reply to `token` as text; `NotFound` while the host has not answered.
pub(crate) fn read_to_string(token: &str) -> std::io::Result<String> {
    let bytes = peek(token).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("the host did not answer {token}"),
        )
    })?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// The reply to `token` as text; panics when the host has not answered.
pub(crate) fn text(token: &str) -> String {
    read_to_string(token).expect("a host reply")
}

/// The reply to `token` as JSON; panics when the host has not answered.
pub(crate) fn json(token: &str) -> serde_json::Value {
    serde_json::from_str(&text(token)).expect("a JSON reply")
}
