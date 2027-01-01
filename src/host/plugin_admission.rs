//! Which plugin code the host starts, and which install sources are accepted
//! (stint 1398).
//!
//! Until third-party installs open, Plexi runs only plugins bundled with it
//! and the person's own plugins. Discovery decides nothing: the registry lists
//! every structurally valid plugin. Whether one may run is decided once, when
//! a live guest starts, by [`PluginAdmission::start_live_plugin`]. It resolves
//! the decision against the profile's current grants and hands the start an
//! [`AdmittedPlugin`]: the only value the live Python and WASM constructors
//! accept, and the only source of the id, root and entry they run.
//!
//! - A profile install root holding a bundled id runs when its files match the
//!   copy built into this binary (the packager's file selection); otherwise it
//!   is refused with a reinstall hint. Other profile installs need one Allow
//!   in the Plexi window for the exact image in its install folder.
//! - Other plugins need trust for the folder holding them (a standalone
//!   component's own folder). Folder trust cannot override a bundled id, an
//!   occupied profile slot, or a different owner discovered in the workspace.
//!
//! Folder trust permits later edits to start. Each start carries the
//! host-derived [`GuestOrigin::package`], and a remembered allow answers only the
//! package it was given to (stint 1279 A2b). The guest runs a [`PluginImage`]:
//! a host-private copy of the package captured at its start, from the same
//! bytes the package digest hashes, so an edit, a lazy import or a `.pyc`
//! placed after the start runs nothing unreviewed (stint 1279 A3).
//!
//! Every install source passes [`admit_install_source`]: bundled (`local:`)
//! sources and local folders install; git, marketplace and package-file
//! sources are refused before anything is fetched. No setting turns them on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::registry::{ManifestType, PluginRegistry, RegistrySource, ResolvedPlugin};
use crate::broker::gate::{AdmitRequest, PermissionMonitor, PluginStartDecision};
use crate::broker::principal::Principal;
use crate::broker::{ActorScope, TargetType};
use crate::host::guest_text::shown;

/// Broker tool for loading one installed copy from the profile.
pub(crate) const LOAD_INSTALLED_TOOL: &str = "plugin.load";
/// Broker tool for trusting one folder of plugins.
pub(crate) const TRUST_FOLDER_TOOL: &str = "plugin.trust_folder";

/// Why a plugin was not admitted. Each message names what was refused, why,
/// and where to change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// A git, marketplace or package-file install source.
    RemoteSource { source: String },
    /// A workspace or path tree that reuses the id of a bundled plugin.
    ShadowsBundled { id: String, dir: PathBuf },
    /// Another tree owns this id in the profile or workspace registry.
    IdOwned {
        id: String,
        owner_dir: PathBuf,
        dir: PathBuf,
        source: RegistrySource,
    },
    /// A local install that would replace a bundled plugin with other files.
    InstallOverBundled { id: String, dir: PathBuf },
    /// A profile install the person has not allowed.
    NotAllowed { id: String, dir: PathBuf },
    /// A plugin in a folder the person has not trusted.
    UntrustedFolder { id: String, folder: PathBuf },
    /// The person denied this plugin or folder and that denial is stored.
    Denied { id: String, dir: PathBuf },
    /// The path names no single plugin (the profile plugins folder itself).
    NotAPlugin {
        id: String,
        dir: PathBuf,
        error: String,
    },
    /// This process has no permission monitor, so it cannot read admissions.
    NotHost { id: String, dir: PathBuf },
}

/// How a copy whose id is taken runs as its own plugin. Tool names need no
/// change: they register under the pane's plugin id (stint 2095 probe).
const RUN_AS_OWN_PLUGIN: &str = "To run it as its own plugin, change [plugin] id and the \
     prefix of every contributes.views and contributes.commands id in its manifest.toml \
     to the new id.";

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RemoteSource { source } => write!(
                f,
                "refused to install from '{}': this Plexi release installs only plugins \
                 bundled with it (local:<name>) and plugin folders on this computer \
                 (`plugin install ./path`). Git, marketplace and .plexipkg sources stay off \
                 until third-party installs open; no setting turns them on.",
                shown(source)
            ),
            Self::ShadowsBundled { id, dir } => write!(
                f,
                "plugin '{}' at {} was not loaded: it uses the id of a plugin bundled with \
                 Plexi, and a workspace or folder plugin cannot replace a bundled one. \
                 {RUN_AS_OWN_PLUGIN}",
                shown(id),
                dir.display()
            ),
            Self::IdOwned {
                id,
                owner_dir,
                dir,
                source: RegistrySource::Global,
            } => write!(
                f,
                "{} was not loaded: '{}' belongs to the plugin installed at {}. Remove this \
                 copy or uninstall the installed plugin. {RUN_AS_OWN_PLUGIN}",
                shown(&dir.to_string_lossy()),
                shown(id),
                shown(&owner_dir.to_string_lossy())
            ),
            Self::IdOwned {
                id, owner_dir, dir, ..
            } => write!(
                f,
                "{} was not loaded: '{}' is owned by the workspace plugin at {}. Open it by \
                 id instead. {RUN_AS_OWN_PLUGIN}",
                shown(&dir.to_string_lossy()),
                shown(id),
                shown(&owner_dir.to_string_lossy())
            ),
            Self::InstallOverBundled { id, dir } => write!(
                f,
                "refused to install {} as '{}': that id or its install folder belongs to a \
                 plugin bundled with Plexi (ids differing only in case share a folder on \
                 macOS) and these files differ from it, so nothing was changed. \
                 {RUN_AS_OWN_PLUGIN}",
                dir.display(),
                shown(id)
            ),
            Self::NotAllowed { id, dir, .. } => write!(
                f,
                "plugin '{}' at {} was not loaded: it is not bundled with Plexi and has not \
                 been allowed. Allow it in the Plexi window (Cmd+I).",
                shown(id),
                dir.display()
            ),
            Self::UntrustedFolder { id, folder } => write!(
                f,
                "plugin '{}' was not loaded: plugins in {} are not trusted. Trust the folder \
                 in the Plexi window (Cmd+I).",
                shown(id),
                folder.display()
            ),
            Self::Denied { id, dir } => write!(
                f,
                "plugin '{}' at {} was not loaded: you denied it. Change that in the \
                 Permissions plugin or with `plexi permissions list`.",
                shown(id),
                dir.display()
            ),
            Self::NotAPlugin { id, dir, error } => write!(
                f,
                "plugin '{}' at {} was not loaded: {error}",
                shown(id),
                dir.display()
            ),
            Self::NotHost { id, dir } => write!(
                f,
                "plugin '{}' at {} was not loaded: only the Plexi host can check whether it \
                 was allowed",
                shown(id),
                dir.display()
            ),
        }
    }
}

/// Where an install would come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallSource<'a> {
    /// `local:<name>`, extracted from this binary.
    Bundled(&'a str),
    /// A plugin folder on this computer.
    Folder(&'a Path),
    /// `github:`, `git+...`, or a pack entry naming either.
    Git(&'a str),
    /// A bare id resolved through the marketplace.
    Marketplace(&'a str),
    /// A `.plexipkg` file.
    PackageFile(&'a Path),
}

/// The one decision on install sources. Callers refuse before any network
/// access or file write.
pub(crate) fn admit_install_source(source: InstallSource<'_>) -> Result<(), Refusal> {
    let refused = match source {
        InstallSource::Bundled(_) | InstallSource::Folder(_) => return Ok(()),
        InstallSource::Git(spec) | InstallSource::Marketplace(spec) => spec.to_string(),
        InstallSource::PackageFile(path) => path.display().to_string(),
    };
    let refusal = Refusal::RemoteSource { source: refused };
    log::info!("plugin_admission: install refused: {refusal}");
    Err(refusal)
}

/// Discovery never lets a workspace plugin own a bundled plugin's id, trusted
/// folder or not and identical bytes or not: the bundled entry always wins.
/// The CLI inventory applies this too.
pub(crate) fn reserved_id(id: &str, plugin_dir: &Path) -> Result<(), Refusal> {
    if crate::cli::install_host::is_bundled_plugin_id(id) {
        return Err(Refusal::ShadowsBundled {
            id: id.to_string(),
            dir: plugin_dir.to_path_buf(),
        });
    }
    Ok(())
}

/// The refusal for a profile copy of a bundled id whose files differ from the
/// shipped copy, naming the command that repairs it.
fn changed_bundled(id: &str, dir: &Path) -> Refusal {
    Refusal::NotAPlugin {
        id: id.to_string(),
        dir: dir.to_path_buf(),
        error: format!(
            "it uses the id of a plugin bundled with Plexi but differs from the copy shipped \
             with this version; `{} plugin install local:{id}` replaces it with the shipped copy",
            crate::cli::setup::cli_name()
        ),
    }
}

/// A profile record may own a bundled id, and so its views, only from the
/// designated install root `<profile plugins>/<id>`: a real folder (not a
/// link) holding the shipped files. Checked before the registry indexes it, so
/// a link or a duplicate record can never supply the owner.
pub(crate) fn verify_reserved_profile_entry(
    id: &str,
    entry_dir: &Path,
    profile_plugins: &Path,
) -> Result<(), Refusal> {
    if !crate::cli::install_host::is_bundled_plugin_id(id) {
        return Ok(());
    }
    let is_link = std::fs::symlink_metadata(entry_dir)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(true);
    if entry_dir != profile_plugins.join(id) || is_link {
        return reserved_id(id, entry_dir);
    }
    if crate::cli::install_host::matches_bundled_plugin(id, entry_dir) {
        return Ok(());
    }
    Err(changed_bundled(id, entry_dir))
}

/// A local folder may install under a bundled plugin's id only when it is that
/// plugin, byte for byte: anything else would replace a working bundled copy
/// with one that is refused at launch.
///
/// An id that differs from a bundled one only in case is refused on every
/// volume: on a case-insensitive one it names the same folder, even before the
/// bundled plugin is seeded. A destination that already resolves to another
/// bundled install (a link) is refused too.
pub(crate) fn admit_local_install(
    id: &str,
    source: &Path,
    profile_plugins: &Path,
) -> Result<(), Refusal> {
    use crate::cli::install_host::{bundled_id_ignoring_case, matches_bundled_plugin};
    let conflicts = match bundled_id_ignoring_case(id) {
        Some(bundled) if bundled == id => !matches_bundled_plugin(id, source),
        Some(_) => true,
        None => false,
    };
    let plugins = crate::platform::path::canonical_or_self(profile_plugins);
    let aliases_bundled = std::fs::canonicalize(profile_plugins.join(id))
        .ok()
        .filter(|actual| actual.parent() == Some(plugins.as_path()))
        .and_then(|actual| {
            let name = actual.file_name()?.to_str()?;
            bundled_id_ignoring_case(name)
        })
        .is_some_and(|bundled| bundled != id);
    if conflicts || aliases_bundled {
        let refusal = Refusal::InstallOverBundled {
            id: id.to_string(),
            dir: source.to_path_buf(),
        };
        log::info!("plugin_admission: install refused: {refusal}");
        return Err(refusal);
    }
    log::info!(
        "plugin_admission: local install admitted: {} from {}",
        shown(id),
        source.display()
    );
    Ok(())
}

/// Why a live start was admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    /// A profile install root identical to the copy built into this binary.
    Bundled,
    /// The person allowed this installed image in the profile.
    ProfileAllow,
    /// The person trusted the folder holding the plugin.
    TrustedFolder,
}

/// Who a live guest is, as the host verified it when the guest started (stint
/// 1733): owner, runtime, canonical root and entry, and why it was admitted.
/// Fixed at construction and never re-read from disk, so a later link change
/// or edit cannot change who the host takes a running guest to be. Only a
/// spent permit produces one; every identity decision about a live guest
/// (bridge, tool names, pane reuse) reads this value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestOrigin {
    owner: String,
    kind: ManifestType,
    root: PathBuf,
    entry: PathBuf,
    basis: Basis,
    command_handlers: BTreeMap<String, String>,
    package: String,
    image: Arc<PluginImage>,
}

impl GuestOrigin {
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
    pub(crate) fn entry(&self) -> &Path {
        &self.entry
    }

    /// The host-derived package this guest was started from: its image digest
    /// and canonical root (see [`package_key`]). Grant rows for plugin
    /// capabilities bind it, so another tree or an edit is another principal.
    pub(crate) fn package(&self) -> &str {
        &self.package
    }

    /// The captured image this guest runs. Its folder lives as long as the
    /// guest's origin does.
    pub(crate) fn image(&self) -> &PluginImage {
        &self.image
    }

    /// Command IDs and handlers from the manifest admitted for this start.
    pub(crate) fn command_handlers(&self) -> &BTreeMap<String, String> {
        &self.command_handlers
    }

    /// Why this guest was admitted, for tests that assert or reuse it.
    #[cfg(test)]
    pub(crate) fn basis(&self) -> Basis {
        self.basis
    }

    /// Whether this guest is the copy bundled with Plexi, verified at its
    /// designated profile root when it started. Not content binding: stint
    /// 1279 replaces this with a binding to the bytes the guest runs.
    pub(crate) fn is_bundled(&self) -> bool {
        self.basis == Basis::Bundled
    }

    /// Only the verified bundled copy can act under a reserved id.
    pub(crate) fn owns_declared_id(&self) -> bool {
        self.is_bundled() || !crate::cli::install_host::is_bundled_plugin_id(&self.owner)
    }
}

/// Permission to start one live guest, minted only by
/// [`PluginAdmission::start_live_plugin`] and consumed by the live Python and
/// WASM constructors, which take the plugin's identity only from it. Private
/// fields, no `Clone`, no deserialisation; its lifetime ends with the
/// synchronous start. While it lives the broker's admission lock is held for a
/// granted start, so a revoke cannot land between the decision and the start.
pub(crate) struct AdmittedPlugin<'start> {
    origin: GuestOrigin,
    _commit: Option<std::sync::MutexGuard<'start, ()>>,
}

impl AdmittedPlugin<'_> {
    pub(crate) fn owner(&self) -> &str {
        &self.origin.owner
    }
    pub(crate) fn package(&self) -> &str {
        &self.origin.package
    }
    pub(crate) fn kind(&self) -> ManifestType {
        self.origin.kind
    }
    pub(crate) fn root(&self) -> &Path {
        &self.origin.root
    }
    pub(crate) fn entry(&self) -> &Path {
        &self.origin.entry
    }
    /// The captured image this start runs.
    pub(crate) fn image(&self) -> &PluginImage {
        &self.origin.image
    }
    /// Why this start was admitted, for tests that assert the basis.
    #[cfg(test)]
    pub(crate) fn basis(&self) -> Basis {
        self.origin.basis
    }

    /// Spend the permit at the start it was minted for. Every live guest start
    /// passes through here, so tests count starts by it. The returned value
    /// keeps the admission lock until the caller has started the guest.
    pub(crate) fn commit<'s>(self) -> CommittedStart<'s>
    where
        Self: 's,
    {
        log::info!(
            "plugin_admission: starting {} from {} ({:?})",
            shown(&self.origin.owner),
            self.origin.entry.display(),
            self.origin.basis
        );
        #[cfg(test)]
        GUEST_STARTS.with(|starts| starts.set(starts.get() + 1));
        CommittedStart {
            origin: self.origin,
            _commit: self._commit,
        }
    }
}

/// What a spent permit names: the origin of the guest it starts. Drop it once
/// the guest has started; that ends the start's hold on the admission lock.
pub(crate) struct CommittedStart<'start> {
    pub origin: GuestOrigin,
    _commit: Option<std::sync::MutexGuard<'start, ()>>,
}

#[cfg(test)]
thread_local! {
    static GUEST_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Live guest starts committed on this test thread.
#[cfg(test)]
pub(crate) fn guest_starts_for_test() -> usize {
    GUEST_STARTS.with(std::cell::Cell::get)
}

/// The grant subject a start needs.
enum Subject {
    /// The installed image captured for this start.
    Copy {
        id: String,
        dir: PathBuf,
        package: String,
    },
    /// Any other tree: the folder holding it.
    Folder { id: String, folder: PathBuf },
}

impl Subject {
    fn principal(&self) -> Principal {
        match self {
            Self::Copy { id, .. } => Principal::plugin(id.clone(), None),
            Self::Folder { .. } => Principal::LocalUser,
        }
    }

    fn admit_request<'a>(
        &'a self,
        profile_plugins: &'a Path,
        principal: &'a Principal,
    ) -> AdmitRequest<'a> {
        let (tool, workspace_root, package_id) = match self {
            Self::Copy { package, .. } => (LOAD_INSTALLED_TOOL, profile_plugins, package.as_str()),
            Self::Folder { folder, .. } => (TRUST_FOLDER_TOOL, folder.as_path(), ""),
        };
        AdmitRequest {
            call_id: "",
            tool,
            input_json: "{}",
            principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root,
            context_id: 0,
            package_id,
            instance_id: 0,
            target_type: TargetType::Package,
        }
    }

    /// Name the installed copy or the folder covered by a load decision.
    fn ask(&self) -> crate::broker::ask::Ask {
        use crate::broker::ask::{Ask, Fact, Plugins, Scope};
        match self {
            Self::Copy { id, dir, package } => {
                let mut ask = Ask::new(vec![Scope::Load {
                    plugins: Plugins::Id(id.clone()),
                    path: dir.clone(),
                }]);
                // Two versions can be awaiting a decision at the same path.
                let digest = package.split_once(':').map_or(package.as_str(), |(_, hash)| hash);
                ask.facts.push(Fact::PluginImage {
                    fingerprint: digest.chars().take(12).collect(),
                });
                ask
            }
            Self::Folder { id, folder } => {
                let mut ask = Ask::new(vec![Scope::Load {
                    plugins: Plugins::Every,
                    path: folder.clone(),
                }]);
                ask.facts.push(Fact::AskedToLoad { plugin: id.clone() });
                ask
            }
        }
    }

    fn waiting(&self) -> Refusal {
        match self {
            Self::Copy { id, dir, .. } => Refusal::NotAllowed {
                id: id.clone(),
                dir: dir.clone(),
            },
            Self::Folder { id, folder } => Refusal::UntrustedFolder {
                id: id.clone(),
                folder: folder.clone(),
            },
        }
    }

    fn denied(&self) -> Refusal {
        let (id, dir) = match self {
            Self::Copy { id, dir, .. } => (id, dir),
            Self::Folder { id, folder } => (id, folder),
        };
        Refusal::Denied {
            id: id.clone(),
            dir: dir.clone(),
        }
    }
}

/// The package a start of `plugin` runs, derived by the host and never by the
/// package: the digest of the image a start captures (a standalone
/// component's own bytes) and its canonical root. Two trees, or one tree
/// before and after an edit, are different packages even when they declare
/// one id. For fixtures that store a grant before the start they test; a
/// start reads [`PluginImage::package`] from its own capture.
#[cfg(test)]
pub(crate) fn package_key(plugin: &ResolvedPlugin) -> Result<String, Refusal> {
    capture_image(&crate::config::config_dir(), plugin)
        .map(|image| image.package.clone())
}

fn component_key(sha256: &str, entry: &Path) -> String {
    format!("component:{sha256}@{}", entry.display())
}

pub(super) fn tree_key(image: &crate::app::package::ImageDigest, root: &Path) -> String {
    format!(
        "image-v{}:{}@{}",
        image.projection_version,
        image.sha256,
        root.display()
    )
}

/// The package image one guest runs (stint 1279 A3): a host-private copy of
/// the package's members (a standalone component's file), captured when the
/// guest starts. The digest in [`Self::package`] is of the bytes written to
/// the copy, so the copy is exactly what grants bind. The folder is removed
/// when the last guest holding it ends; a crashed host's folders are removed
/// by the next host's first capture.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PluginImage {
    dir: PathBuf,
    entry: PathBuf,
    source_entry: PathBuf,
    package: String,
}

impl PluginImage {
    /// The image folder: what a Python guest mounts as `/app`.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
    /// The entry file inside the image: what a WASM guest instantiates.
    pub(crate) fn entry(&self) -> &Path {
        &self.entry
    }
    /// The host-derived package of these bytes (see [`package_key`]).
    pub(crate) fn package(&self) -> &str {
        &self.package
    }
}

impl Drop for PluginImage {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => log::info!("plugin_admission: released image {}", self.dir.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log::error!(
                "plugin_admission: could not remove image {}: {error}",
                self.dir.display()
            ),
        }
    }
}

/// The folder holding captured images in the profile at `profile_dir`.
fn images_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join("host").join("images")
}

/// A fresh, not yet created image path in this process's folder under
/// `images`. The first capture a process makes there removes the folders of
/// hosts that are no longer running.
fn image_slot(images: &Path) -> std::io::Result<PathBuf> {
    static SWEPT: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let own = images.join(std::process::id().to_string());
    std::fs::create_dir_all(&own)?;
    let mut swept = SWEPT.lock().unwrap_or_else(|error| error.into_inner());
    if !swept.iter().any(|done| done == images) {
        swept.push(images.to_path_buf());
        drop(swept);
        sweep_abandoned_images(images);
    }
    Ok(own.join(uuid::Uuid::new_v4().simple().to_string()))
}

/// Remove the image folders of every host process that is no longer running.
/// A live process's folder is never touched; a reused pid only delays removal.
fn sweep_abandoned_images(images: &Path) {
    let entries = match std::fs::read_dir(images) {
        Ok(entries) => entries,
        Err(error) => {
            log::error!(
                "plugin_admission: cannot list images in {}: {error}",
                images.display()
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() || process_alive(pid) {
            continue;
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => log::info!(
                "plugin_admission: removed abandoned images of ended host {pid} at {}",
                entry.path().display()
            ),
            Err(error) => log::error!(
                "plugin_admission: could not remove abandoned images at {}: {error}",
                entry.path().display()
            ),
        }
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    crate::host::pane_liveness::pid_is_alive(pid)
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only probes whether `pid` exists; it delivers nothing.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Copy `plugin` into a new image under `images` and derive its package from
/// the bytes copied. Refuses an entry the image leaves out (a `.pyc`, a file
/// under `target/` or `__pycache__`) and a manifest that changed since
/// `plugin` was resolved, so the declarations in hand are the image's own.
fn capture_image(profile_dir: &Path, plugin: &ResolvedPlugin) -> Result<PluginImage, Refusal> {
    let images = &images_dir(profile_dir);
    let refuse = |error: String| {
        Refusal::NotAPlugin {
        id: plugin.owner.clone(),
        dir: plugin.root.clone(),
        error: format!("its files could not be captured to run: {error}"),
    }
    };
    let dir = image_slot(images).map_err(|error| {
        refuse(format!(
            "cannot create an image in {}: {error}",
            images.display()
        ))
    })?;
    // Built before the copy so a failed copy is removed with it.
    let mut image = PluginImage {
        dir,
        entry: PathBuf::new(),
        source_entry: plugin.entry.clone(),
        package: String::new(),
    };
    if plugin.standalone {
        std::fs::create_dir(&image.dir).map_err(|error| refuse(error.to_string()))?;
        let name = plugin
            .entry
            .file_name()
            .ok_or_else(|| refuse("the component has no file name".to_string()))?;
        image.entry = image.dir.join(name);
        let digest = crate::app::package::capture_component(&plugin.entry, &image.entry)
            .map_err(|error| refuse(error.to_string()))?;
        image.package = component_key(&digest, &plugin.entry);
    } else {
        // The host profile (images included) is never package content, even
        // when a plugin folder holds it.
        let captured =
            crate::app::package::capture_package_image(&plugin.root, &image.dir, profile_dir, images)
            .map_err(|error| refuse(error.to_string()))?;
        let relative = plugin
            .entry
            .strip_prefix(&plugin.root)
            .ok()
            .and_then(Path::to_str)
            .filter(|relative| captured.contains(relative))
            .ok_or_else(|| {
                refuse(format!(
                    "its entry {} is not part of the package it runs: bytecode (.pyc), \
                     __pycache__, .git and root build folders such as target/ are left out; \
                     point the manifest entry at source inside the plugin folder",
                    plugin.entry.display()
                ))
            })?;
        if let Some(installed) = &plugin.installed {
            if captured.manifest_sha256() != Some(installed.manifest_sha256) {
                return Err(refuse(
                    "its manifest.toml changed while it was starting; open it again".to_string(),
                ));
            }
        }
        image.entry = image.dir.join(relative);
        image.package = tree_key(&captured.digest, &plugin.root);
    }
    log::info!(
        "plugin_admission: captured {} from {} into {} as {}",
        shown(&plugin.owner),
        plugin.root.display(),
        image.dir.display(),
        shown(&image.package)
    );
    Ok(image)
}

/// Mint the permit for a decided start. Private to this module: no other code
/// can produce an [`AdmittedPlugin`].
fn mint<'start>(
    plugin: &ResolvedPlugin,
    image: Arc<PluginImage>,
    basis: Basis,
    commit: Option<std::sync::MutexGuard<'start, ()>>,
) -> AdmittedPlugin<'start> {
    let command_handlers = plugin
        .installed
        .iter()
        .flat_map(|installed| &installed.contributes.commands)
        .map(|command| (command.id.clone(), command.handler.clone()))
        .collect();
    AdmittedPlugin {
        origin: GuestOrigin {
            owner: plugin.owner.clone(),
            kind: plugin.kind,
            root: plugin.root.clone(),
            entry: plugin.entry.clone(),
            basis,
            command_handlers,
            package: image.package.clone(),
            image,
        },
        _commit: commit,
    }
}

/// The admission check for one profile.
#[derive(Debug, Clone)]
pub(crate) struct PluginAdmission {
    profile_dir: PathBuf,
    profile_plugins: PathBuf,
}

impl PluginAdmission {
    /// `profile_dir` holds the grant store; `profile_plugins` is the folder
    /// whose entries are installs rather than trusted folders.
    pub(crate) fn new(profile_dir: &Path, profile_plugins: &Path) -> Self {
        Self {
            profile_dir: profile_dir.to_path_buf(),
            profile_plugins: profile_plugins.to_path_buf(),
        }
    }

    /// The running profile's admission.
    pub(crate) fn current() -> Self {
        Self::new(
            &crate::config::config_dir(),
            &crate::app::registry::plugins_dir(),
        )
    }

    /// The profile plugins folder, resolved now: it may not have existed
    /// when this check was built, and paths compare in canonical form.
    fn plugins_folder(&self) -> PathBuf {
        crate::platform::path::canonical_or_self(&self.profile_plugins)
    }

    /// The one live start operation. Decides `plugin` against the profile's
    /// current grants and, when it may run, calls `start` with the permit. A
    /// refusal a click can lift files (or reuses) the ask the Plexi window
    /// shows; the error names what was refused and where to change it.
    pub(crate) fn start_live_plugin<T>(
        &self,
        plugin: &ResolvedPlugin,
        workspace_root: &Path,
        start: impl FnOnce(AdmittedPlugin<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let image = self.capture(plugin)?;
        self.start_captured(plugin, image, workspace_root, start)
    }

    /// Capture `plugin` into a new image in this profile, for a start that
    /// must inspect the bytes it will run before deciding (a WASM component's
    /// imports). Pass the image to [`Self::start_captured`].
    pub(crate) fn capture(&self, plugin: &ResolvedPlugin) -> Result<Arc<PluginImage>, String> {
        capture_image(&self.profile_dir, plugin)
            .map(Arc::new)
            .map_err(|refusal| {
                log::info!("plugin_admission: refused: {refusal}");
                refusal.to_string()
            })
    }

    /// [`Self::start_live_plugin`] for an image already captured from
    /// `plugin`: the guest runs exactly those bytes.
    pub(crate) fn start_captured<T>(
        &self,
        plugin: &ResolvedPlugin,
        image: Arc<PluginImage>,
        workspace_root: &Path,
        start: impl FnOnce(AdmittedPlugin<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        if image.source_entry != plugin.entry {
            return Err(format!(
                "the image of {} was captured from another plugin ({})",
                plugin.entry.display(),
                image.source_entry.display()
            ));
        }
        let plugins = self.plugins_folder();
        let subject = Self::subject_for(plugin, &image, &plugins).and_then(|subject| {
            if subject.is_none() {
                return Ok(None);
            }
            reserved_id(&plugin.owner, &plugin.root)?;
            let slot = plugins.join(&plugin.owner);
            if plugin.root == slot {
                return Ok(subject);
            }
            // Occupancy reserves the slot even if the entry is a dangling link,
            // unless the slot loads as another id: case-insensitive volumes
            // open `plugins/foo` for `plugins/Foo`. An id too long to name a
            // slot has no profile owner.
            let slot_owner = match std::fs::symlink_metadata(&slot) {
                Ok(meta) => Ok(match crate::app::registry::resolve_plugin_dir(&slot) {
                    Ok(resolved) if resolved.owner != plugin.owner => None,
                    // A real directory is compared by its resolved root, which
                    // keeps its on-disk spelling; a link never owns its target.
                    Ok(resolved) if meta.is_dir() => Some(resolved.root),
                    _ => Some(slot.clone()),
                }),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            };
            let (owner_dir, source) = match slot_owner {
                Ok(Some(owner_dir)) => (owner_dir, RegistrySource::Global),
                Ok(None) => {
                    // Discover now so a registry owner added since the last
                    // scan also reserves its id on restore and reload.
                    let registry = PluginRegistry::load_with_global(workspace_root, &plugins);
                    let Some(owner) = registry.get(&plugin.owner) else {
                        return Ok(subject);
                    };
                    (
                        crate::platform::path::canonical_or_self(&owner.plugin_dir),
                        owner.source,
                    )
                }
                Err(error) => {
                    return Err(Refusal::NotAPlugin {
                        id: plugin.owner.clone(),
                        dir: plugin.root.clone(),
                        error: format!(
                            "cannot inspect profile install slot {}: {error}",
                            shown(&slot.to_string_lossy())
                        ),
                    });
                }
            };
            if plugin.root == owner_dir {
                Ok(subject)
            } else {
                Err(Refusal::IdOwned {
                    id: plugin.owner.clone(),
                    owner_dir,
                    dir: plugin.root.clone(),
                    source,
                })
            }
        });
        let subject = match subject {
            Ok(Some(subject)) => subject,
            Ok(None) => return start(mint(plugin, image, Basis::Bundled, None)),
            Err(refusal) => {
                log::info!("plugin_admission: refused: {refusal}");
                return Err(refusal.to_string());
            }
        };
        let Ok(monitor) = PermissionMonitor::for_profile(&self.profile_dir) else {
            let refusal = Refusal::NotHost {
                id: plugin.owner.clone(),
                dir: plugin.root.clone(),
            };
            log::info!("plugin_admission: refused: {refusal}");
            return Err(refusal.to_string());
        };
        let principal = subject.principal();
        let basis = match subject {
            Subject::Copy { .. } => Basis::ProfileAllow,
            Subject::Folder { .. } => Basis::TrustedFolder,
        };
        let decision =
            monitor.begin_plugin_start(subject.admit_request(&plugins, &principal), &subject.ask());
        match decision {
            PluginStartDecision::Allowed(guard) => {
                start(mint(plugin, image, basis, Some(guard)))
            }
            PluginStartDecision::Required { pending_request_id } => {
                let refusal = subject.waiting();
                log::info!("plugin_admission: refused, asked {pending_request_id}: {refusal}");
                Err(format!(
                    "{refusal} The request is waiting there ({pending_request_id})."
                ))
            }
            PluginStartDecision::Denied => {
                let refusal = subject.denied();
                log::info!("plugin_admission: refused: {refusal}");
                Err(refusal.to_string())
            }
        }
    }

    /// What `plugin` needs: nothing (`None`: a verified bundle), the profile
    /// Allow for its captured image (a profile install root), or trust for the folder
    /// holding it (anywhere else).
    fn subject_for(
        plugin: &ResolvedPlugin,
        image: &PluginImage,
        plugins: &Path,
    ) -> Result<Option<Subject>, Refusal> {
        if !plugin.root.starts_with(plugins) {
            return Ok(Some(Subject::Folder {
                id: plugin.owner.clone(),
                folder: plugin.trust_folder(),
            }));
        }
        if plugin.standalone || plugin.root.parent() != Some(plugins) {
            return Err(Refusal::NotAPlugin {
                id: plugin.owner.clone(),
                dir: plugin.root.clone(),
                error: format!(
                    "only a plugin installed directly in {} runs from the profile",
                    plugins.display()
                ),
            });
        }
        if crate::cli::install_host::is_bundled_plugin_id(&plugin.owner) {
            let at_its_root = plugin.root.file_name() == Some(std::ffi::OsStr::new(&plugin.owner));
            if at_its_root
                && crate::cli::install_host::matches_bundled_plugin(&plugin.owner, &plugin.root)
                // The copy that runs must match too, or a swap after the
                // capture would run under the bundled basis.
                && crate::cli::install_host::matches_bundled_plugin(&plugin.owner, &image.dir)
            {
                return Ok(None);
            }
            return Err(changed_bundled(&plugin.owner, &plugin.root));
        }
        Ok(Some(Subject::Copy {
            id: plugin.owner.clone(),
            dir: plugin.root.clone(),
            package: image.package().to_owned(),
        }))
    }
}

#[cfg(test)]
impl AdmittedPlugin<'static> {
    /// A permit for tests that build a live guest directly from a fixture,
    /// outside any route. Compiled out of every non-test build.
    pub(crate) fn for_test(owner: &str, kind: ManifestType, root: &Path, entry: &Path) -> Self {
        Self::with_basis_for_test(owner, kind, root, entry, Basis::TrustedFolder)
    }

    /// [`Self::for_test`] admitted on `basis`, for runtime tests whose subject
    /// is what the origin's basis grants.
    pub(crate) fn with_basis_for_test(
        owner: &str,
        kind: ManifestType,
        root: &Path,
        entry: &Path,
        basis: Basis,
    ) -> Self {
        Self {
            origin: GuestOrigin::for_test(owner, kind, root, entry, basis),
            _commit: None,
        }
    }

    /// This permit started from `package` (a relaunch of an unedited tree).
    pub(crate) fn with_package_for_test(mut self, package: &str) -> Self {
        self.origin.package = package.to_string();
        self
    }
}

#[cfg(test)]
impl GuestOrigin {
    /// An origin for a guest a test builds outside any route.
    pub(crate) fn for_test(
        owner: &str,
        kind: ManifestType,
        root: &Path,
        entry: &Path,
        basis: Basis,
    ) -> Self {
        let fixture = ResolvedPlugin {
            owner: owner.to_string(),
            kind,
            root: root.to_path_buf(),
            entry: entry.to_path_buf(),
            // A test component runs alone, never its fixture folder.
            standalone: kind == ManifestType::Wasm,
            installed: None,
        };
        let profile = crate::config::config_dir();
        // A fixture whose entry lies outside its root tests the runtime's own
        // refusal, so its image holds the root alone.
        let image = if !fixture.standalone && !entry.starts_with(root) {
            let dir = image_slot(&images_dir(&profile)).expect("an image slot");
            crate::app::package::capture_package_image(root, &dir, &profile, &images_dir(&profile))
                .expect("capture the test fixture");
            PluginImage {
                dir,
                entry: entry.to_path_buf(),
                source_entry: entry.to_path_buf(),
                package: test_package(owner),
            }
        } else {
            capture_image(&profile, &fixture)
                .unwrap_or_else(|refusal| panic!("capture the test fixture: {refusal}"))
        };
        Self {
            owner: owner.to_string(),
            kind,
            root: root.to_path_buf(),
            entry: entry.to_path_buf(),
            basis,
            command_handlers: BTreeMap::new(),
            package: test_package(owner),
            image: Arc::new(image),
        }
    }
}

/// The package a guest built by a test outside any route carries. A real
/// start derives [`package_key`] instead.
#[cfg(test)]
pub(crate) fn test_package(owner: &str) -> String {
    format!("test-package:{owner}")
}

/// The package a real start of the plugin at `dir` derives, for fixtures that
/// store a grant before the launch they test.
#[cfg(test)]
pub(crate) fn package_of_dir_for_test(dir: &Path) -> String {
    let resolved = crate::app::registry::resolve_plugin_dir(dir).expect("a plugin");
    package_key(&resolved).expect("its package")
}

/// The package a real start of the component at `path` derives.
#[cfg(test)]
pub(crate) fn package_of_component_for_test(path: &Path) -> String {
    let resolved = crate::app::registry::resolve_component(path).expect("a component");
    package_key(&resolved).expect("its package")
}

#[cfg(test)]
impl PluginAdmission {
    /// Settle the plugin-code ask for `subject` with Allow, as a desktop click
    /// does. Nothing happens when it is already allowed.
    fn allow_for_test(&self, subject: Subject) {
        let monitor =
            PermissionMonitor::for_profile(&self.profile_dir).expect("tests run as the host");
        let principal = subject.principal();
        let plugins = self.plugins_folder();
        let decision = monitor.begin_plugin_start(
            subject.admit_request(&plugins, &principal),
            &subject.ask(),
        );
        match decision {
            PluginStartDecision::Allowed(_) => {}
            PluginStartDecision::Required { pending_request_id } => monitor
                .approve_pending(
                    &pending_request_id,
                    crate::broker::gate::ApprovalChoice::Always,
                )
                .expect("allow recorded"),
            PluginStartDecision::Denied => panic!("a stored denial blocks this test allow"),
        };
    }

    /// Allow profile plugin `id` the way a desktop click does.
    pub(crate) fn allow_copy_for_test(&self, id: &str, plugin_dir: &Path) {
        let plugin = crate::app::registry::resolve_plugin_dir(plugin_dir).expect("fixture plugin");
        let image = self.capture(&plugin).expect("fixture image");
        self.allow_for_test(Subject::Copy {
            id: id.to_string(),
            dir: plugin.root,
            package: image.package().to_owned(),
        });
    }

    /// Trust `folder` the way a desktop click does. For tests that launch
    /// fixture plugins from a folder.
    pub(crate) fn trust_folder_for_test(&self, folder: &Path) {
        self.allow_for_test(Subject::Folder {
            id: "test-fixture".to_string(),
            folder: crate::platform::path::canonical_or_self(folder),
        });
    }
}

/// Trust `root`'s workspace plugin folder in the current test profile, as a
/// click does. For host tests whose fixtures are workspace plugins.
#[cfg(test)]
pub(crate) fn trust_workspace_plugins_for_test(root: &Path) {
    let plugins = crate::app::registry::workspace_plugins_dir(root);
    std::fs::create_dir_all(&plugins).expect("create workspace plugins folder");
    PluginAdmission::current().trust_folder_for_test(&plugins);
}

#[cfg(test)]
#[path = "plugin_admission_tests.rs"]
mod tests;
