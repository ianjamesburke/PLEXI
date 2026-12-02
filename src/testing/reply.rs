//! Replies to requests a test injects without a socket.
//!
//! A test is an in-process caller: [`expect`] registers an
//! [`InProcessReply`](crate::rpc::InProcessReply) and returns its token for
//! the request's `response_file`. The host answers through the production
//! `rpc::write_response`, the same path that answers a CLI caller; there is no
//! test-only reply path. Registrations live until the test's thread ends.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::rpc::InProcessReply;

thread_local! {
    static REPLIES: RefCell<HashMap<String, InProcessReply>> = RefCell::new(HashMap::new());
}

/// Register a reply slot and return the token to send as `response_file`.
pub(crate) fn expect(name: &str) -> String {
    let reply = InProcessReply::open(name, || {});
    let token = reply.token().to_string();
    REPLIES.with(|replies| replies.borrow_mut().insert(token.clone(), reply));
    token
}

/// The reply to `token`, once the host has written it. Taking it empties the
/// slot.
pub(crate) fn take(token: &str) -> Option<Vec<u8>> {
    REPLIES.with(|replies| {
        replies
            .borrow()
            .get(token)
            .unwrap_or_else(|| panic!("no reply slot registered for {token}"))
            .take()
    })
}

/// The reply to `token` as text; panics when the host has not answered.
pub(crate) fn text(token: &str) -> String {
    let bytes = take(token).unwrap_or_else(|| panic!("the host did not answer {token}"));
    String::from_utf8(bytes).expect("a UTF-8 reply")
}

/// The reply to `token` as JSON; panics when the host has not answered.
pub(crate) fn json(token: &str) -> serde_json::Value {
    serde_json::from_str(&text(token)).expect("a JSON reply")
}
