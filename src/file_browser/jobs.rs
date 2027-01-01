//! Paste, cut and duplicate as one job on the Explorer's operation worker
//! (stint 1935). The job owns everything that touches the disk; the view
//! starts it, shows it running, and applies its outcome when host logic
//! drains the worker. Every write keeps the no-overwrite rules of stints
//! 1496 and 1506: exclusive creates, the next free name when one is taken,
//! and a failed copy removes only what it created.

use super::copy::{self, ByteCopy};
use super::{
    rename_no_replace, FileBrowserView, FileOperation, PasteStepError, PASTE_NAME_ATTEMPTS,
};
#[cfg(target_os = "macos")]
use objc2_foundation::NSString;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JobKind {
    /// Paste after Copy.
    Copy,
    /// Paste after Cut: a move.
    Cut,
    Duplicate,
}

impl JobKind {
    /// The name `plexi pane state` reports.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Cut => "cut",
            Self::Duplicate => "duplicate",
        }
    }

    /// What the status bar says while it runs.
    pub(super) fn running(self) -> &'static str {
        match self {
            Self::Copy => "Pasting",
            Self::Cut => "Moving",
            Self::Duplicate => "Duplicating",
        }
    }

    /// What the status bar says once it succeeded.
    pub(super) fn finished(self) -> &'static str {
        match self {
            Self::Copy => "Pasted",
            Self::Cut => "Moved",
            Self::Duplicate => "Duplicated",
        }
    }
}

pub(super) struct FileJob {
    pub(super) kind: JobKind,
    pub(super) sources: Vec<PathBuf>,
    /// The folder the job started in: a paste lands here.
    pub(super) folder: PathBuf,
    /// The no-replace rename a cut tries first; tests substitute an EXDEV.
    pub(super) rename: fn(&Path, &Path) -> std::io::Result<()>,
    /// Checks a cross-volume copy before its original is removed.
    pub(super) verify: fn(&Path, &Path) -> Result<(), String>,
    /// In tests: how a file's bytes are copied, to fail it part way.
    #[cfg(test)]
    pub(super) bytes: ByteCopy,
    /// Holds the job until the test opens it.
    #[cfg(test)]
    pub(super) gate: Option<std::sync::mpsc::Receiver<()>>,
}

pub(super) struct JobOutcome {
    pub(super) kind: JobKind,
    pub(super) folder: PathBuf,
    pub(super) sources: Vec<PathBuf>,
    /// What the job made, in source order.
    pub(super) created: Vec<PathBuf>,
    /// Cut sources not to paste again: moved, or copied by a move whose
    /// original could not be removed.
    pub(super) done_sources: Vec<PathBuf>,
    /// Why the job stopped early; the items before it stay done.
    pub(super) failure: Option<String>,
    #[cfg(test)]
    pub(super) ran_on: std::thread::ThreadId,
}

impl FileJob {
    pub(super) fn paste(operation: FileOperation, sources: Vec<PathBuf>, folder: PathBuf) -> Self {
        let kind = match operation {
            FileOperation::Copy => JobKind::Copy,
            FileOperation::Cut => JobKind::Cut,
        };
        Self::new(kind, sources, folder)
    }

    pub(super) fn duplicate(sources: Vec<PathBuf>, folder: PathBuf) -> Self {
        Self::new(JobKind::Duplicate, sources, folder)
    }

    fn new(kind: JobKind, sources: Vec<PathBuf>, folder: PathBuf) -> Self {
        Self {
            kind,
            sources,
            folder,
            rename: rename_no_replace,
            verify: Self::verify_copy,
            #[cfg(test)]
            bytes: ByteCopy::PRODUCTION,
            #[cfg(test)]
            gate: None,
        }
    }

    /// The operation worker's entry point.
    pub(super) fn work(job: FileJob) -> Result<JobOutcome, String> {
        Ok(job.run(&mut |_| {}))
    }

    /// Run the job on the calling thread. `target_chosen` is called after
    /// each free name is chosen and before anything is written there, so a
    /// test can race another writer into it (stint 1496).
    pub(super) fn run(self, target_chosen: &mut dyn FnMut(&Path)) -> JobOutcome {
        #[cfg(test)]
        if let Some(gate) = &self.gate {
            // A dropped sender opens the gate too.
            let _ = gate.recv();
        }
        let mut outcome = JobOutcome {
            kind: self.kind,
            folder: self.folder.clone(),
            sources: self.sources.clone(),
            created: Vec::new(),
            done_sources: Vec::new(),
            failure: None,
            #[cfg(test)]
            ran_on: std::thread::current().id(),
        };
        outcome.failure = self.run_items(&mut outcome, target_chosen).err();
        log::info!(
            "file_browser: {:?} finished items={} done={} folder='{}' outcome={}",
            self.kind,
            self.sources.len(),
            outcome.created.len(),
            self.folder.display(),
            outcome.failure.as_deref().unwrap_or("ok")
        );
        outcome
    }

    fn run_items(
        &self,
        outcome: &mut JobOutcome,
        target_chosen: &mut dyn FnMut(&Path),
    ) -> Result<(), String> {
        if self.kind != JobKind::Duplicate {
            for source in &self.sources {
                FileBrowserView::ensure_not_pasting_into_itself(source, &self.folder)?;
            }
        }
        for source in &self.sources {
            let Some(file_name) = source.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // A paste lands in the folder; a duplicate beside its source.
            let parent = match self.kind {
                JobKind::Duplicate => match source.parent() {
                    Some(parent) => parent,
                    None => continue,
                },
                JobKind::Copy | JobKind::Cut => self.folder.as_path(),
            };
            let (stem, ext) = FileBrowserView::name_parts(source, file_name);
            // Every write below is exclusive: if another writer takes the
            // chosen name first, nothing is replaced and the next free name
            // is tried (stint 1496).
            let mut attempts = 0;
            let (target, result) = loop {
                let target = match self.kind {
                    JobKind::Duplicate => FileBrowserView::duplicate_child_path(parent, stem, ext),
                    JobKind::Copy | JobKind::Cut => {
                        FileBrowserView::unique_child_path(parent, stem, ext)
                    }
                };
                target_chosen(&target);
                let result = match self.kind {
                    JobKind::Copy | JobKind::Duplicate => {
                        copy::copy_to_new_path(self.bytes(), source, &target).map(drop)
                    }
                    JobKind::Cut => self.move_to(source, &target),
                };
                attempts += 1;
                match result {
                    Err(PasteStepError::NameTaken) if attempts < PASTE_NAME_ATTEMPTS => {
                        log::info!(
                            "file_browser: '{}' was taken before the {:?} wrote it; trying the next name",
                            target.display(),
                            self.kind
                        );
                    }
                    other => break (target, other),
                }
            };
            match result {
                Ok(()) => {
                    if self.kind == JobKind::Cut {
                        outcome.done_sources.push(source.clone());
                    }
                    outcome.created.push(target);
                }
                Err(PasteStepError::CopiedNotRemoved(message)) => {
                    outcome.done_sources.push(source.clone());
                    outcome.created.push(target);
                    return Err(message);
                }
                Err(error) => return Err(error.into_message()),
            }
        }
        Ok(())
    }

    /// How a file's bytes are copied: always the production copy outside
    /// tests.
    fn bytes(&self) -> ByteCopy {
        #[cfg(test)]
        return self.bytes;
        #[cfg(not(test))]
        ByteCopy::PRODUCTION
    }

    /// Move `source` to the free name `target`: a no-replace rename, or on
    /// another volume a copy, a verify, then removing the original.
    fn move_to(&self, source: &Path, target: &Path) -> Result<(), PasteStepError> {
        match (self.rename)(source, target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(PasteStepError::NameTaken)
            }
            Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                self.move_across_volumes(source, target)
            }
            Err(err) => Err(PasteStepError::Failed(format!(
                "Unable to move '{}' to '{}': {err}",
                source.display(),
                target.display()
            ))),
        }
    }

    /// A rename cannot cross volumes (EXDEV). Copy with the paste's own
    /// exclusive copy, check the copy against the original, and only then
    /// remove the original. A copy that does not match is removed and the
    /// original is left as it was.
    fn move_across_volumes(&self, source: &Path, target: &Path) -> Result<(), PasteStepError> {
        log::info!(
            "file_browser: '{}' and '{}' are on different volumes; copying, verifying, then removing the original",
            source.display(),
            target.display()
        );
        let copied = copy::copy_to_new_path(self.bytes(), source, target)?;
        if let Err(why) = (self.verify)(source, target) {
            let removed = copied.remove_copy();
            log::warn!(
                "file_browser: copy '{}' of '{}' failed verification ({why}); removing it: {removed:?}",
                target.display(),
                source.display()
            );
            let what_happened = match removed {
                Ok(()) => "Removed the copy".to_string(),
                Err(err) => format!("The copy could not be removed: {err}"),
            };
            return Err(PasteStepError::Failed(format!(
                "Unable to move '{}' to '{}': the copy did not match the original ({why}). {what_happened}; the original is untouched.",
                source.display(),
                target.display()
            )));
        }
        // Only what was copied, and only while the original's name still
        // holds the item copied (stint 1510).
        copied.remove_original().map_err(|err| {
            log::error!(
                "file_browser: verified copy '{}' made, but removing the original '{}' failed: {err}",
                target.display(),
                source.display()
            );
            PasteStepError::CopiedNotRemoved(format!(
                "Copied '{}' to '{}' and verified the copy, but could not remove the original: {err}. The copy is complete; remove what is left of the original yourself.",
                source.display(),
                target.display()
            ))
        })?;
        log::info!(
            "file_browser: moved '{}' to '{}' across volumes",
            source.display(),
            target.display()
        );
        Ok(())
    }

    /// Whether `target` is a faithful copy of `source`, never following a
    /// link: a link points at the same path, a file has the same size, and
    /// a folder holds the same names, each verified in turn.
    pub(super) fn verify_copy(source: &Path, target: &Path) -> Result<(), String> {
        let metadata = |path: &Path| {
            fs::symlink_metadata(path)
                .map_err(|err| format!("cannot read '{}': {err}", path.display()))
        };
        let (original, copy) = (metadata(source)?.file_type(), metadata(target)?);
        if original.is_symlink() {
            let link = |path: &Path| {
                fs::read_link(path)
                    .map_err(|err| format!("cannot read link '{}': {err}", path.display()))
            };
            if !copy.file_type().is_symlink() || link(source)? != link(target)? {
                return Err(format!(
                    "'{}' is not the same link as '{}'",
                    target.display(),
                    source.display()
                ));
            }
        } else if original.is_dir() {
            if !copy.is_dir() {
                return Err(format!("'{}' is not a folder", target.display()));
            }
            let names = |path: &Path| -> Result<BTreeSet<OsString>, String> {
                fs::read_dir(path)
                    .and_then(|entries| {
                        entries
                            .map(|entry| entry.map(|entry| entry.file_name()))
                            .collect()
                    })
                    .map_err(|err| format!("cannot read folder '{}': {err}", path.display()))
            };
            let (wanted, found) = (names(source)?, names(target)?);
            for (name, copied) in Self::pair_names(source, &wanted, &found)? {
                Self::verify_copy(&source.join(name), &target.join(copied))?;
            }
        } else {
            let size = metadata(source)?.len();
            if !copy.is_file() || copy.len() != size {
                return Err(format!(
                    "'{}' is {size} bytes; the copy '{}' is {} bytes",
                    source.display(),
                    target.display(),
                    copy.len()
                ));
            }
        }
        Ok(())
    }

    /// Pair each name in the folder `source` (`wanted`) with its copy's name
    /// (`found`): the same bytes, or else the same name in another Unicode
    /// normalization form, as exFAT and FAT32 hand back a precomposed name
    /// decomposed (measured, stint 1510). The pairing is one to one, so two
    /// source names that differ only by normalization are never merged.
    pub(super) fn pair_names<'a>(
        source: &Path,
        wanted: &'a BTreeSet<OsString>,
        found: &'a BTreeSet<OsString>,
    ) -> Result<Vec<(&'a OsString, &'a OsString)>, String> {
        if wanted.len() != found.len() {
            let twins = by_normalization(wanted.iter())
                .into_values()
                .find(|names| names.len() > 1)
                .map(|names| {
                    format!(
                        "; '{}' and '{}' differ only by Unicode normalization, which the copy's volume does not keep apart",
                        names[0].to_string_lossy(),
                        names[1].to_string_lossy()
                    )
                })
                .unwrap_or_default();
            return Err(format!(
                "folder '{}' has {} entries; the copy has {}{twins}",
                source.display(),
                wanted.len(),
                found.len()
            ));
        }
        let different = || {
            format!(
                "folder '{}' and its copy hold different names",
                source.display()
            )
        };
        let mut pairs: Vec<_> = wanted
            .intersection(found)
            .map(|name| (name, name))
            .collect();
        let mut copies = by_normalization(found.difference(wanted));
        for (key, names) in by_normalization(wanted.difference(found)) {
            match (names.as_slice(), copies.remove(&key).as_deref()) {
                ([name], Some([copied])) => pairs.push((*name, *copied)),
                _ => return Err(different()),
            }
        }
        if !copies.is_empty() {
            return Err(different());
        }
        Ok(pairs)
    }
}

/// `names` grouped by their Unicode normalization form C.
fn by_normalization<'a>(
    names: impl Iterator<Item = &'a OsString>,
) -> BTreeMap<OsString, Vec<&'a OsString>> {
    let mut groups: BTreeMap<OsString, Vec<&'a OsString>> = BTreeMap::new();
    for name in names {
        groups.entry(normalized(name)).or_default().push(name);
    }
    groups
}

/// `name` in Unicode normalization form C, by Foundation, which the Mac's
/// volumes normalize with; a name that is not UTF-8 is left as it is.
#[cfg(target_os = "macos")]
fn normalized(name: &OsStr) -> OsString {
    match name.to_str() {
        Some(text) => objc2::rc::autoreleasepool(|_| {
            NSString::from_str(text)
                .precomposedStringWithCanonicalMapping()
                .to_string()
        })
        .into(),
        None => name.to_os_string(),
    }
}

/// Other systems' volumes keep a name as it was written.
#[cfg(not(target_os = "macos"))]
fn normalized(name: &OsStr) -> OsString {
    name.to_os_string()
}
