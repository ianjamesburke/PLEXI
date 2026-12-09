use crate::{
    Error, IoContext, Result,
    bounded::Helper,
    package::{Package, hash_file},
    release,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const RECEIPT: &str = "installation.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Generation {
    pub path: PathBuf,
    pub build_id: String,
    pub tag: String,
    pub executable: String,
}
impl Generation {
    pub fn executable(&self) -> PathBuf {
        self.path.join(&self.executable)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnedPath {
    pub path: PathBuf,
    pub sha256: String,
    #[serde(default)]
    pub link_target: Option<PathBuf>,
    /// Set for a copied Mac app bundle: its main executable, relative to the
    /// bundle. `sha256` is that executable's digest. The marker lives in the
    /// receipt because a file inside `Contents/` would break the signature seal.
    #[serde(default)]
    pub bundle_executable: Option<PathBuf>,
}
impl OwnedPath {
    pub fn matches(&self) -> Result<bool> {
        if let Some(executable) = &self.bundle_executable {
            let executable = self.path.join(executable);
            return Ok(!self.path.is_symlink()
                && self.path.is_dir()
                && executable.is_file()
                && hash_file(&executable)? == self.sha256);
        }
        if let Some(target) = &self.link_target {
            return Ok(self.path.is_symlink()
                && fs::read_link(&self.path).context("read owned symlink")? == *target);
        }
        Ok(!self.path.is_symlink() && self.path.is_file() && hash_file(&self.path)? == self.sha256)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PathEdit {
    pub path: PathBuf,
    pub block: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub schema: u32,
    pub channel: String,
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub applications_dir: PathBuf,
    pub active: Generation,
    pub previous: Option<Generation>,
    pub integrations: Vec<OwnedPath>,
    #[serde(default)]
    pub path_edits: Vec<PathEdit>,
    #[serde(default)]
    pub windows_path_added: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    before: Option<PathBuf>,
    staged: PathBuf,
    after_hash: String,
    #[serde(default)]
    executable: bool,
    #[serde(default)]
    link_target: Option<PathBuf>,
    #[serde(default)]
    before_link: Option<PathBuf>,
    #[serde(default)]
    bundle: Option<BundleSwap>,
}
/// Activation of a copied app bundle. `staged` and `aside` share one hidden
/// scratch directory beside the destination, so both moves are renames.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct BundleSwap {
    scratch: PathBuf,
    staged: PathBuf,
    aside: PathBuf,
    executable: PathBuf,
    /// An owned item (old link or copy) occupied the destination.
    previous: bool,
}
#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    before: Option<Receipt>,
    after: Receipt,
    changes: Vec<Change>,
    #[serde(default)]
    windows_path: Option<WindowsPathChange>,
}
#[derive(Debug, Serialize, Deserialize)]
struct WindowsPathChange {
    before: String,
    after: String,
}

pub fn default_root() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PLEXI_DISTRIBUTION_HOME") {
        return Ok(PathBuf::from(path));
    }
    #[cfg(windows)]
    let base = dirs::data_local_dir().map(|p| p.join("Plexi"));
    #[cfg(not(windows))]
    let base = xdg_data_dir().map(|p| p.join("plexi"));
    base.ok_or_else(|| Error::Invalid("cannot resolve user installation directory".into()))
}

#[cfg(not(windows))]
pub fn xdg_data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(dirs::home_dir)
                .map(|p| p.join(".local/share"))
        })
}

pub fn registry_path(channel: &str) -> Result<PathBuf> {
    registry_path_in(&default_root()?, channel)
}
fn registry_path_in(home: &Path, channel: &str) -> Result<PathBuf> {
    release::validate_channel(channel)?;
    Ok(home.join("installations").join(format!("{channel}.json")))
}

pub fn read_receipt(root: &Path) -> Result<Option<Receipt>> {
    let path = root.join(RECEIPT);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::Io {
                action: format!("read {}", path.display()),
                source,
            });
        }
    };
    let receipt: Receipt = serde_json::from_slice(&data)?;
    let canonical = root.canonicalize().context("resolve receipt root")?;
    if receipt.schema != 1
        || receipt.root != canonical
        || !receipt
            .active
            .path
            .starts_with(canonical.join("generations"))
    {
        return Err(Error::Invalid(format!(
            "invalid installation receipt at {}",
            path.display()
        )));
    }
    release::validate_channel(&receipt.channel)?;
    crate::package::relative(&receipt.active.executable)?;
    Ok(Some(receipt))
}

pub fn find_installation(channel: &str) -> Result<Option<Receipt>> {
    let channel = release::normalized_channel(channel);
    let index = registry_path(channel)?;
    match fs::read(index) {
        Ok(data) => {
            let root: PathBuf = serde_json::from_slice(&data)?;
            read_receipt(&root)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            read_receipt(&default_root()?.join(channel))
        }
        Err(source) => Err(Error::Io {
            action: "read installation registry".into(),
            source,
        }),
    }
}

pub fn installations() -> Result<Vec<Receipt>> {
    let registry = default_root()?.join("installations");
    if !registry.exists() {
        return Ok(vec![]);
    }
    let mut receipts = Vec::new();
    for entry in fs::read_dir(registry).context("list installation registry")? {
        let entry = entry.context("read installation registry entry")?;
        if entry.path().extension().is_some_and(|e| e == "json") {
            let root: PathBuf = serde_json::from_slice(
                &fs::read(entry.path()).context("read installation registration")?,
            )?;
            if let Some(receipt) = read_receipt(&root)? {
                receipts.push(receipt);
            }
        }
    }
    receipts.sort_by(|a, b| a.channel.cmp(&b.channel));
    Ok(receipts)
}

pub fn installed_for_executable(exe: &Path) -> Result<Option<Receipt>> {
    let Some(package) = Package::at_executable(exe)? else {
        return managed_bundle_receipt(exe);
    };
    let Some(generations) = package
        .root
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "generations"))
    else {
        return Ok(None);
    };
    let root = generations
        .parent()
        .ok_or_else(|| Error::Invalid("generation has no installation root".into()))?;
    read_receipt(root)
}

/// The receipt whose copied Applications bundle contains `exe`. The copy has
/// no `package.json`; the executable name selects the channel to consult.
fn managed_bundle_receipt(exe: &Path) -> Result<Option<Receipt>> {
    let Some(name) = exe.file_stem().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let channel = match name.strip_prefix("plexi-") {
        Some(channel) => channel,
        None if name == "plexi" => "stable",
        None => return Ok(None),
    };
    if release::validate_channel(channel).is_err() {
        return Ok(None);
    }
    let Some(receipt) = find_installation(channel)? else {
        return Ok(None);
    };
    let Ok(exe) = exe.canonicalize() else {
        return Ok(None);
    };
    let owned = receipt.integrations.iter().any(|o| {
        o.bundle_executable
            .as_ref()
            .is_some_and(|rel| o.path.join(rel).canonicalize().is_ok_and(|p| p == exe))
    });
    Ok(owned.then_some(receipt))
}

/// The package a managed Applications bundle copy was made from, selected by
/// the running build id among the receipt's retained generations.
pub fn managed_bundle_package(exe: &Path, build_id: &str) -> Result<Option<Package>> {
    match managed_bundle_receipt(exe)? {
        Some(receipt) => receipt_package(&receipt, build_id).map(Some),
        None => Ok(None),
    }
}

/// The retained generation of `build_id`. A build the receipt no longer names
/// is refused, never answered with no package: the caller would fall back to
/// another build's SDK (stint 2049).
fn receipt_package(receipt: &Receipt, build_id: &str) -> Result<Package> {
    let generation = std::iter::once(&receipt.active)
        .chain(receipt.previous.iter())
        .find(|g| g.build_id == build_id)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "build {build_id} is no longer installed: the {} receipt names active {} and previous {}; restart Plexi to run the installed build",
                receipt.channel,
                receipt.active.build_id,
                receipt.previous.as_ref().map_or("none", |p| p.build_id.as_str())
            ))
        })?;
    Package::load(&generation.path)
}

/// The package `exe` runs from: its own package layout, else the generation
/// a managed Applications bundle copy was made from.
pub fn package_for_executable(exe: &Path, build_id: &str) -> Result<Option<Package>> {
    if let Some(package) = Package::at_executable(exe)? {
        return Ok(Some(package));
    }
    managed_bundle_package(exe, build_id)
}

pub fn lock(root: &Path) -> Result<File> {
    fs::create_dir_all(root).context("create installation root")?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("install.lock"))
        .context("open installation lock")?;
    file.try_lock().map_err(|e| {
        Error::Invalid(format!(
            "another installer is using {}: {e}",
            root.display()
        ))
    })?;
    Ok(file)
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("destination has no parent".into()))?;
    fs::create_dir_all(parent).context(format!("create {}", parent.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).context("stage atomic write")?;
    if let Ok(metadata) = fs::metadata(path) {
        file.as_file()
            .set_permissions(metadata.permissions())
            .context("preserve destination permissions")?;
    }
    file.write_all(bytes).context("write staged file")?;
    file.as_file().sync_all().context("sync staged file")?;
    file.persist(path).map_err(|e| Error::Io {
        action: format!("activate {}", path.display()),
        source: e.error,
    })?;
    sync_dir(parent)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)
        .context("open directory for sync")?
        .sync_all()
        .context("sync directory")?;
    #[cfg(windows)]
    let _ = path;
    Ok(())
}
fn remove_if_present(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let deadline = Instant::now() + Duration::from_secs(10);
    #[cfg(not(windows))]
    return match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            action: format!("remove {}", path.display()),
            source,
        }),
    };
    #[cfg(windows)]
    loop {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            #[cfg(windows)]
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(source) => {
                return Err(Error::Io {
                    action: format!("remove {}", path.display()),
                    source,
                });
            }
        }
    }
}

fn prepare_file(root: &Path, path: &Path, bytes: &[u8], index: usize) -> Result<Change> {
    let work = root.join("transaction");
    fs::create_dir_all(&work).context("prepare transaction directory")?;
    // Refuse to follow someone else's symlink when taking ownership.
    if path.is_symlink() {
        return Err(Error::Invalid(format!(
            "refusing to replace unowned symlink {}",
            path.display()
        )));
    }
    let before = if path.exists() {
        let backup = work.join(format!("{index}.before"));
        fs::copy(path, &backup).context("back up integration")?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&backup)
            .context("open integration backup")?
            .sync_all()
            .context("sync integration backup")?;
        Some(backup)
    } else {
        None
    };
    let staged = work.join(format!("{index}.after"));
    atomic_write(&staged, bytes)?;
    let after_hash = hash_file(&staged)?;
    Ok(Change {
        path: path.to_path_buf(),
        before,
        staged,
        after_hash,
        executable: false,
        link_target: None,
        before_link: None,
        bundle: None,
    })
}

fn executable_permission(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .context("set launcher executable permission")?;
    }
    #[cfg(windows)]
    let _ = path;
    Ok(())
}

fn apply_changes(changes: &[Change]) -> Result<()> {
    for change in changes {
        if let Some(swap) = &change.bundle {
            swap_bundle(&change.path, swap)?;
        } else if let Some(target) = &change.link_target {
            atomic_link(&change.path, target)?;
        } else {
            let bytes = fs::read(&change.staged).context("read staged integration")?;
            atomic_write(&change.path, &bytes)?;
            if change.executable {
                executable_permission(&change.path)?;
            }
        }
    }
    Ok(())
}

pub fn recover(root: &Path) -> Result<()> {
    let path = root.join("transaction.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(Error::Io {
                action: "read transaction journal".into(),
                source,
            });
        }
    };
    let journal: Journal = serde_json::from_slice(&bytes)?;
    log::info!(
        "distribution: recovering interrupted activation in {}",
        root.display()
    );
    for change in journal.changes.iter().rev() {
        if let Some(swap) = &change.bundle {
            restore_bundle(&change.path, &change.after_hash, swap)?;
            continue;
        }
        let owned = OwnedPath {
            path: change.path.clone(),
            sha256: change.after_hash.clone(),
            link_target: change.link_target.clone(),
            bundle_executable: change.bundle.as_ref().map(|b| b.executable.clone()),
        };
        if owned.matches()? {
            if let Some(target) = &change.before_link {
                atomic_link(&change.path, target)?;
            } else if let Some(before) = &change.before {
                atomic_write(
                    &change.path,
                    &fs::read(before).context("read integration backup")?,
                )?;
            } else {
                remove_if_present(&change.path)?;
            }
        }
    }
    #[cfg(windows)]
    if let Some(change) = &journal.windows_path
        && read_windows_path()? == change.after
    {
        write_windows_path(&change.before)?;
    }
    if let Some(before) = journal.before {
        write_json(&root.join(RECEIPT), &before)?;
    } else {
        remove_if_present(&root.join(RECEIPT))?;
    }
    remove_if_present(&path)?;
    sync_dir(root)
}

pub struct InstallOptions {
    pub channel: String,
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub applications_dir: PathBuf,
    pub modify_path: bool,
}
impl InstallOptions {
    pub fn for_channel(channel: &str) -> Result<Self> {
        let channel = release::normalized_channel(channel);
        release::validate_channel(channel)?;
        if let Some(receipt) = find_installation(channel)? {
            return Ok(Self {
                channel: channel.into(),
                root: receipt.root,
                bin_dir: receipt.bin_dir,
                applications_dir: receipt.applications_dir,
                modify_path: !receipt.path_edits.is_empty(),
            });
        }
        let home = dirs::home_dir()
            .ok_or_else(|| Error::Invalid("cannot resolve home directory".into()))?;
        #[cfg(windows)]
        let bin_dir = default_root()?.join("bin");
        #[cfg(not(windows))]
        let bin_dir = home.join(".local/bin");
        Ok(Self {
            channel: channel.into(),
            root: default_root()?.join(channel),
            bin_dir,
            applications_dir: home.join("Applications"),
            modify_path: false,
        })
    }
}

fn copy_package(package: &Package, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination).context("create package generation")?;
    for name in package
        .manifest
        .files
        .keys()
        .chain(std::iter::once(&"package.json".to_string()))
    {
        let path = destination.join(crate::package::relative(name)?);
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| Error::Invalid("package entry has no parent".into()))?,
        )
        .context("create package directory")?;
        fs::copy(package.root.join(name), &path).context(format!("copy package file {name}"))?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .context("open package file for sync")?
            .sync_all()
            .context("sync package file")?;
    }
    fn sync_tree(dir: &Path) -> Result<()> {
        for entry in fs::read_dir(dir).context("read package directories for sync")? {
            let entry = entry.context("read package directory")?;
            if entry
                .file_type()
                .context("inspect package directory")?
                .is_dir()
            {
                sync_tree(&entry.path())?;
            }
        }
        sync_dir(dir)
    }
    sync_tree(destination)
}

/// Limits for one-shot installer subprocesses. Each finishes within a
/// few seconds when healthy; the limits only stop a hung one from holding the
/// install. Copying a bundle scales with its size, so `ditto` gets longer.
const CHECK_LIMIT: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const COPY_BUNDLE_LIMIT: Duration = Duration::from_secs(300);

fn verify_target(generation: &Generation) -> Result<()> {
    let mut helper = Helper::new(generation.executable());
    helper.arg("--distribution-check");
    clean_environment(&mut helper);
    let output = helper.run("installed runtime check", CHECK_LIMIT)?;
    let identity: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    if identity["build_id"].as_str() != Some(&generation.build_id)
        || identity["tag"].as_str() != Some(&generation.tag)
    {
        return Err(Error::Invalid(
            "installed build identity differs from package".into(),
        ));
    }
    Ok(())
}

/// Something a child's environment can be edited on: a helper, or a raw
/// launch such as the detached restart.
trait ChildEnvironment {
    fn set(&mut self, key: &std::ffi::OsStr, value: &std::ffi::OsStr);
    fn remove(&mut self, key: &std::ffi::OsStr);
}
impl ChildEnvironment for Helper {
    fn set(&mut self, key: &std::ffi::OsStr, value: &std::ffi::OsStr) {
        self.env(key, value);
    }
    fn remove(&mut self, key: &std::ffi::OsStr) {
        self.env_remove(key);
    }
}
impl ChildEnvironment for Command {
    fn set(&mut self, key: &std::ffi::OsStr, value: &std::ffi::OsStr) {
        self.env(key, value);
    }
    fn remove(&mut self, key: &std::ffi::OsStr) {
        self.env_remove(key);
    }
}

fn clean_environment(child: &mut impl ChildEnvironment) {
    clean_environment_from(child, std::env::vars_os());
}

fn clean_environment_from(
    child: &mut impl ChildEnvironment,
    variables: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) {
    for (key, value) in variables {
        // A bootstrap invoked from a Plexi terminal must restore the user's
        // original zsh directory before dropping the pane's integration marker.
        if key == "PLEXI_ORIG_ZDOTDIR" {
            child.set("ZDOTDIR".as_ref(), &value);
        }
        if key.to_string_lossy().starts_with("PLEXI_") {
            child.remove(&key);
        }
    }
}
#[cfg(unix)]
fn quote_shell(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// The completion script `executable completions <shell>` prints. A failed
/// run, an empty script or one past the capture limit is an error, so an
/// incomplete script is never installed.
#[cfg(unix)]
fn completion_script(executable: &Path, shell: &str, name: &str) -> Result<Vec<u8>> {
    let mut helper = Helper::new(executable);
    helper.args(["completions", shell]);
    clean_environment(&mut helper);
    let output = helper.run(&format!("{shell} completions generation"), CHECK_LIMIT)?;
    if output.stdout.is_empty() {
        return Err(Error::Invalid(format!(
            "could not generate {shell} completions for {name}: the script is empty"
        )));
    }
    Ok(output.stdout)
}

fn integration_files(
    package: &Package,
    receipt: &Receipt,
    home: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let name = release::command_name(&receipt.channel);
    let mut files = Vec::new();
    #[cfg(unix)]
    let user_dirs = UserDirs::from_env();
    #[cfg(unix)]
    {
        let installer = package.root.join("plexi-installer");
        let script = format!(
            "#!/bin/sh\nexec {} launch --receipt {} -- \"$@\"\n",
            quote_shell(&installer),
            quote_shell(&receipt.root)
        );
        files.push((receipt.bin_dir.join(&name), script.into_bytes()));
        if !receipt.channel.starts_with("pr-") {
            for shell in ["zsh", "bash", "fish"] {
                let script = completion_script(&receipt.active.executable(), shell, &name)?;
                files.push((completion_path(receipt, shell), script.clone()));
                for dropin in dropin_completion_paths(&name, shell, &user_dirs) {
                    let can_own = (!dropin.exists() && !dropin.is_symlink())
                        || receipt
                            .integrations
                            .iter()
                            .any(|p| p.path == dropin && p.matches().unwrap_or(false));
                    if can_own {
                        files.push((dropin, script.clone()));
                    } else {
                        log::info!(
                            "distribution: skipping unowned completion drop-in {}",
                            dropin.display()
                        );
                    }
                }
            }
            log::info!("distribution: generated shell completions for {name}");
        }
    }
    #[cfg(windows)]
    {
        let launcher = receipt.bin_dir.join(format!("{name}.exe"));
        // This is the schema-1 launcher, not another host executable. It remains
        // stable while versioned application executables can be running.
        if launcher.exists()
            && !receipt
                .integrations
                .iter()
                .any(|p| p.path == launcher && p.matches().unwrap_or(false))
        {
            return Err(Error::Invalid(format!(
                "refusing to use unowned Windows launcher {}",
                launcher.display()
            )));
        }
        if !launcher.exists() {
            files.push((
                launcher,
                fs::read(package.root.join("plexi-installer.exe"))
                    .context("read Windows launcher")?,
            ));
        }
        files.push((
            receipt.bin_dir.join(format!("{name}.install.json")),
            serde_json::to_vec(&receipt.root)?,
        ));
    }
    files.push((
        registry_path_in(home, &receipt.channel)?,
        serde_json::to_vec(&receipt.root)?,
    ));
    #[cfg(target_os = "linux")]
    {
        let desktop = default_root()?
            .parent()
            .ok_or_else(|| Error::Invalid("XDG root has no parent".into()))?
            .join("applications")
            .join(format!("{name}.desktop"));
        let exec = receipt
            .bin_dir
            .join(&name)
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('`', "\\`")
            .replace('$', "\\$");
        let icon = package.resources()?.join("app-icon.png");
        files.push((desktop, format!("[Desktop Entry]\nType=Application\nName={}\nExec=\"{exec}\" host start\nIcon={}\nTerminal=false\nCategories=Development;System;\n", display_name(&receipt.channel), icon.display()).into_bytes()));
    }
    Ok(files)
}

/// Recognize only the old release installer's duplicated command: its bytes
/// must match a host at the exact historical payload path for this channel.
fn legacy_release_command(path: &Path, receipt: &Receipt) -> Result<bool> {
    let name = release::command_name(&receipt.channel);
    let expected = receipt.bin_dir.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name
    });
    if path != expected || path.is_symlink() || !path.is_file() {
        return Ok(false);
    }
    let parent = receipt
        .root
        .parent()
        .ok_or_else(|| Error::Invalid("installation root has no parent".into()))?;
    let legacy = parent.join(if receipt.channel == "stable" && !cfg!(windows) {
        "main"
    } else {
        &receipt.channel
    });
    let checksum = hash_file(path)?;
    for relative in ["plexi", "plexi.exe", "Plexi.app/Contents/MacOS/plexi"] {
        let payload = legacy.join(relative);
        if payload.is_file() && !payload.is_symlink() && hash_file(&payload)? == checksum {
            log::info!(
                "distribution: adopting verified legacy release command {}; retaining legacy payload at {}",
                path.display(),
                legacy.display()
            );
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn display_name(channel: &str) -> String {
    match channel {
        "stable" | "main" => "Plexi".into(),
        "alpha" => "Plexi Alpha".into(),
        "beta" => "Plexi Beta".into(),
        c if c.starts_with("pr-") => format!("Plexi PR{}", &c[3..]),
        c => format!("Plexi {}{}", c[..1].to_uppercase(), &c[1..]),
    }
}

/// Where an activation writes outside its installation root: the channel
/// profile (`installed_tag`) and the distribution home (registry, locks).
#[derive(Clone, Debug)]
struct InstallPlaces {
    profile_dir: PathBuf,
    home: PathBuf,
}
impl InstallPlaces {
    fn for_channel(channel: &str) -> Result<Self> {
        Ok(Self {
            profile_dir: channel_profile_dir(channel)?,
            home: default_root()?,
        })
    }
}

pub fn install(package: &Package, options: InstallOptions) -> Result<Receipt> {
    let places = InstallPlaces::for_channel(&options.channel)?;
    install_checked(package, options, None, &places)
}

/// Refuse an update if another installer or rollback changed the selected base
/// while the release was downloading. The comparison runs under the channel lock.
pub fn update(package: &Package, options: InstallOptions, expected_build: &str) -> Result<Receipt> {
    let places = InstallPlaces::for_channel(&options.channel)?;
    install_checked(package, options, Some(expected_build), &places)
}

fn install_checked(
    package: &Package,
    options: InstallOptions,
    expected_build: Option<&str>,
    places: &InstallPlaces,
) -> Result<Receipt> {
    package.validate()?;
    if package.manifest.channel != options.channel
        || package.manifest.platform != release::platform()?
    {
        return Err(Error::Invalid(
            "package channel or platform does not match the requested installation".into(),
        ));
    }
    let mut options = options;
    for path in [&mut options.bin_dir, &mut options.applications_dir] {
        fs::create_dir_all(&*path).context("create integration directory")?;
        *path = path
            .canonicalize()
            .context("resolve integration directory")?;
    }
    let _lock = lock(&options.root)?;
    let _integration_lock = lock(&places.home.join("integration-lock"))?;
    let root = options
        .root
        .canonicalize()
        .context("canonicalize installation root")?;
    recover(&root)?;
    let before = read_receipt(&root)?;
    if let Some(expected) = expected_build {
        check_update_base(before.as_ref(), expected)?;
    }
    let (installed, generation) = commit_generation(package, &root.join("generations"))?;
    verify_target(&generation)?;
    let previous = retained_previous(before.as_ref(), &generation);
    let mut receipt = Receipt {
        schema: 1,
        channel: options.channel,
        root: root.clone(),
        bin_dir: options.bin_dir,
        applications_dir: options.applications_dir,
        active: generation,
        previous,
        integrations: before
            .as_ref()
            .map(|r| r.integrations.clone())
            .unwrap_or_default(),
        path_edits: before
            .as_ref()
            .map(|r| r.path_edits.clone())
            .unwrap_or_default(),
        windows_path_added: before.as_ref().is_some_and(|r| r.windows_path_added),
    };
    let files = integration_files(&installed, &receipt, &places.home)?;
    let mut changes = Vec::new();
    for (path, bytes) in files {
        if path.exists() || path.is_symlink() {
            let owned = before.as_ref().is_some_and(|r| {
                r.integrations
                    .iter()
                    .any(|p| p.path == path && p.matches().unwrap_or(false))
            });
            if !owned && !legacy_release_command(&path, &receipt)? {
                return Err(Error::Invalid(format!(
                    "refusing to overwrite unowned integration {}",
                    path.display()
                )));
            }
        }
        let mut change = prepare_file(&root, &path, &bytes, changes.len())?;
        change.executable = path
            == receipt
                .bin_dir
                .join(release::command_name(&receipt.channel));
        receipt.integrations.retain(|p| p.path != path);
        receipt.integrations.push(OwnedPath {
            path,
            sha256: change.after_hash.clone(),
            link_target: None,
            bundle_executable: None,
        });
        changes.push(change);
    }
    #[cfg(unix)]
    if options.modify_path || !receipt.path_edits.is_empty() {
        prepare_path_registration(&mut receipt, &mut changes)?;
    }
    let windows_path = prepare_windows_integration(&mut receipt, &mut changes)?;
    // Staged last: it is the only change that leaves scratch outside `root`.
    #[cfg(target_os = "macos")]
    {
        let executable = receipt.active.executable();
        let bundle = executable
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .map(Path::to_path_buf)
            .ok_or_else(|| Error::Invalid("Mac package has no app bundle".into()))?;
        let path = receipt
            .applications_dir
            .join(format!("{}.app", display_name(&receipt.channel)));
        let change = prepare_bundle_change(&root, before.as_ref(), &path, &bundle, &executable)?;
        receipt.integrations.retain(|p| p.path != path);
        receipt.integrations.push(OwnedPath {
            path,
            sha256: change.after_hash.clone(),
            link_target: None,
            bundle_executable: change.bundle.as_ref().map(|b| b.executable.clone()),
        });
        changes.push(change);
    }
    let journal = Journal {
        before,
        after: receipt.clone(),
        changes,
        windows_path,
    };
    write_json(&root.join("transaction.json"), &journal)?;
    let result = (|| {
        apply_changes(&journal.changes)?;
        #[cfg(windows)]
        if let Some(change) = &journal.windows_path {
            write_windows_path(&change.after)?;
        }
        write_json(&root.join(RECEIPT), &receipt)?;
        verify_target(&receipt.active)?;
        remove_if_present(&root.join("transaction.json"))?;
        sync_dir(&root)
    })();
    if let Err(error) = result {
        recover(&root)?;
        return Err(error);
    }
    #[cfg(target_os = "macos")]
    for change in &journal.changes {
        if let Some(swap) = &change.bundle {
            finish_bundle_swap(swap);
            lsregister("-f", &change.path);
            unregister_generation_bundles(&root);
        }
    }
    log::info!(
        "distribution: activated channel={} build={} root={}",
        receipt.channel,
        receipt.active.build_id,
        root.display()
    );
    let tag = installed_tag_text(&receipt.active.tag, &receipt.active.build_id);
    write_installed_tag(&places.profile_dir, &receipt.channel, &tag)?;
    // Last, still under both locks: the activation owes nothing more here,
    // and LaunchServices already forgot these bundles above.
    prune_generations(&receipt, paths_in_use);
    Ok(receipt)
}

/// Copy `package` into `generations` under its manifest digest (reused when
/// already there) and return the verified copy.
fn commit_generation(package: &Package, generations: &Path) -> Result<(Package, Generation)> {
    fs::create_dir_all(generations).context("create generations directory")?;
    let digest = hash_file(&package.root.join("package.json"))?;
    let destination = generations.join(&digest);
    if !destination.exists() {
        let stage = tempfile::Builder::new()
            .prefix(".stage-")
            .tempdir_in(generations)
            .context("stage package beside destination")?;
        copy_package(package, stage.path())?;
        Package::load(stage.path())?.validate()?;
        fs::rename(stage.path(), &destination).context("commit verified package generation")?;
        sync_dir(generations)?;
    }
    let installed = Package::load(&destination)?;
    installed.validate()?;
    let generation = Generation {
        path: destination,
        build_id: installed.manifest.build_id.clone(),
        tag: installed.manifest.tag.clone(),
        executable: installed.manifest.executable.clone(),
    };
    Ok((installed, generation))
}

/// The rollback target once `generation` is active: the displaced active, or
/// the old previous when the active build is installed again.
fn retained_previous(before: Option<&Receipt>, generation: &Generation) -> Option<Generation> {
    before.and_then(|r| {
        if r.active.path == generation.path {
            r.previous.clone()
        } else {
            Some(r.active.clone())
        }
    })
}

/// Remove what `generations` holds beyond the receipt's `active` and
/// `previous` (stint 2048): packages of this channel and abandoned `.stage-*`
/// scratch. Anything a live process holds (its executable, working directory
/// or an open file or directory, such as a running host's Python guest
/// mounts) stays, and so does anything unrecognized. Runs under the channel
/// lock after the activation committed, so a failure is logged and never
/// undoes the install. Returns what was removed.
fn prune_generations(
    receipt: &Receipt,
    in_use: impl Fn() -> std::io::Result<Vec<PathBuf>>,
) -> Vec<PathBuf> {
    let generations = receipt.root.join("generations");
    let listing = generations.canonicalize().and_then(|real| {
        let entries = fs::read_dir(&generations)?.collect::<std::io::Result<Vec<_>>>()?;
        Ok((real, entries))
    });
    let (real_generations, entries) = match listing {
        Ok(listing) => listing,
        Err(error) => {
            log::warn!(
                "distribution: removed no generation: cannot list {}: {error}",
                generations.display()
            );
            return vec![];
        }
    };
    if !entries.iter().any(|e| e.path() == receipt.active.path) {
        log::warn!(
            "distribution: removed no generation: active {} is not in the listing of {}",
            receipt.active.path.display(),
            generations.display()
        );
        return vec![];
    }
    let old: Vec<_> = entries
        .into_iter()
        .filter(|e| {
            let path = e.path();
            path != receipt.active.path && receipt.previous.as_ref().is_none_or(|p| p.path != path)
        })
        .collect();
    if old.is_empty() {
        return vec![];
    }
    log::info!(
        "distribution: pruning up to {} old generations in {}",
        old.len(),
        generations.display()
    );
    let mut removed = Vec::new();
    for entry in old {
        let path = entry.path();
        let real = real_generations.join(entry.file_name());
        match prunable(&entry, &real, &receipt.channel) {
            Ok(true) => {}
            Ok(false) => {
                log::info!(
                    "distribution: preserved unrecognized {} in generations",
                    path.display()
                );
                continue;
            }
            Err(error) => {
                log::warn!("distribution: preserved {}: {error}", path.display());
                continue;
            }
        }
        // Read right before each removal; the first prune can run long.
        let held = match in_use() {
            Ok(held) => held,
            Err(error) => {
                log::warn!(
                    "distribution: stopped pruning {}: cannot list what live processes hold: {error}",
                    generations.display()
                );
                break;
            }
        };
        // Both sides canonical, so a linked HOME or the /private prefix
        // cannot make a live generation look unused.
        if let Some(held) = held
            .into_iter()
            .map(|p| p.canonicalize().unwrap_or(p))
            .find(|p| p.starts_with(&real))
        {
            log::info!(
                "distribution: kept generation {} held by a live process at {}",
                path.display(),
                held.display()
            );
            continue;
        }
        // Renamed out of the way first, so an interrupted or failed delete
        // leaves `.stage-*` scratch the next prune and uninstall remove.
        let tombstone = match tempfile::Builder::new()
            .prefix(".stage-pruned-")
            .tempdir_in(&generations)
        {
            Ok(dir) => dir.keep(),
            Err(error) => {
                log::warn!(
                    "distribution: could not remove generation {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        if let Err(error) = fs::rename(&path, &tombstone) {
            log::warn!(
                "distribution: could not remove generation {}: {error}",
                path.display()
            );
            if let Err(error) = fs::remove_dir(&tombstone) {
                log::warn!(
                    "distribution: could not remove empty {}: {error}",
                    tombstone.display()
                );
            }
            continue;
        }
        match fs::remove_dir_all(&tombstone) {
            Ok(()) => {
                log::info!("distribution: removed generation {}", path.display());
                removed.push(path);
            }
            Err(error) => log::warn!(
                "distribution: could not finish removing generation {} (left as {}): {error}",
                path.display(),
                tombstone.display()
            ),
        }
    }
    removed
}

/// A real directory (never a link) that is installer staging scratch or a
/// valid package of `channel`, the check `uninstall` applies.
fn prunable(entry: &fs::DirEntry, real: &Path, channel: &str) -> Result<bool> {
    if !entry.file_type().context("inspect generation")?.is_dir() {
        return Ok(false);
    }
    let path = entry.path();
    if entry.file_name().to_string_lossy().starts_with(".stage-") {
        return Ok(true);
    }
    if !path.join("package.json").is_file() {
        return Ok(false);
    }
    let package = Package::load(&path)?;
    if package.root != real || package.manifest.channel != channel {
        return Ok(false);
    }
    package.validate()?;
    Ok(true)
}

/// Paths live processes hold: each one's executable, working directory and
/// open files and directories. A process whose details cannot be read
/// (exited since the listing, or another user's) is skipped; every process
/// of this user is readable.
#[cfg(target_os = "macos")]
pub fn paths_in_use() -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for pid in crate::bounded::all_pids()? {
        process_paths(pid, &mut paths);
    }
    Ok(paths)
}
#[cfg(not(target_os = "macos"))]
pub fn paths_in_use() -> std::io::Result<Vec<PathBuf>> {
    Err(std::io::Error::other(
        "paths held by live processes are only read on macOS",
    ))
}

/// `struct proc_fileinfo` from `<sys/proc_info.h>`; libc lacks it.
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}
/// `struct vnode_fdinfowithpath`, filled by `PROC_PIDFDVNODEPATHINFO`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}
#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

#[cfg(target_os = "macos")]
fn vnode_path(info: &libc::vnode_info_path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let bytes: Vec<u8> = info
        .vip_path
        .iter()
        .flatten()
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

/// Append `pid`'s executable, working directory and open vnode paths.
#[cfg(target_os = "macos")]
fn process_paths(pid: libc::pid_t, paths: &mut Vec<PathBuf>) {
    use std::mem::{size_of, zeroed};
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most `buffer.len()` bytes into `buffer`.
    let written =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if written > 0 {
        buffer.truncate(written as usize);
        paths.push(PathBuf::from(std::ffi::OsString::from_vec(buffer)));
    }
    // SAFETY: a zeroed proc_vnodepathinfo is a valid out-parameter.
    let mut dirs: libc::proc_vnodepathinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `dirs`.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut dirs).cast(),
            size,
        )
    };
    if written == size {
        paths.extend(vnode_path(&dirs.pvi_cdir));
    }
    let entry = size_of::<libc::proc_fdinfo>();
    let mut fds: Vec<libc::proc_fdinfo> = Vec::new();
    let mut capacity = 64;
    loop {
        // SAFETY: a zeroed proc_fdinfo is plain data.
        fds.resize_with(capacity, || unsafe { zeroed() });
        let bytes = (capacity * entry) as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `bytes` bytes into `fds`.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                bytes,
            )
        };
        if written <= 0 {
            return;
        }
        // A full buffer may have cut the list short.
        if written < bytes {
            fds.truncate(written as usize / entry);
            break;
        }
        capacity *= 2;
    }
    for fd in fds
        .iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
    {
        // SAFETY: a zeroed vnode_fdinfowithpath is a valid out-parameter.
        let mut info: VnodeFdInfoWithPath = unsafe { zeroed() };
        let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        // SAFETY: proc_pidfdinfo writes at most `size` bytes into `info`.
        let written = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                (&raw mut info).cast(),
                size,
            )
        };
        if written == size {
            paths.extend(vnode_path(&info.pvip));
        }
    }
}

fn installed_tag_text(tag: &str, build_id: &str) -> String {
    if tag.is_empty() {
        build_id.to_string()
    } else {
        tag.to_string()
    }
}

/// Record the package that just activated. This marker is not executable identity.
fn write_installed_tag(profile_dir: &Path, channel: &str, tag: &str) -> Result<()> {
    let path = profile_dir.join("installed_tag");
    atomic_write(&path, tag.as_bytes())?;
    log::info!(
        "distribution: wrote installed_tag {tag} for channel {channel} at {}",
        path.display()
    );
    Ok(())
}

fn check_update_base(receipt: Option<&Receipt>, expected: &str) -> Result<()> {
    if receipt.is_some_and(|r| r.active.build_id == expected) {
        Ok(())
    } else {
        Err(Error::Invalid(
            "installation changed while downloading; run update again".into(),
        ))
    }
}

fn atomic_link(path: &Path, target: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .ok_or_else(|| Error::Invalid("symlink has no parent".into()))?;
        fs::create_dir_all(parent).context("create integration parent")?;
        let temp = tempfile::Builder::new()
            .prefix(".plexi-link-")
            .tempdir_in(parent)
            .context("stage integration link")?;
        let staged = temp.path().join("link");
        std::os::unix::fs::symlink(target, &staged).context("create integration link")?;
        fs::rename(staged, path).context("activate integration link")?;
        sync_dir(parent)
    }
    #[cfg(windows)]
    {
        Err(Error::Invalid(format!(
            "symlink integration unsupported: {} -> {}",
            path.display(),
            target.display()
        )))
    }
}

/// Stage a real copy of the active app bundle beside the Applications
/// destination. Spotlight skips symlinks and hidden directories, so a link
/// into the generation store is invisible to search and leaves one
/// LaunchServices record per generation. Only our old link into this
/// installation root, or a copy the previous receipt records, is replaced.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn prepare_bundle_change(
    root: &Path,
    before: Option<&Receipt>,
    path: &Path,
    source: &Path,
    executable: &Path,
) -> Result<Change> {
    let previous = path.exists() || path.is_symlink();
    let recorded = before.is_some_and(|r| {
        r.integrations
            .iter()
            .any(|p| p.path == path && p.matches().unwrap_or(false))
    });
    let our_link = path.is_symlink()
        && fs::read_link(path)
            .context("read existing Applications link")?
            .starts_with(root);
    if previous && !recorded && !our_link {
        return Err(Error::Invalid(format!(
            "refusing to replace unowned bundle {}",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("Applications bundle has no parent".into()))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::Invalid("Applications bundle has no name".into()))?;
    let relative = executable
        .strip_prefix(source)
        .map_err(|_| Error::Invalid("bundle executable is outside its bundle".into()))?
        .to_path_buf();
    let scratch = tempfile::Builder::new()
        .prefix(".plexi-bundle-")
        .tempdir_in(parent)
        .context("stage Applications bundle")?;
    let staged = scratch.path().join(name);
    copy_bundle(source, &staged)?;
    let after_hash = hash_file(&staged.join(&relative))?;
    if after_hash != hash_file(executable)? {
        return Err(Error::Invalid(format!(
            "copied bundle executable differs from {}",
            executable.display()
        )));
    }
    let scratch = scratch.keep();
    Ok(Change {
        path: path.to_path_buf(),
        before: None,
        staged: PathBuf::new(),
        after_hash,
        executable: false,
        link_target: None,
        before_link: None,
        bundle: Some(BundleSwap {
            aside: scratch.join("previous"),
            staged,
            scratch,
            executable: relative,
            previous,
        }),
    })
}

/// `ditto` keeps the code signature, extended attributes and bundle metadata.
#[cfg(target_os = "macos")]
fn copy_bundle(source: &Path, destination: &Path) -> Result<()> {
    Helper::new("/usr/bin/ditto")
        .arg(source)
        .arg(destination)
        .run(&format!("ditto {}", source.display()), COPY_BUNDLE_LIMIT)?;
    Ok(())
}
#[cfg(all(test, unix, not(target_os = "macos")))]
fn copy_bundle(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination).context("create bundle copy")?;
    for entry in fs::read_dir(source).context("list bundle")? {
        let entry = entry.context("read bundle entry")?;
        let target = destination.join(entry.file_name());
        if entry.file_type().context("bundle entry type")?.is_dir() {
            copy_bundle(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target).context("copy bundle file")?;
        }
    }
    Ok(())
}

fn swap_bundle(path: &Path, swap: &BundleSwap) -> Result<()> {
    if swap.previous {
        fs::rename(path, &swap.aside).context(format!("move aside {}", path.display()))?;
    }
    fs::rename(&swap.staged, path).context(format!("activate {}", path.display()))?;
    sync_dir(path.parent().unwrap_or(path))
}

/// Undo an interrupted `swap_bundle`. The aside item exists only between the
/// swap and post-commit cleanup, so its presence means the swap started.
fn restore_bundle(path: &Path, after_hash: &str, swap: &BundleSwap) -> Result<()> {
    let ours = OwnedPath {
        path: path.to_path_buf(),
        sha256: after_hash.to_string(),
        link_target: None,
        bundle_executable: Some(swap.executable.clone()),
    };
    let aside = swap.aside.exists() || swap.aside.is_symlink();
    if (aside || !swap.previous) && ours.matches()? {
        fs::remove_dir_all(path).context(format!("remove {}", path.display()))?;
    }
    if aside && !path.exists() && !path.is_symlink() {
        fs::rename(&swap.aside, path).context(format!("restore {}", path.display()))?;
    }
    if !swap.aside.exists() && !swap.aside.is_symlink() {
        match fs::remove_dir_all(&swap.scratch) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::Io {
                    action: format!("remove {}", swap.scratch.display()),
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Discard the displaced link or copy once the new receipt is committed.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn finish_bundle_swap(swap: &BundleSwap) {
    if let Err(error) = fs::remove_dir_all(&swap.scratch) {
        log::warn!(
            "distribution: could not remove bundle scratch {}: {error}",
            swap.scratch.display()
        );
    }
}

/// Register (`-f`) or unregister (`-u`) a bundle with LaunchServices. Every
/// error degrades to a log line, including a run that could not be stopped:
/// it runs after the install has committed or while an uninstall removes the
/// bundle, the registration only tells Finder and Spotlight about the
/// bundle, and LaunchServices rescans bundles itself. The installed files
/// are correct either way.
#[cfg(all(target_os = "macos", not(test)))]
fn lsregister(flag: &str, path: &Path) {
    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    match Helper::new(LSREGISTER)
        .arg(flag)
        .arg(path)
        .run("lsregister", CHECK_LIMIT)
    {
        Ok(_) => log::info!("distribution: lsregister {flag} {}", path.display()),
        // -10814 (kLSApplicationNotFoundErr): unregistering a bundle
        // LaunchServices never knew, the normal case for generation bundles.
        Err(crate::bounded::RunError::Failed { stderr, .. })
            if flag == "-u" && String::from_utf8_lossy(&stderr).contains("-10814") =>
        {
            log::debug!(
                "distribution: lsregister -u {} was not registered",
                path.display()
            )
        }
        Err(error) => log::warn!(
            "distribution: lsregister {flag} {} failed: {error}",
            path.display()
        ),
    }
}

/// Tests never touch the user's LaunchServices database; they read the calls.
#[cfg(all(target_os = "macos", test))]
fn lsregister(flag: &str, path: &Path) {
    LSREGISTER_CALLS.with(|calls| {
        calls
            .borrow_mut()
            .push((flag.to_string(), path.to_path_buf()))
    });
}
#[cfg(all(target_os = "macos", test))]
thread_local! {
    static LSREGISTER_CALLS: std::cell::RefCell<Vec<(String, PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Bundles inside the generation store, which LaunchServices must forget so
/// `open -a` and Spotlight resolve to the Applications copy.
#[cfg(target_os = "macos")]
fn unregister_generation_bundles(root: &Path) {
    let Ok(generations) = fs::read_dir(root.join("generations")) else {
        return;
    };
    for generation in generations.flatten() {
        let Ok(entries) = fs::read_dir(generation.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|e| e == "app") {
                lsregister("-u", &entry.path());
            }
        }
    }
}

pub fn remove_owned(owned: &OwnedPath) -> Result<()> {
    if !owned.path.exists() && !owned.path.is_symlink() {
        return Ok(());
    }
    if !owned.matches()? {
        return Err(Error::Invalid(format!(
            "preserving changed or unowned file {}",
            owned.path.display()
        )));
    }
    if owned.bundle_executable.is_some() {
        return fs::remove_dir_all(&owned.path).context(format!("remove {}", owned.path.display()));
    }
    remove_if_present(&owned.path)
}

#[cfg(unix)]
fn completion_path(receipt: &Receipt, shell: &str) -> PathBuf {
    let name = release::command_name(&receipt.channel);
    let file = match shell {
        "zsh" => format!("_{name}"),
        "fish" => format!("{name}.fish"),
        _ => name,
    };
    receipt.root.join("completions").join(shell).join(file)
}

/// User directories that decide where drop-in completions live. Resolved
/// once from the process environment by [`UserDirs::from_env`]; callers that
/// must not read the environment (tests) construct it directly.
#[cfg(unix)]
#[derive(Debug, Clone, Default)]
pub struct UserDirs {
    pub home: Option<PathBuf>,
    pub xdg_data: Option<PathBuf>,
}

#[cfg(unix)]
impl UserDirs {
    pub fn from_env() -> Self {
        Self {
            home: std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(dirs::home_dir),
            xdg_data: xdg_data_dir(),
        }
    }
}

#[cfg(unix)]
pub fn dropin_completion_paths(name: &str, shell: &str, dirs: &UserDirs) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    match shell {
        "fish" => {
            if let Some(xdg) = &dirs.xdg_data {
                paths.push(
                    xdg.join("fish/vendor_completions.d")
                        .join(format!("{name}.fish")),
                );
            }
        }
        "bash" => {
            if let Some(xdg) = &dirs.xdg_data {
                paths.push(xdg.join("bash-completion/completions").join(name));
            }
        }
        "zsh" => {
            if let Some(home) = &dirs.home {
                let zfunc = home.join(".zfunc");
                if zfunc.is_dir() {
                    paths.push(zfunc.join(format!("_{name}")));
                }
            }
        }
        _ => {}
    }
    paths
}

/// Login interactive bash reads the first of these that exists.
#[cfg(unix)]
fn bash_login_profile(home: &Path) -> PathBuf {
    let profile = home.join(".bash_profile");
    if profile.exists() {
        return profile;
    }
    let login = home.join(".bash_login");
    if login.exists() {
        return login;
    }
    home.join(".profile")
}

#[cfg(unix)]
fn prepare_path_registration(receipt: &mut Receipt, changes: &mut Vec<Change>) -> Result<()> {
    let home =
        dirs::home_dir().ok_or_else(|| Error::Invalid("no home for shell configuration".into()))?;
    let marker = format!("# Plexi command path: {}", receipt.bin_dir.display());
    let block = format!(
        "\n{marker}\nexport PATH={}:\"$PATH\"\n# End Plexi command path\n",
        quote_shell(&receipt.bin_dir)
    );
    let mut paths = vec![
        home.join(".profile"),
        home.join(".zprofile"),
        home.join(".zshrc"),
        home.join(".bashrc"),
    ];
    if home.join(".bash_profile").exists() {
        paths.push(home.join(".bash_profile"));
    } else if home.join(".bash_login").exists() {
        paths.push(home.join(".bash_login"));
    }
    let mut blocks: std::collections::BTreeMap<PathBuf, Vec<String>> = paths
        .into_iter()
        .map(|path| (path, vec![block.clone()]))
        .collect();
    if !receipt.channel.starts_with("pr-") {
        let zsh_dir = std::env::var_os("PLEXI_ORIG_ZDOTDIR")
            .or_else(|| std::env::var_os("ZDOTDIR"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.clone());
        let fish_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("fish");
        for (shell, path) in [
            ("zsh", zsh_dir.join(".zshrc")),
            ("bash", home.join(".bashrc")),
            ("fish", fish_dir.join("config.fish")),
        ] {
            let completion = quote_shell(&completion_path(receipt, shell));
            let source = match shell {
                // Explicitly source after compinit, even with an old compdump:
                // autoload can still refer to a removed legacy _plexi file.
                "zsh" => format!(
                    "if [[ -r {completion} ]]; then\n  if (( ! $+functions[compdef] )); then\n    autoload -Uz compinit\n    compinit\n  fi\n  source {completion}\nfi"
                ),
                "fish" => format!("if test -r {completion}\n  source {completion}\nend"),
                _ => format!("if [ -r {completion} ]; then\n  . {completion}\nfi"),
            };
            blocks.entry(path).or_default().push(format!(
                "\n# Plexi completions: {}\n{source}\n# End Plexi completions\n",
                receipt.root.display()
            ));
        }
        // Host panes exec `bash -i -l`. A login interactive bash reads
        // .bash_profile, else .bash_login, else .profile — not .bashrc — so
        // the .bashrc registration above never reaches a pane on its own.
        let login = bash_login_profile(&home);
        let completion = quote_shell(&completion_path(receipt, "bash"));
        let source = if login.ends_with(".profile") {
            format!(
                "if [ -n \"$BASH_VERSION\" ] && [ -r {completion} ]; then\n  . {completion}\nfi"
            )
        } else {
            format!("if [ -r {completion} ]; then\n  . {completion}\nfi")
        };
        log::info!(
            "distribution: registered bash completions for login shells in {}",
            login.display()
        );
        blocks.entry(login).or_default().push(format!(
            "\n# Plexi completions: {}\n{source}\n# End Plexi completions\n",
            receipt.root.display()
        ));
    }
    for (path, blocks) in blocks {
        let mut existing = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(Error::Io {
                    action: format!("read shell profile {}", path.display()),
                    source,
                });
            }
        };
        let original = existing.clone();
        for block in blocks {
            if !existing.contains(&block) {
                let marker = block.trim_start().lines().next().unwrap_or_default();
                if existing.contains(marker) {
                    return Err(Error::Invalid(format!(
                        "Plexi shell block was edited in {}; update it manually",
                        path.display()
                    )));
                }
                existing.push_str(&block);
            }
            if !receipt
                .path_edits
                .iter()
                .any(|edit| edit.path == path && edit.block == block)
            {
                receipt.path_edits.push(PathEdit {
                    path: path.clone(),
                    block,
                });
            }
        }
        if existing != original {
            // Follow a user's dotfile symlink to edit its contents atomically,
            // retaining the symlink itself and preserving all unrelated text.
            let destination = if path.is_symlink() {
                path.canonicalize().context("resolve shell profile link")?
            } else {
                path.clone()
            };
            changes.push(prepare_file(
                &receipt.root,
                &destination,
                existing.as_bytes(),
                changes.len(),
            )?);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn remove_path_registration(receipt: &Receipt) -> Result<()> {
    let mut shared_edits = Vec::new();
    let registry = default_root()?.join("installations");
    if registry.is_dir() {
        for entry in fs::read_dir(registry).context("list other installations")? {
            let entry = entry.context("read installation registry entry")?;
            if entry.path().extension().is_some_and(|e| e == "json") {
                let root: PathBuf = serde_json::from_slice(
                    &fs::read(entry.path()).context("read other installation")?,
                )?;
                if root != receipt.root
                    && let Some(other) = read_receipt(&root)?
                {
                    shared_edits.extend(other.path_edits);
                }
            }
        }
    }
    for edit in &receipt.path_edits {
        if shared_edits
            .iter()
            .any(|other| other.path == edit.path && other.block == edit.block)
        {
            continue;
        }
        if !edit.path.exists() {
            continue;
        }
        let text = fs::read_to_string(&edit.path).context("read shell PATH configuration")?;
        if text.contains(&edit.block) {
            let destination = edit
                .path
                .canonicalize()
                .context("resolve shell PATH configuration")?;
            atomic_write(&destination, text.replace(&edit.block, "").as_bytes())?;
        }
    }
    Ok(())
}

/// Remove the managed installation. Returns what was kept by rule: entries in
/// `generations` that are not this channel's packages (logged and kept, as
/// the prune keeps them). Once removal has started it runs to the end, so the
/// receipt never outlives the generations it names; if anything then failed
/// to go, the result is an error naming each path, since with no receipt a
/// reinstall refuses those paths as unowned.
pub fn uninstall(root: &Path) -> Result<Vec<PathBuf>> {
    uninstall_in(root, &default_root()?)
}

fn uninstall_in(root: &Path, home: &Path) -> Result<Vec<PathBuf>> {
    let _lock = lock(root)?;
    let _integration_lock = lock(&home.join("integration-lock"))?;
    recover(root)?;
    let receipt = read_receipt(root)?
        .ok_or_else(|| Error::Invalid("no managed installation found; no files removed".into()))?;
    // Preflight every owned integration before deleting any of them.
    for owned in &receipt.integrations {
        if (owned.path.exists() || owned.path.is_symlink()) && !owned.matches()? {
            return Err(Error::Invalid(format!(
                "preserving changed integration {}",
                owned.path.display()
            )));
        }
    }
    #[cfg(windows)]
    windows_remove(&receipt)?;
    let mut left = Vec::new();
    let mut keep = |path: &Path, why: &dyn std::fmt::Display| {
        log::warn!(
            "distribution: uninstall left {} in place: {why}",
            path.display()
        );
        left.push(path.to_path_buf());
    };
    let mut failed = Vec::new();
    let mut fail = |path: &Path, error: &dyn std::fmt::Display| {
        log::error!(
            "distribution: uninstall could not remove {}: {error}",
            path.display()
        );
        failed.push(format!("  {}: {error}", path.display()));
    };
    #[cfg(unix)]
    if let Err(error) = remove_path_registration(&receipt) {
        for edit in &receipt.path_edits {
            fail(&edit.path, &error);
        }
    }
    #[cfg(target_os = "macos")]
    {
        unregister_generation_bundles(root);
        for owned in receipt
            .integrations
            .iter()
            .filter(|o| o.bundle_executable.is_some())
        {
            lsregister("-u", &owned.path);
        }
    }
    for owned in &receipt.integrations {
        if let Err(error) = remove_owned(owned) {
            fail(&owned.path, &error);
        }
    }
    // The prune's rule: only real directories that are this channel's
    // packages, and `.stage-*` scratch. Links and anything else stay.
    let generations = root.join("generations");
    let listing = generations.canonicalize().and_then(|real| {
        let entries = fs::read_dir(&generations)?.collect::<std::io::Result<Vec<_>>>()?;
        Ok((real, entries))
    });
    match listing {
        Ok((real, entries)) => {
            for entry in entries {
                let path = entry.path();
                match prunable(&entry, &real.join(entry.file_name()), &receipt.channel) {
                    Ok(true) => {
                        if let Err(error) = fs::remove_dir_all(&path) {
                            fail(&path, &error);
                        }
                    }
                    Ok(false) => keep(&path, &"not a package of this channel"),
                    Err(error) => keep(&path, &error),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => fail(&generations, &error),
    }
    // Activation backups can contain old shell configuration and receipts.
    // They are installer-owned scratch, not retained user profile data.
    match fs::remove_dir_all(root.join("transaction")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => fail(&root.join("transaction"), &error),
    }
    if let Err(error) = remove_if_present(&root.join(RECEIPT)) {
        fail(&root.join(RECEIPT), &error);
    }
    for shell in ["zsh", "bash", "fish"] {
        let _ = fs::remove_dir(root.join("completions").join(shell));
    }
    let _ = fs::remove_dir(root.join("completions"));
    let _ = fs::remove_dir(root.join("generations"));
    drop(_lock);
    let _ = fs::remove_file(root.join("install.lock"));
    let _ = fs::remove_dir(root);
    log::info!(
        "distribution: removed managed channel={} root={}; user data retained; {} items left in place, {} failed",
        receipt.channel,
        root.display(),
        left.len(),
        failed.len()
    );
    if !failed.is_empty() {
        let kept = left_in_place_notice(&left)
            .map(|notice| format!("\n{notice}"))
            .unwrap_or_default();
        return Err(Error::Invalid(format!(
            "Could not remove {} items; delete these before reinstalling:\n{}{kept}",
            failed.len(),
            failed.join("\n")
        )));
    }
    Ok(left)
}

/// The line `uninstall`'s callers print when it left items in place.
pub fn left_in_place_notice(left: &[PathBuf]) -> Option<String> {
    (!left.is_empty()).then(|| {
        let paths: Vec<String> = left.iter().map(|p| format!("  {}", p.display())).collect();
        format!(
            "Left {} items in place (not this installation's):\n{}",
            left.len(),
            paths.join("\n")
        )
    })
}

pub fn rollback(root: &Path) -> Result<Receipt> {
    rollback_in(root, InstallPlaces::for_channel)
}

fn rollback_in(root: &Path, places: impl FnOnce(&str) -> Result<InstallPlaces>) -> Result<Receipt> {
    // install takes the same lock, performs the same checks and retains the
    // displaced generation, so rolling forward again uses the same path.
    let receipt =
        read_receipt(root)?.ok_or_else(|| Error::Invalid("no managed installation".into()))?;
    let previous = receipt
        .previous
        .ok_or_else(|| Error::Invalid("no retained rollback generation".into()))?;
    let package = Package::load(&previous.path)?;
    let places = places(&receipt.channel)?;
    install_checked(
        &package,
        InstallOptions {
            channel: receipt.channel,
            root: receipt.root,
            bin_dir: receipt.bin_dir,
            applications_dir: receipt.applications_dir,
            modify_path: !receipt.path_edits.is_empty(),
        },
        None,
        &places,
    )
}

#[cfg(unix)]
pub fn register_path(root: &Path) -> Result<Receipt> {
    let _lock = lock(root)?;
    let _integration_lock = lock(&default_root()?.join("integration-lock"))?;
    let root = root
        .canonicalize()
        .context("canonicalize installation root")?;
    recover(&root)?;
    let before =
        read_receipt(&root)?.ok_or_else(|| Error::Invalid("no managed installation".into()))?;
    let mut receipt = before.clone();
    let mut changes = Vec::new();
    prepare_path_registration(&mut receipt, &mut changes)?;
    let journal = Journal {
        before: Some(before),
        after: receipt.clone(),
        changes,
        windows_path: None,
    };
    write_json(&root.join("transaction.json"), &journal)?;
    let result = (|| {
        apply_changes(&journal.changes)?;
        write_json(&root.join(RECEIPT), &receipt)?;
        remove_if_present(&root.join("transaction.json"))?;
        sync_dir(&root)
    })();
    if let Err(error) = result {
        recover(&root)?;
        return Err(error);
    }
    Ok(receipt)
}

pub fn launch(root: &Path, args: &[std::ffi::OsString]) -> Result<i32> {
    if let Ok(_lock) = lock(root) {
        recover(root)?;
    }
    let receipt = read_receipt(root)?.ok_or_else(|| {
        Error::Invalid("installation is incomplete; run the installer again".into())
    })?;
    // Contextual bare-command routing is limited to an actual Plexi pane.
    if receipt.channel == "stable"
        && std::env::var("PLEXI_RUNNING").as_deref() == Ok("1")
        && let Ok(channel) = std::env::var("PLEXI_CHANNEL")
        && channel != "stable"
        && channel != "main"
        && let Some(other) = find_installation(&channel)?
    {
        return launch(&other.root, args);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "foreground: the installed Plexi takes over this process and terminal"
    )]
    let mut command = Command::new(receipt.active.executable());
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let source = command.exec();
        Err(Error::Io {
            action: "launch installed Plexi".into(),
            source,
        })
    }
    #[cfg(windows)]
    {
        Ok(command
            .status()
            .context("launch installed Plexi")?
            .code()
            .unwrap_or(1))
    }
}

fn running_identity_matches(response: &serde_json::Value, build_id: &str, commit: &str) -> bool {
    response.get("ready").and_then(|v| v.as_bool()) == Some(true)
        && response
            .pointer("/running/build_id")
            .and_then(|v| v.as_str())
            == Some(build_id)
        && response
            .pointer("/running/source_commit")
            .and_then(|v| v.as_str())
            == Some(commit)
}

/// A host that was running when the install tried to launch.
#[derive(Debug, PartialEq, Eq)]
pub struct RunningHost {
    pub pid: Option<u32>,
}

/// What `launch_ready` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Launched {
    /// The installed build is the verified running host.
    Ready,
    /// Another host was running. No build was run against its profile; the
    /// installed build starts on the next launch after that host exits.
    Deferred(RunningHost),
}

/// Time limits for `launch_ready_in`.
pub struct LaunchLimits {
    /// The endpoint connect of the host-presence probe.
    pub probe: Duration,
    /// `host start`: its own 90s readiness wait plus profile initialization
    /// and seeding, which run before that wait begins.
    pub start: Duration,
    /// `host status --json`.
    pub status: Duration,
}

const LAUNCH_LIMITS: LaunchLimits = LaunchLimits {
    probe: Duration::from_secs(2),
    start: Duration::from_secs(300),
    status: Duration::from_secs(30),
};

/// The profile the installed channel's host uses.
fn channel_profile_dir(channel: &str) -> Result<PathBuf> {
    let account = crate::host_presence::account_home();
    #[cfg(unix)]
    let env_home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    #[cfg(windows)]
    let env_home = account.clone(); // Windows hosts use the known folder on every channel.
    channel_profile_dir_from(channel, env_home, account)
}

fn channel_profile_dir_from(
    channel: &str,
    env_home: Option<PathBuf>,
    account_home: Option<PathBuf>,
) -> Result<PathBuf> {
    use crate::host_presence::ACCOUNT_HOME_ERROR;
    let (home, error) = if channel.starts_with("pr-") {
        #[cfg(unix)]
        let error = "cannot resolve Plexi PR profile home: HOME is unset or empty";
        #[cfg(windows)]
        let error = ACCOUNT_HOME_ERROR;
        (env_home, error)
    } else {
        (account_home, ACCOUNT_HOME_ERROR)
    };
    let home = home.ok_or_else(|| Error::Invalid(error.into()))?;
    Ok(home.join(crate::host_presence::profile_dir_name(channel)))
}

/// Start the installed build as the running host, unless a host is already
/// running on its profile (stint 1605).
pub fn launch_ready(receipt: &Receipt) -> Result<Launched> {
    launch_ready_in(
        receipt,
        &channel_profile_dir(&receipt.channel)?,
        &LAUNCH_LIMITS,
    )
}

/// `launch_ready` against an explicit profile. A running host is never
/// stopped and no build is run to ask about it; when the probe cannot tell,
/// nothing is started.
pub fn launch_ready_in(
    receipt: &Receipt,
    profile_dir: &Path,
    limits: &LaunchLimits,
) -> Result<Launched> {
    use crate::host_presence::{Presence, probe};
    let name = display_name(&receipt.channel);
    match probe(profile_dir, Instant::now() + limits.probe) {
        Presence::Running { pid, evidence } => {
            log::info!(
                "distribution: running host found ({evidence:?}, pid={pid:?}) on {}; deferring start of build={}",
                profile_dir.display(),
                receipt.active.build_id
            );
            return Ok(Launched::Deferred(RunningHost { pid }));
        }
        Presence::Unknown(reason) => {
            log::warn!(
                "distribution: cannot tell whether a host is running on {}: {reason}",
                profile_dir.display()
            );
            return Err(Error::Invalid(format!(
                "cannot tell whether {name} is running ({reason}); nothing was started. Quit {name} if it is open, then open it again"
            )));
        }
        Presence::NotRunning => log::info!(
            "distribution: no running host on {}; starting build={}",
            profile_dir.display(),
            receipt.active.build_id
        ),
    }
    let package = Package::load(&receipt.active.path)?;
    let start_hint = format!("run {} host start", receipt.active.executable().display());
    let host_command = |args: &[&str]| {
        let mut helper = Helper::new(receipt.active.executable());
        if let Some(home) = dirs::home_dir() {
            helper.current_dir(home);
        }
        helper.args(args);
        clean_environment(&mut helper);
        helper
    };
    // `host start` defaults to 15s. A cold Windows install missed that and
    // the package gate reported the host as not ready. The e2e scripts use 90s.
    host_command(&["host", "start", "--timeout-secs", "90"])
        .run("installed host start", limits.start)
        .map_err(|error| Error::Invalid(format!("{error}; {start_hint}")))?;
    // An already-running older host also reports ready; require its identity.
    let status = host_command(&["host", "status", "--json"])
        .run_any_exit("running host identity query", limits.status)?;
    let response: serde_json::Value = if status.status.success() {
        serde_json::from_slice(&status.output.stdout).unwrap_or_default()
    } else {
        serde_json::Value::Null
    };
    if !running_identity_matches(
        &response,
        &receipt.active.build_id,
        &package.manifest.source_commit,
    ) {
        log::warn!(
            "distribution: running host identity unverified or differs from installed build={}",
            receipt.active.build_id
        );
        return Err(Error::Invalid(
            "running host identity is unverified or differs from the installed build; restart it cleanly and retry"
                .into(),
        ));
    }
    log::info!(
        "distribution: verified running host build={} commit={}",
        receipt.active.build_id,
        package.manifest.source_commit
    );
    Ok(Launched::Ready)
}

/// The update restart: wait for the old host `wait_pid` to exit, then launch
/// the installed generation, which defers if another host started meanwhile.
pub fn restart(root: &Path, wait_pid: u32) -> Result<Launched> {
    restart_in(root, wait_pid, None, &LAUNCH_LIMITS)
}

fn restart_in(
    root: &Path,
    wait_pid: u32,
    profile_dir: Option<&Path>,
    limits: &LaunchLimits,
) -> Result<Launched> {
    wait_for_parent(wait_pid)?;
    let receipt = read_receipt(root)?
        .ok_or_else(|| Error::Invalid("installation disappeared during restart".into()))?;
    let profile_dir = match profile_dir {
        Some(dir) => dir.to_path_buf(),
        None => channel_profile_dir(&receipt.channel)?,
    };
    launch_ready_in(&receipt, &profile_dir, limits)
}

pub fn wait_for_parent(pid: u32) -> Result<()> {
    let start = Instant::now();
    while process_alive(pid) {
        if start.elapsed() > Duration::from_secs(120) {
            return Err(Error::Invalid(format!("process {pid} has not exited")));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let result = WaitForSingleObject(handle, 0) == 258;
        CloseHandle(handle);
        result
    }
}

/// `env` is the restart helper's whole environment: the scheduling host's
/// children env, which the relaunched host inherits as its launcher env.
pub fn schedule_restart(
    receipt: &Receipt,
    pid: u32,
    env: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Result<()> {
    let installer = receipt.active.path.join(if cfg!(windows) {
        "plexi-installer.exe"
    } else {
        "plexi-installer"
    });
    #[expect(
        clippy::disallowed_methods,
        reason = "detached: the restart must outlive this installer"
    )]
    let mut command = Command::new(installer);
    command
        .args(["restart", "--receipt"])
        .arg(&receipt.root)
        .arg("--wait-pid")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    let env: Vec<_> = env.into_iter().collect();
    command.envs(env.iter().map(|(k, v)| (k, v)));
    clean_environment_from(&mut command, env.into_iter());
    command
        .spawn()
        .context("schedule restart of installed generation")?;
    Ok(())
}

#[cfg(not(windows))]
fn prepare_windows_integration(
    _receipt: &mut Receipt,
    _changes: &mut Vec<Change>,
) -> Result<Option<WindowsPathChange>> {
    Ok(None)
}

#[cfg(windows)]
fn powershell(script: &str, env: &[(&str, &std::ffi::OsStr)]) -> Result<crate::bounded::Output> {
    let mut helper = Helper::new("powershell");
    helper.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    for (key, value) in env {
        helper.env(key, value);
    }
    Ok(helper.run("Windows integration", CHECK_LIMIT)?)
}
#[cfg(windows)]
fn read_windows_path() -> Result<String> {
    let output = powershell(
        "$ErrorActionPreference='Stop'; ConvertTo-Json -Compress -InputObject ([string][Environment]::GetEnvironmentVariable('Path','User'))",
        &[],
    )?;
    Ok(serde_json::from_slice(&output.stdout)?)
}
#[cfg(windows)]
fn write_windows_path(path: &str) -> Result<()> {
    powershell(
        "$ErrorActionPreference='Stop'; [Environment]::SetEnvironmentVariable('Path',$env:PLEXI_REGISTER_PATH,'User')",
        &[("PLEXI_REGISTER_PATH", std::ffi::OsStr::new(path))],
    )?;
    Ok(())
}
#[cfg(windows)]
pub fn windows_shell_path(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return path.to_path_buf();
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    match prefix.kind() {
        Prefix::VerbatimDisk(_) => PathBuf::from(OsString::from_wide(&wide[4..])),
        Prefix::VerbatimUNC(_, _) => {
            let mut ordinary = vec![b'\\' as u16, b'\\' as u16];
            ordinary.extend_from_slice(&wide[8..]);
            PathBuf::from(OsString::from_wide(&ordinary))
        }
        _ => path.to_path_buf(),
    }
}

#[cfg(windows)]
fn prepare_windows_integration(
    receipt: &mut Receipt,
    changes: &mut Vec<Change>,
) -> Result<Option<WindowsPathChange>> {
    let before = read_windows_path()?;
    let shell_bin = windows_shell_path(&receipt.bin_dir);
    let bin = shell_bin.to_string_lossy();
    let exists = before.split(';').any(|p| p.eq_ignore_ascii_case(&bin));
    receipt.windows_path_added |= !exists;
    let registry = default_root()?.join("installations");
    if registry.is_dir() {
        for entry in fs::read_dir(registry).context("list shared PATH owners")? {
            let entry = entry.context("read shared PATH owner")?;
            if entry.path().extension().is_some_and(|e| e == "json") {
                let root: PathBuf = serde_json::from_slice(
                    &fs::read(entry.path()).context("read shared installation")?,
                )?;
                if read_receipt(&root)?
                    .is_some_and(|r| r.bin_dir == receipt.bin_dir && r.windows_path_added)
                {
                    receipt.windows_path_added = true;
                }
            }
        }
    }
    let after = if exists {
        before.clone()
    } else {
        format!("{bin};{before}")
    };
    let menu = dirs::data_dir()
        .ok_or_else(|| Error::Invalid("no Start Menu directory".into()))?
        .join("Microsoft/Windows/Start Menu/Programs");
    let path = menu.join(format!("{}.lnk", display_name(&receipt.channel)));
    if path.exists()
        && !receipt
            .integrations
            .iter()
            .any(|p| p.path == path && p.matches().unwrap_or(false))
    {
        return Err(Error::Invalid(format!(
            "unowned Start Menu shortcut {}",
            path.display()
        )));
    }
    let stage = receipt.root.join("transaction/menu.lnk");
    let launcher = receipt
        .bin_dir
        .join(format!("{}.exe", release::command_name(&receipt.channel)));
    let shell_stage = windows_shell_path(&stage);
    let shell_launcher = windows_shell_path(&launcher);
    powershell(
        "$ErrorActionPreference='Stop'; $w=New-Object -ComObject WScript.Shell; $s=$w.CreateShortcut($env:PLEXI_REGISTER_LINK); $s.TargetPath=$env:PLEXI_REGISTER_EXE; $s.Arguments='host start'; $s.Save()",
        &[
            ("PLEXI_REGISTER_LINK", shell_stage.as_os_str()),
            ("PLEXI_REGISTER_EXE", shell_launcher.as_os_str()),
        ],
    )?;
    let change = prepare_file(
        &receipt.root,
        &path,
        &fs::read(&stage).context("read staged shortcut")?,
        changes.len(),
    )?;
    receipt.integrations.retain(|p| p.path != path);
    receipt.integrations.push(OwnedPath {
        path,
        sha256: change.after_hash.clone(),
        link_target: None,
        bundle_executable: None,
    });
    changes.push(change);
    Ok(Some(WindowsPathChange { before, after }))
}
#[cfg(windows)]
fn windows_remove(receipt: &Receipt) -> Result<()> {
    if !receipt.windows_path_added {
        return Ok(());
    }
    if fs::read_dir(&receipt.bin_dir)
        .context("list shared Windows launchers")?
        .any(|e| {
            e.is_ok_and(|e| {
                e.path().extension().is_some_and(|x| x == "json")
                    && e.file_name()
                        != format!("{}.install.json", release::command_name(&receipt.channel))
                            .as_str()
            })
        })
    {
        return Ok(());
    }
    let before = read_windows_path()?;
    let shell_bin = windows_shell_path(&receipt.bin_dir);
    let after = before
        .split(';')
        .filter(|p| !p.eq_ignore_ascii_case(&shell_bin.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(";");
    write_windows_path(&after)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1610: a completion script past the capture limit fails the
    /// install instead of being installed cut.
    #[cfg(unix)]
    #[test]
    fn an_oversized_completion_script_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("plexi");
        let script = format!(
            "#!/bin/sh\nhead -c {} /dev/zero\n",
            crate::bounded::CAPTURE_LIMIT + 1
        );
        fs::write(&exe, script).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let error = completion_script(&exe, "zsh", "plexi").unwrap_err();
        assert!(
            matches!(
                error,
                Error::Helper(crate::bounded::RunError::OutputTooLarge { .. })
            ),
            "{error}"
        );
        fs::write(&exe, "#!/bin/sh\necho '#compdef plexi'\n").unwrap();
        assert_eq!(
            completion_script(&exe, "zsh", "plexi").unwrap(),
            b"#compdef plexi\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn shell_paths_remove_verbatim_namespaces_without_losing_spaces_or_unc() {
        for (input, expected) in [
            (r"\\?\C:\Users\Plexi User\bin", r"C:\Users\Plexi User\bin"),
            (
                r"\\?\UNC\server\share\Plexi User",
                r"\\server\share\Plexi User",
            ),
            (r"C:\Users\Plexi User\bin", r"C:\Users\Plexi User\bin"),
        ] {
            assert_eq!(windows_shell_path(Path::new(input)), Path::new(expected));
        }
    }

    #[test]
    fn channel_profile_dir_selects_the_home_for_the_channel() {
        let env = PathBuf::from("env-home");
        let account = PathBuf::from("account-home");
        for (channel, expected) in [
            ("alpha", account.join(".plexi-alpha")),
            ("stable", account.join(".plexi")),
            ("pr-12", env.join(".plexi-pr-12")),
        ] {
            let dir = channel_profile_dir_from(channel, Some(env.clone()), Some(account.clone()));
            assert_eq!(dir.unwrap(), expected);
        }
        let err = channel_profile_dir_from("beta", Some(env), None).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        #[cfg(unix)]
        assert!(err.to_string().contains("getpwuid_r for the current uid"));
    }

    #[test]
    fn alpha_install_records_profile_installed_tag() {
        let home = tempfile::tempdir().unwrap();
        let profile =
            |channel| channel_profile_dir_from(channel, None, Some(home.path().into())).unwrap();
        write_installed_tag(&profile("alpha"), "alpha", "v1.2.3-alpha.4").unwrap();
        let path = home.path().join(".plexi-alpha/installed_tag");
        assert_eq!(fs::read_to_string(&path).unwrap(), "v1.2.3-alpha.4");
        write_installed_tag(&profile("stable"), "stable", "build-no-tag").unwrap();
        assert_eq!(
            fs::read_to_string(home.path().join(".plexi/installed_tag")).unwrap(),
            "build-no-tag"
        );
        assert_eq!(installed_tag_text("", "build-9"), "build-9");
        assert_eq!(
            installed_tag_text("v0.1.0-alpha.2", "build-9"),
            "v0.1.0-alpha.2"
        );
    }

    #[test]
    fn a_second_installer_cannot_lock_the_same_channel() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = lock(dir.path()).unwrap();
        assert!(lock(dir.path()).is_err());
    }

    #[test]
    fn interrupted_activation_restores_the_previous_record_and_integration() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("bin/plexi");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&link, b"old launcher").unwrap();
        let change = prepare_file(dir.path(), &link, b"new launcher", 0).unwrap();
        let journal = Journal {
            before: None,
            after: fixture_receipt(dir.path()),
            changes: vec![change],
            windows_path: None,
        };
        write_json(&dir.path().join("transaction.json"), &journal).unwrap();
        apply_changes(&journal.changes).unwrap();
        write_json(&dir.path().join(RECEIPT), &journal.after).unwrap();
        recover(dir.path()).unwrap();
        assert_eq!(fs::read(&link).unwrap(), b"old launcher");
        assert!(!dir.path().join(RECEIPT).exists());
    }

    #[test]
    fn running_identity_requires_matching_build_and_commit() {
        for (response, matches) in [
            (
                serde_json::json!({"ready": true, "running": {"build_id": "build-b", "source_commit": "commit-b"}}),
                true,
            ),
            (
                serde_json::json!({"ready": true, "running": {"build_id": "build-a", "source_commit": "commit-b"}}),
                false,
            ),
            (
                serde_json::json!({"ready": true, "running": {"build_id": "build-b", "source_commit": "commit-a"}}),
                false,
            ),
            (serde_json::json!({"ready": true, "running": null}), false),
            (
                serde_json::json!({"ready": false, "running": {"build_id": "build-b", "source_commit": "commit-b"}}),
                false,
            ),
        ] {
            assert_eq!(
                running_identity_matches(&response, "build-b", "commit-b"),
                matches
            );
        }
    }

    #[test]
    fn modified_integration_is_never_removed_as_owned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plexi");
        fs::write(&path, b"managed").unwrap();
        let owned = OwnedPath {
            path: path.clone(),
            sha256: crate::package::hash_file(&path).unwrap(),
            link_target: None,
            bundle_executable: None,
        };
        fs::write(&path, b"unrelated development binary").unwrap();
        assert!(remove_owned(&owned).is_err());
        assert!(path.exists());
    }

    #[test]
    fn updates_cannot_overwrite_a_concurrent_upgrade_or_rollback() {
        let receipt = fixture_receipt(Path::new("/unused"));
        assert!(check_update_base(Some(&receipt), "new").is_ok());
        assert!(check_update_base(Some(&receipt), "old").is_err());
        assert!(check_update_base(None, "new").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_integration_changes_preserve_private_dotfile_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".zshrc");
        fs::write(&path, b"#!/bin/sh\nuser shell configuration").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let change = prepare_file(
            dir.path(),
            &path,
            b"#!/bin/sh\nuser shell configuration plus PATH",
            0,
        )
        .unwrap();
        apply_changes(&[change]).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn launch_environment_restores_original_zsh_configuration() {
        let mut helper = Helper::new("unused");
        clean_environment_from(
            &mut helper,
            [
                ("PLEXI_ORIG_ZDOTDIR".into(), "/user/zsh".into()),
                (
                    "ZDOTDIR".into(),
                    "/user/.plexi-beta/shell-integration/zsh".into(),
                ),
                ("PLEXI_CHANNEL".into(), "beta".into()),
            ]
            .into_iter(),
        );
        let edits: std::collections::BTreeMap<_, _> = helper.get_envs().collect();
        assert_eq!(
            edits[std::ffi::OsStr::new("ZDOTDIR")],
            Some(std::ffi::OsStr::new("/user/zsh"))
        );
        assert_eq!(edits[std::ffi::OsStr::new("PLEXI_ORIG_ZDOTDIR")], None);
        assert_eq!(edits[std::ffi::OsStr::new("PLEXI_CHANNEL")], None);
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_windows_path_registration_restores_previous_value() {
        let dir = tempfile::tempdir().unwrap();
        let before = read_windows_path().unwrap();
        let after = format!("{};{before}", dir.path().display());
        let journal = Journal {
            before: None,
            after: fixture_receipt(dir.path()),
            changes: vec![],
            windows_path: Some(WindowsPathChange {
                before: before.clone(),
                after: after.clone(),
            }),
        };
        write_json(&dir.path().join("transaction.json"), &journal).unwrap();
        write_windows_path(&after).unwrap();
        let result = recover(dir.path());
        // Restore even if the assertion below needs to report a failure.
        let observed = read_windows_path().unwrap();
        write_windows_path(&before).unwrap();
        result.unwrap();
        assert_eq!(observed, before);
    }

    /// A fake home: install root with one generation bundle, and ~/Applications.
    #[cfg(unix)]
    fn bundle_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("data/plexi/beta");
        let bundle = root.join("generations/abc/Plexi Beta.app");
        let executable = bundle.join("Contents/MacOS/plexi-beta");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"host build abc").unwrap();
        fs::write(bundle.join("Contents/Info.plist"), b"<plist/>").unwrap();
        let applications = home.path().join("Applications");
        fs::create_dir_all(&applications).unwrap();
        let path = applications.join("Plexi Beta.app");
        (home, root, bundle, executable, path)
    }

    #[cfg(unix)]
    fn activate_bundle(change: &Change) -> OwnedPath {
        apply_changes(std::slice::from_ref(change)).unwrap();
        finish_bundle_swap(change.bundle.as_ref().unwrap());
        OwnedPath {
            path: change.path.clone(),
            sha256: change.after_hash.clone(),
            link_target: None,
            bundle_executable: change.bundle.as_ref().map(|b| b.executable.clone()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn applications_link_into_our_root_becomes_a_real_owned_bundle() {
        let (home, root, bundle, executable, path) = bundle_fixture();
        std::os::unix::fs::symlink(&bundle, &path).unwrap();
        let change = prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap();
        let owned = activate_bundle(&change);
        assert!(!path.is_symlink() && path.is_dir());
        assert_eq!(
            fs::read(path.join("Contents/MacOS/plexi-beta")).unwrap(),
            b"host build abc"
        );
        assert!(owned.matches().unwrap());
        assert!(bundle.is_dir(), "the generation bundle is untouched");
        let leftovers: Vec<_> = fs::read_dir(home.path().join("Applications"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("Plexi Beta.app")]);
        // Upgrading over the recorded copy is allowed; uninstall removes it.
        let mut receipt = fixture_receipt(&root);
        receipt.integrations.push(owned.clone());
        fs::write(&executable, b"host build def").unwrap();
        let change =
            prepare_bundle_change(&root, Some(&receipt), &path, &bundle, &executable).unwrap();
        let upgraded = activate_bundle(&change);
        assert!(!owned.matches().unwrap() && upgraded.matches().unwrap());
        remove_owned(&upgraded).unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unowned_applications_items_are_refused_and_changed_copies_kept() {
        let (home, root, bundle, executable, path) = bundle_fixture();
        fs::create_dir_all(path.join("Contents")).unwrap();
        let error = prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("refusing to replace unowned bundle")
        );
        fs::remove_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(home.path().join("elsewhere.app"), &path).unwrap();
        assert!(prepare_bundle_change(&root, None, &path, &bundle, &executable).is_err());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        let owned = activate_bundle(
            &prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap(),
        );
        fs::write(path.join("Contents/MacOS/plexi-beta"), b"user edit").unwrap();
        assert!(remove_owned(&owned).is_err());
        assert!(path.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_bundle_activation_restores_the_previous_link() {
        let (_home, root, bundle, executable, path) = bundle_fixture();
        std::os::unix::fs::symlink(&bundle, &path).unwrap();
        let change = prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap();
        let journal = Journal {
            before: None,
            after: fixture_receipt(&root),
            changes: vec![change.clone()],
            windows_path: None,
        };
        write_json(&root.join("transaction.json"), &journal).unwrap();
        apply_changes(&journal.changes).unwrap();
        assert!(path.is_dir() && !path.is_symlink());
        recover(&root).unwrap();
        assert_eq!(fs::read_link(&path).unwrap(), bundle);
        assert!(!change.bundle.unwrap().scratch.exists());
        // An interruption before the swap leaves the destination alone.
        let change = prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap();
        restore_bundle(&path, &change.after_hash, change.bundle.as_ref().unwrap()).unwrap();
        assert_eq!(fs::read_link(&path).unwrap(), bundle);
        assert!(!change.bundle.unwrap().scratch.exists());
    }

    /// Regression: an npm `package.json` in `$HOME` made the Applications copy
    /// fail to start ("missing field `schema`") instead of resolving its
    /// generation package.
    #[cfg(unix)]
    #[test]
    fn applications_copy_ignores_foreign_home_package_json() {
        let (tmp, root, bundle, executable, _) = bundle_fixture();
        let home_dir = tmp.path().join("home");
        let applications = home_dir.join("Applications");
        fs::create_dir_all(&applications).unwrap();
        let path = applications.join("Plexi Beta.app");
        fs::write(
            home_dir.join("package.json"),
            r#"{"name":"dotfiles","version":"1.0.0","devDependencies":{}}"#,
        )
        .unwrap();
        let generation = bundle.parent().unwrap().to_path_buf();
        fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        let manifest = crate::package::Manifest {
            schema: 1,
            version: "0.4.2".into(),
            tag: "v0.4.2-beta.1".into(),
            build_id: "abc".into(),
            source_commit: "abc".into(),
            channel: "beta".into(),
            platform: "macos-arm64".into(),
            executable: "Plexi Beta.app/Contents/MacOS/plexi-beta".into(),
            resources: "Plexi Beta.app/Contents/Resources".into(),
            files: Default::default(),
        };
        write_json(&generation.join("package.json"), &manifest).unwrap();
        let owned = activate_bundle(
            &prepare_bundle_change(&root, None, &path, &bundle, &executable).unwrap(),
        );
        let root = root.canonicalize().unwrap();
        let mut receipt = fixture_receipt(&root);
        receipt.channel = "beta".into();
        receipt.applications_dir = applications.clone();
        receipt.active = Generation {
            path: root.join("generations/abc"),
            build_id: "abc".into(),
            tag: "v0.4.2-beta.1".into(),
            executable: manifest.executable.clone(),
        };
        receipt.integrations.push(owned);
        write_json(&root.join(RECEIPT), &receipt).unwrap();
        // SAFETY: the only test in this crate that reads the distribution root.
        unsafe { std::env::set_var("PLEXI_DISTRIBUTION_HOME", root.parent().unwrap()) };

        let copy = path.join("Contents/MacOS/plexi-beta");
        assert!(Package::at_executable(&copy).unwrap().is_none());
        let package = managed_bundle_package(&copy, "abc").unwrap().unwrap();
        let from_generation = Package::at_executable(&executable).unwrap().unwrap();
        assert_eq!(package.root, from_generation.root);
        assert_eq!(
            package.resources().unwrap(),
            from_generation.resources().unwrap()
        );
        assert_eq!(
            package_for_executable(&copy, "abc")
                .unwrap()
                .unwrap()
                .resources()
                .unwrap(),
            from_generation.resources().unwrap()
        );
        assert_eq!(
            installed_for_executable(&copy)
                .unwrap()
                .unwrap()
                .active
                .build_id,
            "abc"
        );
        assert!(managed_bundle_package(&copy, "other-build").is_err());
    }

    /// Stint 2049: a host two installs behind got no package and silently
    /// loaded the fallback SDK; it now gets an error naming all three builds.
    #[test]
    fn a_build_the_receipt_no_longer_names_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let mut receipt = fixture_receipt(tmp.path());
        receipt.previous = Some(Generation {
            path: tmp.path().join("generations/mid"),
            build_id: "mid".into(),
            tag: "v0.9.0".into(),
            executable: "plexi".into(),
        });
        let error = receipt_package(&receipt, "old").unwrap_err().to_string();
        for id in ["build old", "active new", "previous mid"] {
            assert!(error.contains(id), "{error} lacks {id}");
        }
    }

    /// A generation whose executable is a shell script that appends each
    /// invocation's arguments to `<root>/<name>.calls`. `host start` runs
    /// `start` (shell); `host status --json` reports this build as the
    /// running host; anything else fails.
    #[cfg(unix)]
    fn fake_generation(root: &Path, name: &str, start: &str) -> Generation {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("generations").join(name);
        fs::create_dir_all(&path).unwrap();
        let executable = path.join("plexi");
        let calls = root.join(format!("{name}.calls"));
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncase \"$*\" in\n'host start --timeout-secs 90') {start} ;;\n'host status --json') echo '{{\"ready\":true,\"running\":{{\"build_id\":\"{name}\",\"source_commit\":\"{name}\"}}}}' ;;\n*) exit 1 ;;\nesac\n",
                calls = calls.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let manifest = serde_json::json!({
            "schema": 1, "version": "1.0.0", "tag": format!("{name}-tag"),
            "build_id": name, "source_commit": name, "channel": "stable",
            "platform": "test", "executable": "plexi", "resources": "resources",
            "files": {},
        });
        fs::write(path.join("package.json"), manifest.to_string()).unwrap();
        Generation {
            path,
            build_id: name.into(),
            tag: format!("{name}-tag"),
            executable: "plexi".into(),
        }
    }

    #[cfg(unix)]
    fn calls(root: &Path, name: &str) -> Vec<String> {
        fs::read_to_string(root.join(format!("{name}.calls")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    fn test_limits(start: Duration) -> LaunchLimits {
        LaunchLimits {
            probe: Duration::from_secs(2),
            start,
            status: Duration::from_secs(10),
        }
    }

    /// A receipt with fake active `c` and previous `b` generations, and an
    /// empty profile directory beside them.
    #[cfg(unix)]
    fn launch_fixture(start: &str) -> (tempfile::TempDir, Receipt, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let canonical = root.path().canonicalize().unwrap();
        let mut receipt = fixture_receipt(&canonical);
        receipt.active = fake_generation(&canonical, "c", start);
        receipt.previous = Some(fake_generation(&canonical, "b", "exit 0"));
        let profile = canonical.join("profile");
        fs::create_dir_all(&profile).unwrap();
        (root, receipt, profile)
    }

    /// Hold the host-instance lock the way a running host does.
    fn hold_host_lock(profile: &Path, pid: u32) -> File {
        let path = profile.join(crate::host_presence::LOCK_FILE);
        fs::write(&path, format!("{pid}\n")).unwrap();
        let file = File::options().read(true).write(true).open(&path).unwrap();
        file.try_lock().unwrap();
        file
    }

    /// Stint 1605 (Codex R1.1): over a running host no generation is run,
    /// not the installed one and not the previous one.
    #[cfg(unix)]
    #[test]
    fn a_running_host_defers_without_running_any_generation() {
        let (_root, receipt, profile) = launch_fixture("exit 0");
        let _host = hold_host_lock(&profile, 4242);
        assert_eq!(
            launch_ready_in(&receipt, &profile, &test_limits(Duration::from_secs(10))).unwrap(),
            Launched::Deferred(RunningHost { pid: Some(4242) })
        );
        assert!(calls(&receipt.root, "c").is_empty());
        assert!(calls(&receipt.root, "b").is_empty());
    }

    /// Codex R1.2: a probe that cannot tell refuses; nothing is started.
    #[cfg(unix)]
    #[test]
    fn an_unknown_presence_refuses_and_starts_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, receipt, profile) = launch_fixture("exit 0");
        let lock = profile.join(crate::host_presence::LOCK_FILE);
        fs::write(&lock, "").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
        let result = launch_ready_in(&receipt, &profile, &test_limits(Duration::from_secs(10)));
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.contains("nothing was started"), "{error}");
        assert!(calls(&receipt.root, "c").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn with_no_running_host_the_installed_build_is_started_and_verified() {
        let (_root, receipt, profile) = launch_fixture("exit 0");
        assert_eq!(
            launch_ready_in(&receipt, &profile, &test_limits(Duration::from_secs(10))).unwrap(),
            Launched::Ready
        );
        assert_eq!(
            calls(&receipt.root, "c"),
            ["host start --timeout-secs 90", "host status --json"]
        );
        assert!(calls(&receipt.root, "b").is_empty());
    }

    /// Codex R2.2/R2.5: a hung `host start` and its descendant are killed at
    /// the limit and the launch fails instead of hanging.
    #[cfg(unix)]
    #[test]
    fn a_hung_host_start_and_its_descendant_are_stopped_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (child, sleeper) = (dir.path().join("child"), dir.path().join("sleeper"));
        let (_root, receipt, profile) = launch_fixture(&format!(
            "echo $$ > '{}'; sleep 600 & echo $! > '{}'; wait",
            child.display(),
            sleeper.display()
        ));
        let started = Instant::now();
        let error = launch_ready_in(&receipt, &profile, &test_limits(Duration::from_millis(500)))
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(10), "{error}");
        assert!(error.contains("did not finish within"), "{error}");
        assert!(error.contains("host start"), "{error}");
        let pid =
            |path: &Path| -> u32 { fs::read_to_string(path).unwrap().trim().parse().unwrap() };
        let (child, sleeper) = (pid(&child), pid(&sleeper));
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_alive(sleeper) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!process_alive(child), "host start {child} survived");
        assert!(!process_alive(sleeper), "descendant {sleeper} survived");
        assert_eq!(calls(&receipt.root, "c"), ["host start --timeout-secs 90"]);
    }

    /// The update restart waits for the old host, then defers if another
    /// host took the profile meanwhile; nothing is run against it.
    #[cfg(unix)]
    #[test]
    fn the_restart_path_defers_to_a_host_that_started_while_it_waited() {
        let (_root, receipt, profile) = launch_fixture("exit 0");
        write_json(&receipt.root.join(RECEIPT), &receipt).unwrap();
        let mut old_host = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let old_pid = old_host.id();
        let reaper = std::thread::spawn(move || old_host.wait());
        let _new_host = hold_host_lock(&profile, 5151);
        let launched = restart_in(
            &receipt.root,
            old_pid,
            Some(&profile),
            &test_limits(Duration::from_secs(10)),
        )
        .unwrap();
        reaper.join().unwrap().unwrap();
        assert_eq!(
            launched,
            Launched::Deferred(RunningHost { pid: Some(5151) })
        );
        assert!(calls(&receipt.root, "c").is_empty());
    }

    const PRUNE_CHANNEL: &str = "pr-2048";
    const PRUNE_APP: &str = "Plexi PR2048.app";

    /// A private installation of `pr-2048`: every place an activation
    /// writes (root, commands, Applications, profile, registry) is in a temp
    /// dir, and LaunchServices calls are only recorded.
    struct PruneFixture {
        dir: tempfile::TempDir,
        base: PathBuf,
        root: PathBuf,
        places: InstallPlaces,
    }

    #[cfg(target_os = "macos")]
    impl PruneFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let places = InstallPlaces {
                profile_dir: base.join(".plexi-pr-2048"),
                home: base.join("plexi"),
            };
            Self {
                root: places.home.join(PRUNE_CHANNEL),
                dir,
                base,
                places,
            }
        }

        fn options(&self) -> InstallOptions {
            InstallOptions {
                channel: PRUNE_CHANNEL.into(),
                root: self.root.clone(),
                bin_dir: self.base.join("bin"),
                applications_dir: self.base.join("Applications"),
                modify_path: false,
            }
        }

        /// A valid package of build `build` in the channel `channel`. Its
        /// host answers the runtime check; `bin/sleep` is a real program a
        /// test can run from the installed generation.
        fn package_in(&self, dir: &Path, build: &str, channel: &str) -> Package {
            use crate::package::{STDLIB_FILE, WASI_FILE};
            use std::os::unix::fs::PermissionsExt;
            let root = dir.join(build);
            let contents = format!("{PRUNE_APP}/Contents");
            let host = format!("{contents}/MacOS/plexi-pr-2048");
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = --distribution-check ] && printf '{{\"build_id\":\"{build}\",\"tag\":\"v1.0.0-{build}\"}}'\n"
            );
            for (name, body) in [
                ("plexi-installer".to_string(), script.clone()),
                (host.clone(), script),
                (format!("{contents}/Info.plist"), "<plist/>".into()),
                (format!("{contents}/Resources/{WASI_FILE}"), build.into()),
                (format!("{contents}/Resources/{STDLIB_FILE}"), build.into()),
                (
                    format!("{contents}/Resources/sdk/plexi_sdk/_v3_process.py"),
                    build.into(),
                ),
                (
                    format!("{contents}/Resources/smoke-app/manifest.toml"),
                    build.into(),
                ),
            ] {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, body).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::create_dir_all(root.join("bin")).unwrap();
            fs::copy("/bin/sleep", root.join("bin/sleep")).unwrap();
            let manifest = crate::package::Manifest {
                schema: 1,
                version: "1.0.0".into(),
                tag: format!("v1.0.0-{build}"),
                build_id: build.into(),
                source_commit: build.into(),
                channel: channel.into(),
                platform: release::platform().unwrap(),
                executable: host,
                resources: format!("{contents}/Resources"),
                files: crate::package::inventory(&root).unwrap(),
            };
            write_json(&root.join("package.json"), &manifest).unwrap();
            Package::load(&root).unwrap()
        }

        /// `install_checked` of a fresh build, as `install` runs it.
        fn install(&self, build: &str) -> Receipt {
            let package = self.package_in(&self.base.join("sources"), build, PRUNE_CHANNEL);
            install_checked(&package, self.options(), None, &self.places).unwrap()
        }

        fn rollback(&self) -> Receipt {
            rollback_in(&self.root, |_| Ok(self.places.clone())).unwrap()
        }

        fn generations(&self) -> PathBuf {
            self.root.join("generations")
        }

        fn names(&self) -> std::collections::BTreeSet<String> {
            fs::read_dir(self.generations())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    fn name_of(generation: &Generation) -> String {
        generation
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    /// Stint 2048: three installs through `install_checked` leave only
    /// `active` and `previous`; abandoned staging goes too, removed bundles
    /// were unregistered from LaunchServices, and `installed_tag` is written.
    #[cfg(target_os = "macos")]
    #[test]
    fn three_installs_leave_only_active_and_previous() {
        let fixture = PruneFixture::new();
        let first = fixture.install("one");
        let stage = fixture.generations().join(".stage-abandoned");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("plexi"), b"partial").unwrap();
        fixture.install("two");
        let receipt = fixture.install("three");
        assert_eq!(receipt.active.build_id, "three");
        assert_eq!(receipt.previous.as_ref().unwrap().build_id, "two");
        assert_eq!(
            fixture.names(),
            [
                name_of(&receipt.active),
                name_of(receipt.previous.as_ref().unwrap())
            ]
            .into()
        );
        let unregistered = ("-u".to_string(), first.active.path.join(PRUNE_APP));
        assert!(LSREGISTER_CALLS.with(|calls| calls.borrow().contains(&unregistered)));
        assert_eq!(
            fs::read_to_string(fixture.places.profile_dir.join("installed_tag")).unwrap(),
            "v1.0.0-three"
        );
    }

    /// Stint 2048: `rollback` after a prune restores `previous`, and the
    /// rollback's own prune keeps both builds it still references.
    #[cfg(target_os = "macos")]
    #[test]
    fn rollback_works_after_a_prune() {
        let fixture = PruneFixture::new();
        for build in ["one", "two", "three"] {
            fixture.install(build);
        }
        // Left by an earlier interrupted prune; the rollback's prune clears it.
        let tombstone = fixture.generations().join(".stage-pruned-left");
        fs::create_dir_all(&tombstone).unwrap();
        let rolled = fixture.rollback();
        assert_eq!(rolled.active.build_id, "two");
        assert_eq!(rolled.previous.as_ref().unwrap().build_id, "three");
        assert_eq!(
            fixture.names(),
            [
                name_of(&rolled.active),
                name_of(rolled.previous.as_ref().unwrap())
            ]
            .into()
        );
        let copy = fixture
            .options()
            .applications_dir
            .join(PRUNE_APP)
            .join("Contents/MacOS/plexi-pr-2048");
        assert_eq!(
            hash_file(&copy).unwrap(),
            hash_file(&rolled.active.executable()).unwrap()
        );
        assert_eq!(fixture.rollback().active.build_id, "three");
    }

    /// Stint 2048: only packages of this channel are removed. A foreign
    /// directory, another channel's package, a corrupted package, a file and
    /// a link to a package elsewhere all survive, and so does the target.
    #[cfg(target_os = "macos")]
    #[test]
    fn unrecognized_entries_in_generations_survive_a_prune() {
        let fixture = PruneFixture::new();
        fixture.install("one");
        let generations = fixture.generations();
        let foreign = generations.join("notes");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("todo.txt"), b"mine").unwrap();
        fs::write(generations.join("stray-file"), b"mine").unwrap();
        fixture.package_in(&generations, "beta-build", "beta");
        let outside = fixture.package_in(&fixture.base, "outside", PRUNE_CHANNEL);
        std::os::unix::fs::symlink(&outside.root, generations.join("linked")).unwrap();
        let corrupt = fixture.package_in(&generations, "corrupt", PRUNE_CHANNEL);
        fs::write(corrupt.root.join("plexi-installer"), b"changed").unwrap();
        fixture.install("two");
        fixture.install("three");
        let names = fixture.names();
        for kept in ["notes", "stray-file", "beta-build", "linked", "corrupt"] {
            assert!(names.contains(kept), "{kept} was removed: {names:?}");
        }
        assert_eq!(names.len(), 7, "{names:?}");
        assert!(foreign.join("todo.txt").is_file());
        outside.validate().unwrap();
    }

    /// Stint 2048: the root guard refuses a package that loads from
    /// anywhere but the entry's own canonical path.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_package_whose_root_is_not_the_entry_is_not_prunable() {
        let fixture = PruneFixture::new();
        let generations = fixture.base.join("generations");
        fixture.package_in(&generations, "old", PRUNE_CHANNEL);
        let entry = fs::read_dir(&generations).unwrap().next().unwrap().unwrap();
        let real = generations.join("old");
        assert!(prunable(&entry, &real, PRUNE_CHANNEL).unwrap());
        assert!(!prunable(&entry, &fixture.base.join("elsewhere"), PRUNE_CHANNEL).unwrap());
        assert!(!prunable(&entry, &real, "beta").unwrap());
    }

    /// Stint 2048: a generation a live process executes from survives the
    /// prune and goes with the first prune after that process exits. The
    /// process list comes from libproc, not a mock.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_generation_in_use_by_a_live_process_survives() {
        let fixture = PruneFixture::new();
        let first = fixture.install("one");
        let sleep = first.active.path.join("bin/sleep");
        let mut process = Command::new(&sleep).arg("60").spawn().unwrap();
        assert!(
            paths_in_use().unwrap().contains(&sleep),
            "{} not among paths in use",
            sleep.display()
        );
        fixture.install("two");
        fixture.install("three");
        assert!(fixture.names().contains(&name_of(&first.active)));
        process.kill().unwrap();
        process.wait().unwrap();
        fixture.install("four");
        assert!(!fixture.names().contains(&name_of(&first.active)));
        // An unreadable process list keeps everything rather than guessing.
        fixture.install("five");
        let receipt = read_receipt(&fixture.root).unwrap().unwrap();
        fixture.install("six");
        let before = fixture.names();
        assert!(prune_generations(&receipt, || Err(std::io::Error::other("no list"))).is_empty());
        assert_eq!(fixture.names(), before);
    }

    /// Stint 2048: a host on build A, opened from the Applications copy, holds
    /// generation A's directories open for its Python guests. Installs B and
    /// C keep A while that host runs; the first install after it exits
    /// removes A.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_on_build_a_keeps_generation_a_through_installs_b_and_c() {
        let fixture = PruneFixture::new();
        let a = fixture.install("a");
        // The host's executable is outside every generation, as the copy is.
        let host = fixture.base.join("host-copy/plexi-pr-2048");
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::copy("/bin/sleep", &host).unwrap();
        let sdk = a
            .active
            .path
            .join(format!("{PRUNE_APP}/Contents/Resources/sdk"));
        let mut process = Command::new("/bin/sh")
            .args(["-c", "exec 3< \"$1\"; exec \"$2\" 60", "sh"])
            .arg(&sdk)
            .arg(&host)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !paths_in_use().unwrap().contains(&host) {
            assert!(Instant::now() < deadline, "host never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(paths_in_use().unwrap().contains(&sdk));
        fixture.install("b");
        let c = fixture.install("c");
        assert_eq!(c.previous.as_ref().unwrap().build_id, "b");
        assert!(fixture.names().contains(&name_of(&a.active)));
        process.kill().unwrap();
        process.wait().unwrap();
        fixture.install("d");
        assert!(!fixture.names().contains(&name_of(&a.active)));
    }

    /// Stint 2048: a root reached through a linked directory and a process
    /// started through another link still match, so the generation stays.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_live_generation_behind_linked_paths_survives() {
        let fixture = PruneFixture::new();
        let first = fixture.install("one");
        let (root_link, exe_link) = (
            fixture.dir.path().join("root-link"),
            fixture.dir.path().join("exe-link"),
        );
        for link in [&root_link, &exe_link] {
            std::os::unix::fs::symlink(&fixture.base, link).unwrap();
        }
        let via = |path: &Path, link: &Path| link.join(path.strip_prefix(&fixture.base).unwrap());
        let linked_exe = via(&first.active.path.join("bin/sleep"), &exe_link);
        let mut process = Command::new(&linked_exe).arg("60").spawn().unwrap();
        fixture.install("two");
        fixture.install("three");
        let mut linked = read_receipt(&fixture.root).unwrap().unwrap();
        linked.root = via(&linked.root, &root_link);
        linked.active.path = via(&linked.active.path, &root_link);
        let previous = linked.previous.as_mut().unwrap();
        previous.path = via(&previous.path, &root_link);
        assert!(prune_generations(&linked, || Ok(vec![linked_exe.clone()])).is_empty());
        assert!(prune_generations(&linked, paths_in_use).is_empty());
        assert!(fixture.names().contains(&name_of(&first.active)));
        process.kill().unwrap();
        process.wait().unwrap();
        assert_eq!(
            prune_generations(&linked, paths_in_use),
            vec![via(&first.active.path, &root_link)]
        );
    }

    /// Stint 2048: what live processes hold is read again right before each
    /// removal, so a process that starts mid-prune still keeps its generation.
    #[cfg(target_os = "macos")]
    #[test]
    fn in_use_is_read_again_before_each_removal() {
        let fixture = PruneFixture::new();
        let receipt = fixture.install("one");
        let first = fixture.package_in(&fixture.generations(), "old-1", PRUNE_CHANNEL);
        let second = fixture.package_in(&fixture.generations(), "old-2", PRUNE_CHANNEL);
        let reads = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let removed = prune_generations(&receipt, || {
            // After the first read, both old generations count as held.
            let held = reads.borrow().clone();
            reads
                .borrow_mut()
                .extend([first.root.clone(), second.root.clone()]);
            Ok(held)
        });
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert!(first.root.is_dir() != second.root.is_dir());
    }

    /// Stint 2048: nothing is removed when the listing does not show the
    /// receipt's `active`, so a misspelled receipt cannot cost `previous`.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_is_removed_unless_active_is_listed() {
        let fixture = PruneFixture::new();
        fixture.install("one");
        fixture.install("two");
        let mut receipt = fixture.install("three");
        let old = fixture.package_in(&fixture.generations(), "old", PRUNE_CHANNEL);
        receipt.active.path = fixture.generations().join("missing");
        assert!(prune_generations(&receipt, paths_in_use).is_empty());
        assert!(old.root.is_dir());
    }

    /// Stint 2048: a removal that fails leaves the install successful and a
    /// `.stage-*` tombstone; the next prune clears it, and uninstall succeeds
    /// after a failed removal and over a partial tombstone.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_removal_failure_leaves_the_install_successful() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = PruneFixture::new();
        let stuck = fixture.install("one");
        fixture.install("two");
        let locked = stuck
            .active
            .path
            .join(format!("{PRUNE_APP}/Contents/Resources/sdk/plexi_sdk"));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let receipt = fixture.install("three");
        let tombstones: Vec<PathBuf> = fs::read_dir(fixture.generations())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".stage-pruned-")
            })
            .collect();
        assert_eq!(tombstones.len(), 1, "{:?}", fixture.names());
        assert!(!fixture.names().contains(&name_of(&stuck.active)));
        assert_eq!(
            read_receipt(&fixture.root).unwrap().unwrap().active.path,
            receipt.active.path
        );
        fs::set_permissions(
            tombstones[0].join(format!("{PRUNE_APP}/Contents/Resources/sdk/plexi_sdk")),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fixture.install("four");
        assert!(!tombstones[0].exists(), "{:?}", fixture.names());
        // A delete cut short after the rename: a partial package as scratch.
        let partial =
            fixture.package_in(&fixture.generations(), ".stage-pruned-cut", PRUNE_CHANNEL);
        fs::remove_file(partial.root.join("plexi-installer")).unwrap();
        assert!(
            uninstall_in(&fixture.root, &fixture.places.home)
                .unwrap()
                .is_empty()
        );
        assert!(!fixture.root.exists());
    }

    /// Stint 2048: uninstall never follows a link in `generations`; the link
    /// and the valid package it points at both survive.
    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_keeps_a_linked_package_and_its_target() {
        let fixture = PruneFixture::new();
        let receipt = fixture.install("one");
        let outside = fixture.package_in(&fixture.base, "outside", PRUNE_CHANNEL);
        let link = fixture.generations().join("linked");
        std::os::unix::fs::symlink(&outside.root, &link).unwrap();
        let left = uninstall_in(&fixture.root, &fixture.places.home).unwrap();
        assert_eq!(left, vec![link.clone()]);
        assert!(!receipt.active.path.exists());
        assert!(link.is_symlink());
        outside.validate().unwrap();
    }

    /// Stint 2048: an entry whose `package.json` does not load is reported
    /// and kept; uninstall still removes everything it owns, receipt last,
    /// so no receipt names a deleted generation.
    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_completes_and_keeps_a_directory_with_a_corrupt_package_json() {
        let fixture = PruneFixture::new();
        fixture.install("one");
        let receipt = fixture.install("two");
        let broken = fixture.generations().join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("package.json"), br#"{"schema": 1,"#).unwrap();
        let left = uninstall_in(&fixture.root, &fixture.places.home).unwrap();
        assert_eq!(left, vec![broken.clone()]);
        assert!(broken.join("package.json").is_file());
        assert!(read_receipt(&fixture.root).unwrap().is_none());
        assert!(!fixture.root.join(RECEIPT).exists());
        for generation in [&receipt.active, receipt.previous.as_ref().unwrap()] {
            assert!(!generation.path.exists(), "{}", generation.path.display());
        }
        for owned in &receipt.integrations {
            assert!(!owned.path.exists(), "{}", owned.path.display());
        }
        assert!(
            left_in_place_notice(&left)
                .unwrap()
                .contains(&broken.display().to_string())
        );
    }

    /// Stint 2048: an owned item that cannot be removed makes uninstall fail
    /// with its path, after finishing everything else; items kept by rule
    /// alone still succeed.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_bundle_removal_fails_uninstall_and_names_the_path() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = PruneFixture::new();
        let receipt = fixture.install("one");
        let beta = fixture.package_in(&fixture.generations(), "beta-build", "beta");
        let applications = fixture.options().applications_dir;
        let bundle = applications.join(PRUNE_APP);
        fs::set_permissions(&applications, fs::Permissions::from_mode(0o555)).unwrap();
        let result = uninstall_in(&fixture.root, &fixture.places.home);
        fs::set_permissions(&applications, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Could not remove 1 items; delete these before reinstalling"),
            "{error}"
        );
        assert!(error.contains(&bundle.display().to_string()), "{error}");
        assert!(error.contains(&beta.root.display().to_string()), "{error}");
        assert!(bundle.exists());
        // Everything else still went, receipt last.
        assert!(!receipt.active.path.exists());
        assert!(read_receipt(&fixture.root).unwrap().is_none());
    }

    /// Stint 2048: another channel's package in `generations` survives
    /// uninstall, as it survives the prune.
    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_keeps_another_channels_package() {
        let fixture = PruneFixture::new();
        fixture.install("one");
        let beta = fixture.package_in(&fixture.generations(), "beta-build", "beta");
        let left = uninstall_in(&fixture.root, &fixture.places.home).unwrap();
        assert_eq!(left, vec![beta.root.clone()]);
        beta.validate().unwrap();
        assert!(read_receipt(&fixture.root).unwrap().is_none());
    }

    fn fixture_receipt(root: &Path) -> Receipt {
        Receipt {
            schema: 1,
            channel: "stable".into(),
            root: root.to_path_buf(),
            bin_dir: root.join("bin"),
            applications_dir: root.join("Applications"),
            active: Generation {
                path: root.join("generations/new"),
                build_id: "new".into(),
                tag: "v1.0.0".into(),
                executable: "plexi".into(),
            },
            previous: None,
            integrations: vec![],
            path_edits: vec![],
            windows_path_added: false,
        }
    }
}
