//! Replies to requests a test injects without a socket.
//!
//! A test is an in-process caller: [`expect`] registers an
//! [`InProcessReply`](crate::rpc::InProcessReply) and returns its token for
//! the request's `response_file`. The host answers through the production
//! `rpc::write_response`, the same path that answers a CLI caller; there is no
//! test-only reply path. Registrations live until the test's thread ends.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::rpc::{InProcessReply, SlotReply};

struct Expected {
    reply: InProcessReply,
    /// The last reply received, kept so a test can look at it more than once.
    seen: Option<Vec<u8>>,
}

thread_local! {
    static REPLIES: RefCell<HashMap<String, Expected>> = RefCell::new(HashMap::new());
}

/// Register a reply slot and return the token to send as `response_file`.
pub(crate) fn expect(name: &str) -> String {
    let reply = InProcessReply::open(name, || {});
    let token = reply.token().to_string();
    let expected = Expected { reply, seen: None };
    REPLIES.with(|replies| replies.borrow_mut().insert(token.clone(), expected));
    token
}

fn with_slot<T>(token: &str, f: impl FnOnce(&mut Expected) -> T) -> T {
    REPLIES.with(|replies| {
        f(replies
            .borrow_mut()
            .get_mut(token)
            .unwrap_or_else(|| panic!("no reply slot registered for {token}")))
    })
}

/// The reply to `token`, once the host has written it. Taking it empties the
/// slot.
pub(crate) fn take(token: &str) -> Option<Vec<u8>> {
    with_slot(token, |slot| slot.reply.take().or_else(|| slot.seen.take()))
}

/// The newest reply to `token`, left in place. A slot verb's refusal is read
/// under `<token>.err`, as a caller of `rpc::poll_slot_reply` tells the two
/// apart; the base token then has no data.
pub(crate) fn peek(token: &str) -> Option<Vec<u8>> {
    let (base, wants_err) = match token.strip_suffix(".err") {
        Some(base) => (base, true),
        None => (token, false),
    };
    let bytes = with_slot(base, |slot| {
        if let Some(newer) = slot.reply.take() {
            slot.seen = Some(newer);
        }
        slot.seen.clone()
    })?;
    match crate::rpc::slot_reply(bytes) {
        SlotReply::Err(err) => wants_err.then_some(err),
        SlotReply::Data(data) => (!wants_err).then_some(data),
    }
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
