//! Index ↔ keychain reconciliation.
//!
//! The keychain is authoritative; `secrets-index.json` is a cache written only
//! when a secret goes through `SecretStore::set`. A key that reached the
//! keychain any other way (`security add-generic-password`, a pre-index build)
//! is readable by the resolver but invisible to every listing, so reconcile
//! rebuilds the index from an attributes-only scan. It reads no secret value.

use std::collections::BTreeSet;

use super::keychain_service;
use super::store::SecretError;

#[cfg(all(target_os = "macos", not(test)))]
use super::index::{index_read, index_write};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use super::system_store;

/// Split `plexi:<scope>:<friendly>` into its scope and friendly parts. `None`
/// for any account that is not in the namespaced form.
fn split_account(account: &str) -> Option<(&str, &str)> {
    account.strip_prefix("plexi:")?.split_once(':')
}

/// Replace the index file at `path`, readable by its owner only. Atomic: a
/// reader that met a torn file would see no accounts. The path is the
/// caller's, so a test binary still has no route to the real index.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn write_index_file(
    path: &std::path::Path,
    entries: &[String],
) -> Result<(), SecretError> {
    let serialized = serde_json::to_string_pretty(entries)
        .map_err(|e| SecretError::Backend(format!("serialize secrets index: {e}")))?;
    crate::platform::fs::atomic_write_with_mode(path, serialized.as_bytes(), 0o600)
        .map_err(SecretError::Backend)
}

/// The scanned accounts the index lists: namespaced, sorted, each once.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn indexable(scanned: &[String]) -> Vec<String> {
    let accounts: BTreeSet<_> = scanned
        .iter()
        .filter(|account| split_account(account).is_some())
        .cloned()
        .collect();
    accounts.into_iter().collect()
}

/// Outcome of one reconcile pass. Every field is reported to the caller so the
/// UI can surface what changed; `index` is the contents the caller must persist.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Keychain accounts that were missing from the index and are now listed.
    pub adopted: Vec<String>,
    /// Index entries with no backing keychain item — dropped as stale.
    pub stale: Vec<String>,
    /// Keychain accounts under the Plexi service that are not in namespaced
    /// form — never adopted into the index.
    pub ignored: Vec<String>,
    /// Reconciled index: every namespaced account that really exists.
    pub index: Vec<String>,
}

impl ReconcileReport {
    /// True when the pass left the index exactly as it found it.
    pub fn is_noop(&self) -> bool {
        self.adopted.is_empty() && self.stale.is_empty()
    }
}

/// Reconcile `index` against a real keychain scan.
///
/// `scanned` is every account under this channel's [`keychain_service`]. The
/// returned `index` is what the caller persists — this function never writes
/// the index file itself.
pub(super) fn reconcile(scanned: &[String], index: &[String]) -> ReconcileReport {
    let mut report = ReconcileReport::default();

    let mut live: BTreeSet<String> = BTreeSet::new();
    for account in scanned {
        if split_account(account).is_some() {
            live.insert(account.clone());
        } else if !report.ignored.iter().any(|a| a == account) {
            report.ignored.push(account.clone());
        }
    }
    if !report.ignored.is_empty() {
        log::info!(
            "workspace_secrets::reconcile: ignoring {} non-namespaced keychain account(s) under service '{}'",
            report.ignored.len(),
            keychain_service()
        );
    }

    let indexed: BTreeSet<&str> = index.iter().map(String::as_str).collect();
    for account in &live {
        if indexed.contains(account.as_str()) {
            continue;
        }
        log::info!(
            "workspace_secrets::reconcile: adopted keychain account '{account}' that was missing from the index"
        );
        report.adopted.push(account.clone());
    }
    for account in &indexed {
        if live.contains(*account) {
            continue;
        }
        log::warn!(
            "workspace_secrets::reconcile: index entry '{account}' has no keychain item — dropping as stale"
        );
        report.stale.push((*account).to_string());
    }

    report.index = live.into_iter().collect();
    log::info!(
        "workspace_secrets::reconcile: {} account(s) live — {} adopted, {} stale",
        report.index.len(),
        report.adopted.len(),
        report.stale.len()
    );
    report
}

/// Scan the store backend, reconcile `secrets-index.json` against it, and
/// persist the result. Called when the Secrets plugin loads or is refreshed.
#[cfg(all(target_os = "macos", not(test)))]
pub fn reconcile_index_with_keychain(
    host: &crate::broker::custody::HostProcess,
) -> Result<ReconcileReport, SecretError> {
    let store = system_store(host);
    let scanned = store.scan_accounts()?;
    let index = index_read();
    let report = reconcile(&scanned, &index);
    // Persist only when the index contents actually changed.
    if report.index != index {
        index_write(&report.index)?;
        log::info!(
            "workspace_secrets::reconcile: rewrote secrets index with {} account(s)",
            report.index.len()
        );
    }
    Ok(report)
}

/// Index-free variant, for test builds and for Windows.
///
/// Test binaries have the index-file layer compiled out entirely — its only
/// possible target is the user's real `secrets-index.json` — so there is no
/// file to read back or persist. Windows never had one: `CredEnumerateW`
/// enumerates the backend directly, so the scan is already authoritative and
/// a sidecar could only go stale. Either way the scan is the whole truth.
#[cfg(all(target_os = "linux", not(test)))]
pub fn reconcile_index_with_keychain(
    host: &crate::broker::custody::HostProcess,
) -> Result<ReconcileReport, SecretError> {
    let store = system_store(host);
    let scanned = store.scan_accounts()?;
    Ok(reconcile(&scanned, &scanned))
}

#[cfg(any(
    all(any(target_os = "macos", target_os = "linux"), test),
    all(windows, not(test))
))]
pub fn reconcile_index_with_keychain(
    host: &crate::broker::custody::HostProcess,
) -> Result<ReconcileReport, SecretError> {
    let store = system_store(host);
    let scanned = store.scan_accounts()?;
    Ok(reconcile(&scanned, &[]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::secrets::accounts;

    #[cfg(unix)]
    #[test]
    fn an_index_rewrite_leaves_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets-index.json");
        let entries = accounts(&["plexi:user:NAME"]);
        for mode in [0o600, 0o644] {
            std::fs::write(&path, "[]").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            write_index_file(&path, &entries).unwrap();
            let left = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(left, 0o600, "rewrite of a {mode:o} index left {left:o}");
            let stored: Vec<String> =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(stored, entries);
        }
    }

    #[test]
    fn the_old_openrouter_spelling_stays_listed_under_its_own_name() {
        let scanned = accounts(&[
            "plexi:user:openrouter-api-key",
            "unrelated",
            "plexi:folder:2f:NAME",
            "plexi:user:openrouter-api-key",
        ]);
        let rebuilt = indexable(&scanned);
        assert_eq!(
            rebuilt,
            accounts(&["plexi:folder:2f:NAME", "plexi:user:openrouter-api-key"]),
            "no spelling is migrated (stint 2133)"
        );
        assert_eq!(reconcile(&scanned, &[]).index, rebuilt);
    }

    #[test]
    fn reconcile_adopts_keychain_accounts_missing_from_index() {
        let scanned = accounts(&["plexi:user:OPENAI_API_KEY", "plexi:ws-1:GITHUB_TOKEN"]);
        let index = accounts(&["plexi:user:OPENAI_API_KEY"]);

        let report = reconcile(&scanned, &index);

        assert_eq!(report.adopted, accounts(&["plexi:ws-1:GITHUB_TOKEN"]));
        assert!(report.stale.is_empty(), "{:?}", report.stale);
        assert_eq!(
            report.index,
            accounts(&["plexi:user:OPENAI_API_KEY", "plexi:ws-1:GITHUB_TOKEN"])
        );
    }

    #[test]
    fn reconcile_drops_index_entries_with_no_keychain_item() {
        let scanned = accounts(&["plexi:user:OPENAI_API_KEY"]);
        let index = accounts(&["plexi:user:OPENAI_API_KEY", "plexi:user:DELETED_BY_HAND"]);

        let report = reconcile(&scanned, &index);

        assert_eq!(report.stale, accounts(&["plexi:user:DELETED_BY_HAND"]));
        assert!(report.adopted.is_empty(), "{:?}", report.adopted);
        assert_eq!(report.index, accounts(&["plexi:user:OPENAI_API_KEY"]));
    }

    #[test]
    fn reconcile_is_noop_when_index_matches_keychain() {
        let scanned = accounts(&["plexi:user:OPENAI_API_KEY"]);

        let report = reconcile(&scanned, &scanned);

        assert!(report.is_noop(), "{report:?}");
        assert_eq!(report.index, scanned);
    }

    #[test]
    fn reconcile_never_adopts_non_namespaced_legacy_accounts() {
        // Pre-#322 accounts still live under the same keychain service.
        let scanned = accounts(&["plexi-run//Users/me/project/TEST_KEY", "plexi:user:AGE"]);

        let report = reconcile(&scanned, &[]);

        assert_eq!(
            report.ignored,
            accounts(&["plexi-run//Users/me/project/TEST_KEY"])
        );
        assert_eq!(report.index, accounts(&["plexi:user:AGE"]));
    }
}
