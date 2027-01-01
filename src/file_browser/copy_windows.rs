//! Windows stand-in for the Explorer's copy chain. `copy.rs` is built on Unix
//! folder descriptors and macOS clones; until there is a handle-relative
//! Windows version, every copy is refused rather than done less safely.

use super::PasteStepError;
use std::path::Path;

#[derive(Clone, Copy)]
pub(super) struct ByteCopy;

impl ByteCopy {
    pub(super) const PRODUCTION: Self = Self;
}

/// No copy finishes on Windows, so no value of this type exists.
#[derive(Debug)]
pub(super) enum Copied {}

impl Copied {
    pub(super) fn remove_copy(&self) -> Result<(), String> {
        match *self {}
    }

    pub(super) fn remove_original(&self) -> Result<(), String> {
        match *self {}
    }
}

pub(super) fn copy_to_new_path(
    _bytes: ByteCopy,
    source: &Path,
    _target: &Path,
) -> Result<Copied, PasteStepError> {
    log::warn!("file_browser: copy refused on Windows: {}", source.display());
    Err(PasteStepError::Failed(
        "Copying files is not supported on Windows yet".to_string(),
    ))
}
