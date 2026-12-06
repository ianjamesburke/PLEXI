//! Crash-safe replacement of an installed plugin directory (stint 1175).
//!
//! An update stages the complete new tree outside the plugins directory, marks it
//! complete, then swaps it into place. A crash at any point leaves either the
//! old complete install or the new complete install at the destination, never
//! a missing or half-copied plugin, and never a second manifest-bearing directory
//! inside the plugins directory for the registry to load. Grants bind package
//! content (`package::content_digest`), so the swap itself needs no reapproval
//! logic: new bytes are a new identity and ask again.

use std::io;
use std::path::{Path, PathBuf};

use super::package::{image_digest, ImageDigest, INSTALL_COMPLETE_MARKER};
use serde::{Deserialize, Serialize};

const RECEIPT_VERSION: u32 = 2;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InstallReceipt {
    receipt_version: u32,
    slot: String,
    image: ImageDigest,
}

/// Where staged installs live. Outside `plugins/` so the registry never scans them.
pub(crate) fn staging_root() -> PathBuf {
    crate::config::config_dir()
        .join("run")
        .join("install-staging")
}

/// Remove staging directories an interrupted install of `plugin_id` left behind.
pub(crate) fn clear_stale_staging(root: &Path, plugin_id: &str) {
    // App ids never contain '@', so one id cannot prefix another's staging.
    let prefix = format!("{plugin_id}@");
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            if let Err(error) = std::fs::remove_dir_all(entry.path()) {
                log::warn!(
                    "plugin::install: could not remove stale staging {}: {error}",
                    entry.path().display()
                );
            } else {
                log::info!(
                    "plugin::install: removed stale staging {} from an interrupted install",
                    entry.path().display()
                );
            }
        }
    }
}

/// A new, unique staging directory path for `plugin_id` under `root`.
pub(crate) fn new_staging_dir(root: &Path, plugin_id: &str) -> PathBuf {
    root.join(format!("{plugin_id}@{}", uuid::Uuid::new_v4().simple()))
}

/// Mark a fully copied staging tree complete. Written last, before the swap.
pub(crate) fn mark_complete(
    staging: &Path,
    slot: &str,
    expected: Option<&ImageDigest>,
) -> io::Result<()> {
    let (image, manifest) = image_digest(staging)?;
    if let Some(expected) = expected {
        if *expected != image {
            log::info!(
                "plugin::install: source for {slot} changed during install (validated {}, staged {})",
                &expected.sha256[..12],
                &image.sha256[..12],
            );
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the source changed while installing, run it again",
            ));
        }
    }
    if manifest.plugin.id != slot {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged manifest id '{}' does not match install slot '{slot}'",
                manifest.plugin.id
            ),
        ));
    }
    let data = receipt_text(slot, image)?;
    let path = staging.join(INSTALL_COMPLETE_MARKER);
    std::fs::write(&path, data)?;
    log::info!(
        "plugin::install: recorded staged digest for {slot} at {}",
        path.display()
    );
    Ok(())
}

fn receipt_text(slot: &str, image: ImageDigest) -> io::Result<String> {
    toml::to_string(&InstallReceipt {
        receipt_version: RECEIPT_VERSION,
        slot: slot.into(),
        image,
    })
    .map_err(io::Error::other)
}

/// Commit a receipt for an in-place resource overlay after it finishes copying.
pub(crate) fn write_overlay_receipt(dir: &Path, slot: &str, image: ImageDigest) -> io::Result<()> {
    use std::io::Write;

    let data = receipt_text(slot, image)?;
    let path = dir.join(INSTALL_COMPLETE_MARKER);
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(data.as_bytes())?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(&path)
        .map_err(|error| error.error)?;
    log::info!(
        "distribution: recorded resource digest for {slot} at {}",
        path.display()
    );
    Ok(())
}

// A2 will use the reader when resolving install provenance.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReceiptStatus {
    Missing,
    Legacy,
    Verified,
    Changed,
}

#[cfg(test)]
pub(crate) fn receipt_status(
    dir: &Path,
    slot: &str,
    image: &ImageDigest,
) -> io::Result<ReceiptStatus> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
    use cap_std::fs::{Dir, OpenOptions};
    use std::io::Read;

    const MAX_RECEIPT_BYTES: u64 = 4096;
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let dir = Dir::open_ambient_dir(dir, cap_std::ambient_authority())?;
    let file = match dir.open_with(
        INSTALL_COMPLETE_MARKER,
        OpenOptions::new()
            .read(true)
            .follow(FollowSymlinks::No)
            .nonblock(true),
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ReceiptStatus::Missing),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("install receipt is not a regular file"));
    }
    let mut data = String::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_string(&mut data)?;
    if data == "complete\n" {
        return Ok(ReceiptStatus::Legacy);
    }
    if data.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(invalid("install receipt is too large"));
    }
    let receipt: InstallReceipt =
        toml::from_str(&data).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if receipt.receipt_version != RECEIPT_VERSION
        || receipt.image.projection_version != super::package::PROJECTION_VERSION
        || receipt.image.sha256.len() != 64
        || !receipt
            .image
            .sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || receipt.slot != slot
    {
        return Err(invalid(
            "install receipt has an invalid version, digest or slot",
        ));
    }
    if &receipt.image == image {
        Ok(ReceiptStatus::Verified)
    } else {
        log::info!(
            "plugin::install: image for {slot} changed since install (staged {}, current {})",
            &receipt.image.sha256[..12],
            &image.sha256[..12],
        );
        Ok(ReceiptStatus::Changed)
    }
}

/// Make `staging` the content of `dest`. With an existing `dest` on macOS this
/// is one atomic exchange (`renamex_np(RENAME_SWAP)`); the displaced old tree
/// is then removed. Elsewhere, and when `dest` is absent, it is a rename.
pub(crate) fn replace_dir(staging: &Path, dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !dest.exists() {
        return std::fs::rename(staging, dest);
    }
    swap_in_place(staging, dest)?;
    // `staging` now holds the previous install.
    if let Err(error) = std::fs::remove_dir_all(staging) {
        log::warn!(
            "plugin::install: could not remove replaced install {}: {error}",
            staging.display()
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn swap_in_place(staging: &Path, dest: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let to_c = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
    };
    let (from, to) = (to_c(staging)?, to_c(dest)?);
    // SAFETY: both pointers are valid NUL-terminated strings for the call.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn swap_in_place(staging: &Path, dest: &Path) -> io::Result<()> {
    // No atomic directory exchange here: park the old tree, move the new one in,
    // and put the old one back if that fails. A crash between the two renames
    // leaves `dest` absent, which launches nothing and is repaired by
    // reinstalling; it never leaves a partial tree.
    let parked = staging.with_extension("previous");
    std::fs::rename(dest, &parked)?;
    if let Err(error) = std::fs::rename(staging, dest) {
        let _ = std::fs::rename(&parked, dest);
        return Err(error);
    }
    std::fs::rename(&parked, staging)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "schema_version = 2\n[launch]\n[plugin]\nid = 'x'\nname = 'X'\nversion = '1.0.0'\ndescription = 'A test app'\n[plugin.capabilities]\ncapabilities = []\n[runtime]\nkind = 'python'\nentry = 'main.py'\n[[contributes.views]]\nid = 'x.main'\ndefault = true\n";

    fn tree(root: &Path, files: &[(&str, &str)]) {
        for (name, body) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
    }

    fn status(dir: &Path) -> ReceiptStatus {
        receipt_status(dir, "x", &image_digest(dir).unwrap().0).unwrap()
    }

    #[test]
    fn replacing_swaps_content_atomically_and_removes_the_old_tree() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("apps/x");
        let staging = new_staging_dir(&root.path().join("staging"), "x");
        tree(&dest, &[("main.py", "old"), ("only-old.txt", "gone")]);
        tree(&staging, &[("manifest.toml", MANIFEST), ("main.py", "new")]);
        mark_complete(&staging, "x", None).unwrap();
        replace_dir(&staging, &dest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("main.py")).unwrap(),
            "new"
        );
        assert!(
            !dest.join("only-old.txt").exists(),
            "no file from the old install may survive"
        );
        assert!(dest.join(INSTALL_COMPLETE_MARKER).is_file());
        assert!(!staging.exists(), "the displaced tree is removed");
    }

    #[test]
    fn first_install_has_no_previous_tree() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("apps/x");
        let staging = new_staging_dir(&root.path().join("staging"), "x");
        tree(&staging, &[("manifest.toml", MANIFEST), ("main.py", "new")]);
        mark_complete(&staging, "x", None).unwrap();
        replace_dir(&staging, &dest).unwrap();
        assert!(dest.join(INSTALL_COMPLETE_MARKER).is_file());
    }

    #[test]
    fn receipt_distinguishes_first_install_edit_legacy_and_missing() {
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("plugins/x");
        let staging = root.path().join("stage");
        tree(&staging, &[("manifest.toml", MANIFEST), ("main.py", "new")]);
        assert_eq!(status(&staging), ReceiptStatus::Missing);
        mark_complete(&staging, "x", None).unwrap();
        replace_dir(&staging, &dest).unwrap();
        assert_eq!(status(&dest), ReceiptStatus::Verified);
        let marker = dest.join(INSTALL_COMPLETE_MARKER);
        let bytes = fs::read(&marker).unwrap();
        fs::write(dest.join("main.py"), "edited").unwrap();
        fs::write(dest.join("installed_version.txt"), "1.0.0").unwrap();
        assert_eq!(status(&dest), ReceiptStatus::Changed);
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        assert_eq!(fs::read_to_string(dest.join("main.py")).unwrap(), "edited");
        assert_eq!(
            fs::read_to_string(dest.join("installed_version.txt")).unwrap(),
            "1.0.0"
        );
        fs::write(&marker, b"complete\n").unwrap();
        assert_eq!(status(&dest), ReceiptStatus::Legacy);
        assert_eq!(fs::read(&marker).unwrap(), b"complete\n");
        fs::remove_file(&marker).unwrap();
        assert_eq!(status(&dest), ReceiptStatus::Missing);
        assert!(!marker.exists());
    }

    #[test]
    fn stale_staging_of_one_plugin_is_cleared_and_others_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let staging_root = root.path().join("staging");
        let mine = new_staging_dir(&staging_root, "x");
        let other = new_staging_dir(&staging_root, "x-y");
        tree(&mine, &[("main.py", "half")]);
        tree(&other, &[("main.py", "half")]);
        clear_stale_staging(&staging_root, "x");
        assert!(!mine.exists());
        assert!(
            other.exists(),
            "prefix match must not eat another plugin's staging"
        );
    }
}
