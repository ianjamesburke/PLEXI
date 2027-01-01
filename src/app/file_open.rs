//! `file.open`: open one file or directory in the Plexi surface that handles it.
//!
//! One operation serves `plexi file open` and its shorthand `plexi open`; the
//! Explorer's file activation shares its classification. Every open runs one
//! pipeline, in order: resolve, authorize, classify, deliver.
//!
//! - [`resolve_open_target`] resolves the caller's literal path once, against
//!   the caller's working directory, to the canonical target. That canonical
//!   path is the only one authorized, classified and delivered.
//! - Authorization checks the canonical target against the calling pane's
//!   context authority (`pane_may_access_context_root`) before anything reads
//!   it or launches a handler.
//! - [`classify_open_target`] refuses anything that is not a regular file or a
//!   directory, then picks the handler. Directories open in Explorer. Files
//!   follow the cascade: the user's `[file_handlers]` override, the handler a
//!   plugin manifest declares for the extension (`file_types`), a built-in
//!   media player, then the built-in text editor for a known text extension or
//!   for content that reads as UTF-8 text, and last the macOS default app.
//!   Before any target goes to the OS, a file whose type conforms to a
//!   launch type (executable, script, application, installer) is refused.
//!   Classification never executes the file and reads at most
//!   [`CONTENT_SAMPLE_BYTES`].
//! - Delivery gives the handler a fresh pane carrying the target, and the
//!   receipt reports only what was actually delivered.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use super::file_handlers::FileHandler;
use super::PlexiApp;
use plexi_host_model::model::PaneId;
use plexi_protocol::{ArtifactOpenMode, OpenPlacement};

/// The operation id both CLI spellings and every in-host entry point share.
pub(crate) const OPERATION_ID: &str = "file.open";

/// Bytes read to decide whether a file without a known extension is text.
pub(crate) const CONTENT_SAMPLE_BYTES: usize = 8 * 1024;

const TEXT_EDITOR: &str = "text-editor";
const EXPLORER: &str = "file_browser";

/// The surface that receives an opened target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenHandler {
    /// Explorer rooted at the directory.
    Explorer,
    /// The built-in text editor.
    TextEditor,
    /// A view launched with the path as its only argument: a built-in media
    /// player or a plugin that claims the file type.
    View(String),
    /// The OS default opener: an explicit `os` association, or the last
    /// step of the cascade. Never a launch type ([`refuse_launch_type`]).
    System,
}

impl OpenHandler {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Explorer => EXPLORER,
            Self::TextEditor => TEXT_EDITOR,
            Self::View(id) => id,
            Self::System => "os",
        }
    }
}

/// Why a handler was chosen. Reported in the receipt as `matched_by`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatchedBy {
    Directory,
    UserOverride,
    Manifest,
    Media,
    Extension,
    Content,
    /// No Plexi handler claims the file, so the OS default app opens it.
    OsDefault,
    /// A missing file opened as a new document at the caller's request.
    Created,
}

impl MatchedBy {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::UserOverride => "user_override",
            Self::Manifest => "manifest",
            Self::Media => "media",
            Self::Extension => "extension",
            Self::Content => "content",
            Self::OsDefault => "os_default",
            Self::Created => "created",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Classified {
    pub(crate) handler: OpenHandler,
    pub(crate) matched_by: MatchedBy,
}

/// The associations that apply to one target in the caller's context.
#[derive(Debug, Clone, Default)]
pub(crate) struct OpenAssociations {
    /// The raw `[file_handlers]` spec for the target's extension.
    pub(crate) user_override: Option<String>,
    /// The plugin a manifest `file_types` entry declares for the extension.
    pub(crate) manifest_handler: Option<String>,
}

/// A typed refusal. `code` is the stable `error_code` in the reply.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum FileOpenError {
    #[error("no path given")]
    EmptyPath,
    #[error(
        "cannot resolve relative path {path:?}: the caller's working directory is unavailable"
    )]
    CwdUnavailable { path: String },
    #[error("{} does not exist", path.display())]
    NotFound {
        path: PathBuf,
        /// `file.open` with `create` would open it as a new document.
        can_create: bool,
    },
    #[error("{} names a directory, and create opens files only", path.display())]
    NotAFilePath { path: PathBuf },
    #[error("{} is a symbolic link to a missing target", path.display())]
    DanglingLink { path: PathBuf },
    #[error("cannot read {}: {reason}", path.display())]
    Unreadable { path: PathBuf, reason: String },
    #[error("{} is a {kind} ({type_id}); plexi open never hands a file that launches or runs something to the OS", path.display())]
    LaunchTypeRefused {
        path: PathBuf,
        /// The launch type it conforms to, e.g. `public.script`.
        kind: &'static str,
        /// Its own UTType identifier.
        type_id: String,
    },
    #[error("{} is not a regular file or directory; it is never opened or read", path.display())]
    SpecialFile { path: PathBuf },
    #[error("{} has no Plexi pane: {reason}", path.display())]
    NotPaneHandled { path: PathBuf, reason: String },
    #[error("{} {denial} (root {})", path.display(), root.display())]
    OutsideAuthority {
        path: PathBuf,
        root: PathBuf,
        denial: super::ScopeDenial,
    },
    #[error("{} cannot be passed to {handler}: the path is not valid UTF-8", path.display())]
    UnrepresentablePath { path: PathBuf, handler: String },
    #[error("{handler} could not load {}: {reason}", path.display())]
    LoadFailed {
        path: PathBuf,
        handler: String,
        reason: String,
        /// A live editor that holds the failed load, when one is reported.
        pane: Option<PaneId>,
    },
    #[error("the OS opener failed: {reason}")]
    ExternalOpenFailed { reason: String },
    #[error("the caller could not be identified: {reason}")]
    CallerUnidentified { reason: String },
    #[error("handler {handler:?} is unavailable: {reason}")]
    HandlerUnavailable { handler: String, reason: String },
    #[error("no anchor pane: a caller outside every Plexi pane must pass --from <pane>")]
    NoAnchor,
    #[error("anchor pane {pane} does not exist")]
    AnchorNotFound { pane: u64 },
    #[error("anchor pane {pane} is in another context than the calling pane")]
    AnchorOutsideContext { pane: u64 },
    #[error("{} is already open in pane {existing_pane_id}; a second editor would be a second writable copy", path.display())]
    PlacementConflict {
        path: PathBuf,
        existing_pane_id: PaneId,
    },
}

impl FileOpenError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::EmptyPath => "invalid_path",
            Self::CwdUnavailable { .. } => "cwd_unavailable",
            Self::NotFound { .. } => "not_found",
            Self::NotAFilePath { .. } => "invalid_path",
            Self::DanglingLink { .. } => "dangling_link",
            Self::Unreadable { .. } => "unreadable",
            Self::LaunchTypeRefused { .. } => "launch_type_refused",
            Self::SpecialFile { .. } => "special_file",
            Self::NotPaneHandled { .. } => "not_pane_handled",
            Self::OutsideAuthority { .. } => "outside_authority",
            Self::UnrepresentablePath { .. } => "unrepresentable_path",
            Self::LoadFailed { .. } => "load_failed",
            Self::ExternalOpenFailed { .. } => "external_open_failed",
            Self::CallerUnidentified { .. } => "caller_unidentified",
            Self::HandlerUnavailable { .. } => "handler_unavailable",
            Self::NoAnchor => "no_anchor",
            Self::AnchorNotFound { .. } => "anchor_not_found",
            Self::AnchorOutsideContext { .. } => "anchor_outside_context",
            Self::PlacementConflict { .. } => "placement_conflict",
        }
    }

    fn reply(&self) -> serde_json::Value {
        let mut reply = serde_json::json!({
            "error": self.to_string(),
            "error_code": self.code(),
        });
        match self {
            Self::PlacementConflict {
                existing_pane_id, ..
            }
            | Self::LoadFailed {
                pane: Some(existing_pane_id),
                ..
            } => reply["pane_id"] = serde_json::json!(existing_pane_id),
            Self::NotFound {
                can_create: true, ..
            } => reply["can_create"] = serde_json::json!(true),
            _ => {}
        }
        reply
    }
}

/// What the caller's literal path names on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Located {
    /// The canonical path of something that exists.
    Existing(PathBuf),
    Missing(MissingTarget),
}

/// A path that does not exist. Authority is checked on `path` before the
/// caller learns anything about the disk, so an out-of-scope open answers
/// `outside_authority` whether or not the file is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingTarget {
    /// The deepest existing ancestor, canonical, plus the missing components.
    pub(crate) path: PathBuf,
    /// The directory that would hold the file exists.
    parent_is_dir: bool,
    /// The caller wrote the path with a trailing separator: it names a
    /// directory, never a file.
    dir_shaped: bool,
}

impl MissingTarget {
    /// The refusal for this path as it is, without creating it.
    pub(crate) fn not_found(&self) -> FileOpenError {
        FileOpenError::NotFound {
            path: self.path.clone(),
            can_create: self.parent_is_dir && !self.dir_shaped,
        }
    }

    /// The path to open as a new document, or why it cannot be one. Nothing
    /// is written.
    pub(crate) fn creatable(&self) -> Result<&Path, FileOpenError> {
        if self.dir_shaped {
            return Err(FileOpenError::NotAFilePath {
                path: self.path.clone(),
            });
        }
        if !self.parent_is_dir {
            return Err(FileOpenError::NotFound {
                path: self.path.parent().unwrap_or(&self.path).to_path_buf(),
                can_create: false,
            });
        }
        Ok(&self.path)
    }
}

/// Resolve the caller's literal `path` once, against `cwd`. Existing paths
/// come back canonical; a missing one comes back as [`Located::Missing`] for
/// the host to authorize before it answers. A link to a missing target is an
/// error here, before any handler is chosen.
pub(crate) fn locate_open_target(path: &str, cwd: Option<&Path>) -> Result<Located, FileOpenError> {
    if path.is_empty() {
        return Err(FileOpenError::EmptyPath);
    }
    let literal = Path::new(path);
    let joined = if literal.is_absolute() {
        literal.to_path_buf()
    } else {
        cwd.ok_or_else(|| FileOpenError::CwdUnavailable {
            path: path.to_string(),
        })?
        .join(literal)
    };
    match std::fs::symlink_metadata(&joined) {
        Ok(meta) if meta.file_type().is_symlink() && std::fs::metadata(&joined).is_err() => {
            return Err(FileOpenError::DanglingLink { path: joined });
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Located::Missing(missing_target(
                &joined,
                path.ends_with(std::path::MAIN_SEPARATOR),
            )));
        }
        Err(error) => {
            return Err(FileOpenError::Unreadable {
                path: joined,
                reason: error.to_string(),
            })
        }
    }
    std::fs::canonicalize(&joined)
        .map(Located::Existing)
        .map_err(|error| FileOpenError::Unreadable {
            path: joined,
            reason: error.to_string(),
        })
}

/// `joined` as far as it exists, canonical, then the rest of its components
/// with `.` and `..` folded lexically (a directory that does not exist has
/// no links to follow).
fn missing_target(joined: &Path, dir_shaped: bool) -> MissingTarget {
    let (existing, canonical) = joined
        .ancestors()
        .find_map(|ancestor| {
            std::fs::canonicalize(ancestor)
                .ok()
                .map(|canonical| (ancestor, canonical))
        })
        .unwrap_or((Path::new(""), PathBuf::new()));
    let mut path = canonical;
    let mut missing = 0usize;
    for component in joined.strip_prefix(existing).unwrap_or(joined).components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir if missing > 0 => {
                path.pop();
                missing -= 1;
            }
            Component::ParentDir => {
                path.pop();
            }
            other => {
                path.push(other);
                missing += 1;
            }
        }
    }
    let parent_is_dir = missing == 1 && path.parent().is_some_and(Path::is_dir);
    MissingTarget {
        path,
        parent_is_dir,
        dir_shaped,
    }
}

fn lowercase_extension(target: &Path) -> String {
    target
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

/// Choose the handler for `target`. See the module docs for the order.
pub(crate) fn classify_open_target(
    target: &Path,
    associations: &OpenAssociations,
) -> Result<Classified, FileOpenError> {
    let classified = |handler, matched_by| {
        Ok(Classified {
            handler,
            matched_by,
        })
    };
    #[cfg(test)]
    prepared_on::record(target);
    // Gate on the file type first, before any association can pick a
    // handler that would read it: a FIFO, device or socket is never opened.
    let meta = std::fs::metadata(target).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            FileOpenError::NotFound {
                path: target.to_path_buf(),
                can_create: false,
            }
        } else {
            FileOpenError::Unreadable {
                path: target.to_path_buf(),
                reason: error.to_string(),
            }
        }
    })?;
    if meta.is_dir() {
        return classified(OpenHandler::Explorer, MatchedBy::Directory);
    }
    if !meta.is_file() {
        return Err(FileOpenError::SpecialFile {
            path: target.to_path_buf(),
        });
    }
    if let Some(spec) = &associations.user_override {
        match FileHandler::parse(spec) {
            Ok(FileHandler::Os) => {
                refuse_launch_type(target)?;
                return classified(OpenHandler::System, MatchedBy::UserOverride);
            }
            Ok(FileHandler::View(id)) => {
                return classified(view_handler(id), MatchedBy::UserOverride)
            }
            Err(error) => log::warn!(
                "{OPERATION_ID}: [file_handlers] entry for {} ignored ({error})",
                target.display()
            ),
        }
    }
    if let Some(id) = &associations.manifest_handler {
        return classified(view_handler(id.clone()), MatchedBy::Manifest);
    }
    if let Some(id) = crate::file_browser::MediaKind::for_path(target).player_plugin_id() {
        return classified(OpenHandler::View(id.to_string()), MatchedBy::Media);
    }
    if crate::app::text_editor_view::is_text_editable_ext(&lowercase_extension(target)) {
        return classified(OpenHandler::TextEditor, MatchedBy::Extension);
    }
    match sample_is_text(target) {
        Ok(true) => classified(OpenHandler::TextEditor, MatchedBy::Content),
        Ok(false) => {
            refuse_launch_type(target)?;
            log::info!(
                "{OPERATION_ID}: {} → OS default (no Plexi handler claims it)",
                target.display()
            );
            classified(OpenHandler::System, MatchedBy::OsDefault)
        }
        Err(error) => Err(error),
    }
}

/// Source files: the OS default app for one is usually an editor, so a pane
/// that shows the text is what `open` would do.
const SOURCE_SCRIPT: &str = "public.script";

/// UTTypes the OS would launch or run rather than show, with the name a
/// refusal reports. Conformance covers every subtype (`.command`, `.jar`,
/// `.app`, an executable-bit file).
const LAUNCH_TYPES: &[(&str, &str)] = &[
    ("public.executable", "executable"),
    // `.command` and `.tool`: Terminal runs them. Listed before its parent
    // `public.script` so `--pane-only` can tell them from source files.
    ("com.apple.terminal.shell-script", "Terminal script"),
    (SOURCE_SCRIPT, "script"),
    ("com.apple.application", "application"),
    ("com.apple.installer-package-archive", "installer package"),
    ("com.apple.installer-meta-package", "installer package"),
    // A `.terminal` settings file can run a command when Terminal opens it.
    ("com.apple.terminal.settings", "Terminal settings file"),
    ("com.apple.terminal.session", "Terminal session file"),
    // An alias opens whatever it points at, an application included.
    ("com.apple.alias-file", "Finder alias"),
    // .webloc, .fileloc, .inetloc and .url open a destination Plexi never checked.
    ("public.stored-url", "location file"),
    // Opening one installs it: profiles, preference panes, screen savers, shortcuts.
    ("com.apple.mobileconfig", "configuration profile"),
    ("com.apple.systempreference.prefpane", "preference pane"),
    ("com.apple.systempreference.screen-saver", "screen saver"),
    ("com.apple.shortcut", "shortcut"),
    ("com.apple.shortcuts.workflow-file", "shortcut"),
    // Automator and AppleScript bundles that run actions; none conform to public.script.
    ("com.apple.automator-workflow", "Automator workflow"),
    ("com.apple.automator-action", "Automator action"),
    ("com.apple.applescript.script-bundle", "script"),
];

/// A guard rail against accidental or prompt-obedient launches through Plexi, not a defense against a concurrent writer swapping files (that check-then-open race is known and out of scope).
/// Refuse a target the OS default opener would launch, run or install. The
/// platform's type system decides from the item itself (extension, bundle
/// type and executable bit), never an extension list; a type it cannot read
/// is refused too. Classification runs it for the receipt; `shell_open` runs
/// it again at spawn time, the one boundary every OS handoff crosses.
pub(crate) fn refuse_launch_type(target: &Path) -> Result<(), FileOpenError> {
    let refuse = |kind, type_id: String| {
        log::info!(
            "{OPERATION_ID}: refused {} as a {kind} ({type_id}) before the OS opener",
            target.display()
        );
        Err(FileOpenError::LaunchTypeRefused {
            path: target.to_path_buf(),
            kind,
            type_id,
        })
    };
    match content_type_launch_kind(target) {
        Ok(None) => Ok(()),
        Ok(Some((_, kind, type_id))) => refuse(kind, type_id),
        Err(reason) => refuse("file of unknown type", reason),
    }
}

/// `--pane-only`: keep `classified` only when it puts `target` in a pane and
/// macOS `open` would show the target there too: not the OS default app, a
/// package, something macOS launches or runs, or HTML (macOS renders it in
/// the browser). Anything else is `not_pane_handled`.
fn require_pane(target: &Path, classified: Classified) -> Result<Classified, FileOpenError> {
    let reason = match &classified.handler {
        OpenHandler::System => {
            "no Plexi view claims it; the macOS default app opens it".to_string()
        }
        OpenHandler::Explorer => match conforms_to(target, true, PACKAGE) {
            Ok(false) => return Ok(classified),
            Ok(true) => "it is a package (an app or bundle) that macOS opens as one item".into(),
            Err(reason) => format!("its type is unreadable: {reason}"),
        },
        _ => match content_type_launch_kind(target) {
            Ok(Some((launch_id, kind, type_id))) if launch_id != SOURCE_SCRIPT => {
                format!("it is a {kind} ({type_id}) that macOS launches or runs")
            }
            Ok(_) => match HTML.iter().try_fold(false, |html, id| {
                Ok::<_, String>(html || conforms_to(target, false, id)?)
            }) {
                Ok(false) => return Ok(classified),
                Ok(true) => "it is HTML, which macOS renders in the browser".into(),
                Err(reason) => format!("its type is unreadable: {reason}"),
            },
            Err(reason) => format!("its type is unreadable: {reason}"),
        },
    };
    log::info!(
        "{OPERATION_ID}: pane-only declined {}: {reason}",
        target.display()
    );
    Err(FileOpenError::NotPaneHandled {
        path: target.to_path_buf(),
        reason,
    })
}

/// HTML and XHTML: macOS `open` renders them in the browser.
const HTML: [&str; 2] = ["public.html", "public.xhtml"];

/// A directory macOS treats as one item: `.app`, `.bundle`, `.framework`.
const PACKAGE: &str = "com.apple.package";

/// The file's UTType identifier and the launch type it conforms to (its
/// `LAUNCH_TYPES` id and name), if any.
fn content_type_launch_kind(
    target: &Path,
) -> Result<Option<(&'static str, &'static str, String)>, String> {
    with_content_type(target, false, |content_type| {
        let type_id = content_type.identifier().to_string();
        for (launch_id, kind) in LAUNCH_TYPES {
            if conforms(content_type, launch_id)? {
                return Ok(Some((*launch_id, *kind, type_id)));
            }
        }
        Ok(None)
    })
}

/// Whether the item at `target` conforms to the UTType `type_id`.
fn conforms_to(target: &Path, is_dir: bool, type_id: &str) -> Result<bool, String> {
    with_content_type(target, is_dir, |content_type| {
        conforms(content_type, type_id)
    })
}

#[cfg(target_os = "macos")]
fn conforms(
    content_type: &objc2_uniform_type_identifiers::UTType,
    type_id: &str,
) -> Result<bool, String> {
    use objc2_foundation::NSString;
    use objc2_uniform_type_identifiers::UTType;
    let Some(parent) = UTType::typeWithIdentifier(&NSString::from_str(type_id)) else {
        return Err(format!("type {type_id} is not registered"));
    };
    Ok(content_type.conformsToType(&parent))
}

/// Only macOS reports a content type, so no value of this type exists.
#[cfg(not(target_os = "macos"))]
enum NoContentType {}

#[cfg(not(target_os = "macos"))]
impl NoContentType {
    fn identifier(&self) -> String {
        match *self {}
    }
}

#[cfg(not(target_os = "macos"))]
fn conforms(content_type: &NoContentType, _type_id: &str) -> Result<bool, String> {
    match *content_type {}
}

#[cfg(not(target_os = "macos"))]
fn with_content_type<T>(
    _target: &Path,
    _is_dir: bool,
    _read: impl FnOnce(&NoContentType) -> Result<T, String>,
) -> Result<T, String> {
    Err("content types are read only on macOS".to_string())
}

/// Run `read` on the UTType the platform reports for the item at `target`.
#[cfg(target_os = "macos")]
fn with_content_type<T>(
    target: &Path,
    is_dir: bool,
    read: impl FnOnce(&objc2_uniform_type_identifiers::UTType) -> Result<T, String>,
) -> Result<T, String> {
    use objc2_foundation::{NSURLContentTypeKey, NSURL};
    use objc2_uniform_type_identifiers::UTType;
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::CString::new(target.as_os_str().as_bytes())
        .map_err(|_| "the path contains a NUL byte".to_string())?;
    objc2::rc::autoreleasepool(|_pool| {
        // SAFETY: `raw` is a NUL-terminated path that outlives the call.
        let url = unsafe {
            NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
                std::ptr::NonNull::from(raw.as_c_str()).cast(),
                is_dir,
                None,
            )
        };
        let mut value = None;
        // SAFETY: `NSURLContentTypeKey` yields a `UTType`, checked below.
        unsafe { url.getResourceValue_forKey_error(&mut value, NSURLContentTypeKey) }
            .map_err(|error| format!("content type unreadable: {error}"))?;
        let content_type = value
            .and_then(|value| value.downcast::<UTType>().ok())
            .ok_or_else(|| "no content type".to_string())?;
        read(&content_type)
    })
}

/// The argument a string-argument handler receives for `target`. A path that
/// is not valid UTF-8 has no lossless string form, so it is refused rather
/// than sent as a lossy spelling that could name a different file.
/// An open the host has resolved without touching the disk: the target,
/// the associations of the requesting pane's context and the directory a
/// launched handler starts in.
pub(crate) struct OpenRequest {
    pub(crate) target: std::path::PathBuf,
    pub(crate) associations: OpenAssociations,
    pub(crate) cwd: std::path::PathBuf,
    /// A text editor already holds the target: opening focuses it, so its
    /// body is not read.
    pub(crate) editor_open: bool,
    /// The target is a file that does not exist yet: it opens in the text
    /// editor as a new document, with nothing to classify.
    pub(crate) creating: bool,
    /// `--pane-only`: refuse with `not_pane_handled` unless a pane shows it
    /// ([`require_pane`]).
    pub(crate) pane_only: bool,
}

/// Everything opening a target reads from disk, gathered by
/// [`prepare_open`] so a caller can run it off the UI thread.
pub(crate) struct PreparedOpen {
    pub(crate) target: std::path::PathBuf,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) classified: Result<Classified, FileOpenError>,
    /// The classification without the manifest handler, for when that
    /// handler fails to launch. `None` when no manifest handler applied.
    pub(crate) fallback: Option<Result<Classified, FileOpenError>>,
    /// The text editor's read, when either classification picked it and no
    /// editor already held the target.
    pub(crate) text: Option<crate::pane_ops::create::TextEditorRead>,
}

/// Do the disk half of opening `request.target`: stat, content sample, and
/// the text editor's read. Never touches host state.
pub(crate) fn prepare_open(request: OpenRequest) -> PreparedOpen {
    prepare_open_for(request, true)
}

fn prepare_open_for(request: OpenRequest, allow_manifest_fallback: bool) -> PreparedOpen {
    let OpenRequest {
        target,
        mut associations,
        cwd,
        editor_open,
        creating,
        pane_only,
    } = request;
    let classified = if creating {
        Ok(Classified {
            handler: OpenHandler::TextEditor,
            matched_by: MatchedBy::Created,
        })
    } else if pane_only {
        classify_open_target(&target, &associations).and_then(|c| require_pane(&target, c))
    } else {
        classify_open_target(&target, &associations)
    };
    // The cascade without the manifest handler, read now so a failed
    // manifest launch needs no second trip to the disk.
    let fallback =
        if allow_manifest_fallback && !creating && associations.manifest_handler.take().is_some() {
            Some(classify_open_target(&target, &associations))
        } else {
            None
        };
    let mut prepared = PreparedOpen {
        target,
        cwd,
        classified,
        fallback,
        text: None,
    };
    if !editor_open && prepared.needs_text_read() {
        prepared = prepared.read_text();
    }
    prepared
}

impl PreparedOpen {
    fn needs_text_read(&self) -> bool {
        let edits = |result: &Result<Classified, FileOpenError>| {
            matches!(
                result,
                Ok(Classified {
                    handler: OpenHandler::TextEditor,
                    ..
                })
            )
        };
        self.text.is_none()
            && (edits(&self.classified) || self.fallback.as_ref().is_some_and(edits))
    }

    fn read_text(mut self) -> Self {
        self.text = Some(crate::pane_ops::create::TextEditorRead::read(
            &self.target,
            &self.cwd,
        ));
        self
    }
}

/// Which thread classified each open, for tests that keep disk reads off the
/// UI thread. Keyed by target so parallel tests do not see each other.
#[cfg(test)]
pub(crate) mod prepared_on {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::thread::ThreadId;

    static PREPARED: Mutex<Vec<(PathBuf, ThreadId)>> = Mutex::new(Vec::new());
    static BODY_READS: Mutex<Vec<(PathBuf, ThreadId)>> = Mutex::new(Vec::new());

    pub(crate) fn record_body_read(target: &Path) {
        BODY_READS
            .lock()
            .unwrap()
            .push((target.to_path_buf(), std::thread::current().id()));
    }

    pub(crate) fn body_reads(target: &Path) -> Vec<ThreadId> {
        BODY_READS
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == target)
            .map(|(_, thread)| *thread)
            .collect()
    }

    pub(super) fn record(target: &Path) {
        if let Ok(mut prepared) = PREPARED.lock() {
            prepared.push((target.to_path_buf(), std::thread::current().id()));
        }
    }

    /// The threads that prepared an open of `target`.
    pub(crate) fn threads(target: &Path) -> Vec<ThreadId> {
        PREPARED.lock().map_or_else(
            |_| Vec::new(),
            |prepared| {
                prepared
                    .iter()
                    .filter(|(path, _)| path == target)
                    .map(|(_, thread)| *thread)
                    .collect()
            },
        )
    }
}

pub(crate) fn handler_arg(target: &Path, handler: &str) -> Result<String, FileOpenError> {
    target
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| FileOpenError::UnrepresentablePath {
            path: target.to_path_buf(),
            handler: handler.to_string(),
        })
}

/// The active child of every tab group above `tile`, innermost first.
fn tab_actives(
    window: &crate::host::context::Window,
    tile: egui_tiles::TileId,
) -> Vec<(egui_tiles::TileId, Option<egui_tiles::TileId>)> {
    let mut actives = Vec::new();
    let mut current = tile;
    while let Some((tabs_id, _)) = window.find_ancestor_tabs(current) {
        if let Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(tabs))) =
            window.tree.tiles.get(tabs_id)
        {
            actives.push((tabs_id, tabs.active));
        }
        current = tabs_id;
    }
    actives
}

/// Show again what the tab groups above `anchor` showed before an open:
/// a recorded group gets its recorded child back; a group the open created
/// shows the anchor's side.
fn restore_tab_actives(
    window: &mut crate::host::context::Window,
    anchor: egui_tiles::TileId,
    recorded: &[(egui_tiles::TileId, Option<egui_tiles::TileId>)],
) {
    let mut current = anchor;
    while let Some((tabs_id, child)) = window.find_ancestor_tabs(current) {
        let show = recorded
            .iter()
            .find(|(group, _)| *group == tabs_id)
            .map_or(Some(child), |(_, active)| *active);
        if let (Some(show), Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(tabs)))) =
            (show, window.tree.tiles.get_mut(tabs_id))
        {
            tabs.set_active(show);
        }
        current = tabs_id;
    }
}

/// A user association or manifest claim naming the editor opens the editor.
fn view_handler(id: String) -> OpenHandler {
    if id == TEXT_EDITOR {
        OpenHandler::TextEditor
    } else {
        OpenHandler::View(id)
    }
}

/// Whether the first [`CONTENT_SAMPLE_BYTES`] of a regular file read as text:
/// no NUL byte and valid UTF-8, allowing a character cut by the sample's end.
/// The caller has already established that `target` is a regular file.
fn sample_is_text(target: &Path) -> Result<bool, FileOpenError> {
    let mut sample = Vec::with_capacity(CONTENT_SAMPLE_BYTES);
    std::fs::File::open(target)
        .and_then(|file| {
            file.take(CONTENT_SAMPLE_BYTES as u64)
                .read_to_end(&mut sample)
        })
        .map_err(|error| FileOpenError::Unreadable {
            path: target.to_path_buf(),
            reason: error.to_string(),
        })?;
    // A PDF can be all printable ASCII; it is still a PDF. Only leading
    // whitespace (and a BOM) may precede the header: text that quotes the
    // signature mid-file stays text.
    let pdf_header = sample
        .strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(&sample)
        .trim_ascii_start()
        .starts_with(b"%PDF-");
    if sample.contains(&0) || pdf_header {
        return Ok(false);
    }
    Ok(match std::str::from_utf8(&sample) {
        Ok(_) => true,
        // `error_len() == None` means the input ended inside a character.
        Err(error) => error.error_len().is_none(),
    })
}

/// One `HostRequest::FileOpen`, minus the host-stamped identity.
#[derive(Clone, Copy)]
pub(super) struct FileOpenRequest<'a> {
    pub(super) path: &'a str,
    pub(super) cwd: Option<&'a Path>,
    pub(super) from_pane_id: Option<u64>,
    pub(super) placement: Option<OpenPlacement>,
    pub(super) no_focus: bool,
    pub(super) create: bool,
    pub(super) pane_only: bool,
}

struct CliOpen {
    path: String,
    cwd: Option<PathBuf>,
    from_pane_id: Option<PaneId>,
    placement: Option<OpenPlacement>,
    no_focus: bool,
    create: bool,
    pane_only: bool,
    caller: &'static str,
    anchor: PaneId,
    context_id: u64,
    response_file: String,
}

enum OpenSource {
    Artifact {
        sender: PaneId,
        path: String,
        /// What the sender's paths are judged against, fixed at dispatch.
        scope: Option<super::canvas_bindings::ArtifactScope>,
    },
    Cli(CliOpen),
}

enum OpenStage {
    Resolved(PathBuf),
    /// The path does not exist. Only a CLI open produces it.
    Missing(MissingTarget),
    ArtifactDirectory(PathBuf),
    ArtifactDenied,
    Prepared(Box<PreparedOpen>),
}

pub(super) struct FileOpenTask {
    source: OpenSource,
    result: Receiver<Result<OpenStage, FileOpenError>>,
}

/// What `serve_file_open` delivered.
struct Delivered {
    status: &'static str,
    pane_id: Option<PaneId>,
}

/// `--pane-only` is total: a pane shows the file, or `not_pane_handled`
/// hands it to macOS `open`. Every other refusal becomes that decline, with
/// its own code in the reason; a placement conflict stays, since the caller
/// asked for a placement the open file cannot take.
fn pane_only_refusal(error: FileOpenError, path: &str, pane_only: bool) -> FileOpenError {
    match error {
        FileOpenError::NotPaneHandled { .. } | FileOpenError::PlacementConflict { .. } => error,
        error if pane_only => {
            log::info!(
                "{OPERATION_ID}: pane-only declined path={path:?}: {}: {error}",
                error.code()
            );
            FileOpenError::NotPaneHandled {
                path: PathBuf::from(path),
                reason: format!("{}: {error}", error.code()),
            }
        }
        error => error,
    }
}

impl CliOpen {
    fn reply(&self, reply: Result<serde_json::Value, FileOpenError>) {
        let reply = reply.map_err(|error| pane_only_refusal(error, &self.path, self.pane_only));
        let reply = reply.unwrap_or_else(|error| {
            log::info!(
                "{OPERATION_ID}: refused path={:?} cwd={:?} caller={} from={:?} error_code={} error={error}",
                self.path, self.cwd, self.caller, self.from_pane_id, error.code()
            );
            error.reply()
        });
        crate::rpc::write_json_response(&self.response_file, reply);
    }
}

impl PlexiApp {
    /// The associations for `target` in context `context_id`.
    pub(super) fn open_associations(&mut self, context_id: u64, target: &Path) -> OpenAssociations {
        let ext = lowercase_extension(target);
        OpenAssociations {
            user_override: super::file_handlers::spec_for_ext(
                self.config.file_handlers.as_ref(),
                &ext,
            )
            .map(str::to_string),
            manifest_handler: self
                .registries
                .view_for_context(context_id, &self.router)
                .handler_for_ext(&ext)
                .map(str::to_string),
        }
    }

    /// Resolve the literal path on a worker. The host authorizes the
    /// canonical target before a worker classifies it or reads its content.
    pub(super) fn serve_file_open(
        &mut self,
        request: &FileOpenRequest<'_>,
        origin: &crate::broker::caller::RequestOrigin,
        response_file: &str,
    ) {
        let (anchor, context_id) = match self.file_open_anchor(request.from_pane_id, origin) {
            Ok(anchor) => anchor,
            Err(error) => {
                let error = pane_only_refusal(error, request.path, request.pane_only);
                log::info!(
                    "{OPERATION_ID}: refused path={:?} cwd={:?} caller={} from={:?} error_code={} error={error}",
                    request.path, request.cwd, origin.class(), request.from_pane_id, error.code()
                );
                crate::rpc::write_json_response(response_file, error.reply());
                return;
            }
        };
        let cli = CliOpen {
            path: request.path.to_owned(),
            cwd: request.cwd.map(Path::to_path_buf),
            from_pane_id: request.from_pane_id,
            placement: request.placement,
            no_focus: request.no_focus,
            create: request.create,
            pane_only: request.pane_only,
            caller: origin.class(),
            anchor,
            context_id,
            response_file: response_file.to_owned(),
        };
        let path = cli.path.clone();
        let cwd = cli.cwd.clone();
        self.start_file_open_task(OpenSource::Cli(cli), move || {
            locate_open_target(&path, cwd.as_deref()).map(|located| match located {
                Located::Existing(path) => OpenStage::Resolved(path),
                Located::Missing(missing) => OpenStage::Missing(missing),
            })
        });
    }

    /// `plexi config edit` from a pane (stint 2123). The Cmd+, route, not
    /// `file.open`: the global config lies outside every context root, so
    /// the host picks the file itself and the request names no path. Only a
    /// terminal pane's shell is served; a view's child (the Assistant's Pi)
    /// is refused.
    pub(super) fn serve_config_open(
        &mut self,
        scope: plexi_protocol::ConfigScope,
        origin: &crate::broker::caller::RequestOrigin,
        response_file: &str,
    ) {
        let reply = self.config_open(scope, origin).unwrap_or_else(|(code, error)| {
            log::info!(
                "config.open: refused scope={scope:?} caller={} source=cli error_code={code} error={error}",
                origin.class()
            );
            serde_json::json!({"error": error, "error_code": code})
        });
        crate::rpc::write_json_response(response_file, reply);
    }

    fn config_open(
        &mut self,
        scope: plexi_protocol::ConfigScope,
        origin: &crate::broker::caller::RequestOrigin,
    ) -> Result<serde_json::Value, (&'static str, String)> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        use plexi_protocol::ConfigScope;
        let RequestOrigin::Socket(SocketCaller::Pane(caller)) = origin else {
            return Err((
                "caller_not_terminal",
                format!(
                    "config.open is served to a Plexi terminal pane, not {}",
                    origin.class()
                ),
            ));
        };
        if let Some(sealed) = caller.authority.grant().sealed_reason() {
            return Err(("caller_unidentified", sealed.explanation()));
        }
        let is_terminal = self
            .find_pane_in_any_window(caller.terminal_pane)
            .and_then(|(window, _)| self.windows[window].panes.get(&caller.terminal_pane))
            .is_some_and(|pane| pane.as_terminal().is_some());
        if !is_terminal {
            return Err((
                "caller_not_terminal",
                format!(
                    "config.open is served to a shell in a terminal pane; pane {} is not one",
                    caller.terminal_pane
                ),
            ));
        }
        let root = self
            .context_authority_root(caller.context_id)
            .ok_or_else(|| {
                (
                    "no_context",
                    format!("context {} is gone", caller.context_id),
                )
            })?;
        let workspace = crate::app::registry::resolve_workspace_root(&root);
        let path = match (scope, workspace) {
            (ConfigScope::Global, _) | (ConfigScope::Effective, None) => {
                crate::config::ensure_config_file()
            }
            (ConfigScope::Workspace | ConfigScope::Effective, Some(workspace)) => {
                crate::config::ensure_workspace_config_file(&workspace)
            }
            (ConfigScope::Workspace, None) => {
                return Err((
                    "not_in_workspace",
                    format!(
                        "not inside a Plexi workspace (context root {})",
                        root.display()
                    ),
                ))
            }
        };
        self.pane_navigate(caller.visible_pane);
        let (pane_id, reused) = self
            .open_config_editor(path.clone(), None)
            .map_err(|error| ("open_failed", error))?;
        log::info!(
            "config.open: scope={scope:?} source=cli caller_pane={} path={} pane_id={pane_id} reused={reused}",
            caller.terminal_pane,
            path.display()
        );
        Ok(serde_json::json!({
            "status": if reused { "reused" } else { "opened" },
            "path": path,
            "pane_id": pane_id,
        }))
    }

    fn file_open_anchor(
        &self,
        from_pane_id: Option<PaneId>,
        origin: &crate::broker::caller::RequestOrigin,
    ) -> Result<(PaneId, u64), FileOpenError> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let window_of = |app: &Self, pane| {
            app.find_pane_in_any_window(pane)
                .map(|(window, _)| window)
                .ok_or(FileOpenError::AnchorNotFound { pane })
        };
        // The anchor only places. Authority comes from the caller's live
        // context, the same narrowing for every pane (stint 1285): a pane
        // the person opened gets no wider reach than an agent's. An outside
        // process acts in the anchor's context with no pane authority.
        let pane_caller = match origin {
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => Some(pane),
            RequestOrigin::Socket(SocketCaller::External(_))
            | RequestOrigin::HostUi
            | RequestOrigin::HostSystem => None,
            RequestOrigin::Socket(SocketCaller::Unidentified(reason)) => {
                return Err(FileOpenError::CallerUnidentified {
                    reason: reason.to_string(),
                })
            }
            RequestOrigin::InjectedInput(_)
            | RequestOrigin::SpawnQueue
            | RequestOrigin::PluginGuest(_) => {
                return Err(FileOpenError::CallerUnidentified {
                    reason: format!("file.open is not served to {}", origin.class()),
                })
            }
        };
        if let Some(sealed) = pane_caller.and_then(|pane| pane.authority.grant().sealed_reason()) {
            return Err(FileOpenError::CallerUnidentified {
                reason: sealed.explanation(),
            });
        }
        let (anchor, context_id) = match (pane_caller, from_pane_id) {
            (Some(pane), None) => (pane.visible_pane, pane.context_id),
            (Some(pane), Some(from)) => {
                if self.windows[window_of(self, from)?].context_id != pane.context_id {
                    return Err(FileOpenError::AnchorOutsideContext { pane: from });
                }
                (from, pane.context_id)
            }
            (None, Some(from)) => (from, self.windows[window_of(self, from)?].context_id),
            (None, None) => return Err(FileOpenError::NoAnchor),
        };
        window_of(self, anchor)?;
        Ok((anchor, context_id))
    }

    pub(super) fn queue_artifact_file_open(
        &mut self,
        sender: PaneId,
        path: String,
        scope: Option<super::canvas_bindings::ArtifactScope>,
    ) {
        let literal = path.clone();
        let checked_scope = scope.clone();
        let source = OpenSource::Artifact {
            sender,
            path,
            scope,
        };
        self.start_file_open_task(source, move || {
            let Some(target) = super::canvas_bindings::resolve_artifact_target(
                sender,
                &literal,
                checked_scope.as_ref(),
            ) else {
                return Ok(OpenStage::ArtifactDenied);
            };
            if target.is_dir() {
                Ok(OpenStage::ArtifactDirectory(target))
            } else {
                Ok(OpenStage::Resolved(target))
            }
        });
    }

    fn start_file_open_task(
        &mut self,
        source: OpenSource,
        work: impl FnOnce() -> Result<OpenStage, FileOpenError> + Send + 'static,
    ) {
        let (done, result) = mpsc::channel();
        let wake = std::sync::Arc::clone(&self.ui_wake);
        let spawned = std::thread::Builder::new()
            .name("plexi-file-open".to_owned())
            .spawn(move || {
                if done.send(work()).is_ok() {
                    wake.wake("file_open");
                }
            });
        match spawned {
            Ok(_) => self
                .pending_file_opens
                .push(FileOpenTask { source, result }),
            Err(error) => self.fail_file_open_task(source, error.to_string()),
        }
    }

    pub(super) fn drain_file_opens(&mut self) {
        for task in std::mem::take(&mut self.pending_file_opens) {
            match task.result.try_recv() {
                Ok(Ok(stage)) => self.finish_file_open_stage(task.source, stage),
                Ok(Err(error)) => {
                    if let OpenSource::Cli(cli) = task.source {
                        cli.reply(Err(error));
                    }
                }
                Err(TryRecvError::Empty) => self.pending_file_opens.push(task),
                Err(TryRecvError::Disconnected) => {
                    self.fail_file_open_task(
                        task.source,
                        "file reader exited without an answer".into(),
                    );
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_file_opens_for_test(&mut self) {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        while !self.pending_file_opens.is_empty() {
            self.drain_file_opens();
            assert!(Instant::now() < deadline, "file opens did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fail_file_open_task(&mut self, source: OpenSource, reason: String) {
        match source {
            OpenSource::Artifact { sender, path, .. } => {
                log::warn!("OpenArtifact: pane {sender} could not prepare {path:?}: {reason}");
            }
            OpenSource::Cli(cli) => {
                let path = PathBuf::from(&cli.path);
                cli.reply(Err(FileOpenError::Unreadable { path, reason }));
            }
        }
    }

    fn finish_file_open_stage(&mut self, source: OpenSource, stage: OpenStage) {
        match (source, stage) {
            (OpenSource::Artifact { sender, path, .. }, OpenStage::ArtifactDenied) => {
                self.report_artifact_guard_to_explorer(
                    sender,
                    &path,
                    ArtifactOpenMode::OpenInPane,
                    false,
                );
            }
            (
                OpenSource::Artifact {
                    sender,
                    path,
                    scope,
                },
                OpenStage::ArtifactDirectory(target),
            ) => {
                let allowed = self.artifact_scope_admits(sender, scope.as_ref(), &target);
                if !allowed {
                    self.report_artifact_guard_to_explorer(
                        sender,
                        &path,
                        ArtifactOpenMode::OpenInPane,
                        false,
                    );
                    return;
                }
                log::info!("OpenArtifact: path={path:?} target={target:?} mode=OpenInPane");
                let window = self.launch_window_beside(sender);
                self.open_file_browser_in(window, target);
                self.report_artifact_guard_to_explorer(
                    sender,
                    &path,
                    ArtifactOpenMode::OpenInPane,
                    true,
                );
                self.ctx.request_repaint();
            }
            (source, OpenStage::Resolved(target)) => {
                let request = match &source {
                    OpenSource::Artifact {
                        sender,
                        path,
                        scope,
                    } => {
                        let allowed = self.artifact_scope_admits(*sender, scope.as_ref(), &target);
                        if !allowed {
                            self.report_artifact_guard_to_explorer(
                                *sender,
                                path,
                                ArtifactOpenMode::OpenInPane,
                                false,
                            );
                            return;
                        }
                        log::info!("OpenArtifact: path={path:?} target={target:?} mode=OpenInPane");
                        self.report_artifact_guard_to_explorer(
                            *sender,
                            path,
                            ArtifactOpenMode::OpenInPane,
                            true,
                        );
                        self.open_request(*sender, &target)
                    }
                    OpenSource::Cli(cli) => match self.cli_open_request(cli, target) {
                        Ok(request) => Some(request),
                        Err(error) => {
                            cli.reply(Err(error));
                            return;
                        }
                    },
                };
                if let Some(request) = request {
                    let allow_manifest_fallback = matches!(source, OpenSource::Artifact { .. });
                    self.start_file_open_task(source, move || {
                        Ok(OpenStage::Prepared(Box::new(prepare_open_for(
                            request,
                            allow_manifest_fallback,
                        ))))
                    });
                }
            }
            (source, OpenStage::Prepared(prepared)) => {
                let prepared = *prepared;
                // An editor can close after the worker skipped its body read.
                // Reuse the classification and read it on the worker too.
                if prepared.needs_text_read()
                    && !self.open_source_editor_exists(&source, &prepared.target)
                {
                    self.start_file_open_task(source, move || {
                        Ok(OpenStage::Prepared(Box::new(prepared.read_text())))
                    });
                    return;
                }
                match source {
                    OpenSource::Artifact { sender, .. } => {
                        self.finish_artifact_open(sender, prepared)
                    }
                    OpenSource::Cli(cli) => cli.reply(self.finish_cli_file_open(&cli, prepared)),
                }
                self.ctx.request_repaint();
            }
            (OpenSource::Cli(cli), OpenStage::Missing(missing)) => {
                // Authority first: an out-of-scope path learns nothing about
                // the disk, not even that it is missing.
                let mut request = match self.cli_open_request(&cli, missing.path.clone()) {
                    Ok(request) => request,
                    Err(error) => {
                        cli.reply(Err(error));
                        return;
                    }
                };
                // A live editor on the path is an unsaved new document:
                // opening it again reuses it.
                let held = self
                    .file_open_editor_in_context(cli.context_id, &missing.path)
                    .is_some();
                if !held {
                    let creatable = if cli.create {
                        missing.creatable().map(|_| ())
                    } else {
                        Err(missing.not_found())
                    };
                    if let Err(error) = creatable {
                        cli.reply(Err(error));
                        return;
                    }
                }
                request.creating = true;
                self.start_file_open_task(OpenSource::Cli(cli), move || {
                    Ok(OpenStage::Prepared(Box::new(prepare_open_for(
                        request, false,
                    ))))
                });
            }
            (OpenSource::Artifact { sender, path, .. }, OpenStage::Missing(_)) => {
                log::warn!("OpenArtifact: pane {sender} got a missing-file stage for {path:?}");
            }
            (OpenSource::Cli(cli), OpenStage::ArtifactDenied | OpenStage::ArtifactDirectory(_)) => {
                let path = PathBuf::from(&cli.path);
                cli.reply(Err(FileOpenError::Unreadable {
                    path,
                    reason: "unexpected file reader result".into(),
                }));
            }
        }
    }

    fn open_source_editor_exists(&self, source: &OpenSource, target: &Path) -> bool {
        match source {
            OpenSource::Artifact { .. } => {
                self.find_open_text_editor_pane_any_window(target).is_some()
            }
            OpenSource::Cli(cli) => self
                .file_open_editor_in_context(cli.context_id, target)
                .is_some(),
        }
    }

    fn file_open_editor_in_context(&self, context_id: u64, target: &Path) -> Option<PaneId> {
        self.windows
            .iter()
            .enumerate()
            .filter(|(_, window)| window.context_id == context_id)
            .find_map(|(idx, _)| self.find_open_text_editor_tile(idx, target))
            .map(|(_, pane)| pane)
    }

    fn validate_cli_anchor(&self, cli: &CliOpen) -> Result<(), FileOpenError> {
        let (window, _) = self
            .find_pane_in_any_window(cli.anchor)
            .ok_or(FileOpenError::AnchorNotFound { pane: cli.anchor })?;
        if self.windows[window].context_id != cli.context_id {
            return Err(FileOpenError::AnchorOutsideContext { pane: cli.anchor });
        }
        Ok(())
    }

    fn cli_open_request(
        &mut self,
        cli: &CliOpen,
        target: PathBuf,
    ) -> Result<OpenRequest, FileOpenError> {
        self.validate_cli_anchor(cli)?;
        let root = self
            .context_authority_root(cli.context_id)
            .ok_or(FileOpenError::AnchorNotFound { pane: cli.anchor })?;
        // The receipt names the target, so it must have an exact string form.
        handler_arg(&target, "the receipt")?;
        if let Some(denial) = self.scope_denial(&root, &target) {
            return Err(FileOpenError::OutsideAuthority {
                root,
                path: target,
                denial,
            });
        }
        let context_id = cli.context_id;
        Ok(OpenRequest {
            associations: self.open_associations(context_id, &target),
            cwd: self.launch_cwd(context_id, None),
            editor_open: self
                .file_open_editor_in_context(context_id, &target)
                .is_some(),
            target,
            creating: false,
            pane_only: cli.pane_only,
        })
    }

    fn finish_cli_file_open(
        &mut self,
        cli: &CliOpen,
        prepared: PreparedOpen,
    ) -> Result<serde_json::Value, FileOpenError> {
        self.validate_cli_anchor(cli)?;
        let PreparedOpen {
            target,
            cwd,
            classified,
            text,
            ..
        } = prepared;
        let Classified {
            handler,
            matched_by,
        } = classified?;
        let CliOpen {
            context_id,
            anchor,
            placement,
            path,
            caller,
            ..
        } = cli;
        let delivered = self.deliver_file_open(
            cli,
            &target,
            &handler,
            matched_by == MatchedBy::Created,
            text.map(|read| (cwd, read)),
        )?;
        let focused = delivered
            .pane_id
            .is_some_and(|pane| self.pane_is_shown_focused(pane));
        let placement_name = match delivered.status {
            "opened" => placement.unwrap_or(OpenPlacement::Right).as_str(),
            "reused" => "existing",
            _ => "external",
        };
        log::info!(
            "{OPERATION_ID}: status={} path={path:?} target={} creating={} handler={} matched_by={} \
             context_id={context_id} anchor={anchor} caller={} placement={placement_name} \
             pane_id={:?} focused={focused}",
            delivered.status,
            target.display(),
            matched_by == MatchedBy::Created,
            handler.id(),
            matched_by.as_str(),
            caller,
            delivered.pane_id,
        );
        Ok(serde_json::json!({
            "status": delivered.status,
            "path": target.display().to_string(),
            "handler": handler.id(),
            "matched_by": matched_by.as_str(),
            "context_id": context_id,
            "pane_id": delivered.pane_id,
            "placement": placement_name,
            "focused": focused,
        }))
    }

    /// Whether `pane` is the focused pane of the active window and visible:
    /// every tab group above it shows it.
    fn pane_is_shown_focused(&self, pane: PaneId) -> bool {
        let window = &self.windows[self.active_window];
        let Some(tile) = window.tree.tiles.find_pane(&pane) else {
            return false;
        };
        if window.focused_pane != Some(tile) {
            return false;
        }
        let mut current = tile;
        while let Some((tabs_id, child)) = window.find_ancestor_tabs(current) {
            match window.tree.tiles.get(tabs_id) {
                Some(egui_tiles::Tile::Container(egui_tiles::Container::Tabs(tabs)))
                    if tabs.active == Some(child) => {}
                _ => return false,
            }
            current = tabs_id;
        }
        true
    }

    fn deliver_file_open(
        &mut self,
        cli: &CliOpen,
        target: &Path,
        handler: &OpenHandler,
        creating: bool,
        text: Option<(PathBuf, crate::pane_ops::create::TextEditorRead)>,
    ) -> Result<Delivered, FileOpenError> {
        let CliOpen {
            anchor,
            placement,
            no_focus,
            ..
        } = *cli;
        // Every handler gets a fresh instance carrying the target: a plugin's
        // `[launch] on_launch` reuse cannot deliver arguments to a running
        // instance, so honoring it here would report a file that never opened.
        let (id, args, cwd_override) = match handler {
            OpenHandler::System => {
                super::canvas_bindings::shell_open(target, false)?;
                return Ok(Delivered {
                    status: "external_dispatched",
                    pane_id: None,
                });
            }
            OpenHandler::Explorer => (EXPLORER, Vec::new(), Some(target.to_path_buf())),
            OpenHandler::TextEditor => (TEXT_EDITOR, Vec::new(), None),
            OpenHandler::View(id) => (id.as_str(), vec![handler_arg(target, id)?], None),
        };
        let (anchor_window, anchor_tile) = self
            .find_pane_in_any_window(anchor)
            .ok_or(FileOpenError::AnchorNotFound { pane: anchor })?;
        let context_id = self.windows[anchor_window].context_id;
        // Decide on the id the launcher will dispatch on: a contributed view
        // resolves to its owning plugin. Only a view that opens its path
        // argument may receive a file; anything else (a terminal would run
        // the path as a command) is refused before it starts. The launch
        // below passes the requested id, which the launcher resolves the same
        // way (`resolve_launch_id`), so an explicit view id keeps naming its
        // view.
        if matches!(handler, OpenHandler::View(_)) {
            let owner = self.resolve_launch_id(context_id, id).map_err(|reason| {
                FileOpenError::HandlerUnavailable {
                    handler: id.to_string(),
                    reason,
                }
            })?;
            if !crate::pane_ops::create::opens_path_argument(&owner) {
                return Err(FileOpenError::HandlerUnavailable {
                    handler: id.to_string(),
                    reason: format!("it resolves to {owner}, which is not a view that opens files"),
                });
            }
        }

        // One writable buffer per file and context.
        if *handler == OpenHandler::TextEditor {
            if let Some(existing_pane_id) = self.file_open_editor_in_context(context_id, target) {
                // A buffer that never loaded this file is not the file, unless
                // the caller is creating it: an unsaved new document is then
                // exactly what is wanted. A real load error never is.
                if let Some(reason) = self
                    .find_pane_in_any_window(existing_pane_id)
                    .and_then(|(window, _)| self.windows[window].panes.get(&existing_pane_id))
                    .and_then(|pane| pane.as_view())
                    .and_then(|view| view.runtime.document_load())
                    .and_then(|load| load.refusal(creating))
                {
                    return Err(FileOpenError::LoadFailed {
                        path: target.to_path_buf(),
                        handler: TEXT_EDITOR.to_string(),
                        reason,
                        pane: Some(existing_pane_id),
                    });
                }
                if placement.is_some() {
                    return Err(FileOpenError::PlacementConflict {
                        path: target.to_path_buf(),
                        existing_pane_id,
                    });
                }
                if !no_focus {
                    self.pane_navigate(existing_pane_id);
                }
                return Ok(Delivered {
                    status: "reused",
                    pane_id: Some(existing_pane_id),
                });
            }
        }

        let placement = placement.unwrap_or(OpenPlacement::Right);
        let active = self.active_window;
        let window_count = self.windows.len();
        let shown_tabs = tab_actives(&self.windows[anchor_window], anchor_tile);
        let (target_window, restore_tile) = if placement == OpenPlacement::Window {
            (self.open_empty_window_beside(anchor_window), None)
        } else {
            let saved = self.windows[anchor_window].focused_pane;
            self.set_window_focused_pane(anchor_window, anchor_tile);
            (anchor_window, saved)
        };
        let predicted = self.host.next_pane_id();
        // The anchor redirect and the launch are staging, not a focus move
        // the person made: they record no history. The one recorded step is
        // the final navigation below, from where focus really was.
        let recording = std::mem::replace(&mut self.navigating_history, true);
        let layout = Some(placement.layout_hint().to_string());
        let launched = if id == TEXT_EDITOR {
            match text {
                Some((cwd, read)) => self
                    .open_built_text_editor(
                        target_window,
                        layout,
                        crate::pane_ops::create::text_editor_from_read(target.to_path_buf(), read),
                        cwd,
                    )
                    .map(|_| None),
                None => Err("file reader did not prepare the editor buffer".into()),
            }
        } else {
            self.launch_view_by_id_with_layout_at(
                crate::pane_ops::create::IdViewLaunchOptions {
                    target_win: target_window,
                    bypass_on_launch: true,
                    follow_file_browser_cwd: false,
                },
                id,
                layout,
                &args,
                cwd_override,
            )
        };
        self.navigating_history = recording;
        let unavailable = |reason: String| FileOpenError::HandlerUnavailable {
            handler: id.to_string(),
            reason,
        };
        let outcome = match launched {
            Ok(None) => {
                let view = self.windows[target_window]
                    .panes
                    .get(&predicted)
                    .and_then(|pane| pane.as_view())
                    .map(|view| {
                        (
                            view.runtime.type_id(),
                            view.runtime
                                .document_load()
                                .and_then(|load| load.refusal(creating)),
                        )
                    });
                match view {
                    Some(("launch_failed", _)) => {
                        // A capability preflight failed; the tile holds no file.
                        self.close_pane_by_id(predicted);
                        Err(unavailable(
                            "the plugin is missing capabilities it requires".to_string(),
                        ))
                    }
                    Some((_, Some(reason))) => {
                        // The pane opened on an empty buffer, not the file.
                        self.close_pane_by_id(predicted);
                        Err(FileOpenError::LoadFailed {
                            path: target.to_path_buf(),
                            handler: id.to_string(),
                            reason,
                            pane: None,
                        })
                    }
                    Some(_) => Ok(Delivered {
                        status: "opened",
                        pane_id: Some(predicted),
                    }),
                    None => Err(unavailable("the handler did not open a pane".to_string())),
                }
            }
            Ok(Some(other)) => Err(unavailable(format!(
                "the handler focused pane {other} instead of opening the file"
            ))),
            Err(reason) => Err(unavailable(reason)),
        };
        if placement == OpenPlacement::Window
            && self.windows.len() > window_count
            && self.windows[target_window].panes.is_empty()
        {
            // The window was pushed last and nothing landed in it.
            self.windows.remove(target_window);
        }
        // Undo the staging: the anchor's tab groups show what they showed
        // before and keyboard focus returns to where it was, so an unfocused
        // open (or a failed one) leaves a new tab hidden.
        self.active_window = active;
        if placement != OpenPlacement::Window {
            restore_tab_actives(&mut self.windows[anchor_window], anchor_tile, &shown_tabs);
            self.restore_window_focused_pane(anchor_window, restore_tile);
        }
        if let Ok(Delivered {
            pane_id: Some(pane),
            ..
        }) = &outcome
        {
            if !no_focus && self.windows[active].context_id == context_id {
                self.pane_navigate(*pane);
            }
        }
        outcome
    }

    /// Push an empty window to the right of `win_idx`'s row, in its context.
    /// Does not activate it. Returns its index.
    fn open_empty_window_beside(&mut self, win_idx: usize) -> usize {
        let context_id = self.windows[win_idx].context_id;
        let grid_y = self.windows[win_idx].grid_y;
        let grid_x = self
            .windows
            .iter()
            .filter(|w| w.context_id == context_id && w.grid_y == grid_y)
            .map(|w| w.grid_x)
            .max()
            .map_or(0, |x| x + 1);
        let window_id = self.next_window_id;
        self.next_window_id += 1;
        let path = self.windows[win_idx].path.clone();
        self.windows.push(crate::host::context::Window {
            name: String::new(),
            path,
            tree: egui_tiles::Tree::empty(format!("file_open_{window_id}")),
            panes: Default::default(),
            focused_pane: None,
            zoomed_pane: None,
            grid_x,
            grid_y,
            window_id,
            context_id,
            tree_history: Default::default(),
        });
        log::info!(
            "{OPERATION_ID}: created window={window_id} context={context_id} grid=({grid_x},{grid_y})"
        );
        self.windows.len() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A located path settled the way the host settles it, minus authority.
    #[derive(Debug, PartialEq, Eq)]
    struct Resolved {
        path: PathBuf,
        creating: bool,
    }

    fn resolve_open_target(
        path: &str,
        cwd: Option<&Path>,
        create: bool,
    ) -> Result<Resolved, FileOpenError> {
        match locate_open_target(path, cwd)? {
            Located::Existing(path) => Ok(Resolved {
                path,
                creating: false,
            }),
            Located::Missing(missing) if create => Ok(Resolved {
                path: missing.creatable()?.to_path_buf(),
                creating: true,
            }),
            Located::Missing(missing) => Err(missing.not_found()),
        }
    }

    fn repo_file(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(name)
    }

    fn none() -> OpenAssociations {
        OpenAssociations::default()
    }

    #[test]
    fn real_justfile_opens_in_the_editor_by_content() {
        let target = resolve_open_target(
            "justfile",
            Some(Path::new(env!("CARGO_MANIFEST_DIR"))),
            false,
        )
        .expect("justfile resolves")
        .path;
        assert_eq!(target, repo_file("justfile").canonicalize().unwrap());
        assert_eq!(
            classify_open_target(&target, &none()).unwrap(),
            Classified {
                handler: OpenHandler::TextEditor,
                matched_by: MatchedBy::Content
            }
        );
    }

    #[test]
    fn real_readme_opens_in_the_editor_by_extension() {
        let target = resolve_open_target(
            "README.md",
            Some(Path::new(env!("CARGO_MANIFEST_DIR"))),
            false,
        )
        .unwrap()
        .path;
        assert_eq!(
            classify_open_target(&target, &none()).unwrap(),
            Classified {
                handler: OpenHandler::TextEditor,
                matched_by: MatchedBy::Extension
            }
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_callers_cwd_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("README.md"), "root").unwrap();
        std::fs::write(dir.path().join("docs/README.md"), "docs").unwrap();
        let docs = dir.path().join("docs");
        let target = resolve_open_target("README.md", Some(&docs), false)
            .unwrap()
            .path;
        assert_eq!(target, docs.join("README.md").canonicalize().unwrap());
        // An absolute path ignores the cwd.
        let absolute = dir.path().join("README.md");
        assert_eq!(
            resolve_open_target(absolute.to_str().unwrap(), Some(&docs), false)
                .unwrap()
                .path,
            absolute.canonicalize().unwrap()
        );
    }

    #[test]
    fn a_leading_dash_name_is_a_literal_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("-notes.txt"), "x").unwrap();
        let target = resolve_open_target("-notes.txt", Some(dir.path()), false)
            .unwrap()
            .path;
        assert_eq!(target.file_name().unwrap(), "-notes.txt");
    }

    #[test]
    fn unresolvable_paths_are_typed_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_open_target("", Some(dir.path()), false)
                .unwrap_err()
                .code(),
            "invalid_path"
        );
        assert_eq!(
            resolve_open_target("missing.md", Some(dir.path()), false)
                .unwrap_err()
                .code(),
            "not_found"
        );
        assert_eq!(
            resolve_open_target("README.md", None, false)
                .unwrap_err()
                .code(),
            "cwd_unavailable"
        );
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("link")).unwrap();
        assert_eq!(
            resolve_open_target("link", Some(dir.path()), false)
                .unwrap_err()
                .code(),
            "dangling_link"
        );
    }

    #[test]
    fn create_resolves_a_missing_file_under_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let resolved = resolve_open_target("new.md", Some(&root), true).unwrap();
        assert_eq!(
            resolved,
            Resolved {
                path: root.join("new.md"),
                creating: true
            }
        );
        assert!(!root.join("new.md").exists(), "resolving never writes");
        // A relative parent with `..` resolves to the canonical parent.
        std::fs::create_dir(root.join("sub")).unwrap();
        let resolved = resolve_open_target("sub/../sub/n.txt", Some(&root), true).unwrap();
        assert_eq!(resolved.path, root.join("sub/n.txt"));
    }

    #[test]
    fn create_on_an_existing_file_is_a_normal_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("here.md"), "x").unwrap();
        let resolved = resolve_open_target("here.md", Some(dir.path()), true).unwrap();
        assert!(!resolved.creating);
        assert_eq!(
            resolved.path,
            dir.path().join("here.md").canonicalize().unwrap()
        );
    }

    #[test]
    fn create_under_a_missing_or_file_parent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let error = resolve_open_target("nope/new.md", Some(&root), true).unwrap_err();
        assert_eq!(error.code(), "not_found");
        assert_eq!(
            error,
            FileOpenError::NotFound {
                path: root.join("nope"),
                can_create: false
            }
        );
        std::fs::write(root.join("file"), "x").unwrap();
        assert_eq!(
            resolve_open_target("file/new.md", Some(&root), true)
                .unwrap_err()
                .code(),
            "unreadable"
        );
        // A dangling link is not a missing file to create through.
        std::os::unix::fs::symlink(root.join("gone"), root.join("link")).unwrap();
        assert_eq!(
            resolve_open_target("link", Some(&root), true)
                .unwrap_err()
                .code(),
            "dangling_link"
        );
    }

    #[test]
    fn a_missing_file_says_whether_create_would_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let can_create = |path: &str| match resolve_open_target(path, Some(&root), false) {
            Err(FileOpenError::NotFound { can_create, .. }) => can_create,
            other => panic!("{path}: {other:?}"),
        };
        assert!(can_create("new.md"));
        assert!(!can_create("nope/new.md"));
        assert!(!can_create("newdir/"));
        assert_eq!(
            resolve_open_target("newdir/", Some(&root), true)
                .unwrap_err()
                .code(),
            "invalid_path"
        );
    }

    #[test]
    fn a_missing_path_folds_dot_dot_after_the_existing_part() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let Located::Missing(missing) =
            locate_open_target("nope/../deeper/../new.md", Some(&root)).unwrap()
        else {
            panic!("missing")
        };
        assert_eq!(missing.path, root.join("new.md"));
        assert_eq!(missing.creatable().unwrap(), root.join("new.md"));
    }

    #[test]
    fn a_file_no_handler_claims_goes_to_the_os_default() {
        let dir = tempfile::tempdir().unwrap();
        let os_default = Classified {
            handler: OpenHandler::System,
            matched_by: MatchedBy::OsDefault,
        };
        for (name, bytes) in [
            ("blob", &[0x7f, b'E', b'L', b'F', 0, 1, 2][..]),
            ("latin1", &[b'a', 0xe9, b'b'][..]),
            ("paper.pdf", &b"%PDF-1.7\n\x00\x01"[..]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                classify_open_target(&path, &none()).unwrap(),
                os_default,
                "{name}"
            );
        }
    }

    /// Anything the OS would launch or run instead of show is refused at
    /// the OS step, whether the cascade fell through to it or an `os`
    /// association chose it.
    #[test]
    fn a_launch_type_is_refused_before_the_os_step() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = [0u8, 159, 146, 150];
        for name in [
            "run.command",
            "Tool.app",
            "setup.pkg",
            "suite.mpkg",
            "tool.jar",
            "site.webloc",
            "here.fileloc",
            "news.inetloc",
            "shell.term",
            "Basic.terminal",
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, binary).unwrap();
            assert_eq!(
                classify_open_target(&path, &none()).unwrap_err().code(),
                "launch_type_refused",
                "{name}"
            );
        }
        let executable = dir.path().join("tool");
        std::fs::write(&executable, binary).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            classify_open_target(&executable, &none())
                .unwrap_err()
                .code(),
            "launch_type_refused"
        );
        let script = dir.path().join("deploy.command");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        let os = OpenAssociations {
            user_override: Some("os".into()),
            manifest_handler: None,
        };
        assert_eq!(
            classify_open_target(&script, &os).unwrap_err().code(),
            "launch_type_refused"
        );
        // Without the `os` association a script is text, shown in the editor.
        assert_eq!(
            classify_open_target(&script, &none()).unwrap().handler,
            OpenHandler::TextEditor
        );
    }

    #[test]
    fn a_character_cut_by_the_sample_end_is_still_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long");
        let mut body = "a".repeat(CONTENT_SAMPLE_BYTES - 1).into_bytes();
        body.extend_from_slice("é".as_bytes());
        std::fs::write(&path, body).unwrap();
        assert_eq!(
            classify_open_target(&path, &none()).unwrap().matched_by,
            MatchedBy::Content
        );
    }

    #[test]
    fn handler_cascade_is_override_then_manifest_then_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "# hi").unwrap();
        let both = OpenAssociations {
            user_override: Some("app:mdviewer".into()),
            manifest_handler: Some("other".into()),
        };
        assert_eq!(
            classify_open_target(&notes, &both).unwrap(),
            Classified {
                handler: OpenHandler::View("mdviewer".into()),
                matched_by: MatchedBy::UserOverride
            }
        );
        let os = OpenAssociations {
            user_override: Some("os".into()),
            manifest_handler: None,
        };
        assert_eq!(
            classify_open_target(&notes, &os).unwrap().handler,
            OpenHandler::System
        );
        let manifest = OpenAssociations {
            user_override: Some("cmd:bad".into()),
            manifest_handler: Some("other".into()),
        };
        assert_eq!(
            classify_open_target(&notes, &manifest).unwrap(),
            Classified {
                handler: OpenHandler::View("other".into()),
                matched_by: MatchedBy::Manifest
            }
        );
        std::fs::write(dir.path().join("photo.png"), [0x89, b'P', b'N', b'G']).unwrap();
        assert_eq!(
            classify_open_target(&dir.path().join("photo.png"), &none())
                .unwrap()
                .handler,
            OpenHandler::View("image-viewer".into())
        );
        assert_eq!(
            classify_open_target(dir.path(), &both).unwrap(),
            Classified {
                handler: OpenHandler::Explorer,
                matched_by: MatchedBy::Directory
            }
        );
    }

    /// A FIFO blocks any reader. Whatever name or association it carries,
    /// it is refused before a handler is chosen.
    #[test]
    fn a_special_file_is_refused_before_any_handler_is_chosen() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["pipe", "pipe.txt", "pipe.md"] {
            let fifo = dir.path().join(name);
            let status = std::process::Command::new("/usr/bin/mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            for associations in [
                none(),
                OpenAssociations {
                    user_override: Some("app:text-editor".into()),
                    manifest_handler: None,
                },
                OpenAssociations {
                    user_override: Some("os".into()),
                    manifest_handler: None,
                },
                OpenAssociations {
                    user_override: None,
                    manifest_handler: Some("viewer".into()),
                },
            ] {
                assert_eq!(
                    classify_open_target(&fifo, &associations)
                        .unwrap_err()
                        .code(),
                    "special_file",
                    "{name} with {associations:?}"
                );
            }
        }
    }

    /// A path that is not valid UTF-8 has no lossless string form; it is
    /// refused instead of being sent under a lossy spelling.
    #[test]
    fn a_non_utf8_path_is_refused_for_string_handlers() {
        use std::os::unix::ffi::OsStrExt;
        let raw = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9.txt"));
        assert_eq!(
            handler_arg(raw, "text-editor").unwrap_err().code(),
            "unrepresentable_path"
        );
        assert_eq!(
            handler_arg(Path::new("/tmp/café.txt"), "text-editor").unwrap(),
            "/tmp/café.txt"
        );
    }

    /// The OS opener receives the path's exact bytes.
    #[test]
    fn the_os_opener_receives_the_exact_path_bytes() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv");
        let opener = dir.path().join("opener");
        std::fs::write(
            &opener,
            format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > '{}.tmp' && mv '{0}.tmp' '{0}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::super::canvas_bindings::set_test_opener(Some(opener.to_str().unwrap()));
        let mut bytes = dir.path().as_os_str().as_bytes().to_vec();
        // APFS refuses non-UTF-8 names, and the boundary checks the file's
        // type, so the target exists: decomposed é, a space and a quote.
        bytes.extend_from_slice("/cafe\u{301} 'x'.txt".as_bytes());
        let raw = Path::new(std::ffi::OsStr::from_bytes(&bytes));
        std::fs::write(raw, "x").unwrap();
        super::super::canvas_bindings::shell_open(raw, false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() {
            assert!(std::time::Instant::now() < deadline, "opener never ran");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The opener gets the resolved path (the tempdir sits behind /var).
        assert_eq!(
            std::fs::read(&out).unwrap(),
            raw.canonicalize().unwrap().as_os_str().as_bytes()
        );
    }

    /// The OS boundary refuses a launch type itself, whatever its caller
    /// decided, and the opener never starts.
    #[test]
    fn the_os_boundary_refuses_a_launch_type_and_spawns_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let opener = dir.path().join("opener");
        std::fs::write(&opener, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::super::canvas_bindings::set_test_opener(Some(opener.to_str().unwrap()));
        let script = dir.path().join("deploy.command");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        let executable = dir.path().join("tool");
        std::fs::write(&executable, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        for target in [&script, &executable] {
            assert_eq!(
                super::super::canvas_bindings::shell_open(target, false)
                    .unwrap_err()
                    .code(),
                "launch_type_refused",
                "{}",
                target.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!ran.exists(), "the opener ran for a launch type");
    }

    /// A symlink with an innocent name is judged, and opened, as the file it
    /// resolves to.
    #[test]
    fn the_os_boundary_judges_a_symlink_by_its_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv");
        let opener = dir.path().join("opener");
        std::fs::write(
            &opener,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" > '{}.tmp' && mv '{0}.tmp' '{0}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::super::canvas_bindings::set_test_opener(Some(opener.to_str().unwrap()));
        let script = dir.path().join("deploy.command");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        let executable = dir.path().join("tool");
        std::fs::write(&executable, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pdf = dir.path().join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n\x00\x01").unwrap();
        for (link, target) in [("link.pdf", &script), ("other.pdf", &executable)] {
            let link = dir.path().join(link);
            symlink(target, &link).unwrap();
            assert_eq!(
                super::super::canvas_bindings::shell_open(&link, false)
                    .unwrap_err()
                    .code(),
                "launch_type_refused",
                "{}",
                link.display()
            );
        }
        let link = dir.path().join("doc.pdf");
        symlink(&pdf, &link).unwrap();
        super::super::canvas_bindings::shell_open(&link, false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() {
            assert!(std::time::Instant::now() < deadline, "opener never ran");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let opened = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            opened.trim_end(),
            pdf.canonicalize().unwrap().to_str().unwrap(),
            "only the resolved PDF reached the opener"
        );
    }

    /// Host OS opens name `/usr/bin/open` itself, so the pane `open` shim
    /// earlier on a PATH can never intercept one and loop back into Plexi.
    #[test]
    fn host_os_opens_spawn_usr_bin_open_by_absolute_path() {
        use super::super::canvas_bindings::{open_http_url, recorded_opens, shell_open};
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n\x00\x01").unwrap();
        let opens = recorded_opens(|| {
            shell_open(&pdf, false).unwrap();
            shell_open(&pdf, true).unwrap();
            open_http_url("https://example.com").unwrap();
        });
        let programs: Vec<&str> = opens.iter().map(|(program, _)| program.as_str()).collect();
        assert_eq!(programs, ["/usr/bin/open"; 3]);
        assert_eq!(opens[2].1, ["https://example.com"]);
    }

    /// The content decides text; a platform type never vetoes it. Only a PDF
    /// signature overrides a text-looking sample.
    #[test]
    fn content_decides_text_except_a_pdf_signature() {
        let dir = tempfile::tempdir().unwrap();
        let pdf =
            "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n";
        let plist =
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict/></plist>\n";
        let pem = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        let (leading_newline, leading_junk) = (format!("\n{pdf}"), format!("junk bytes\r\n{pdf}"));
        let text = (OpenHandler::TextEditor, MatchedBy::Content);
        let os = (OpenHandler::System, MatchedBy::OsDefault);
        for (name, body, (handler, matched_by)) in [
            ("deps.edn", "{:paths [\"src\"]}\n", text.clone()),
            ("go.mod", "module example.com/x\n\ngo 1.22\n", text.clone()),
            ("server.pem", pem, text.clone()),
            ("Info.plist", plist, text.clone()),
            ("paper.pdf", pdf, os.clone()),
            ("paper", pdf, os.clone()),
            ("leading-newline.pdf", &leading_newline, os.clone()),
            // Known gap: a PDF with non-whitespace bytes before its header
            // reads as text.
            ("leading-junk.pdf", &leading_junk, text.clone()),
            ("pdf", "0 string %PDF- PDF document\n", text.clone()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            assert_eq!(
                classify_open_target(&path, &OpenAssociations::default()).unwrap(),
                Classified {
                    handler,
                    matched_by
                },
                "{name}"
            );
        }
    }
}
