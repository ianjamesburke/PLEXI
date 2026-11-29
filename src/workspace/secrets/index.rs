//! `secrets-index.json`: an accounts-only cache of the keychain.
//!
//! Full account strings (`plexi:<scope>:<friendly>`) are the single natural
//! primary key — the workspace id is embedded in the account name.
//!
//! The ambient index path is compiled out under test, so a test binary
//! can only exercise this layer against an explicit fixture path.

use super::store::SecretError;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[cfg(not(test))]
pub(super) fn index_path() -> std::path::PathBuf {
    crate::config::config_dir().join("secrets-index.json")
}

#[cfg(not(test))]
pub(super) fn index_read() -> Vec<String> {
    read_index_file(&index_path())
}

fn read_index_file(path: &Path) -> Vec<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            log::error!("workspace_secrets: failed to read index {path:?}: {e}");
            return Vec::new();
        }
    };
    match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(v) => v,
        Err(e) => {
            log::error!("workspace_secrets: failed to parse index {path:?}: {e}");
            Vec::new()
        }
    }
}

#[cfg(not(test))]
pub(super) fn index_write(entries: &[String]) -> Result<(), SecretError> {
    super::reconcile::write_index_file(&index_path(), entries)
}

/// Make the index exactly the namespaced accounts of one backend scan.
#[cfg(not(test))]
pub(super) fn index_rebuild(scanned: &[String]) -> Result<(), SecretError> {
    rebuild_index_file(&index_path(), scanned)
}

fn rebuild_index_file(path: &Path, scanned: &[String]) -> Result<(), SecretError> {
    let entries = super::reconcile::indexable(scanned);
    if entries != read_index_file(path) || index_mode_needs_repair(path)? {
        super::reconcile::write_index_file(path, &entries)?;
        log::info!(
            "workspace_secrets: rebuilt the index from a scan, {} account(s)",
            entries.len()
        );
    }
    Ok(())
}

fn index_mode_needs_repair(path: &Path) -> Result<bool, SecretError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.permissions().mode() & 0o7777 != 0o600),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SecretError::Backend(format!(
            "inspect secrets index permissions for {}: {error}",
            path.display()
        ))),
    }
}

/// Index maintenance that rides along with a Keychain write. The value is
/// already stored at this point, so an index failure is logged rather than
/// propagated — the index is a cache, and failing the write would tell the
/// caller their secret was not saved.
#[cfg(not(test))]
pub(super) fn index_add(account: &str) {
    let mut entries = index_read();
    if !entries.iter().any(|a| a == account) {
        entries.push(account.to_string());
        if let Err(e) = index_write(&entries) {
            log::error!("workspace_secrets: failed to index '{account}': {e}");
        }
    }
}

#[cfg(not(test))]
pub(super) fn index_remove(account: &str) {
    let mut entries = index_read();
    entries.retain(|a| a != account);
    if let Err(e) = index_write(&entries) {
        log::error!("workspace_secrets: failed to unindex '{account}': {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};

    #[test]
    fn unchanged_index_scan_repairs_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets-index.json");
        let entries = vec!["plexi:user:FIXTURE".to_string()];
        super::super::reconcile::write_index_file(&path, &entries).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

        rebuild_index_file(&path, &entries).unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_index_file(&path), entries);
    }
}
