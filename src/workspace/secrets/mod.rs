//! Workspace-scoped secret routing (issue #322).
//!
//! Three layers:
//! 1. **Keychain** stores raw values under namespaced names:
//!    `plexi:<workspace-id>:<friendly-name>` for workspace-scoped, and
//!    `plexi:user:<friendly-name>` for cross-workspace fallback.
//! 2. **App manifest** declares canonical secret names — the plugin calls
//!    `ctx.secret("OPENAI_API_KEY")` but never knows the friendly Keychain name.
//! 3. **Workspace router** at `<workspace_root>/.plexi/secrets.toml` maps
//!    canonical names per-plugin (and a shared `[default]` route) to friendly
//!    Keychain names. Plus a required `fallback` flag controlling whether
//!    `plexi:user:*` is consulted on a miss.
//!
//! ## Runtime resolution (4-step order)
//!
//! When plugin `<plugin-id>` in workspace `<root>` calls `ctx.secret("X")`:
//! 1. `[plugins.<plugin-id>] X = "fname"` → return `plexi:<workspace-id>:fname`.
//! 2. `[default] X = "fname"` → return `plexi:<workspace-id>:fname`.
//! 3. `fallback = true` AND `plexi:user:X` exists → return user-scope value.
//! 4. Else: missing-secret prompt (or hard error if `fallback = false` and no
//!    route is defined). Out-of-band of this module — resolved by the host at
//!    plugin launch, not here.
//!
//! ## Module layout
//!
//! - [`store`] — the `NonDestructiveStore` / `SecretStore` trait split and the
//!   keychain backends.
//! - [`index`] — the `secrets-index.json` cache (compiled out under test).
//! - [`reconcile`] — index ↔ keychain reconciliation and canonical spellings.
//! - [`resolver`] — the workspace TOML model and the canonical-name resolver.
//! - [`binding`] — which folder may resolve as which workspace id.
//! - [`file`] — `workspace init` scaffolding and `secrets.toml` upserts.
//! - [`pane_read`] — a pane's `plexi secret get`, admitted by the host gate.
//!
//! This file is the module's public surface: the keychain account naming
//! helpers, [`system_store`], and the re-exports every caller reaches through.

mod binding;
mod file;
#[cfg(any(test, target_os = "macos"))]
mod mac_keychain;
pub(crate) mod manager;
mod pane_read;
mod reconcile;
mod resolver;
mod store;
#[cfg(any(test, target_os = "linux"))]
mod user_store;

pub(crate) const APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(target_os = "macos")]
mod index;

#[cfg(all(target_os = "macos", not(test)))]
pub(crate) use mac_keychain::open_test_keychain;
#[cfg(all(target_os = "macos", not(test)))]
pub(crate) use store::keychain_call_lock;
pub(crate) use store::client_gone;
pub use store::{DeleteOutcome, NonDestructiveStore, SecretStore};
#[cfg(all(target_os = "macos", not(test)))]
pub(crate) use store::keychain_path_override;
pub(crate) use store::parse_keychain_path;
pub(crate) use store::SecretError;

#[cfg(test)]
pub use store::{
    set_test_listing, share_test_listing, take_test_store_calls, take_test_value_reads, test_listing, DeleteOnlyStore,
    InMemoryKeychain, TestListing,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use reconcile::reconcile_index_with_keychain;

#[cfg(test)]
pub use pane_read::read_pane_secret;
#[cfg(test)]
pub use pane_read::SECRET_GET_TOOL;
pub use pane_read::{read_pane_secret_with, ReadResult, ReadTarget, SecretActor, SecretScope};
pub(crate) use resolver::{injection_terms, resolve_interactive, unsealed_injections};
#[cfg(test)]
pub(crate) use resolver::seal_terminal_env_for_test;
pub use resolver::{
    resolve_terminal_env, resolve_with_source, ResolveOutcome, ResolveWithSourceOutcome,
    ResolvedSecretSource, TerminalEnv, WorkspaceConfig, WorkspaceSecrets,
};

pub use binding::{bind_workspace, BoundWorkspace, FolderAccess, HeldFolder};
#[cfg(test)]
pub(crate) use binding::{approve_workspace_for_test, workspace_account_for_test};

pub(crate) use file::ensure_plugin_state_gitignore;
pub use file::{init_workspace, renew_workspace_id, write_default_route, write_terminal_env_inject};

// ── Keychain naming ──────────────────────────────────────────────────────────

/// Keychain generic-password service this channel's secrets live under:
/// `plexi` for stable, `plexi-<channel>` otherwise, the profile directory's
/// rule. macOS gives an item's value only to the channel whose signature
/// created it, so channels never share items. The channel is the running
/// binary's own, never one inherited from a pane's environment.
pub fn keychain_service() -> String {
    keychain_service_for(crate::config::build_channel().as_deref())
}

fn keychain_service_for(channel: Option<&str>) -> String {
    plexi_distribution::host_presence::profile_dir_name(channel.unwrap_or("stable"))
        .trim_start_matches('.')
        .to_string()
}

fn workspace_account(workspace_id: &str, friendly: &str) -> String {
    format!("plexi:{workspace_id}:{friendly}")
}

/// Build the workspace-namespaced Keychain account: `plexi:<workspace-id>:<friendly>`.
pub fn keychain_workspace_name(workspace: &BoundWorkspace, friendly: &str) -> String {
    workspace_account(workspace.id(), friendly)
}

/// Build the user-scope (cross-workspace) Keychain account: `plexi:user:<friendly>`.
pub fn keychain_user_name(friendly: &str) -> String {
    format!("plexi:user:{friendly}")
}

/// Reserve account namespaces for the host seal, user secrets, and retired
/// directory bindings so a workspace id cannot claim those accounts.
pub fn workspace_id_is_reserved(id: &str) -> bool {
    let id = id.trim();
    id.is_empty()
        || id == "host"
        || id == "user"
        || id == "folder"
        || id.contains(':')
        || id.chars().any(char::is_whitespace)
}

pub fn reserved_secret_error(workspace_id: &str) -> String {
    format!(
        "workspace id '{workspace_id}' is reserved. The host seal key is not a workspace secret and cannot be read with plexi secret get."
    )
}

// ── Backend selector ─────────────────────────────────────────────────────────

/// The process-wide secret store handle — the ONLY way to reach a store
/// backend. Production builds return the platform keychain — macOS Keychain
/// or Windows Credential Manager; test builds
/// ALWAYS return a process-local in-memory store, and the real backend type
/// is not even compiled under `cfg(test)`, so a test that tries to name it
/// does not build. Default-safe, opt-in-dangerous — except the opt-in does
/// not exist inside a test binary.
///
/// Why (2026-07-28): macOS keychain ACLs are per-binary, so every freshly
/// compiled test binary is a new unsigned plugin and each login-keychain value
/// read from a test fires its own credential dialog — an unattended agent
/// gate cannot click one, so a prompting test silently stalls automation.
/// Windows Credential Manager does not prompt, but a test binary writing into
/// the developer's real credential store is its own problem, so the same rule
/// applies there.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn system_store(_host: &crate::broker::custody::HostProcess) -> &'static dyn SecretStore {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        static STORE: store::MacKeychain = store::MacKeychain;
        &STORE
    }
    #[cfg(all(target_os = "linux", not(test)))]
    {
        user_store::platform_user_store()
    }
    #[cfg(all(windows, not(test)))]
    {
        static STORE: store::CredentialManager = store::CredentialManager;
        &STORE
    }
    #[cfg(test)]
    {
        static STORE: std::sync::OnceLock<InMemoryKeychain> = std::sync::OnceLock::new();
        STORE.get_or_init(InMemoryKeychain::new)
    }
}

/// Shared test helper: build an owned account list from string literals.
#[cfg(test)]
fn accounts(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_ids_cover_the_host_namespace() {
        assert!(workspace_id_is_reserved("host"));
        assert!(workspace_id_is_reserved("user"));
        assert!(workspace_id_is_reserved("folder"));
        assert!(workspace_id_is_reserved(""));
        assert!(workspace_id_is_reserved("a:b"));
        assert!(workspace_id_is_reserved("has space"));
        assert!(!workspace_id_is_reserved("ws-1"));
    }

    #[test]
    fn keychain_naming_uses_workspace_and_user_namespaces() {
        assert_eq!(
            workspace_account_for_test("abc-123", "openai_prod"),
            "plexi:abc-123:openai_prod"
        );
        assert_eq!(
            keychain_user_name("github_token"),
            "plexi:user:github_token"
        );
    }

    #[test]
    fn each_channel_has_its_own_keychain_service() {
        assert_eq!(keychain_service_for(None), "plexi");
        assert_eq!(keychain_service_for(Some("stable")), "plexi");
        assert_eq!(keychain_service_for(Some("alpha")), "plexi-alpha");
        assert_eq!(keychain_service_for(Some("beta")), "plexi-beta");
        assert_eq!(keychain_service_for(Some("pr-3545")), "plexi-pr-3545");
        let _channel = crate::config::set_test_channel("pr-77");
        assert_eq!(keychain_service(), "plexi-pr-77");
    }
}
