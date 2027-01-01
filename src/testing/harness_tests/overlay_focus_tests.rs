use super::*;


// -- Shell execution security (issue #1177) ───────────────────────────────


// -- Context root CWD resolution ------------------------------------------

/// Regression guard for #1534: `reset_active_context` (Cmd+N from welcome
/// screen) must use `cwd_for_welcome_tab()` — which checks the context root
/// — rather than hardcoding `home_dir()`.
#[test]
fn cwd_for_welcome_tab_returns_context_root_when_set() {
    // Any real directory proves the point, but it must be a *private* one:
    // `set_context_root` auto-inits a workspace, so rooting this at the
    // shared temp dir itself leaves a `/tmp/.plexi` behind on Linux and
    // every later `tempfile::tempdir()` inherits it as a workspace root.
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    let mut h = HostHarness::new();
    h.app.router.get_mut(0).root = root.clone();
    assert_eq!(
        h.app.cwd_for_welcome_tab(),
        root,
        "cwd_for_welcome_tab must return the context root when one is set"
    );
}

/// A context is always anchored (stint 0651): with no explicit `set-root`,
/// the welcome tab opens at the context's creation-time root — never a panic,
/// never an arbitrary dir (regression lineage: #1534).
#[test]
fn cwd_for_welcome_tab_uses_creation_root_without_explicit_set_root() {
    let h = HostHarness::new();
    assert_eq!(
        h.app.cwd_for_welcome_tab(),
        h.app.router.active().root,
        "cwd_for_welcome_tab must return the context's anchor root"
    );
}

// -- Capability modal focus layer -----------------------------------------


// -- QuickNote paste (#1637) -----------------------------------------------







// -- QuickNote destination (stint 2265) ------------------------------------











// -- Layer 2 post-CentralPanel focus guard (#1601) -------------------------







// -- Rename pre-selection (stint 0545) ------------------------------------





