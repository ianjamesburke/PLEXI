//! Single-plugin package artifact — `.plexipkg` (stint 0015).
//!
//! A package is a gzipped tar with the plugin's files at the archive root plus a
//! generated `PACKAGE.toml` describing the contents:
//!
//! ```toml
//! schema_version = 1
//!
//! [package]
//! id      = "my-plugin"
//! version = "0.1.0"
//! runtime = "python"   # generated, never authored — see below
//!
//! capabilities = ["ai.query"]
//!
//! [[files]]
//! path   = "manifest.toml"
//! sha256 = "…"
//! size   = 123
//! ```
//!
//! `runtime` is derived at build time by [`PackageRuntime::from_manifest`]
//! (`[plugin] type = "wasm"` → `"wasm"`, a `.py` entry → `"python"`; anything
//! else is rejected as unlaunchable) and written into the generated
//! `PACKAGE.toml`. It is not a manifest key: no `manifest.toml` declares a
//! `runtime = "…"` scalar. The author-facing runtime key is the manifest's
//! `[runtime] python_compat` marker (`PluginManifestRuntime` in
//! `src/app/registry.rs`); actual routing into the CPython-in-WASM adapter
//! keys off the `.py` entry (`PythonLaunchConfig::from_manifest_file`
//! in `src/host/wasm_python.rs`).
//!
//! NOT a "pack" (`src/app/packs.rs`) — a pack is a *collection* manifest that
//! lists multiple plugins to install; a package is one plugin's distributable
//! artifact.
//!
//! The validator is fail-closed: every check is a hard [`PackageError`], never
//! a warning. Archive extraction is streaming and path-checked — absolute
//! paths, `..` components, and symlinks (in package content or as archive
//! entries) are all rejected before any byte is written. Root-level generated
//! development artifacts such as `.venv/` are excluded before validation.

use crate::app::permissions::Capability;
use crate::app::registry::{PluginManifest, MANIFEST_SCHEMA_VERSION};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::fs::{Dir, DirEntry, File, FileType, MetadataExt, OpenOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::convert::TryFrom;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Current `PACKAGE.toml` schema version.
pub const PACKAGE_SCHEMA_VERSION: u32 = 1;

/// File extension for single-plugin package artifacts.
pub const PACKAGE_EXTENSION: &str = "plexipkg";

/// Name of the generated package descriptor inside the archive.
pub const PACKAGE_TOML: &str = "PACKAGE.toml";

// ── Errors ────────────────────────────────────────────────────────────────────

/// Fail-closed package validation/build errors. Every variant names what
/// failed, what was expected, and the offending path or value.
#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("io error during {action} at {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("not a directory: {0} — expected a plugin directory containing manifest.toml")]
    NotADirectory(PathBuf),
    #[error("manifest.toml not found in {0} — every package requires one at the plugin root")]
    ManifestMissing(PathBuf),
    #[error(transparent)]
    ManifestContract(#[from] crate::app::registry::ManifestError),
    #[error("manifest schema_version {found} is newer than supported (max {max}) in {path}")]
    UnsupportedSchemaVersion { found: u32, max: u32, path: PathBuf },
    #[error("manifest field [plugin].{field} is missing or empty in {path}")]
    MissingField { field: &'static str, path: PathBuf },
    #[error("entry file '{entry}' declared in manifest.toml not found at {path}")]
    EntryMissing { entry: String, path: PathBuf },
    #[error("symlink not allowed in a package: {0} — packages must contain only regular files")]
    SymlinkInDir(PathBuf),
    #[error("archive entry '{0}' is a {1} — only regular files and directories are allowed")]
    ForbiddenEntryType(String, &'static str),
    #[error("unsafe archive path '{0}' — absolute paths and '..' components are rejected")]
    UnsafePath(String),
    #[error(
        "unknown capability '{value}' in {path} — valid capabilities: {valid}",
        valid = Capability::all_str_values().join(", ")
    )]
    UnknownCapability { value: String, path: PathBuf },
    #[error("invalid cli_operation in {path}: {message}")]
    InvalidCliOperation { path: PathBuf, message: String },
    #[error("manifest at {path} declares [[cli_operation]] but not the `cli.operations` capability — add it to [plugin.capabilities].capabilities")]
    CliOperationsWithoutCapability { path: PathBuf },
    #[error("{path} declares [plugin.capabilities.wasm] but its runtime is {runtime}; that table is only for WASM plugins. Move these ids to [plugin.capabilities].capabilities or remove the table")]
    WasmCapabilitiesOnNonWasmRuntime { runtime: &'static str, path: PathBuf },
    #[error("unknown raw WASM capability '{value}' in {path}: {message}")]
    UnknownWasmCapability {
        value: String,
        path: PathBuf,
        message: String,
    },
    #[error(
        "sha256 mismatch for '{path}': PACKAGE.toml says {expected}, actual content is {actual}"
    )]
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("size mismatch for '{path}': PACKAGE.toml says {expected} bytes, actual is {actual}")]
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    #[error("PACKAGE.toml missing from archive {0} — not a valid .plexipkg")]
    PackageTomlMissing(PathBuf),
    #[error("PACKAGE.toml in {path} failed to parse: {source}")]
    PackageTomlParse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("PACKAGE.toml schema_version {found} is newer than supported (max {max})")]
    UnsupportedPackageSchema { found: u32, max: u32 },
    #[error("PACKAGE.toml id '{package}' disagrees with manifest.toml id '{manifest}'")]
    IdMismatch { package: String, manifest: String },
    #[error("PACKAGE.toml version '{package}' disagrees with manifest.toml version '{manifest}'")]
    VersionMismatch { package: String, manifest: String },
    #[error("unsupported runtime '{0}' in PACKAGE.toml — expected \"python\" or \"wasm\"")]
    UnsupportedRuntime(String),
    #[error(
        "manifest entry '{0}' is neither WASM (`[runtime] kind = \"wasm\"`) nor a `.py` file — the host has no launch path for a native-executable entry (see docs/wasm-runtime.md § Security Model)"
    )]
    UnlaunchableEntry(String),
    #[error(
        "review required for {runtime} package: {category} bypass pattern in {path}:{line}: {snippet} — reviewed native plugins are not sandboxed"
    )]
    BypassReviewRequired {
        runtime: &'static str,
        category: &'static str,
        path: PathBuf,
        line: usize,
        snippet: String,
    },
    #[error("file '{0}' listed in PACKAGE.toml is missing from the archive")]
    ListedFileMissing(String),
    #[error("file '{0}' present in the archive but not listed in PACKAGE.toml")]
    UnlistedFile(String),
    #[error("package file {0} does not have the .{PACKAGE_EXTENSION} extension")]
    WrongExtension(PathBuf),
}

fn io_err(action: &'static str, path: &Path, source: std::io::Error) -> PackageError {
    PackageError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}

// ── Runtime ───────────────────────────────────────────────────────────────────

/// Package runtime — derived from the manifest entry point.
///
/// There is no "native executable" variant: the host has exactly two launch
/// paths (`ManifestType::Wasm` → wasmtime, `.py` entry → the
/// CPython-in-WASM adapter in `src/host/wasm_python.rs`), so a package whose
/// entry is neither is rejected at validate time by
/// [`PackageRuntime::from_manifest`] rather than classified as launchable
/// (stint 0411 — the previous `Native` variant/`NativeUnreviewed` trust label
/// described a package shape that could never actually launch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRuntime {
    /// Entry ends in `.py` — launched through the CPython-in-WASM adapter (`src/host/wasm_python.rs`).
    Python,
    /// `[plugin] type = "wasm"` — launched through the wasmtime runtime.
    Wasm,
}

impl PackageRuntime {
    pub fn from_manifest(
        manifest_type: crate::app::registry::ManifestType,
        entry: &str,
    ) -> Result<Self, PackageError> {
        if manifest_type == crate::app::registry::ManifestType::Wasm {
            Ok(Self::Wasm)
        } else if entry.ends_with(".py") {
            Ok(Self::Python)
        } else {
            Err(PackageError::UnlaunchableEntry(entry.to_string()))
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Wasm => "wasm",
        }
    }

    fn parse(s: &str) -> Result<Self, PackageError> {
        match s {
            "python" => Ok(Self::Python),
            "wasm" => Ok(Self::Wasm),
            other => Err(PackageError::UnsupportedRuntime(other.to_string())),
        }
    }
}

// ── PACKAGE.toml schema ───────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct PackageToml {
    schema_version: u32,
    package: PackageSection,
    capabilities: Vec<String>,
    files: Vec<PackageFile>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PackageSection {
    id: String,
    version: String,
    runtime: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PackageFile {
    path: String,
    sha256: String,
    size: u64,
}

// ── Report ────────────────────────────────────────────────────────────────────

/// Result of a successful validation — the parsed identity of the package.
/// Reused by `plexi plugin install <file.plexipkg>` and the future inspect path
/// (stint 0016).
#[derive(Debug, Clone)]
pub struct PackageReport {
    pub id: String,
    pub name: String,
    pub version: String,
    pub runtime: PackageRuntime,
    pub entry: String,
    pub capabilities: Vec<Capability>,
    pub wasm_required_capabilities: Vec<String>,
    pub wasm_optional_capabilities: Vec<String>,
    pub file_count: usize,
    pub total_size: u64,
    /// Declared `[requires].plexi_min` — minimum host version, if any.
    pub requires_plexi_min: Option<String>,
    /// Declared `[requires].plexi_max` — soft ceiling host version, if any.
    pub requires_plexi_max: Option<String>,
}

// ── Trust label ───────────────────────────────────────────────────────────────

/// Blunt trust classification shown before any install proceeds (stint 0016).
///
/// All runtimes are sandboxed WASM components today (stint 0285 replaced the
/// native Python subprocess with the CPython-in-WASM adapter); the label
/// distinguishes authoring path and marketplace review status, not sandbox
/// presence. See `docs/wasm-runtime.md`'s "Security Model" section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustLabel {
    /// Byte-identical to the plugin built into this Plexi.
    FirstPartyCore,
    /// Any other Python plugin.
    PythonUnreviewed,
    /// A Python plugin that has passed marketplace review.
    ReviewedNative,
    /// Any other WASM component.
    SandboxedWasm,
}

impl TrustLabel {
    /// Review provenance label; runtime isolation is described separately.
    pub fn display_str(self) -> &'static str {
        match self {
            Self::FirstPartyCore => "Bundled",
            Self::PythonUnreviewed => "Unreviewed Python plugin",
            Self::ReviewedNative => "Reviewed Python plugin — human-reviewed",
            Self::SandboxedWasm => "Sandboxed WASM — scoped host imports are capability-gated",
        }
    }
}

/// Classify a validated package/dir for the trust sheet. `verified_bundle` is
/// true only when the files were compared with the copy built into this binary
/// (`crate::cli::install_host::matches_bundled_plugin`): an id proves nothing.
///
/// `marketplace_reviewed` is a host-side flag set by the install flow when it
/// has external proof from a trusted source (e.g. a marketplace server). It is
/// NOT read from inside the package — any in-package self-attestation is
/// attacker-controlled and must not be used here. For local installs pass
/// `false`; marketplace installs will pass `true` based on server attestation
/// when that flow ships.
pub fn trust_label(
    report: &PackageReport,
    verified_bundle: bool,
    marketplace_reviewed: bool,
) -> TrustLabel {
    if verified_bundle {
        TrustLabel::FirstPartyCore
    } else {
        match report.runtime {
            PackageRuntime::Python => {
                if marketplace_reviewed {
                    TrustLabel::ReviewedNative
                } else {
                    TrustLabel::PythonUnreviewed
                }
            }
            PackageRuntime::Wasm => TrustLabel::SandboxedWasm,
        }
    }
}

// ── Directory validation ──────────────────────────────────────────────────────

/// Validate a plugin directory as packageable. Fail-closed: any structural
/// problem is a hard error. A root-level `PACKAGE.toml` (left over from a
/// previous extraction) is ignored by the file walk — it is regenerated at
/// build time and verified at package-validate time.
pub fn validate_dir(plugin_dir: &Path) -> Result<PackageReport, PackageError> {
    let report = validate_dir_inner(plugin_dir, NativeBypassReview::Block)?;
    log::info!(
        "package: validate_dir ok id={} version={} runtime={} files={} bytes={} dir={}",
        report.id,
        report.version,
        report.runtime.as_str(),
        report.file_count,
        report.total_size,
        plugin_dir.display()
    );
    Ok(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeBypassReview {
    Block,
    Reviewed,
}

fn validate_dir_inner(
    plugin_dir: &Path,
    native_bypass_review: NativeBypassReview,
) -> Result<PackageReport, PackageError> {
    if !plugin_dir.is_dir() {
        return Err(PackageError::NotADirectory(plugin_dir.to_path_buf()));
    }

    let manifest = read_manifest(plugin_dir)?;
    validate_dir_manifest(plugin_dir, &manifest, native_bypass_review, None)
}

fn validate_dir_manifest(
    plugin_dir: &Path,
    manifest: &PluginManifest,
    native_bypass_review: NativeBypassReview,
    image: Option<&PackageImage>,
) -> Result<PackageReport, PackageError> {
    validate_manifest_fields(plugin_dir.join("manifest.toml"), manifest)?;
    let entry = manifest.plugin.entry.clone();

    // Entry must exist and must not be a symlink.
    let entry_path = plugin_dir.join(&entry);
    let entry_meta = fs::symlink_metadata(&entry_path).map_err(|_| PackageError::EntryMissing {
        entry: entry.clone(),
        path: entry_path.clone(),
    })?;
    if entry_meta.file_type().is_symlink() {
        return Err(PackageError::SymlinkInDir(entry_path));
    }

    let capabilities = parse_capabilities(
        &manifest.plugin.capabilities.capabilities,
        &plugin_dir.join("manifest.toml"),
    )?;
    if !manifest.cli_operations.is_empty() && !capabilities.contains(&Capability::CliOperations) {
        return Err(PackageError::CliOperationsWithoutCapability {
            path: plugin_dir.join("manifest.toml"),
        });
    }
    let wasm_required_capabilities = parse_wasm_capabilities(
        &manifest.plugin.capabilities.wasm.required,
        &plugin_dir.join("manifest.toml"),
    )?;
    let wasm_optional_capabilities = parse_wasm_capabilities(
        &manifest.plugin.capabilities.wasm.optional,
        &plugin_dir.join("manifest.toml"),
    )?;

    let files = collect_files(plugin_dir)?;
    let runtime = PackageRuntime::from_manifest(manifest.plugin.manifest_type, &entry)?;
    // The table names raw WASM imports. On any other runtime its ids would
    // only alias Python capability strings (stint 1291).
    if runtime != PackageRuntime::Wasm
        && !(wasm_required_capabilities.is_empty() && wasm_optional_capabilities.is_empty())
    {
        return Err(PackageError::WasmCapabilitiesOnNonWasmRuntime {
            runtime: runtime.as_str(),
            path: plugin_dir.join("manifest.toml"),
        });
    }
    scan_native_bypass_patterns(plugin_dir, &files, runtime, native_bypass_review, image)?;
    let (file_count, total_size) = match image {
        Some(image) => (
            image.files.len(),
            image.files.values().map(|file| file.size).sum(),
        ),
        None => (files.len(), files.iter().map(|(_, size)| size).sum()),
    };

    let (requires_plexi_min, requires_plexi_max) = manifest
        .requires
        .as_ref()
        .map(|r| (r.plexi_min.clone(), r.plexi_max.clone()))
        .unwrap_or((None, None));

    Ok(PackageReport {
        id: manifest.plugin.id.clone(),
        name: manifest.plugin.name.clone(),
        version: manifest.plugin.version.clone(),
        runtime,
        entry,
        capabilities,
        wasm_required_capabilities,
        wasm_optional_capabilities,
        file_count,
        total_size,
        requires_plexi_min,
        requires_plexi_max,
    })
}

/// Read `manifest.toml` for package validation outside the folder installer.
pub(crate) fn read_manifest(plugin_dir: &Path) -> Result<PluginManifest, PackageError> {
    let manifest_path = plugin_dir.join("manifest.toml");
    if !manifest_path.exists() {
        return Err(PackageError::ManifestMissing(plugin_dir.to_path_buf()));
    }
    let raw = fs::read_to_string(&manifest_path).map_err(|e| io_err("read", &manifest_path, e))?;
    Ok(PluginManifest::parse(&raw)?)
}

fn validate_manifest_fields(
    manifest_path: PathBuf,
    manifest: &PluginManifest,
) -> Result<(), PackageError> {
    if manifest.schema_version > MANIFEST_SCHEMA_VERSION {
        return Err(PackageError::UnsupportedSchemaVersion {
            found: manifest.schema_version,
            max: MANIFEST_SCHEMA_VERSION,
            path: manifest_path,
        });
    }
    crate::app::cli_operation::validate_all(&manifest.cli_operations).map_err(|e| {
        PackageError::InvalidCliOperation {
            path: manifest_path.clone(),
            message: e.to_string(),
        }
    })?;
    // serde enforces id/name/entry presence; version is serde(default) so an
    // empty version must be rejected here — the artifact name needs it.
    for (field, value) in [
        ("id", &manifest.plugin.id),
        ("name", &manifest.plugin.name),
        ("entry", &manifest.plugin.entry),
        ("version", &manifest.plugin.version),
    ] {
        if value.is_empty() {
            return Err(PackageError::MissingField {
                field,
                path: manifest_path,
            });
        }
    }
    Ok(())
}

/// Parse capability strings against the real enum. Unknown → hard error.
fn parse_capabilities(
    strings: &[String],
    source_path: &Path,
) -> Result<Vec<Capability>, PackageError> {
    strings
        .iter()
        .map(|s| {
            Capability::try_from(s.as_str()).map_err(|_| PackageError::UnknownCapability {
                value: s.clone(),
                path: source_path.to_path_buf(),
            })
        })
        .collect()
}

fn parse_wasm_capabilities(
    strings: &[String],
    source_path: &Path,
) -> Result<Vec<String>, PackageError> {
    for value in strings {
        if let Err(message) = crate::app::permissions::validate_wasm_capability_id(value) {
            return Err(PackageError::UnknownWasmCapability {
                value: value.clone(),
                path: source_path.to_path_buf(),
                message,
            });
        }
    }
    Ok(strings.to_vec())
}

fn scan_native_bypass_patterns(
    root: &Path,
    files: &[(PathBuf, u64)],
    runtime: PackageRuntime,
    native_bypass_review: NativeBypassReview,
    image: Option<&PackageImage>,
) -> Result<(), PackageError> {
    if runtime == PackageRuntime::Wasm {
        return Ok(());
    }

    // Review every captured source file and require the reviewed bytes to
    // match. Any other listed file keeps the legacy unhashed check.
    let legacy_paths = files.iter().map(|(path, _)| path.as_path()).filter(|path| {
        !image.is_some_and(|image| {
            path.to_str()
                .is_some_and(|name| image.files.contains_key(name))
        })
    });
    let image_paths = image
        .into_iter()
        .flat_map(|image| image.files.keys().map(Path::new));
    for rel in legacy_paths.chain(image_paths) {
        if !should_scan_bypass_file(rel) {
            continue;
        }
        let path = root.join(rel);
        let raw = match image {
            Some(image) => image.read_review_source(rel, &path)?,
            None => fs::read_to_string(&path).map_err(|e| io_err("read", &path, e))?,
        };
        for (idx, line) in raw.lines().enumerate() {
            if let Some((category, snippet)) = detect_native_bypass_line(line) {
                if native_bypass_review == NativeBypassReview::Reviewed {
                    log::info!(
                        "package: reviewed native bypass accepted runtime={} category={} path={} line={}",
                        runtime.as_str(),
                        category,
                        rel.display(),
                        idx + 1
                    );
                    continue;
                }
                return Err(PackageError::BypassReviewRequired {
                    runtime: runtime.as_str(),
                    category,
                    path: rel.to_path_buf(),
                    line: idx + 1,
                    snippet,
                });
            }
        }
    }

    Ok(())
}

fn should_scan_bypass_file(rel: &Path) -> bool {
    if rel.components().any(|component| {
        matches!(
            component,
            Component::Normal(name) if name == "tests" || name == "test"
        )
    }) {
        return false;
    }
    if rel
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("test_"))
    {
        return false;
    }

    matches!(
        rel.extension().and_then(|ext| ext.to_str()),
        Some("py" | "pyw" | "sh" | "bash" | "zsh")
    )
}

fn detect_native_bypass_line(line: &str) -> Option<(&'static str, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    let category = if contains_host_routing_pattern(trimmed) {
        "host routing"
    } else if contains_subprocess_pattern(&lower) {
        "subprocess"
    } else if contains_direct_socket_pattern(&lower) {
        "direct socket"
    } else if contains_path_traversal_pattern(&lower) {
        "path traversal"
    } else {
        return None;
    };

    Some((category, snippet_for_error(trimmed)))
}

fn contains_host_routing_pattern(line: &str) -> bool {
    line.contains("PLEXI_SOCKET") || line.contains("notify.sock")
}

fn contains_subprocess_pattern(lower: &str) -> bool {
    lower.starts_with("import subprocess")
        || lower.starts_with("from subprocess import")
        || lower.contains(" subprocess.")
        || lower.contains("subprocess.")
        || lower.contains("asyncio.create_subprocess")
        || lower.contains("os.system(")
        || lower.contains("os.popen(")
        || lower.contains("os.spawn")
        || lower.contains("os.exec")
        || lower.contains("pty.spawn(")
}

fn contains_direct_socket_pattern(lower: &str) -> bool {
    lower.starts_with("import socket")
        || lower.starts_with("from socket import")
        || lower.contains(" socket.")
        || lower.contains("socket.")
        || lower.contains("asyncio.open_connection(")
        || lower.contains("socketserver")
        || lower.contains("af_unix")
}

fn contains_path_traversal_pattern(lower: &str) -> bool {
    lower.contains("../")
        || lower.contains("..\\")
        || lower.contains("os.pardir")
        || lower.contains(".parent.parent")
        || lower.contains("path(\"..\")")
        || lower.contains("path('..')")
        || lower.contains("joinpath(\"..\")")
        || lower.contains("joinpath('..')")
        || lower.contains("join(\"..\")")
        || lower.contains("join('..')")
}

fn snippet_for_error(line: &str) -> String {
    const MAX: usize = 96;
    let mut snippet: String = line.chars().take(MAX).collect();
    if line.chars().count() > MAX {
        snippet.push_str("...");
    }
    snippet
}

/// Directory names produced by scaffold/check tooling (env, cache, build
/// output). Single authority shared by packaging (root-level exclusion) and
/// the Assistant's file-tool walks (skipped at any depth) so the two lists
/// cannot drift.
pub(crate) fn is_generated_dev_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".venv"
            | "__pycache__"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".tox"
            | ".nox"
            | "target"
    )
}

/// Returns true for root-level dev artifacts generated by scaffold/check flows
/// that must not become package content.
pub(crate) fn is_generated_dev_artifact_rel(rel_path: &Path) -> bool {
    let mut components = rel_path.components();
    let Some(Component::Normal(name)) = components.next() else {
        return false;
    };
    if components.next().is_some() {
        return false;
    }
    name.to_str().is_some_and(is_generated_dev_dir_name)
}

/// Compiled bytecode and Python cache dirs that are never package content at
/// any nesting depth — unlike [`is_generated_dev_artifact_rel`], which only
/// strips root-level env/build dirs. Excluded so packages stay reproducible:
/// `.pyc`/`.pyo` are interpreter- and machine-specific, so leaving them in
/// would perturb the checksum the registry is addressed by. Nested caches like
/// `tests/__pycache__/` are the common offender.
fn is_never_package_rel(rel_path: &Path) -> bool {
    let is_cache_dir = rel_path
        .components()
        .any(|c| matches!(c, Component::Normal(name) if name == "__pycache__"));
    let is_bytecode = matches!(
        rel_path.extension().and_then(|e| e.to_str()),
        Some("pyc" | "pyo")
    );
    is_cache_dir || is_bytecode
}

/// Recursively collect every regular file under `root` as
/// `(relative path, size)`, sorted by path for deterministic archives.
/// Rejects any symlink in included content. Skips root-level generated dev
/// artifacts, compiled bytecode / caches at any depth, and a root-level
/// PACKAGE.toml.
fn collect_files(root: &Path) -> Result<Vec<(PathBuf, u64)>, PackageError> {
    let mut files = Vec::new();
    collect_files_rec(root, Path::new(""), &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_files_rec(
    root: &Path,
    rel: &Path,
    out: &mut Vec<(PathBuf, u64)>,
) -> Result<(), PackageError> {
    let dir = root.join(rel);
    let entries = fs::read_dir(&dir).map_err(|e| io_err("read_dir", &dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_err("read_dir", &dir, e))?;
        let path = entry.path();
        let rel_path = rel.join(entry.file_name());
        if is_generated_dev_artifact_rel(&rel_path) {
            log::info!(
                "package: skipping generated dev artifact {}",
                path.display()
            );
            continue;
        }
        if is_never_package_rel(&rel_path) {
            log::info!(
                "package: skipping compiled/cache artifact {}",
                path.display()
            );
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err("stat", &path, e))?;
        if meta.file_type().is_symlink() {
            return Err(PackageError::SymlinkInDir(path));
        }
        if meta.is_dir() {
            collect_files_rec(root, &rel_path, out)?;
        } else {
            // Root-level PACKAGE.toml is the descriptor, never package content:
            // regenerated at build, verified separately at validate.
            if rel_path == Path::new(PACKAGE_TOML) {
                continue;
            }
            out.push((rel_path, meta.len()));
        }
    }
    Ok(())
}

// ── Build ─────────────────────────────────────────────────────────────────────

/// Build a `.plexipkg` artifact from a plugin directory.
///
/// Validates the directory first (fail-closed), then writes
/// `<id>-<version>.plexipkg` into the current directory, or to `out` when
/// given (used verbatim as the output file path).
pub fn build_package(plugin_dir: &Path, out: Option<&Path>) -> Result<PathBuf, PackageError> {
    let report = validate_dir(plugin_dir)?;
    if plugin_dir.join(PACKAGE_TOML).exists() {
        log::warn!(
            "package: ignoring stale root-level {PACKAGE_TOML} in {} — it is regenerated at build",
            plugin_dir.display()
        );
    }
    let files = collect_files(plugin_dir)?;

    // Hash every file.
    let mut package_files = Vec::with_capacity(files.len());
    for (rel, size) in &files {
        let abs = plugin_dir.join(rel);
        let sha256 = sha256_file(&abs)?;
        package_files.push(PackageFile {
            path: rel.to_string_lossy().into_owned(),
            sha256,
            size: *size,
        });
    }

    let descriptor = PackageToml {
        schema_version: PACKAGE_SCHEMA_VERSION,
        package: PackageSection {
            id: report.id.clone(),
            version: report.version.clone(),
            runtime: report.runtime.as_str().to_string(),
        },
        capabilities: report
            .capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect(),
        files: package_files,
    };
    let descriptor_toml = toml::to_string_pretty(&descriptor).map_err(|e| {
        // Serialization of an in-memory struct failing is unexpected; surface
        // it as an io-class error on the output path.
        io_err(
            "serialize PACKAGE.toml",
            plugin_dir,
            std::io::Error::other(e),
        )
    })?;

    let out_path = match out {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!(
            "{}-{}.{PACKAGE_EXTENSION}",
            report.id, report.version
        )),
    };

    let out_file = fs::File::create(&out_path).map_err(|e| io_err("create", &out_path, e))?;
    let gz = flate2::write::GzEncoder::new(out_file, flate2::Compression::default());
    let mut builder = tar::Builder::new(gz);

    // PACKAGE.toml first, then plugin files at the archive root.
    let descriptor_bytes = descriptor_toml.as_bytes();
    let mut header = tar::Header::new_gnu();
    header.set_size(descriptor_bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, PACKAGE_TOML, descriptor_bytes)
        .map_err(|e| io_err("append PACKAGE.toml", &out_path, e))?;

    for (rel, _) in &files {
        let abs = plugin_dir.join(rel);
        builder
            .append_path_with_name(&abs, rel)
            .map_err(|e| io_err("append file", &abs, e))?;
    }

    let gz = builder
        .into_inner()
        .map_err(|e| io_err("finish tar", &out_path, e))?;
    gz.finish()
        .map_err(|e| io_err("finish gzip", &out_path, e))?;

    log::info!(
        "package: built id={} version={} files={} → {}",
        report.id,
        report.version,
        files.len(),
        out_path.display()
    );
    Ok(out_path)
}

/// sha256 of a file's contents, hex-encoded. Reused by the marketplace
/// publisher path to checksum a built `.plexipkg` artifact.
pub(crate) fn sha256_file(path: &Path) -> Result<String, PackageError> {
    let mut file = fs::File::open(path).map_err(|e| io_err("open", path, e))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|e| io_err("hash", path, e))?;
    Ok(hex_string(&hasher.finalize()))
}

/// Host-written files at the plugin root that are not package content. Excluded so
/// a version pin or the install marker never changes the content identity.
pub(crate) const HOST_METADATA_FILES: [&str; 3] = [
    "installed_version.txt",
    "pinned_version.txt",
    INSTALL_COMPLETE_MARKER,
];

/// Marker the installer writes last. A plugin directory without it is a partial
/// or interrupted install and is never trusted for CLI operations.
pub(crate) const INSTALL_COMPLETE_MARKER: &str = ".plexi-install-complete";

pub(crate) const PROJECTION_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageDigest {
    pub(crate) projection_version: u32,
    pub(crate) sha256: String,
}

struct FileDigest {
    size: u64,
    hash: [u8; 32],
}

pub(crate) struct PackageImage {
    pub(crate) digest: ImageDigest,
    pub(crate) manifest: PluginManifest,
    dir: Dir,
    files: BTreeMap<String, FileDigest>,
}

impl PackageImage {
    pub(crate) fn validate_install(&self, root: &Path) -> Result<PackageReport, PackageError> {
        validate_dir_manifest(root, &self.manifest, NativeBypassReview::Block, Some(self))
    }

    /// Match the image members that the strict bundled check compares. The
    /// strict check still covers the paths outside the image projection.
    pub(crate) fn matches_embedded(
        &self,
        embedded: &HashMap<PathBuf, &[u8]>,
        ignored: impl Fn(&Path) -> bool,
    ) -> bool {
        self.files.iter().all(|(name, file)| {
            let path = Path::new(name);
            ignored(path)
                || embedded.get(path).is_some_and(|bytes| {
                    file.size == bytes.len() as u64
                        && file.hash == <[u8; 32]>::from(Sha256::digest(bytes))
                })
        }) && embedded.keys().all(|path| {
            path.to_str().is_some_and(|name| {
                is_outside_image(path, name) || ignored(path) || self.files.contains_key(name)
            })
        })
    }

    fn read_review_source(&self, rel: &Path, path: &Path) -> Result<String, PackageError> {
        let read_error = |error| io_err("read", path, error);
        let Some(expected) = rel.to_str().and_then(|name| self.files.get(name)) else {
            return fs::read_to_string(path).map_err(read_error);
        };
        let mut file = self
            .dir
            .open_with(rel, &image_open_options())
            .map_err(read_error)?;
        ensure_regular_image_file(&file, rel).map_err(read_error)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(read_error)?;
        if expected.hash != <[u8; 32]>::from(Sha256::digest(text.as_bytes())) {
            return Err(read_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "the source changed while validating, run it again",
            )));
        }
        Ok(text)
    }
}

/// Hash the execution projection and parse the manifest from its hashed bytes.
pub(crate) fn image_digest(root: &Path) -> io::Result<(ImageDigest, PluginManifest)> {
    let image = read_package_image(root)?;
    Ok((image.digest, image.manifest))
}

pub(crate) fn read_package_image(root: &Path) -> io::Result<PackageImage> {
    let (dir, files, manifest) = walk_image(root, None)?;
    let manifest = manifest.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("manifest.toml missing from {}", root.display()),
        )
    })?;
    Ok(PackageImage {
        digest: tree_digest(&files),
        manifest,
        dir,
        files,
    })
}

/// A package image copied for a guest to run: the digest of exactly the bytes
/// written to the copy, which members it holds, and the hash of its manifest.
pub(crate) struct CapturedImage {
    pub(crate) digest: ImageDigest,
    files: BTreeMap<String, FileDigest>,
}

impl CapturedImage {
    /// Whether `relative` (a `/`-separated path inside the package) is a member.
    pub(crate) fn contains(&self, relative: &str) -> bool {
        self.files.contains_key(relative)
    }

    /// SHA-256 of the image's `manifest.toml`, when it has one.
    pub(crate) fn manifest_sha256(&self) -> Option<[u8; 32]> {
        self.files
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("manifest.toml"))
            .map(|(_, file)| file.hash)
    }
}

/// Most members, bytes and folder depth one captured image may hold. A tree
/// beyond any of them is refused by name before a guest runs it.
const MAX_IMAGE_FILES: usize = 20_000;
const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_IMAGE_DEPTH: usize = 32;

/// Copy the execution projection of `root` into the new folder `dest`, hashing
/// each member from the same read that writes it, so the digest describes the
/// copy and a later edit of `root` changes neither. Only members are copied:
/// host metadata, `.git`, `__pycache__`, `.pyc`/`.pyo` and root build folders
/// stay out, so the guest cannot load them. `profile` is the host profile and
/// `store` the folder holding every image inside it: the walk never enters
/// either, so the copy never copies itself or host state.
pub(crate) fn capture_package_image(
    root: &Path,
    dest: &Path,
    profile: &Path,
    store: &Path,
) -> io::Result<CapturedImage> {
    fs::create_dir(dest).map_err(|error| image_path_error(dest, error))?;
    let out = Dir::open_ambient_dir(dest, cap_std::ambient_authority())
        .map_err(|error| image_path_error(dest, error))?;
    use std::os::unix::fs::MetadataExt as _;
    let id = |path: &Path| {
        fs::metadata(path)
            .map(|meta| (meta.dev(), meta.ino()))
            .map_err(|error| image_path_error(path, error))
    };
    let skip = [id(profile)?, id(store)?];
    let mut budget = CaptureBudget::default();
    let (_, files, _) = walk_image(
        root,
        Some(ImageWriter {
            dir: out,
            budget: &mut budget,
            skip,
        }),
    )?;
    Ok(CapturedImage {
        digest: tree_digest(&files),
        files,
    })
}

/// Copy one standalone component file to `dest`, hashing the bytes written.
pub(crate) fn capture_component(component: &Path, dest: &Path) -> io::Result<String> {
    let mut source =
        fs::File::open(component).map_err(|error| image_path_error(component, error))?;
    if !source
        .metadata()
        .map_err(|error| image_path_error(component, error))?
        .is_file()
    {
        return Err(nonregular_image_member(component));
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|error| image_path_error(dest, error))?;
    let mut budget = CaptureBudget::default();
    let (_, hash) = copy_hashed(&mut source, &mut out, &mut budget, component)?;
    Ok(hex_string(&hash))
}

#[derive(Default)]
struct CaptureBudget {
    files: usize,
    bytes: u64,
}

struct ImageWriter<'a> {
    dir: Dir,
    budget: &'a mut CaptureBudget,
    /// Device and inode of the folders never walked into.
    skip: [(u64, u64); 2],
}

fn over_budget(path: &Path, what: String) -> io::Error {
    image_path_error(path, io::Error::new(io::ErrorKind::InvalidData, what))
}

/// Copy `source` to `out` in one pass, returning the size and SHA-256 of the
/// bytes written and charging them to `budget`.
fn copy_hashed(
    source: &mut impl Read,
    out: &mut impl io::Write,
    budget: &mut CaptureBudget,
    path: &Path,
) -> io::Result<(u64, [u8; 32])> {
    budget.files += 1;
    if budget.files > MAX_IMAGE_FILES {
        return Err(over_budget(
            path,
            format!("the package has more than {MAX_IMAGE_FILES} files"),
        ));
    }
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(image_path_error(path, error)),
        };
        budget.bytes += read as u64;
        if budget.bytes > MAX_IMAGE_BYTES {
            return Err(over_budget(
                path,
                format!(
                    "the package is larger than {} MiB",
                    MAX_IMAGE_BYTES / (1024 * 1024)
                ),
            ));
        }
        hash.update(&buf[..read]);
        out.write_all(&buf[..read])
            .map_err(|error| image_path_error(path, error))?;
        size += read as u64;
    }
    Ok((size, hash.finalize().into()))
}

type ImageWalk = (Dir, BTreeMap<String, FileDigest>, Option<PluginManifest>);

fn walk_image(root: &Path, writer: Option<ImageWriter<'_>>) -> io::Result<ImageWalk> {
    let dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())
        .map_err(|error| image_path_error(root, error))?;
    let mut files = BTreeMap::new();
    let mut manifest = None;
    collect_image_members(&dir, Path::new(""), &mut files, &mut manifest, writer)?;
    Ok((dir, files, manifest))
}

fn tree_digest(files: &BTreeMap<String, FileDigest>) -> ImageDigest {
    let mut hash = Sha256::new();
    hash.update(b"plexi-package-image\0");
    hash.update(PROJECTION_VERSION.to_le_bytes());
    hash.update(b"tree\0");
    for (path, file) in files {
        hash.update(b"file\0");
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        hash.update(file.size.to_le_bytes());
        hash.update(file.hash);
    }
    ImageDigest {
        projection_version: PROJECTION_VERSION,
        sha256: hex_string(&hash.finalize()),
    }
}

fn collect_image_members(
    dir: &Dir,
    prefix: &Path,
    files: &mut BTreeMap<String, FileDigest>,
    manifest: &mut Option<PluginManifest>,
    mut writer: Option<ImageWriter<'_>>,
) -> io::Result<()> {
    if writer.is_some() && prefix.components().count() > MAX_IMAGE_DEPTH {
        return Err(over_budget(
            prefix,
            format!("the package nests folders deeper than {MAX_IMAGE_DEPTH}"),
        ));
    }
    let entries = dir
        .entries()
        .map_err(|error| image_path_error(prefix, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| image_path_error(prefix, error))?;
        let name = entry.file_name();
        let path = prefix.join(&name);
        let relative = path.to_str().ok_or_else(|| {
            image_path_error(
                &path,
                io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 name"),
            )
        })?;
        if is_outside_image(&path, relative) {
            continue;
        }
        let kind = entry
            .file_type()
            .and_then(|kind| image_entry_type(&entry, kind))
            .map_err(|error| image_path_error(&path, error))?;
        if kind.is_dir() {
            let child = dir
                .open_dir_nofollow(&name)
                .map_err(|error| image_path_error(&path, error))?;
            let child_writer = match writer.as_mut() {
                Some(writer) => {
                    let meta = child
                        .dir_metadata()
                        .map_err(|error| image_path_error(&path, error))?;
                    if writer.skip.contains(&(meta.dev(), meta.ino())) {
                        continue;
                    }
                    writer
                        .dir
                        .create_dir(&name)
                        .map_err(|error| image_path_error(&path, error))?;
                    Some(ImageWriter {
                        dir: writer
                            .dir
                            .open_dir_nofollow(&name)
                            .map_err(|error| image_path_error(&path, error))?,
                        budget: &mut *writer.budget,
                        skip: writer.skip,
                    })
                }
                None => None,
            };
            collect_image_members(&child, &path, files, manifest, child_writer)?;
            continue;
        }
        if !kind.is_file() {
            return Err(nonregular_image_member(&path));
        }

        let mut file = open_image_member(&entry, &path)?;
        let mut out = match writer.as_mut() {
            Some(writer) => Some((
                writer
                    .dir
                    .open_with(&name, OpenOptions::new().write(true).create_new(true))
                    .map_err(|error| image_path_error(&path, error))?,
                &mut *writer.budget,
            )),
            None => None,
        };
        let digest = if relative == "manifest.toml"
            || (manifest.is_none() && is_manifest_case_alias(dir, relative, &file)?)
        {
            let (bytes, parsed) =
                read_image_manifest(file).map_err(|error| image_path_error(&path, error))?;
            *manifest = Some(parsed);
            if let Some((out, budget)) = out.as_mut() {
                copy_hashed(&mut bytes.as_slice(), out, budget, &path)?;
            }
            FileDigest {
                size: bytes.len() as u64,
                hash: Sha256::digest(&bytes).into(),
            }
        } else if let Some((out, budget)) = out.as_mut() {
            let (size, hash) = copy_hashed(&mut file, out, budget, &path)?;
            FileDigest { size, hash }
        } else {
            let mut hash = Sha256::new();
            let size =
                io::copy(&mut file, &mut hash).map_err(|error| image_path_error(&path, error))?;
            FileDigest {
                size,
                hash: hash.finalize().into(),
            }
        };
        files.insert(relative.to_string(), digest);
    }
    Ok(())
}

fn image_entry_type(entry: &DirEntry, kind: FileType) -> io::Result<FileType> {
    if kind == FileType::unknown() {
        return entry.metadata().map(|metadata| metadata.file_type());
    }
    Ok(kind)
}

// shortcut: APFS non-ASCII folding of host metadata names is not matched (such
// names fail safe); revisit when A3 captures the image.
fn is_outside_image(path: &Path, relative: &str) -> bool {
    HOST_METADATA_FILES
        .into_iter()
        .chain([
            PACKAGE_TOML,
            crate::app::marketplace::INSTALLED_REGISTRY_SOURCE_FILE,
        ])
        .any(|name| relative.eq_ignore_ascii_case(name))
        || is_generated_dev_artifact_rel(path)
        || is_never_package_rel(path)
        || path
            .iter()
            .any(|part| part.as_encoded_bytes().eq_ignore_ascii_case(b".git"))
        || path.file_name().is_some_and(|name| name == ".DS_Store")
}

fn open_image_member(entry: &DirEntry, path: &Path) -> io::Result<File> {
    let file = entry
        .open_with(&image_open_options())
        .map_err(|error| image_path_error(path, error))?;
    ensure_regular_image_file(&file, path)?;
    Ok(file)
}

fn image_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    options
}

fn ensure_regular_image_file(file: &File, path: &Path) -> io::Result<()> {
    if !file
        .metadata()
        .map_err(|error| image_path_error(path, error))?
        .is_file()
    {
        return Err(nonregular_image_member(path));
    }
    Ok(())
}

// On a case-insensitive volume the install validator can open the manifest
// under a different spelling. Identify that same member by its open handle.
fn is_manifest_case_alias(dir: &Dir, relative: &str, file: &File) -> io::Result<bool> {
    if !relative.eq_ignore_ascii_case("manifest.toml") {
        return Ok(false);
    }
    let expected = match dir.symlink_metadata("manifest.toml") {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(image_path_error(Path::new(relative), error)),
    };
    let opened = file
        .metadata()
        .map_err(|error| image_path_error(Path::new(relative), error))?;
    Ok(expected.is_file() && expected.dev() == opened.dev() && expected.ino() == opened.ino())
}

fn read_image_manifest(file: File) -> io::Result<(Vec<u8>, PluginManifest)> {
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "manifest exceeds 1 MiB",
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let manifest = PluginManifest::parse(text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((bytes, manifest))
}

fn nonregular_image_member(path: &Path) -> io::Error {
    image_path_error(
        path,
        io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file or directory without symlinks",
        ),
    )
}

fn image_path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("package image at {}: {error}", path.display()),
    )
}

/// Deterministic identity of an installed package's content: SHA-256 over the
/// sorted `(relative path, file sha256, size)` of every regular file that
/// package building includes, excluding host metadata. A symlink in included
/// content is an error. Grants bind this value, so any file change, addition or
/// removal produces a new identity and requires a new decision.
pub(crate) fn content_digest(plugin_dir: &Path) -> Result<String, PackageError> {
    let mut hasher = Sha256::new();
    for (rel, size) in collect_files(plugin_dir)? {
        if rel.parent().is_none_or(|p| p.as_os_str().is_empty())
            && rel
                .to_str()
                .is_some_and(|name| HOST_METADATA_FILES.contains(&name))
        {
            continue;
        }
        let digest = sha256_file(&plugin_dir.join(&rel))?;
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(digest.as_bytes());
        hasher.update([0]);
        hasher.update(size.to_le_bytes());
    }
    Ok(hex_string(&hasher.finalize()))
}

fn hex_string(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

// ── Archive extraction (safe, streaming) ──────────────────────────────────────

/// Returns the path-safe relative form of an archive entry path, or an error
/// if the path is absolute or contains `..` / non-normal components.
fn safe_entry_path(raw: &Path) -> Result<PathBuf, PackageError> {
    let display = raw.display().to_string();
    if raw.is_absolute() {
        return Err(PackageError::UnsafePath(display));
    }
    let mut safe = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(c) => safe.push(c),
            Component::CurDir => {}
            _ => return Err(PackageError::UnsafePath(display)),
        }
    }
    if safe.as_os_str().is_empty() {
        return Err(PackageError::UnsafePath(display));
    }
    Ok(safe)
}

/// Safely extract a `.plexipkg` archive into `dest` (created if absent).
/// Streams entries; each path is checked before any write; only regular files
/// and directories are accepted — symlinks, hardlinks, and devices are
/// rejected. Does NOT validate content hashes — callers wanting the full
/// fail-closed gate use [`validate_package`].
pub fn extract_package(file: &Path, dest: &Path) -> Result<(), PackageError> {
    let f = fs::File::open(file).map_err(|e| io_err("open", file, e))?;
    let gz = flate2::read::GzDecoder::new(f);
    let mut archive = tar::Archive::new(gz);

    fs::create_dir_all(dest).map_err(|e| io_err("create_dir_all", dest, e))?;

    let entries = archive
        .entries()
        .map_err(|e| io_err("read archive", file, e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| io_err("read archive entry", file, e))?;
        let raw_path = entry
            .path()
            .map_err(|e| io_err("read entry path", file, e))?
            .into_owned();
        let rel = safe_entry_path(&raw_path)?;
        let entry_type = entry.header().entry_type();
        match entry_type {
            tar::EntryType::Directory => {
                let dir = dest.join(&rel);
                fs::create_dir_all(&dir).map_err(|e| io_err("create_dir_all", &dir, e))?;
            }
            tar::EntryType::Regular => {
                let target = dest.join(&rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_err("create_dir_all", parent, e))?;
                }
                let mut out =
                    fs::File::create(&target).map_err(|e| io_err("create", &target, e))?;
                std::io::copy(&mut entry, &mut out).map_err(|e| io_err("write", &target, e))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(mode) = entry.header().mode() {
                        // Preserve the executable bit; never honor setuid/sticky bits.
                        let mode = mode & 0o777;
                        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
                    }
                }
            }
            other => {
                let kind: &'static str = match other {
                    tar::EntryType::Symlink => "symlink",
                    tar::EntryType::Link => "hardlink",
                    _ => "non-regular entry",
                };
                return Err(PackageError::ForbiddenEntryType(
                    rel.to_string_lossy().into_owned(),
                    kind,
                ));
            }
        }
    }
    Ok(())
}

/// Removes a temp extraction dir on drop — cleanup happens on both the success
/// and every error path.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            if self.0.exists() {
                log::warn!(
                    "package: could not clean up temp dir {}: {e}",
                    self.0.display()
                );
            }
        }
    }
}

/// Create a unique temp dir for package extraction.
fn unique_temp_dir() -> Result<TempDirGuard, PackageError> {
    let dir = std::env::temp_dir().join(format!("plexipkg-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).map_err(|e| io_err("create_dir_all", &dir, e))?;
    Ok(TempDirGuard(dir))
}

// ── Package validation ────────────────────────────────────────────────────────

/// Validate a `.plexipkg` file end-to-end (fail-closed):
///
/// 1. safe streaming extraction into a unique temp dir (path + entry-type checks)
/// 2. `PACKAGE.toml` present, parseable, supported schema, supported runtime
/// 3. every listed file present with matching sha256 + size; no unlisted files
/// 4. the extracted tree passes [`validate_dir`] (manifest, entry, symlinks,
///    capability strings)
/// 5. `PACKAGE.toml` id/version/runtime agree with `manifest.toml`
pub fn validate_package(file: &Path) -> Result<PackageReport, PackageError> {
    validate_package_with_review(file, NativeBypassReview::Block)
}

pub fn validate_package_reviewed_native(file: &Path) -> Result<PackageReport, PackageError> {
    validate_package_with_review(file, NativeBypassReview::Reviewed)
}

fn validate_package_with_review(
    file: &Path,
    native_bypass_review: NativeBypassReview,
) -> Result<PackageReport, PackageError> {
    let result = validate_package_inner(file, native_bypass_review);
    match &result {
        Ok(report) => log::info!(
            "package: validate_package ok id={} version={} files={} file={}",
            report.id,
            report.version,
            report.file_count,
            file.display()
        ),
        Err(e) => log::warn!(
            "package: validate_package failed for {}: {e}",
            file.display()
        ),
    }
    result
}

fn validate_package_inner(
    file: &Path,
    native_bypass_review: NativeBypassReview,
) -> Result<PackageReport, PackageError> {
    if file.extension().and_then(|e| e.to_str()) != Some(PACKAGE_EXTENSION) {
        return Err(PackageError::WrongExtension(file.to_path_buf()));
    }

    let tmp = unique_temp_dir()?;
    let root = tmp.0.clone();
    extract_package(file, &root)?;

    // PACKAGE.toml
    let descriptor_path = root.join(PACKAGE_TOML);
    if !descriptor_path.exists() {
        return Err(PackageError::PackageTomlMissing(file.to_path_buf()));
    }
    let raw =
        fs::read_to_string(&descriptor_path).map_err(|e| io_err("read", &descriptor_path, e))?;
    let descriptor: PackageToml =
        toml::from_str(&raw).map_err(|e| PackageError::PackageTomlParse {
            path: file.to_path_buf(),
            source: Box::new(e),
        })?;
    if descriptor.schema_version > PACKAGE_SCHEMA_VERSION {
        return Err(PackageError::UnsupportedPackageSchema {
            found: descriptor.schema_version,
            max: PACKAGE_SCHEMA_VERSION,
        });
    }
    let declared_runtime = PackageRuntime::parse(&descriptor.package.runtime)?;
    // Capability strings in PACKAGE.toml must also resolve against the enum.
    parse_capabilities(&descriptor.capabilities, file)?;

    // Verify every listed file's checksum + size, and that nothing extra is present.
    let on_disk = collect_files(&root)?; // also rejects symlinks defensively
    let mut listed: std::collections::BTreeMap<&str, &PackageFile> =
        std::collections::BTreeMap::new();
    for pf in &descriptor.files {
        // Listed paths must themselves be safe before we join them anywhere.
        safe_entry_path(Path::new(&pf.path))?;
        listed.insert(pf.path.as_str(), pf);
    }
    for (rel, size) in &on_disk {
        let rel_str = rel.to_string_lossy();
        let Some(pf) = listed.remove(rel_str.as_ref()) else {
            return Err(PackageError::UnlistedFile(rel_str.into_owned()));
        };
        if *size != pf.size {
            return Err(PackageError::SizeMismatch {
                path: pf.path.clone(),
                expected: pf.size,
                actual: *size,
            });
        }
        let actual = sha256_file(&root.join(rel))?;
        if actual != pf.sha256 {
            return Err(PackageError::ChecksumMismatch {
                path: pf.path.clone(),
                expected: pf.sha256.clone(),
                actual,
            });
        }
    }
    if let Some((path, _)) = listed.into_iter().next() {
        return Err(PackageError::ListedFileMissing(path.to_string()));
    }

    // The extracted tree must itself be a valid plugin dir.
    let report = validate_dir_inner(&root, native_bypass_review)?;

    // PACKAGE.toml identity must agree with manifest.toml.
    if descriptor.package.id != report.id {
        return Err(PackageError::IdMismatch {
            package: descriptor.package.id,
            manifest: report.id,
        });
    }
    if descriptor.package.version != report.version {
        return Err(PackageError::VersionMismatch {
            package: descriptor.package.version,
            manifest: report.version,
        });
    }
    if declared_runtime != report.runtime {
        return Err(PackageError::UnsupportedRuntime(format!(
            "{} (manifest entry '{}' implies {})",
            descriptor.package.runtime,
            report.entry,
            report.runtime.as_str()
        )));
    }

    Ok(report)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use tempfile::TempDir;

    /// Minimal valid python plugin dir: manifest + entry.
    fn write_plugin(dir: &Path, id: &str, capabilities: &str) {
        fs::write(
            dir.join("manifest.toml"),
            format!(
                "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"{id}\"\nname = \"Test App\"\nversion = \"0.1.0\"\ndescription = \"A test app\"\n\n[plugin.capabilities]\ncapabilities = [{capabilities}]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
            ),
        )
        .unwrap();
        fs::write(dir.join("main.py"), "# entry\nprint('hi')\n").unwrap();
    }

    #[test]
    fn image_digest_describes_the_bytes_actually_opened() {
        let digest = |root: &Path| image_digest(root).unwrap();
        let root = TempDir::new().unwrap();
        let dir = root.path();
        write_plugin(dir, "image", "");
        let (initial, manifest) = digest(dir);
        assert_eq!(manifest.plugin.id, "image");

        for name in HOST_METADATA_FILES.into_iter().chain([
            PACKAGE_TOML,
            crate::app::marketplace::INSTALLED_REGISTRY_SOURCE_FILE,
            ".DS_Store",
            ".git/config",
            "nested/.git/config",
            "nested/__pycache__/cached.pyc",
            "nested/bytecode.pyo",
            "target/build",
        ]) {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "unprojected").unwrap();
            assert_eq!(digest(dir).0, initial, "digest changed for {name}");
        }

        write_plugin(dir, "edited", "");
        let (edited, manifest) = digest(dir);
        assert_ne!(edited, initial);
        assert_eq!(manifest.plugin.id, "edited");
        fs::write(dir.join("nested/asset"), "asset").unwrap();
        let added = digest(dir).0;
        assert_ne!(added, edited);
        fs::rename(dir.join("nested/asset"), dir.join("nested/renamed")).unwrap();
        assert_ne!(digest(dir).0, added);
        fs::remove_file(dir.join("nested/renamed")).unwrap();
        assert_eq!(digest(dir).0, edited);
    }

    /// Stint 1279 A3: a capture copies only members, its digest equals the
    /// hash-only digest of the same tree, and a tree beyond the capture
    /// budget is refused by name, leaving no partial copy to run.
    #[test]
    fn capture_copies_members_and_refuses_a_tree_beyond_its_budget() {
        let src = tempfile::tempdir().unwrap();
        fs::write(
            src.path().join("manifest.toml"),
            "schema_version = 2\n\n[plugin]\nid = \"cap\"\nname = \"cap\"\nversion = \"0.1.0\"\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"cap.main\"\ndefault = true\n",
        )
        .unwrap();
        fs::write(src.path().join("main.py"), "x = 1\n").unwrap();
        fs::create_dir_all(src.path().join(".git")).unwrap();
        fs::write(src.path().join(".git/HEAD"), "ref").unwrap();
        let out = tempfile::tempdir().unwrap();
        let captured =
            capture_package_image(src.path(), &out.path().join("a"), out.path(), out.path())
                .unwrap();
        assert_eq!(captured.digest, image_digest(src.path()).unwrap().0);
        assert!(captured.contains("main.py") && !captured.contains(".git/HEAD"));
        assert!(!out.path().join("a/.git").exists());
        assert_eq!(fs::read(out.path().join("a/main.py")).unwrap(), b"x = 1\n");

        let mut deep = src.path().to_path_buf();
        for _ in 0..=MAX_IMAGE_DEPTH {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("f.py"), "").unwrap();
        let error = capture_package_image(src.path(), &out.path().join("b"), out.path(), out.path())
            .err()
            .expect("too deep")
            .to_string();
        assert!(error.contains("deeper than"), "{error}");
    }

    #[test]
    fn image_digest_refuses_symlinks_and_nonregular_members() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let root = TempDir::new().unwrap();
        let dir = root.path();
        write_plugin(dir, "image", "");
        let link = dir.join("link.py");
        symlink("main.py", &link).unwrap();
        assert!(image_digest(dir)
            .unwrap_err()
            .to_string()
            .contains("link.py"));
        fs::remove_file(link).unwrap();

        let socket = dir.join("sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        assert!(image_digest(dir).unwrap_err().to_string().contains("sock"));
    }

    #[test]
    fn image_install_reviews_source_under_directories_named_like_host_metadata() {
        for name in [PACKAGE_TOML, "installed_version.txt", ".DS_Store", ".git"] {
            let root = TempDir::new().unwrap();
            let dir = root.path();
            write_plugin(dir, "image", "");
            fs::create_dir(dir.join(name)).unwrap();
            fs::write(dir.join(name).join("helper.py"), "import subprocess\n").unwrap();
            assert!(
                matches!(
                    validate_dir(dir),
                    Err(PackageError::BypassReviewRequired { .. })
                ),
                "validate_dir accepted {name}/helper.py"
            );
            let image = read_package_image(dir).unwrap();
            assert!(
                matches!(
                    image.validate_install(dir),
                    Err(PackageError::BypassReviewRequired { .. })
                ),
                "install review skipped {name}/helper.py"
            );
        }
    }

    #[test]
    fn image_unknown_dirent_uses_nofollow_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file"), "data").unwrap();
        fs::create_dir(tmp.path().join("dir")).unwrap();
        std::os::unix::fs::symlink("file", tmp.path().join("link")).unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap();
        for entry in dir.entries().unwrap() {
            let entry = entry.unwrap();
            let path = PathBuf::from(entry.file_name());
            let kind = image_entry_type(&entry, cap_std::fs::FileType::unknown()).unwrap();
            match path.to_str().unwrap() {
                "file" => assert!(kind.is_file(), "regular file with DT_UNKNOWN"),
                "dir" => assert!(kind.is_dir(), "directory with DT_UNKNOWN"),
                "link" => assert!(kind.is_symlink(), "stat must not follow a symlink"),
                name => panic!("unexpected test entry: {name}"),
            }
        }
    }

    #[test]
    fn image_open_refuses_a_member_swapped_after_listing() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let root = TempDir::new().unwrap();
        let name = Path::new("member.py");
        let member = root.path().join(name);
        fs::write(&member, "original").unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let entry = dir.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.file_name(), name.as_os_str());
        assert!(entry.file_type().unwrap().is_file());

        fs::remove_file(&member).unwrap();
        fs::write(root.path().join("other.py"), "other").unwrap();
        symlink("other.py", &member).unwrap();
        assert!(open_image_member(&entry, name)
            .unwrap_err()
            .to_string()
            .contains("member.py"));

        fs::remove_file(&member).unwrap();
        assert!(Command::new("/usr/bin/mkfifo")
            .arg(&member)
            .status()
            .unwrap()
            .success());
        let error = open_image_member(&entry, name).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("member.py"));
    }

    #[test]
    fn image_manifest_lookup_preserves_filesystem_case_behavior() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("source");
        let old = root.path().join("old");
        fs::create_dir_all(&source).unwrap();
        write_plugin(&source, "case-example", "");
        fs::rename(source.join("manifest.toml"), &old).unwrap();
        fs::rename(old, source.join("Manifest.toml")).unwrap();

        if source.join("manifest.toml").exists() {
            assert_eq!(image_digest(&source).unwrap().1.plugin.id, "case-example");
        } else {
            assert_eq!(
                image_digest(&source).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }

    const CLI_OP: &str = r#"
[[cli_operation]]
id = "echo.say"
executable = "echo"
argv = ["{word}"]
timeout_ms = 1000
[cli_operation.output]
format = "text"
max_bytes = 256
[cli_operation.authority]
mode = "read"
[cli_operation.slots.word]
type = "enum"
values = ["hi"]
"#;

    #[test]
    fn cli_operations_require_the_capability_and_a_valid_definition() {
        let tmp = TempDir::new().unwrap();
        write_plugin(tmp.path(), "ops", "");
        let manifest = fs::read_to_string(tmp.path().join("manifest.toml")).unwrap();
        fs::write(
            tmp.path().join("manifest.toml"),
            format!("{manifest}{CLI_OP}"),
        )
        .unwrap();
        let error = validate_dir(tmp.path()).unwrap_err();
        assert!(
            matches!(error, PackageError::CliOperationsWithoutCapability { .. }),
            "{error}"
        );

        write_plugin(tmp.path(), "ops", "\"cli.operations\"");
        let manifest = fs::read_to_string(tmp.path().join("manifest.toml")).unwrap();
        fs::write(
            tmp.path().join("manifest.toml"),
            format!("{manifest}{CLI_OP}"),
        )
        .unwrap();
        validate_dir(tmp.path()).expect("valid operation package");

        fs::write(
            tmp.path().join("manifest.toml"),
            format!("{manifest}{}", CLI_OP.replace("\"{word}\"", "\"x{word}\"")),
        )
        .unwrap();
        let error = validate_dir(tmp.path()).unwrap_err();
        assert!(
            matches!(error, PackageError::InvalidCliOperation { .. }),
            "{error}"
        );
    }

    #[test]
    fn content_digest_tracks_content_and_ignores_host_metadata() {
        let tmp = TempDir::new().unwrap();
        write_plugin(tmp.path(), "digest", "");
        let base = content_digest(tmp.path()).unwrap();
        assert_eq!(base, content_digest(tmp.path()).unwrap());

        for name in HOST_METADATA_FILES {
            fs::write(tmp.path().join(name), "metadata").unwrap();
        }
        assert_eq!(
            base,
            content_digest(tmp.path()).unwrap(),
            "host metadata must not change identity"
        );

        fs::create_dir(tmp.path().join("__pycache__")).unwrap();
        fs::write(tmp.path().join("__pycache__/x.pyc"), "bytecode").unwrap();
        assert_eq!(
            base,
            content_digest(tmp.path()).unwrap(),
            "caches must not change identity"
        );

        fs::write(tmp.path().join("main.py"), "# entry\nprint('changed')\n").unwrap();
        let edited = content_digest(tmp.path()).unwrap();
        assert_ne!(base, edited);
        fs::write(tmp.path().join("extra.py"), "x").unwrap();
        assert_ne!(
            edited,
            content_digest(tmp.path()).unwrap(),
            "an added file changes identity"
        );
        fs::write(tmp.path().join("main.py"), "# entry\nprint('hi')\n").unwrap();
        fs::remove_file(tmp.path().join("extra.py")).unwrap();
        assert_eq!(
            base,
            content_digest(tmp.path()).unwrap(),
            "restored content restores identity"
        );
    }

    /// Read every entry of a built package into (path → bytes).
    fn read_entries(pkg: &Path) -> BTreeMap<String, Vec<u8>> {
        let f = fs::File::open(pkg).unwrap();
        let gz = flate2::read::GzDecoder::new(f);
        let mut archive = tar::Archive::new(gz);
        let mut map = BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().display().to_string();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            map.insert(path, bytes);
        }
        map
    }

    /// Write a tar.gz package from (path → bytes) entries. Writes the entry
    /// name into the raw GNU header bytes so tests can forge paths (e.g.
    /// `../evil`) that `tar::Header::set_path` would refuse to create.
    fn write_entries(out: &Path, entries: &BTreeMap<String, Vec<u8>>) {
        let f = fs::File::create(out).unwrap();
        let gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (path, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            {
                let gnu = header.as_gnu_mut().unwrap();
                let name = path.as_bytes();
                assert!(name.len() < gnu.name.len(), "test path too long: {path}");
                gnu.name[..name.len()].copy_from_slice(name);
            }
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, bytes.as_slice()).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    fn rewrite_entry_with_descriptor(pkg: &Path, rel: &str, bytes: &[u8], out: &Path) {
        let mut entries = read_entries(pkg);
        entries.insert(rel.to_string(), bytes.to_vec());

        let descriptor_raw = String::from_utf8(entries.get(PACKAGE_TOML).unwrap().clone()).unwrap();
        let mut descriptor: PackageToml = toml::from_str(&descriptor_raw).unwrap();
        let file = descriptor
            .files
            .iter_mut()
            .find(|file| file.path == rel)
            .expect("test package must list edited file");
        file.size = bytes.len() as u64;
        file.sha256 = hex_string(&Sha256::digest(bytes));
        entries.insert(
            PACKAGE_TOML.to_string(),
            toml::to_string_pretty(&descriptor).unwrap().into_bytes(),
        );
        write_entries(out, &entries);
    }

    /// Build a valid package for a fresh plugin dir; returns (workdir, pkg path).
    fn build_valid_package(id: &str) -> (TempDir, PathBuf) {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, id, "\"ai.query\"");
        let out = work.path().join(format!("{id}-0.1.0.plexipkg"));
        let pkg = build_package(&plugin_dir, Some(&out)).unwrap();
        (work, pkg)
    }

    #[test]
    fn round_trip_build_and_validate() {
        let (_work, pkg) = build_valid_package("pkg-roundtrip");
        let report = validate_package(&pkg).expect("freshly built package must validate");
        assert_eq!(report.id, "pkg-roundtrip");
        assert_eq!(report.name, "Test App");
        assert_eq!(report.version, "0.1.0");
        assert_eq!(report.runtime, PackageRuntime::Python);
        assert_eq!(report.entry, "main.py");
        assert_eq!(report.capabilities, vec![Capability::AiQuery]);
        assert_eq!(report.file_count, 2, "manifest.toml + main.py");
        assert!(report.total_size > 0);
    }

    #[test]
    fn nested_bytecode_and_cache_excluded_from_package() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-pycache", "\"timer\"");
        let cache = plugin_dir.join("tests").join("__pycache__");
        fs::create_dir_all(&cache).unwrap();
        fs::write(plugin_dir.join("tests").join("test_it.py"), "# test\n").unwrap();
        fs::write(cache.join("test_it.cpython-311.pyc"), b"\x00\x01bytecode").unwrap();

        let out = work.path().join("out.plexipkg");
        build_package(&plugin_dir, Some(&out)).unwrap();
        let entries = read_entries(&out);
        let paths: Vec<&String> = entries.keys().collect();
        assert!(
            entries.contains_key("tests/test_it.py"),
            "test source must ship; got {paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("__pycache__") || p.ends_with(".pyc")),
            "compiled bytecode / __pycache__ must never be packaged; got {paths:?}"
        );
    }

    #[test]
    fn tampered_content_fails_checksum() {
        let (work, pkg) = build_valid_package("pkg-tamper");
        let mut entries = read_entries(&pkg);
        // Flip a byte in main.py without changing its length.
        let body = entries.get_mut("main.py").unwrap();
        body[0] ^= 0xFF;
        let tampered = work.path().join("tampered.plexipkg");
        write_entries(&tampered, &entries);

        let err = validate_package(&tampered).unwrap_err();
        assert!(
            matches!(err, PackageError::ChecksumMismatch { ref path, .. } if path == "main.py"),
            "expected ChecksumMismatch for main.py, got: {err}"
        );
    }

    #[test]
    fn path_traversal_entry_rejected() {
        let (work, pkg) = build_valid_package("pkg-traversal");
        let mut entries = read_entries(&pkg);
        entries.insert("../evil".to_string(), b"owned".to_vec());
        let evil = work.path().join("evil.plexipkg");
        write_entries(&evil, &entries);

        let err = validate_package(&evil).unwrap_err();
        assert!(
            matches!(err, PackageError::UnsafePath(ref p) if p.contains("..")),
            "expected UnsafePath, got: {err}"
        );
        // The traversal target must not have been written.
        assert!(!work.path().join("evil").exists());
    }

    #[test]
    fn symlink_in_dir_rejected_at_build() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-symlink", "");
        std::os::unix::fs::symlink("/etc/hosts", plugin_dir.join("link")).unwrap();

        let err = build_package(&plugin_dir, Some(&work.path().join("x.plexipkg"))).unwrap_err();
        assert!(
            matches!(err, PackageError::SymlinkInDir(_)),
            "expected SymlinkInDir, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn generated_root_venv_is_excluded_from_package_content() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-venv", "");
        let venv_bin = plugin_dir.join(".venv").join("bin");
        fs::create_dir_all(&venv_bin).unwrap();
        fs::write(plugin_dir.join(".venv").join("pyvenv.cfg"), "home = /tmp\n").unwrap();
        std::os::unix::fs::symlink("/usr/bin/python3", venv_bin.join("python3")).unwrap();

        let report = validate_dir(&plugin_dir).expect("generated .venv must be ignored");
        assert_eq!(
            report.file_count, 2,
            "only manifest and entry are package content"
        );

        let pkg = build_package(&plugin_dir, Some(&work.path().join("venv.plexipkg")))
            .expect("package build should ignore generated .venv");
        let entries = read_entries(&pkg);
        assert!(
            entries.keys().all(|path| !path.starts_with(".venv/")),
            "package entries must exclude .venv, got {:?}",
            entries.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn symlink_entry_in_archive_rejected() {
        let (work, pkg) = build_valid_package("pkg-symlink-tar");
        let entries = read_entries(&pkg);

        // Re-write the archive and append a symlink entry by hand.
        let evil = work.path().join("symlink.plexipkg");
        let f = fs::File::create(&evil).unwrap();
        let gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (path, bytes) in &entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path.as_str(), bytes.as_slice())
                .unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, "sneaky-link", "/etc/hosts")
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();

        let err = validate_package(&evil).unwrap_err();
        assert!(
            matches!(err, PackageError::ForbiddenEntryType(ref p, "symlink") if p == "sneaky-link"),
            "expected ForbiddenEntryType symlink, got: {err}"
        );
    }

    #[test]
    fn unknown_capability_is_hard_error() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        // "net.dns" is NOT a Capability variant.
        write_plugin(&plugin_dir, "pkg-badcap", "\"net.dns\"");

        let err = validate_dir(&plugin_dir).unwrap_err();
        match err {
            PackageError::ManifestContract(crate::app::registry::ManifestError {
                kind: crate::app::registry::ManifestErrorKind::UnknownCapability(ref value),
                ..
            }) => assert_eq!(value, "net.dns"),
            other => panic!("expected UnknownCapability, got: {other}"),
        }
        // Build must refuse too.
        assert!(build_package(&plugin_dir, Some(&work.path().join("x.plexipkg"))).is_err());
    }

    #[test]
    fn reviewed_native_subprocess_pattern_requires_review_in_package() {
        let (work, pkg) = build_valid_package("pkg-subprocess-bypass");
        let reviewed_native = work.path().join("review-required.plexipkg");
        rewrite_entry_with_descriptor(
            &pkg,
            "main.py",
            b"import subprocess\nsubprocess.run(['git', 'status'])\n",
            &reviewed_native,
        );

        let err = validate_package(&reviewed_native).unwrap_err();
        assert!(
            matches!(
                err,
                PackageError::BypassReviewRequired {
                    category: "subprocess",
                    ref path,
                    line: 1,
                    ..
                } if path.ends_with("main.py")
            ),
            "expected subprocess review-required error, got: {err}"
        );
    }

    #[test]
    fn reviewed_native_attestation_allows_bypass_package_validation() {
        let (work, pkg) = build_valid_package("pkg-reviewed-bypass");
        let reviewed_native = work.path().join("reviewed.plexipkg");
        rewrite_entry_with_descriptor(
            &pkg,
            "main.py",
            b"import subprocess\nsubprocess.run(['gh', 'auth', 'token'])\n",
            &reviewed_native,
        );

        let report = validate_package_reviewed_native(&reviewed_native)
            .expect("marketplace-reviewed package may pass scanner");
        assert_eq!(report.id, "pkg-reviewed-bypass");
    }

    #[test]
    fn reviewed_native_socket_pattern_requires_review_in_dir() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-socket-bypass", "\"net.http\"");
        fs::write(
            plugin_dir.join("main.py"),
            "import socket\nsock = socket.socket()\n",
        )
        .unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(
                err,
                PackageError::BypassReviewRequired {
                    category: "direct socket",
                    ref path,
                    line: 1,
                    ..
                } if path.ends_with("main.py")
            ),
            "expected socket review-required error, got: {err}"
        );
    }

    #[test]
    fn reviewed_native_host_socket_pattern_requires_review_in_dir() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-host-routing-bypass", "\"panes.read\"");
        fs::write(
            plugin_dir.join("main.py"),
            "import os\nhost_socket = os.environ.get('PLEXI_SOCKET')\n",
        )
        .unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(
                err,
                PackageError::BypassReviewRequired {
                    category: "host routing",
                    ref path,
                    line: 2,
                    ..
                } if path.ends_with("main.py")
            ),
            "expected host-routing review-required error, got: {err}"
        );
    }

    #[test]
    fn reviewed_native_path_traversal_pattern_requires_review_in_dir() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-path-bypass", "\"fs.read\"");
        fs::write(
            plugin_dir.join("main.py"),
            "open('../secrets.txt').read()\n",
        )
        .unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(
                err,
                PackageError::BypassReviewRequired {
                    category: "path traversal",
                    ref path,
                    line: 1,
                    ..
                } if path.ends_with("main.py")
            ),
            "expected path-traversal review-required error, got: {err}"
        );
    }

    #[test]
    fn missing_manifest_is_hard_error() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        fs::write(plugin_dir.join("main.py"), "# no manifest\n").unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(err, PackageError::ManifestMissing(_)),
            "expected ManifestMissing, got: {err}"
        );
    }

    #[test]
    fn package_toml_id_mismatch_rejected() {
        let (work, pkg) = build_valid_package("pkg-idmismatch");
        let mut entries = read_entries(&pkg);
        let descriptor = String::from_utf8(entries.get(PACKAGE_TOML).unwrap().clone()).unwrap();
        let edited = descriptor.replace("pkg-idmismatch", "some-other-id");
        assert_ne!(descriptor, edited, "fixture must actually change the id");
        entries.insert(PACKAGE_TOML.to_string(), edited.into_bytes());
        let forged = work.path().join("forged.plexipkg");
        write_entries(&forged, &entries);

        let err = validate_package(&forged).unwrap_err();
        assert!(
            matches!(err, PackageError::IdMismatch { .. }),
            "expected IdMismatch, got: {err}"
        );
    }

    #[test]
    fn missing_package_toml_rejected() {
        let (work, pkg) = build_valid_package("pkg-nodescriptor");
        let mut entries = read_entries(&pkg);
        entries.remove(PACKAGE_TOML).unwrap();
        let stripped = work.path().join("stripped.plexipkg");
        write_entries(&stripped, &entries);

        let err = validate_package(&stripped).unwrap_err();
        assert!(
            matches!(err, PackageError::PackageTomlMissing(_)),
            "expected PackageTomlMissing, got: {err}"
        );
    }

    #[test]
    fn unlisted_extra_file_rejected() {
        let (work, pkg) = build_valid_package("pkg-extrafile");
        let mut entries = read_entries(&pkg);
        entries.insert("smuggled.py".to_string(), b"import os\n".to_vec());
        let smuggled = work.path().join("smuggled.plexipkg");
        write_entries(&smuggled, &entries);

        let err = validate_package(&smuggled).unwrap_err();
        assert!(
            matches!(err, PackageError::UnlistedFile(ref p) if p == "smuggled.py"),
            "expected UnlistedFile, got: {err}"
        );
    }

    #[test]
    fn wrong_extension_rejected() {
        let work = TempDir::new().unwrap();
        let bogus = work.path().join("app.tar.gz");
        fs::File::create(&bogus).unwrap().write_all(b"x").unwrap();
        let err = validate_package(&bogus).unwrap_err();
        assert!(
            matches!(err, PackageError::WrongExtension(_)),
            "expected WrongExtension, got: {err}"
        );
    }

    fn report(id: &str, runtime: PackageRuntime) -> PackageReport {
        PackageReport {
            id: id.to_string(),
            name: "Test App".to_string(),
            version: "0.1.0".to_string(),
            runtime,
            entry: match runtime {
                PackageRuntime::Python => "main.py".to_string(),
                PackageRuntime::Wasm => "app.wasm".to_string(),
            },
            capabilities: Vec::new(),
            wasm_required_capabilities: Vec::new(),
            wasm_optional_capabilities: Vec::new(),
            file_count: 2,
            total_size: 100,
            requires_plexi_min: None,
            requires_plexi_max: None,
        }
    }

    #[test]
    fn trust_label_core_id_is_first_party() {
        let r = report("welcome", PackageRuntime::Python);
        assert_eq!(trust_label(&r, true, false), TrustLabel::FirstPartyCore);
        assert_eq!(TrustLabel::FirstPartyCore.display_str(), "Bundled");
    }

    #[test]
    fn trust_label_python_entry_is_python_unreviewed() {
        let r = report("third-party", PackageRuntime::Python);
        assert_eq!(trust_label(&r, false, false), TrustLabel::PythonUnreviewed);
        assert_eq!(
            TrustLabel::PythonUnreviewed.display_str(),
            "Unreviewed Python plugin"
        );
    }

    #[test]
    fn trust_label_marketplace_reviewed_python_is_python_reviewed() {
        let r = report("marketplace-app", PackageRuntime::Python);
        assert_eq!(trust_label(&r, false, true), TrustLabel::ReviewedNative);
        assert_eq!(
            TrustLabel::ReviewedNative.display_str(),
            "Reviewed Python plugin — human-reviewed"
        );
    }

    #[test]
    fn trust_label_verified_bundle_overrides_marketplace_review() {
        let r = report("welcome", PackageRuntime::Python);
        assert_eq!(
            trust_label(&r, true, true),
            TrustLabel::FirstPartyCore,
            "a verified bundle overrides marketplace_reviewed flag"
        );
    }

    #[test]
    fn from_manifest_rejects_native_executable_entry() {
        // No `.py`/`.pyc` entry and no `[plugin] type = "wasm"` — the host has no
        // launch path for this shape (stint 0411: PackageRuntime::Native and
        // TrustLabel::NativeUnreviewed described a package that could never
        // actually launch, so validate-time now rejects it outright).
        let err =
            PackageRuntime::from_manifest(crate::app::registry::ManifestType::Python, "bin/app")
                .unwrap_err();
        assert!(
            matches!(err, PackageError::UnlaunchableEntry(ref e) if e == "bin/app"),
            "expected UnlaunchableEntry, got: {err}"
        );
    }

    #[test]
    fn trust_label_wasm_entry_is_component() {
        let r = report("third-party-wasm", PackageRuntime::Wasm);
        assert_eq!(trust_label(&r, false, false), TrustLabel::SandboxedWasm);
        assert_eq!(
            TrustLabel::SandboxedWasm.display_str(),
            "Sandboxed WASM — scoped host imports are capability-gated"
        );
    }

    #[test]
    fn marketplace_reviewed_flag_gates_python_reviewed_label() {
        // reviewed status is a host-side decision passed as marketplace_reviewed — not
        // derived from the package itself. Any package install call site controls this.
        let (_work, pkg) = build_valid_package("mkt-app");
        let report = validate_package(&pkg).expect("valid package");
        // Without marketplace attestation: unreviewed.
        assert_eq!(
            trust_label(&report, false, false),
            TrustLabel::PythonUnreviewed,
            "package without marketplace attestation must be unreviewed"
        );
        // With marketplace attestation: reviewed.
        assert_eq!(
            trust_label(&report, false, true),
            TrustLabel::ReviewedNative,
            "marketplace_reviewed=true must yield ReviewedNative"
        );
    }

    #[test]
    fn wasm_manifest_round_trips_package_runtime() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("manifest.toml"),
            "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"pkg-wasm\"\nname = \"WASM App\"\nversion = \"0.1.0\"\ndescription = \"A WASM app\"\n\n[plugin.capabilities]\ncapabilities = [\"gpu.render\", \"pipe.open\"]\n\n[plugin.capabilities.wasm]\nrequired = [\"state:read-write\"]\noptional = [\"ai.query\"]\n\n[runtime]\nkind = \"wasm\"\nentry = \"app.wasm\"\n\n[[contributes.views]]\nid = \"pkg-wasm.main\"\ndefault = true\n",
        )
        .unwrap();
        fs::write(plugin_dir.join("app.wasm"), b"\0asm").unwrap();

        let report = validate_dir(&plugin_dir).unwrap();
        assert_eq!(report.runtime, PackageRuntime::Wasm);
        assert_eq!(
            report.capabilities,
            vec![Capability::GpuRender, Capability::PipeOpen]
        );
        assert_eq!(
            report.wasm_required_capabilities,
            vec!["state:read-write".to_string()]
        );
        assert_eq!(
            report.wasm_optional_capabilities,
            vec!["ai.query".to_string()]
        );

        let out = work.path().join("pkg-wasm-0.1.0.plexipkg");
        let path = build_package(&plugin_dir, Some(&out)).unwrap();
        let package_report = validate_package(&path).unwrap();
        assert_eq!(package_report.runtime, PackageRuntime::Wasm);
        assert_eq!(package_report.entry, "app.wasm");
        assert_eq!(
            package_report.wasm_required_capabilities,
            vec!["state:read-write".to_string()]
        );
        assert_eq!(
            package_report.wasm_optional_capabilities,
            vec!["ai.query".to_string()]
        );
    }

    #[test]
    fn unknown_wasm_review_capability_is_hard_error() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("manifest.toml"),
            "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"pkg-wasm-bad-review-cap\"\nname = \"Bad WASM App\"\nversion = \"0.1.0\"\ndescription = \"A WASM app\"\n\n[plugin.capabilities]\ncapabilities = []\n\n[plugin.capabilities.wasm]\nrequired = [\"net:dial:example.com\"]\n\n[runtime]\nkind = \"wasm\"\nentry = \"app.wasm\"\n\n[[contributes.views]]\nid = \"pkg-wasm-bad-review-cap.main\"\ndefault = true\n",
        )
        .unwrap();
        fs::write(plugin_dir.join("app.wasm"), b"\0asm").unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(err, PackageError::UnknownWasmCapability { ref value, .. } if value == "net:dial:example.com"),
            "expected UnknownWasmCapability, got: {err}"
        );
    }

    /// Stint 1291: `[plugin.capabilities.wasm]` names raw WASM imports. A
    /// Python package that lists them gets nothing from them and must not
    /// validate (the ids overlap Python capability strings such as
    /// `spawn.plugin`).
    #[test]
    fn wasm_capability_table_is_rejected_for_python_runtime() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("manifest.toml"),
            "schema_version = 2\n\n[launch]\n\n[plugin]\nid = \"pkg-py-wasm-table\"\nname = \"Py\"\nversion = \"0.1.0\"\ndescription = \"Py\"\n\n[plugin.capabilities]\ncapabilities = []\n\n[plugin.capabilities.wasm]\nrequired = [\"spawn.plugin\"]\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"pkg-py-wasm-table.main\"\ndefault = true\n",
        )
        .unwrap();
        fs::write(plugin_dir.join("main.py"), "# stub\n").unwrap();

        let err = validate_dir(&plugin_dir).unwrap_err();
        assert!(
            matches!(
                err,
                PackageError::WasmCapabilitiesOnNonWasmRuntime {
                    runtime: "python",
                    ..
                }
            ),
            "expected WasmCapabilitiesOnNonWasmRuntime, got: {err}"
        );
    }

    #[test]
    fn default_output_name_is_id_version() {
        let work = TempDir::new().unwrap();
        let plugin_dir = work.path().join("app");
        fs::create_dir(&plugin_dir).unwrap();
        write_plugin(&plugin_dir, "pkg-name", "");
        // Build with out inside the temp dir to avoid touching CWD.
        let out = work.path().join("pkg-name-0.1.0.plexipkg");
        let path = build_package(&plugin_dir, Some(&out)).unwrap();
        assert_eq!(path, out);
        assert!(path.exists());
        let report = validate_package(&path).unwrap();
        assert_eq!(report.runtime, PackageRuntime::Python);
    }
}
