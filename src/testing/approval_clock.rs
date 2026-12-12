//! Advance the permission monitor's clock while a real approval is pending.
use crate::broker::gate::PermissionMonitor;
use std::time::{Duration, Instant};
use syn::visit::Visit;

pub(crate) fn advance(monitor: &PermissionMonitor) {
    monitor.set_now_for_test(monitor.now_secs() + 121);
}

/// Wait for the worker to enter its loop before advancing. Two polls at the
/// new time bracket a full unanswered iteration, regardless of whether a
/// deadline check comes before or after the decision lookup.
pub(crate) fn advance_while_waiting(monitor: &PermissionMonitor, pending: &str) {
    let polls = monitor.observe_approval_polls();
    let deadline = Instant::now() + super::load_aware_timeout(Duration::from_secs(5));
    let next_poll = || {
        let (id, now) = polls
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("worker stopped polling the unanswered approval");
        assert_eq!(id, pending);
        now
    };
    let start = next_poll();
    advance(monitor);
    let late = monitor.now_secs();
    assert!(late - start > 120);
    // A poll from before the jump may already be queued.
    while next_poll() < late {}
    assert_eq!(next_poll(), late);
}

/// The old waits read Instant::now() directly. That bypasses the monitor's
/// test clock, so guard just the wait functions against that regression too.
pub(crate) fn assert_no_direct_clock(source: &str, functions: &[&str]) {
    struct CheckClock;
    impl<'ast> Visit<'ast> for CheckClock {
        fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
            let name = &expr.path.segments.last().unwrap().ident;
            assert!(
                name != "now" && name != "now_secs" && name != "now_millis",
                "approval waits must use the permission monitor's clock"
            );
        }
    }

    let mut checked = 0;
    let mut check = |sig: &syn::Signature, body: &syn::Block| {
        if functions.iter().any(|name| sig.ident == *name) {
            CheckClock.visit_block(body);
            checked += 1;
        }
    };
    for item in syn::parse_file(source).unwrap().items {
        match item {
            syn::Item::Fn(f) => check(&f.sig, &f.block),
            syn::Item::Impl(block) => {
                for item in block.items {
                    if let syn::ImplItem::Fn(f) = item {
                        check(&f.sig, &f.block);
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(checked, functions.len(), "approval wait function moved");
}
