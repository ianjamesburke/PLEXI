pub mod router;

use crate::host::context::Context;
use plexi_host_model::model::PaneId;
use egui_tiles::{TileId, Tree};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
pub struct WorkspaceFile {
    pub version: u32,
    /// Active context index (sidebar item).
    pub active_context: usize,
    pub sidebar_visible: bool,
    pub next_pane_id: u64,
    pub contexts: Vec<Context>,
    pub windows: Vec<SavedWindow>,
    /// context_id → last active window_id for that context.
    #[serde(default, serialize_with = "sorted_map")]
    pub context_active_window: HashMap<u64, u64>,
}

/// Writes a map in key order. A `HashMap`'s own order changes between
/// instances, so the same workspace would serialize to different bytes and
/// the unchanged-save check could never match (stint 1517).
fn sorted_map<K, V, S>(map: &HashMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    K: Ord + Serialize,
    V: Serialize,
    S: serde::Serializer,
{
    map.iter()
        .collect::<std::collections::BTreeMap<_, _>>()
        .serialize(serializer)
}

#[derive(Serialize, Deserialize)]
pub struct SavedWindow {
    pub name: String,
    pub path: PathBuf,
    pub tree: Tree<PaneId>,
    pub panes: Vec<SavedPane>,
    pub focused_pane: Option<TileId>,
    #[serde(default)]
    pub grid_x: u32,
    #[serde(default)]
    pub grid_y: u32,
    #[serde(default)]
    pub window_id: u64,
    #[serde(default)]
    pub context_id: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SavedPane {
    pub id: u64,
    #[serde(default)]
    pub kind: SavedPaneKind,
    pub cwd: PathBuf,
    #[serde(default)]
    pub name: Option<String>,
    /// The user named this pane, so terminal titles leave the name alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub name_locked: bool,
}


/// What a saved pane was. This build writes only terminals; the other kinds
/// are read from workspaces an earlier Plexi saved.
#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum SavedPaneKind {
    #[default]
    Terminal,
    /// A plugin view. Restored as a terminal in the same directory.
    #[serde(rename = "app")]
    View,
    /// A window onto a child context. Restored as nothing: the child context
    /// itself becomes an ordinary one.
    #[serde(alias = "sub_context")]
    Portal { context_id: u64 },
}

pub fn workspace_path_in(profile_dir: &Path) -> PathBuf {
    profile_dir.join("workspaces").join("default.json")
}

/// Env switch for a hermetic host session, set by `plexi host start
/// --ephemeral`. When present, [`WorkspaceFile::load`] restores nothing and
/// [`WorkspaceFile::save`] persists nothing, so automated runs (scene
/// runners, release gates) neither inherit nor clobber the channel's saved
/// session. This is the sanctioned isolation affordance — gate any future
/// automated-host workflow on the same variable instead of stashing
/// `workspaces/default.json` by hand.
pub const EPHEMERAL_SESSION_ENV: &str = "PLEXI_EPHEMERAL_SESSION";

fn ephemeral_session() -> bool {
    ephemeral_session_from(std::env::var_os(EPHEMERAL_SESSION_ENV).as_deref())
}

/// Pure predicate behind [`ephemeral_session`], testable without mutating
/// process env: set (non-empty) means hermetic.
fn ephemeral_session_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Boot-mode switch set only by an explicit `plexi host start --background`.
/// It is process-local launch state, not persisted configuration.
pub const BACKGROUND_SESSION_ENV: &str = "PLEXI_BACKGROUND_HOST";

/// Owned process boot state captured before launch-only environment markers
/// are removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostBootState {
    background: bool,
}

impl HostBootState {
    pub fn is_background(self) -> bool {
        self.background
    }
}

static HOST_BOOT_STATE: std::sync::OnceLock<HostBootState> = std::sync::OnceLock::new();

/// Snapshot and consume launch-only host state exactly once.
///
/// Production must call this as the first action in `main`, before any thread
/// can read or inherit the process environment. Removing an environment
/// variable while another thread accesses the environment is not safe.
pub fn consume_host_boot_state() -> HostBootState {
    *HOST_BOOT_STATE.get_or_init(|| {
        let background =
            background_session_from(std::env::var_os(BACKGROUND_SESSION_ENV).as_deref());
        // SAFETY: `main` calls this before config initialization, logging,
        // shell probes, the heartbeat, or any other thread creation.
        unsafe {
            std::env::remove_var(BACKGROUND_SESSION_ENV);
        }
        HostBootState { background }
    })
}

fn background_session_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Why [`WorkspaceFile::load_from`] returned no workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceLoadError {
    /// Nothing to restore: no workspace file, or an ephemeral session.
    NotSaved,
    /// A workspace file exists but cannot be restored. The file is left as it
    /// was found, and a session started without it must not save over it.
    Unusable {
        path: PathBuf,
        reason: String,
        cause: UnusableCause,
    },
}

/// What stopped the restore, which decides what the user is told to fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnusableCause {
    /// The workspace file itself is unreadable, malformed or inconsistent.
    WorkspaceFile,
    /// The file is a layout version whose converter was deleted (stint 1312).
    RetiredVersion,
    /// The file is fine, but a pane in it could not start its shell.
    NotStarted,
}

impl WorkspaceLoadError {
    /// The layout was read, but a pane in it did not start.
    pub fn not_started(profile_dir: &Path, reason: String) -> Self {
        Self::unusable(
            &workspace_path_in(profile_dir),
            reason,
            UnusableCause::NotStarted,
        )
    }

    fn unusable(path: &Path, reason: String, cause: UnusableCause) -> Self {
        log::error!(
            "workspace_load: cannot restore {} ({cause:?}): {reason}; preserving original",
            path.display()
        );
        Self::Unusable {
            path: path.to_path_buf(),
            reason,
            cause,
        }
    }


    /// Why a session started after this outcome must not save its workspace.
    /// `None` when there was simply nothing to restore.
    pub fn save_block(&self) -> Option<String> {
        match self {
            Self::NotSaved => None,
            Self::Unusable { .. } => Some(self.to_string()),
        }
    }
}

impl std::fmt::Display for WorkspaceLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSaved => f.write_str("no saved workspace"),
            Self::Unusable {
                path,
                reason,
                cause,
            } => {
                let remedy = match cause {
                    UnusableCause::NotStarted => "restart Plexi to try again".to_owned(),
                    UnusableCause::WorkspaceFile => {
                        "repair or move the file, then restart Plexi".to_owned()
                    }
                    UnusableCause::RetiredVersion => {
                        "open this profile once with Plexi 0.4.1 to 0.4.6, which converts it to \
                         version 3, then update again; or move the file aside to \
                         start with an empty layout"
                        .to_owned()
                    }
                };
                write!(
                    f,
                    "workspace file {} could not be restored: {reason}. It was left untouched and \
                     this session will not save over it; {remedy}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for WorkspaceLoadError {}

impl WorkspaceFile {
    pub fn save(&self) -> io::Result<()> {
        if ephemeral_session() {
            log::info!("workspace_save: skipped (ephemeral session)");
            return Ok(());
        }
        self.save_to(&crate::config::config_dir())
    }

    pub fn save_to(&self, profile_dir: &Path) -> io::Result<()> {
        let path = workspace_path_in(profile_dir);
        if self.version != CURRENT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "refusing to write workspace {} at version {}; only version {CURRENT_VERSION} is written",
                    path.display(),
                    self.version
                ),
            ));
        }
        self.validate()?;
        let temp_path = unique_temp_path(&path);
        let started = Instant::now();
        let result = (|| {
            let parent = path.parent().ok_or_else(|| {
                save_error(
                    "resolve workspace directory",
                    &temp_path,
                    io::Error::new(io::ErrorKind::InvalidInput, "workspace path has no parent"),
                )
            })?;
            std::fs::create_dir_all(parent)
                .map_err(|error| save_error("create workspace directory", &temp_path, error))?;
            let json = serde_json::to_string_pretty(self).map_err(|error| {
                save_error("serialize workspace", &temp_path, io::Error::other(error))
            })?;
            match std::fs::read(&path) {
                Ok(data) => {
                    if saved_version(&data) == Some(RETIRED_VERSION) {
                        return Err(retired_version_error(&path));
                    }
                    // Never replace a file this build cannot read: it may hold
                    // a layout only another version understands.
                    let existing: Self = serde_json::from_slice(&data).map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "refusing to overwrite invalid workspace {}: {error}",
                                path.display()
                            ),
                        )
                    })?;
                    if !READABLE_VERSIONS.contains(&existing.version) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "refusing to overwrite workspace {} with unsupported version {}",
                                path.display(),
                                existing.version
                            ),
                        ));
                    }
                    // One comparison at the one write point covers every save
                    // trigger (stint 1517): identical bytes are not rewritten.
                    if data == json.as_bytes() {
                        return Ok(None);
                    }
                    if existing.version != CURRENT_VERSION {
                        keep_original(&path, &data)
                            .map_err(|error| save_error("keep original", &temp_path, error))?;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            atomic_save(&path, &temp_path, json.as_bytes(), |file, bytes| {
                file.write_all(bytes)
            })?;
            Ok(Some(json.len()))
        })();
        match result {
            Ok(None) => {
                // Debug: a host that marks dirty often would otherwise log
                // this on every flush (stint 1508).
                log::debug!(
                    "workspace_save: unchanged, not rewritten elapsed_ms={}",
                    started.elapsed().as_millis()
                );
                Ok(())
            }
            Ok(Some(byte_count)) => {
                let pane_count: usize = self.windows.iter().map(|window| window.panes.len()).sum();
                log::info!(
                    "workspace_save: saved bytes={} windows={} panes={} elapsed_ms={}",
                    byte_count,
                    self.windows.len(),
                    pane_count,
                    started.elapsed().as_millis()
                );
                Ok(())
            }
            Err(error) => {
                log::error!("workspace_save: {error}");
                Err(error)
            }
        }
    }

    pub fn load() -> Result<Self, WorkspaceLoadError> {
        if ephemeral_session() {
            log::info!("workspace_load: skipped (ephemeral session)");
            return Err(WorkspaceLoadError::NotSaved);
        }
        Self::load_from(&crate::config::config_dir())
    }

    /// Read, validate and migrate the saved workspace. A missing file is
    /// [`WorkspaceLoadError::NotSaved`]; every other failure is
    /// [`WorkspaceLoadError::Unusable`] naming the file, and leaves it as found.
    pub fn load_from(profile_dir: &Path) -> Result<Self, WorkspaceLoadError> {
        let path = workspace_path_in(profile_dir);
        let unusable = |reason: String| {
            WorkspaceLoadError::unusable(&path, reason, UnusableCause::WorkspaceFile)
        };
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceLoadError::NotSaved)
            }
            Err(error) => return Err(unusable(format!("cannot read the file: {error}"))),
        };
        // Checked before the full shape so a retired file is named as
        // retired even if it no longer parses as a current one.
        if saved_version(data.as_bytes()) == Some(RETIRED_VERSION) {
            return Err(WorkspaceLoadError::unusable(
                &path,
                format!(
                    "it is a version {RETIRED_VERSION} layout, which this Plexi no longer converts"
                ),
                UnusableCause::RetiredVersion,
            ));
        }
        let mut ws: Self = serde_json::from_str(&data)
            .map_err(|error| unusable(format!("not valid workspace JSON: {error}")))?;
        if !READABLE_VERSIONS.contains(&ws.version) {
            return Err(unusable(format!(
                "unsupported workspace version {} (this build reads versions {READABLE_VERSIONS:?})",
                ws.version
            )));
        }
        ws.version = CURRENT_VERSION;
        ws.repair();
        ws.validate()
            .map_err(|error| unusable(format!("invalid workspace: {error}")))?;
        Ok(ws)
    }

    /// Make the layout consistent without losing a pane. A save must not fail
    /// because one tile points nowhere: refusing it means every later change
    /// is lost at the next quit (89 such saves were refused in one beta log).
    /// Each repair is logged, since it means a layout operation went wrong.
    pub(crate) fn repair(&mut self) {
        if self.active_context >= self.contexts.len() {
            self.active_context = 0;
        }
        for window in &mut self.windows {
            window.repair_tree();
            window.heal_stale_focus();
        }
        let windows = &self.windows;
        self.context_active_window.retain(|context, id| {
            windows
                .iter()
                .any(|window| window.context_id == *context && window.window_id == *id)
        });
        let after_last_pane = self
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .map(|pane| pane.id + 1)
            .max()
            .unwrap_or(1);
        self.next_pane_id = self.next_pane_id.max(after_last_pane);
    }

    fn validate(&self) -> io::Result<()> {
        let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
        let context_ids: std::collections::HashSet<_> =
            self.contexts.iter().map(|c| c.context_id).collect();
        if context_ids.len() != self.contexts.len() {
            return Err(invalid("duplicate context identity".into()));
        }
        if !self.contexts.is_empty() && self.active_context >= self.contexts.len() {
            return Err(invalid(format!(
                "invalid active context index {}",
                self.active_context
            )));
        }
        let mut owners = HashMap::new();
        let mut window_ids = std::collections::HashSet::new();
        for window in &self.windows {
            if window.window_id == 0 || !window_ids.insert(window.window_id) {
                return Err(invalid(format!(
                    "invalid or duplicate window identity {}",
                    window.window_id
                )));
            }
            if !context_ids.contains(&window.context_id) {
                return Err(invalid(format!(
                    "window {} references missing context {}",
                    window.window_id, window.context_id
                )));
            }
            for pane in &window.panes {
                if owners.insert(pane.id, window.context_id).is_some() {
                    return Err(invalid(format!("duplicate pane identity {}", pane.id)));
                }
            }
        }
        for (context, window_id) in &self.context_active_window {
            let matches = self
                .windows
                .iter()
                .filter(|window| window.context_id == *context && window.window_id == *window_id)
                .count();
            if !context_ids.contains(context) || matches != 1 {
                return Err(invalid(format!(
                    "context {context} references invalid active window {window_id}"
                )));
            }
        }
        for window in &self.windows {
            if let Some(focused) = window.focused_pane {
                if !matches!(
                    window.tree.tiles.get(focused),
                    Some(egui_tiles::Tile::Pane(_))
                ) {
                    return Err(invalid(format!(
                        "window {} references invalid focused tile",
                        window.window_id
                    )));
                }
            }
        }
        if owners.keys().any(|id| *id >= self.next_pane_id) {
            return Err(invalid(format!(
                "next pane identity {} is not greater than every saved pane",
                self.next_pane_id
            )));
        }
        for window in &self.windows {
            if let Some(root) = window.tree.root() {
                validate_saved_tree(window, root, &owners, &mut std::collections::HashSet::new())?;
            }
        }
        Ok(())
    }
}

impl SavedWindow {
    /// Drop links to tiles that do not exist, drop tiles whose pane is gone,
    /// and put back any pane no tile shows.
    fn repair_tree(&mut self) {
        use egui_tiles::{Container, Tile};
        let known: std::collections::HashSet<PaneId> =
            self.panes.iter().map(|pane| pane.id).collect();
        let mut repair = TreeRepair {
            tiles: &mut self.tree.tiles,
            known: &known,
            seen: Default::default(),
            shown: Default::default(),
            dropped: 0,
        };
        self.tree.root = self.tree.root.filter(|&root| repair.keep(root));
        let TreeRepair { shown, dropped, .. } = repair;
        let lost: Vec<PaneId> = self
            .panes
            .iter()
            .map(|pane| pane.id)
            .filter(|id| !shown.contains(id))
            .collect();
        for &pane in &lost {
            // A tile for it may exist outside the tree; start from a new one.
            if let Some(orphan) = self.tree.tiles.find_pane(&pane) {
                self.tree.tiles.remove(orphan);
            }
            let tile = self.tree.tiles.insert_pane(pane);
            self.tree.root = Some(match self.tree.root {
                None => tile,
                Some(root) => match self.tree.tiles.get_mut(root) {
                    Some(Tile::Container(Container::Linear(linear)))
                        if linear.dir == egui_tiles::LinearDir::Horizontal =>
                    {
                        linear.add_child(tile);
                        root
                    }
                    _ => self.tree.tiles.insert_horizontal_tile(vec![root, tile]),
                },
            });
        }
        if dropped > 0 || !lost.is_empty() {
            log::error!(
                "workspace: repaired window {}: dropped {dropped} dead tiles, put back panes {lost:?}",
                self.window_id
            );
        }
    }

    /// A saved `focused_pane` can name a container: `Tree::simplify` re-wraps
    /// panes in Tabs and the container takes over the old pane's tile id. Move
    /// the focus to the pane that is showing there.
    fn heal_stale_focus(&mut self) {
        let Some(old) = self.focused_pane else { return };
        if matches!(self.tree.tiles.get(old), Some(egui_tiles::Tile::Pane(_))) {
            return;
        }
        let new = crate::host::context::first_visible_pane_in(&self.tree, old);
        log::info!(
            "workspace: healed stale focus window={} old={old:?} new={new:?}",
            self.window_id
        );
        self.focused_pane = new;
    }
}

fn validate_saved_tree(
    window: &SavedWindow,
    tile_id: TileId,
    owners: &HashMap<PaneId, u64>,
    visited: &mut std::collections::HashSet<TileId>,
) -> io::Result<()> {
    if !visited.insert(tile_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("window {} contains a repeated tile", window.window_id),
        ));
    }
    let tile = window.tree.tiles.get(tile_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("window {} references a missing tile", window.window_id),
        )
    })?;
    match tile {
        egui_tiles::Tile::Pane(id) if !owners.contains_key(id) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("window {} references missing pane {id}", window.window_id),
            ));
        }
        egui_tiles::Tile::Pane(_) => {}
        egui_tiles::Tile::Container(egui_tiles::Container::Grid(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "window {} uses an unsupported grid layout",
                    window.window_id
                ),
            ));
        }
        egui_tiles::Tile::Container(container) => {
            for &child in container.children() {
                validate_saved_tree(window, child, owners, visited)?;
            }
        }
    }
    Ok(())
}

fn atomic_save<F>(path: &Path, temp_path: &Path, bytes: &[u8], write_temp: F) -> io::Result<()>
where
    F: FnOnce(&mut File, &[u8]) -> io::Result<()>,
{
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("workspace path has no parent: {}", path.display()),
        )
    })?;
    let result = (|| {
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)
            .map_err(|error| save_error("create temp file", temp_path, error))?;
        write_temp(&mut temp, bytes)
            .map_err(|error| save_error("write temp file", temp_path, error))?;
        temp.sync_all()
            .map_err(|error| save_error("sync temp file", temp_path, error))?;

        if path.exists() {
            let previous_path = path.with_extension("json.prev");
            let previous_temp_path = unique_temp_path(&previous_path);
            let backup_result = (|| {
                let mut source = File::open(path)
                    .map_err(|error| save_error("open previous workspace", temp_path, error))?;
                let mut previous_temp = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&previous_temp_path)
                    .map_err(|error| save_error("create previous temp file", temp_path, error))?;
                io::copy(&mut source, &mut previous_temp)
                    .map_err(|error| save_error("copy previous workspace", temp_path, error))?;
                previous_temp
                    .sync_all()
                    .map_err(|error| save_error("sync previous workspace", temp_path, error))?;
                std::fs::rename(&previous_temp_path, &previous_path)
                    .map_err(|error| save_error("replace previous workspace", temp_path, error))
            })();
            if backup_result.is_err() {
                let _ = std::fs::remove_file(&previous_temp_path);
            }
            backup_result?;
        }

        std::fs::rename(temp_path, path)
            .map_err(|error| save_error("replace workspace", temp_path, error))?;
        sync_directory(parent)
            .map_err(|error| save_error("sync workspace directory", temp_path, error))
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(temp_path);
    }
    result
}

/// Make a rename in `directory` durable. Windows cannot open a directory as a
/// file, and NTFS journals the rename itself.
fn sync_directory(directory: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    File::open(directory)?.sync_all()
}

/// Keep the workspace an earlier Plexi saved with panes this build no longer
/// has, once, so the first save here cannot lose them.
fn keep_original(path: &Path, data: &[u8]) -> io::Result<()> {
    let kept = path.with_extension("json.before-slim");
    match OpenOptions::new().write(true).create_new(true).open(&kept) {
        Ok(mut file) => {
            file.write_all(data)?;
            file.sync_all()?;
            log::info!("workspace_save: kept the original at {}", kept.display());
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn unique_temp_path(path: &Path) -> PathBuf {
    let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    path.with_file_name(format!("{file_name}.tmp-{}-{sequence}", std::process::id()))
}

fn save_error(operation: &str, temp_path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "{operation} failed (temp_path={}): {error}",
            temp_path.display()
        ),
    )
}

/// One walk over a saved tree, dropping what does not belong in it.
struct TreeRepair<'a> {
    tiles: &'a mut egui_tiles::Tiles<PaneId>,
    known: &'a std::collections::HashSet<PaneId>,
    seen: std::collections::HashSet<TileId>,
    shown: std::collections::HashSet<PaneId>,
    dropped: usize,
}

impl TreeRepair<'_> {
    /// Whether `id` still shows anything once its own children are repaired.
    fn keep(&mut self, id: TileId) -> bool {
        use egui_tiles::{Container, Linear, LinearDir, Tile};
        let children: Vec<TileId> = match self.tiles.get(id) {
            // Seen twice: the first place keeps it.
            Some(_) if !self.seen.insert(id) => {
                self.dropped += 1;
                return false;
            }
            None => {
                self.dropped += 1;
                return false;
            }
            Some(Tile::Pane(pane)) => {
                let keep = self.known.contains(pane) && self.shown.insert(*pane);
                if !keep {
                    self.dropped += 1;
                    self.tiles.remove(id);
                }
                return keep;
            }
            Some(Tile::Container(container)) => container.children().copied().collect(),
        };
        let kept: Vec<TileId> = children
            .iter()
            .copied()
            .filter(|&child| self.keep(child))
            .collect();
        if kept.is_empty() {
            self.tiles.remove(id);
            return false;
        }
        match self.tiles.get_mut(id) {
            Some(Tile::Container(Container::Linear(linear))) => linear.children = kept,
            Some(Tile::Container(Container::Tabs(tabs))) => {
                if tabs.active.is_none_or(|active| !kept.contains(&active)) {
                    tabs.active = kept.first().copied();
                }
                tabs.children = kept;
            }
            Some(Tile::Container(grid)) => {
                *grid = Container::Linear(Linear::new(LinearDir::Horizontal, kept));
            }
            _ => {}
        }
        true
    }
}

/// The workspace version this build writes.
pub(crate) const CURRENT_VERSION: u32 = 4;

/// Version 3 also holds app panes, contexts inside contexts, and a second copy
/// of the layout (`strips`). It is converted on load, and the first save keeps
/// the original file beside the new one.
const READABLE_VERSIONS: [u32; 2] = [3, CURRENT_VERSION];

/// The pre-strip layout. Its converter shipped in Plexi 0.4.1 to 0.4.6 and was
/// deleted in stint 1312; a file at this version is reported, never rewritten.
const RETIRED_VERSION: u32 = 2;

/// Just the `version` of a saved workspace, read before the full shape so a
/// retired file is named as retired even if it no longer parses as one.
#[derive(Deserialize)]
struct SavedVersion {
    version: u32,
}

fn saved_version(bytes: &[u8]) -> Option<u32> {
    serde_json::from_slice::<SavedVersion>(bytes)
        .ok()
        .map(|saved| saved.version)
}

fn retired_version_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "workspace {} is a version {RETIRED_VERSION} layout, which this Plexi no longer \
             converts. It was left unchanged and nothing from it was restored. Fix: open this \
             profile once with Plexi 0.4.1 to 0.4.6, which converts it to version 3, then update again; or move {} aside to start with an empty \
             layout.",
            path.display(),
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_atomic_save<F>(path: &Path, bytes: &[u8], write_temp: F) -> io::Result<()>
    where
        F: FnOnce(&mut File, &[u8]) -> io::Result<()>,
    {
        atomic_save(path, &unique_temp_path(path), bytes, write_temp)
    }

    #[test]
    fn ephemeral_session_predicate_requires_nonempty_value() {
        use std::ffi::OsStr;
        assert!(!super::ephemeral_session_from(None));
        assert!(!super::ephemeral_session_from(Some(OsStr::new(""))));
        assert!(super::ephemeral_session_from(Some(OsStr::new("1"))));
    }

    #[test]
    fn background_session_predicate_requires_nonempty_value() {
        use std::ffi::OsStr;
        assert!(!super::background_session_from(None));
        assert!(!super::background_session_from(Some(OsStr::new(""))));
        assert!(super::background_session_from(Some(OsStr::new("1"))));
    }

    #[cfg(unix)]
    #[test]
    fn background_launch_marker_does_not_reach_descendants() {
        const PROBE_ENV: &str = "PLEXI_TEST_BACKGROUND_MARKER_PROBE";

        if std::env::var_os(PROBE_ENV).is_some() {
            let boot_state = super::consume_host_boot_state();
            assert!(boot_state.is_background());
            let output = std::process::Command::new("/usr/bin/printenv")
                .arg(super::BACKGROUND_SESSION_ENV)
                .output()
                .expect("run inherited-env probe");
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "background marker leaked to child: status={:?} stdout={:?}",
                output.status,
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let output = std::process::Command::new(
            std::env::current_exe().expect("resolve current test binary"),
        )
        .args([
            "--exact",
            "workspace::tests::background_launch_marker_does_not_reach_descendants",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, "1")
        .env(super::BACKGROUND_SESSION_ENV, "1")
        .output()
        .expect("run isolated background marker probe");

        assert!(
            output.status.success(),
            "isolated marker probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn invalid_workspace_load_preserves_original_file() {
        let profile = tempfile::tempdir().expect("temporary profile");
        let path = workspace_path_in(profile.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"{invalid workspace";
        std::fs::write(&path, original).unwrap();
        assert!(WorkspaceFile::load_from(profile.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    /// Stint 1127: an existing workspace that cannot be used is a named
    /// failure carrying the file and the reason, never "no workspace".
    #[test]
    fn unusable_workspace_load_names_the_file_and_reason() {
        let profile = tempfile::tempdir().expect("temporary profile");
        assert_eq!(
            WorkspaceFile::load_from(profile.path()).err(),
            Some(WorkspaceLoadError::NotSaved),
            "a missing file is not a failure"
        );
        let path = workspace_path_in(profile.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"{corrupt workspace";
        std::fs::write(&path, original).unwrap();
        let error = WorkspaceFile::load_from(profile.path())
            .err()
            .expect("a corrupt workspace must not load");
        let WorkspaceLoadError::Unusable {
            path: named,
            reason,
            cause: UnusableCause::WorkspaceFile,
        } = &error
        else {
            panic!("corrupt file must be Unusable, got {error:?}");
        };
        assert_eq!(named, &path);
        assert!(!reason.is_empty());
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains(reason.as_str()), "{message}");
        assert!(message.contains("repair or move the file"), "{message}");
        assert_eq!(error.save_block().as_deref(), Some(message.as_str()));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // An unreadable path (a directory where the file belongs) is named too.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            WorkspaceFile::load_from(profile.path()),
            Err(WorkspaceLoadError::Unusable { path: named, .. }) if named == path
        ));
    }

    /// Stint 1127, adapted from PR #2978: a permission-denied workspace file
    /// is named with its path and its bytes survive.
    #[cfg(unix)]
    #[test]
    fn permission_denied_workspace_load_names_the_file_and_preserves_it() {
        use std::os::unix::fs::PermissionsExt;
        let profile = tempfile::tempdir().unwrap();
        let path = workspace_path_in(profile.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"original workspace";
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = WorkspaceFile::load_from(profile.path());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let error = result.err().expect("an unreadable workspace must fail");
        assert!(
            matches!(&error, WorkspaceLoadError::Unusable { path: named, .. } if named == &path),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("cannot read the file"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn save_rejects_unreadable_existing_workspace() {
        let profile = tempfile::tempdir().expect("temporary profile");
        let path = workspace_path_in(profile.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"{invalid workspace";
        std::fs::write(&path, original).unwrap();
        let workspace: WorkspaceFile = serde_json::from_str(
            r#"{"version":3,"active_context":0,"sidebar_visible":true,"next_pane_id":1,"contexts":[],"windows":[]}"#,
        )
        .unwrap();
        assert!(workspace.save_to(profile.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn retired_v2_workspace_fails_loudly_and_is_never_rewritten() {
        let profile = tempfile::tempdir().unwrap();
        let path = workspace_path_in(profile.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = br#"{"version":2,"active_context":0,"sidebar_visible":true,"next_pane_id":1,"contexts":[],"windows":[]}"#;
        std::fs::write(&path, original).unwrap();

        let error = WorkspaceFile::load_from(profile.path())
            .err()
            .expect("a version 2 file must not load");
        assert!(
            matches!(
                &error,
                WorkspaceLoadError::Unusable {
                    path: named,
                    cause: UnusableCause::RetiredVersion,
                    ..
                } if named == &path
            ),
            "{error:?}"
        );
        let block = error.save_block().expect("a retired file blocks saves");
        assert!(block.contains("version 2"), "{block}");
        assert!(block.contains("Plexi 0.4.1 to 0.4.6"), "{block}");
        assert!(block.contains("move the file aside"), "{block}");
        assert!(!block.contains("repair"), "{block}");
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let mut current: WorkspaceFile = serde_json::from_slice(original).unwrap();
        current.version = CURRENT_VERSION;
        let message = current
            .save_to(profile.path())
            .expect_err("a save must not replace a version 2 file")
            .to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("version 2"), "{message}");
        assert!(message.contains("left unchanged"), "{message}");
        assert!(
            message.contains("Plexi 0.4.1 to 0.4.6"),
            "the fix names the converting release: {message}"
        );
        assert!(
            message.contains("move"),
            "the fix names moving it aside: {message}"
        );

        assert_eq!(std::fs::read(&path).unwrap(), original);
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [std::ffi::OsString::from("default.json")]);
    }


    #[test]
    fn atomic_save_replaces_workspace_without_temp_residue() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("default.json");

        test_atomic_save(&path, b"new workspace", |file, bytes| file.write_all(bytes))
            .expect("atomic save");

        assert_eq!(
            std::fs::read(&path).expect("read workspace"),
            b"new workspace"
        );
        let entries: Vec<_> = std::fs::read_dir(directory.path())
            .expect("read workspace directory")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();
        assert_eq!(entries, [std::ffi::OsString::from("default.json")]);
    }

    #[test]
    fn atomic_save_rotates_one_previous_generation() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("default.json");
        let previous_path = directory.path().join("default.json.prev");

        test_atomic_save(&path, b"first", |file, bytes| file.write_all(bytes)).expect("first save");
        assert!(
            !previous_path.exists(),
            "first save has no prior generation"
        );

        test_atomic_save(&path, b"second", |file, bytes| file.write_all(bytes))
            .expect("second save");
        assert_eq!(
            std::fs::read(&previous_path).expect("read first backup"),
            b"first"
        );

        test_atomic_save(&path, b"third", |file, bytes| file.write_all(bytes)).expect("third save");
        assert_eq!(std::fs::read(&path).expect("read current"), b"third");
        assert_eq!(
            std::fs::read(&previous_path).expect("read rolling backup"),
            b"second"
        );
    }

    #[test]
    fn failed_partial_temp_write_preserves_loadable_workspace() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("default.json");
        let prior = br#"{"version":3,"active_context":0,"sidebar_visible":true,"next_pane_id":1,"contexts":[],"windows":[],"context_active_window":{}}"#;
        std::fs::write(&path, prior).expect("seed prior workspace");

        let error = test_atomic_save(&path, b"replacement", |file, bytes| {
            file.write_all(&bytes[..4])?;
            Err(io::Error::new(
                io::ErrorKind::Other,
                "injected write failure",
            ))
        })
        .expect_err("partial write must fail");

        assert!(error.to_string().contains("write temp file failed"));
        assert!(error.to_string().contains("temp_path="));
        assert_eq!(std::fs::read(&path).expect("read prior workspace"), prior);
        let loaded: WorkspaceFile =
            serde_json::from_slice(&std::fs::read(&path).expect("read JSON"))
                .expect("prior workspace remains loadable");
        assert_eq!(loaded.version, 3);
        assert!(std::fs::read_dir(directory.path())
            .expect("read workspace directory")
            .all(|entry| !entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .contains(".tmp-")));
    }


    /// SavedWindow omits `grid_x` / `grid_y` defaults cleanly.
    #[test]
    fn grid_coords_default_to_zero_on_load() {
        use egui_tiles::Tree;

        let tree: Tree<PaneId> = Tree::empty("test");
        let tree_json = serde_json::to_string(&tree).expect("tree must serialize");

        let json = format!(
            r#"{{
                "name": "Default",
                "path": "/tmp",
                "tree": {},
                "panes": [],
                "focused_pane": null
            }}"#,
            tree_json
        );

        let restored: SavedWindow = serde_json::from_str(&json)
            .expect("SavedWindow without grid_x/grid_y must deserialize");
        assert_eq!(restored.grid_x, 0, "grid_x must default to 0");
        assert_eq!(restored.grid_y, 0, "grid_y must default to 0");
    }

    /// Legacy workspace files without optional fields still deserialize cleanly.
    #[test]
    fn legacy_saved_pane_deserializes_cleanly() {
        let legacy_json = r#"{
            "id": 1,
            "kind": "terminal",
            "cwd": "/tmp"
        }"#;
        let restored: SavedPane =
            serde_json::from_str(legacy_json).expect("legacy SavedPane must deserialize");
        assert_eq!(restored.kind, SavedPaneKind::Terminal);
    }



    /// Legacy workspace JSON carrying both `path` and an explicit `root`
    /// keeps the root — it was the field `set-root` wrote and the only one
    /// that affected behavior.
    #[test]
    fn legacy_context_with_path_and_root_prefers_root() {
        let legacy_json = r#"{
            "name": "old-ctx",
            "path": "/tmp",
            "root": "/projects/dev",
            "context_id": 7
        }"#;
        let restored: Context =
            serde_json::from_str(legacy_json).expect("legacy Context must deserialize");
        assert_eq!(restored.root, PathBuf::from("/projects/dev"));
    }

    /// A context with neither `root` nor legacy `path` is corrupt and must
    /// fail loudly (naming the context), never half-load a layout.
    #[test]
    fn context_without_root_or_path_fails_loudly() {
        let corrupt_json = r#"{
            "name": "broken-ctx",
            "context_id": 9
        }"#;
        let error = serde_json::from_str::<Context>(corrupt_json)
            .expect_err("context without root or path must not deserialize");
        assert!(error.to_string().contains("broken-ctx"), "{error}");
    }

}

