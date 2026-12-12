use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

pub(crate) const TEXT_PREVIEW_MAX_BYTES: u64 = 32 * 1024;

/// Longest edge a decoded preview image keeps; larger images are
/// downscaled before upload. Shared by the Explorer and the palette.
pub(crate) const IMAGE_PREVIEW_MAX_EDGE: u32 = 2048;

/// Whether a lowercase extension names an image the previews decode.
pub(crate) fn is_image_extension(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tiff" | "webp"
    )
}

/// Decode `path` for a preview, downscaled to `IMAGE_PREVIEW_MAX_EDGE`.
/// Slow for large files. Call from a worker.
pub(crate) fn decode_image_preview(path: &Path) -> Result<image::RgbaImage, String> {
    let decoded = image::open(path).map_err(|e| format!("Unable to decode image: {e}"))?;
    let decoded = if decoded.width().max(decoded.height()) > IMAGE_PREVIEW_MAX_EDGE {
        decoded.resize(
            IMAGE_PREVIEW_MAX_EDGE,
            IMAGE_PREVIEW_MAX_EDGE,
            image::imageops::FilterType::Triangle,
        )
    } else {
        decoded
    };
    Ok(decoded.to_rgba8())
}

/// Why a text preview has no body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextPreviewError {
    /// A NUL byte in the previewed bytes.
    Binary,
    Io(String),
}

impl std::fmt::Display for TextPreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TextPreviewError::Binary => f.write_str("File looks binary"),
            TextPreviewError::Io(error) => f.write_str(error),
        }
    }
}

/// Routing classification for a file the user wants to open. Drives the
/// GUI↔terminal media bridge (#79): video/audio files spawn the in-plugin
/// player examples; everything else falls through to the system default
/// (`open` / `xdg-open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Image,
    Video,
    Audio,
    Other,
}

impl MediaKind {
    /// Classify a path by extension. Case-insensitive. Paths with no
    /// extension or unrecognised extensions return `Other`.
    pub(crate) fn for_path(path: &Path) -> Self {
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
        else {
            return Self::Other;
        };
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tiff" | "webp" => Self::Image,
            // Common video container formats. AVFoundation handles the
            // big three on macOS (#346); the rest still route to the
            // in-plugin player so it can surface a decoder error rather
            // than the user double-clicking into QuickTime.
            "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" => Self::Video,
            // Common audio formats. v3.4 audio-player is a
            // command-bridge POC — actual decode is shelled to `ffplay`
            // via `RunInLinkedTerminal`. All recognised extensions route
            // identically.
            "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" => Self::Audio,
            _ => Self::Other,
        }
    }

    /// Manifest id of the in-plugin player for this media kind. `None`
    /// means "fall through to the system default opener".
    pub(crate) fn player_plugin_id(self) -> Option<&'static str> {
        match self {
            Self::Image => Some("image-viewer"),
            Self::Video => Some("video-player"),
            Self::Audio => Some("audio-player"),
            Self::Other => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: std::path::PathBuf,
    pub is_dir: bool,
    pub is_image: bool,
    pub size_bytes: Option<u64>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub extension: Option<String>,
    pub permissions: String,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ColumnId {
    Name,
    Kind,
    Size,
    Modified,
    Created,
    Extension,
    Permissions,
}

impl ColumnId {
    pub const ALL: [Self; 7] = [
        Self::Name,
        Self::Kind,
        Self::Size,
        Self::Modified,
        Self::Created,
        Self::Extension,
        Self::Permissions,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Kind => "kind",
            Self::Size => "size",
            Self::Modified => "modified",
            Self::Created => "created",
            Self::Extension => "extension",
            Self::Permissions => "permissions",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Kind => "Kind",
            Self::Size => "Size",
            Self::Modified => "Modified",
            Self::Created => "Created",
            Self::Extension => "Ext",
            Self::Permissions => "Perms",
        }
    }

    pub(crate) fn default_width(self) -> f32 {
        match self {
            Self::Name => 260.0,
            Self::Kind => 92.0,
            Self::Size => 96.0,
            Self::Modified => 116.0,
            Self::Created => 116.0,
            Self::Extension => 72.0,
            Self::Permissions => 76.0,
        }
    }

    pub(crate) fn min_width(self) -> f32 {
        match self {
            Self::Name => 160.0,
            Self::Kind => 72.0,
            Self::Size => 72.0,
            Self::Modified | Self::Created => 92.0,
            Self::Extension | Self::Permissions => 60.0,
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "name" => Some(Self::Name),
            "kind" => Some(Self::Kind),
            "size" => Some(Self::Size),
            "modified" => Some(Self::Modified),
            "created" => Some(Self::Created),
            "extension" => Some(Self::Extension),
            "permissions" => Some(Self::Permissions),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub fn toggled(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "asc" => Some(Self::Asc),
            "desc" => Some(Self::Desc),
            _ => None,
        }
    }
}

/// How the list is sorted, written `<column> <asc|desc>` in the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SortDescriptor {
    pub column: ColumnId,
    pub direction: SortDirection,
}

impl From<SortDescriptor> for String {
    fn from(sort: SortDescriptor) -> Self {
        format!("{} {}", sort.column.key(), sort.direction.key())
    }
}

impl TryFrom<String> for SortDescriptor {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value
            .split_once(' ')
            .and_then(|(column, direction)| {
                Some(Self {
                    column: ColumnId::from_key(column)?,
                    direction: SortDirection::from_key(direction)?,
                })
            })
            .ok_or_else(|| {
                format!(
                    "explorer.sort {value:?} must be a column and a direction, such as \"name asc\"; columns: {}",
                    ColumnId::ALL.map(ColumnId::key).join(", ")
                )
            })
    }
}

impl Default for SortDescriptor {
    fn default() -> Self {
        Self {
            column: ColumnId::Modified,
            direction: SortDirection::Desc,
        }
    }
}

/// The view choices every Explorer shares. The host owns the value and keeps
/// it in `[explorer]` of the global config (`app::explorer_prefs`); each view
/// holds a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorerPrefs {
    pub show_hidden: bool,
    pub folders_first: bool,
    pub sort: SortDescriptor,
    /// Columns shown beside Name, which always shows.
    pub columns: BTreeSet<ColumnId>,
}

impl Default for ExplorerPrefs {
    fn default() -> Self {
        Self {
            show_hidden: false,
            folders_first: false,
            sort: SortDescriptor::default(),
            columns: BTreeSet::from([ColumnId::Size, ColumnId::Modified]),
        }
    }
}

impl ExplorerPrefs {
    pub(crate) fn from_config(config: Option<&crate::config::ExplorerConfig>) -> Self {
        let default = Self::default();
        let Some(config) = config else {
            return default;
        };
        let mut columns = config.columns.clone().unwrap_or(default.columns);
        columns.remove(&ColumnId::Name);
        Self {
            show_hidden: config.show_hidden.unwrap_or(default.show_hidden),
            folders_first: config.folders_first.unwrap_or(default.folders_first),
            sort: config.sort.unwrap_or(default.sort),
            columns,
        }
    }

    pub(crate) fn toggle_sort(&mut self, column: ColumnId) {
        self.sort = if self.sort.column == column {
            SortDescriptor {
                column,
                direction: self.sort.direction.toggled(),
            }
        } else {
            SortDescriptor {
                column,
                direction: default_direction_for(column),
            }
        };
    }

    pub(crate) fn set_column_visible(&mut self, id: ColumnId, visible: bool) {
        if id == ColumnId::Name {
            return;
        }
        if visible {
            self.columns.insert(id);
        } else {
            self.columns.remove(&id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ColumnConfig {
    pub id: ColumnId,
    pub width: f32,
}

impl ColumnConfig {
    pub(crate) fn new(id: ColumnId) -> Self {
        Self {
            id,
            width: id.default_width(),
        }
    }
}

/// One Explorer's table: its own column order and widths, plus its copy of
/// the shared preferences.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ColumnModel {
    pub columns: Vec<ColumnConfig>,
    pub prefs: ExplorerPrefs,
}

impl Default for ColumnModel {
    fn default() -> Self {
        Self {
            columns: ColumnId::ALL.map(ColumnConfig::new).to_vec(),
            prefs: ExplorerPrefs::default(),
        }
    }
}

impl ColumnModel {
    pub(crate) fn visible_columns(&self) -> impl Iterator<Item = &ColumnConfig> {
        self.columns.iter().filter(|column| {
            column.id == ColumnId::Name || self.prefs.columns.contains(&column.id)
        })
    }

    pub(crate) fn resize_column(&mut self, id: ColumnId, width: f32) {
        if let Some(column) = self.columns.iter_mut().find(|column| column.id == id) {
            column.width = width.max(id.min_width());
        }
    }

    pub(crate) fn move_column(&mut self, id: ColumnId, offset: isize) {
        let Some(index) = self.columns.iter().position(|column| column.id == id) else {
            return;
        };
        let new_index = if offset.is_negative() {
            index.saturating_sub(offset.unsigned_abs())
        } else {
            (index + offset as usize).min(self.columns.len().saturating_sub(1))
        };
        if index != new_index {
            self.columns.swap(index, new_index);
        }
    }

    /// The per-pane half for saved pane state. The shared preferences live in
    /// the config only.
    pub(crate) fn layout_json(&self) -> serde_json::Value {
        serde_json::json!({
            "columns": self.columns.iter().map(|column| {
                serde_json::json!({ "id": column.id.key(), "width": column.width })
            }).collect::<Vec<_>>(),
        })
    }

    /// Restore [`Self::layout_json`]. Preference fields an older saved state
    /// carries are ignored.
    pub(crate) fn restore_layout(&mut self, value: &serde_json::Value) {
        let Some(columns) = value["columns"].as_array() else {
            return;
        };
        let mut restored: Vec<ColumnConfig> = Vec::new();
        for item in columns {
            let Some(id) = item["id"].as_str().and_then(ColumnId::from_key) else {
                continue;
            };
            if restored.iter().any(|column| column.id == id) {
                continue;
            }
            restored.push(ColumnConfig {
                id,
                width: item["width"]
                    .as_f64()
                    .map(|width| width as f32)
                    .unwrap_or_else(|| id.default_width())
                    .max(id.min_width()),
            });
        }
        for id in ColumnId::ALL {
            if !restored.iter().any(|column| column.id == id) {
                restored.push(ColumnConfig::new(id));
            }
        }
        self.columns = restored;
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DirStats {
    pub file_count: usize,
    pub dir_count: usize,
    pub total_bytes: u64,
    pub truncated: bool,
}

#[derive(Clone)]
pub(crate) struct TextPreview {
    pub body: String,
    pub truncated: bool,
}

pub(crate) fn is_text_preview_candidate(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if matches!(
        name,
        "Makefile" | "Dockerfile" | "README" | "LICENSE" | "CHANGELOG"
    ) {
        return true;
    }
    let Some(ext) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
    else {
        return false;
    };
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "log"
            | "rs"
            | "py"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "css"
            | "html"
            | "sh"
            | "zsh"
            | "bash"
            | "sql"
            | "xml"
            | "csv"
    )
}

pub(crate) fn read_text_preview(path: &Path) -> Result<TextPreview, TextPreviewError> {
    read_text_preview_while(path, || true)
}

pub(crate) fn read_text_preview_while(
    path: &Path,
    current: impl Fn() -> bool,
) -> Result<TextPreview, TextPreviewError> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| TextPreviewError::Io(format!("Unable to open text: {e}")))?;
    let mut bytes = Vec::new();
    while bytes.len() <= TEXT_PREVIEW_MAX_BYTES as usize {
        if !current() {
            return Err(TextPreviewError::Io("Preview cancelled".into()));
        }
        let remaining = TEXT_PREVIEW_MAX_BYTES + 1 - bytes.len() as u64;
        let chunk = remaining.min(8192);
        let count = file
            .by_ref()
            .take(chunk)
            .read_to_end(&mut bytes)
            .map_err(|e| TextPreviewError::Io(format!("Unable to read text: {e}")))?;
        if count < chunk as usize {
            break;
        }
    }
    let truncated = bytes.len() > TEXT_PREVIEW_MAX_BYTES as usize;
    if truncated {
        bytes.truncate(TEXT_PREVIEW_MAX_BYTES as usize);
        if let Err(err) = std::str::from_utf8(&bytes) {
            if err.error_len().is_none() {
                bytes.truncate(err.valid_up_to());
            }
        }
    }
    if bytes.contains(&0) {
        return Err(TextPreviewError::Binary);
    }
    Ok(TextPreview {
        body: String::from_utf8_lossy(&bytes).to_string(),
        truncated,
    })
}

pub(crate) fn default_direction_for(column: ColumnId) -> SortDirection {
    match column {
        ColumnId::Name | ColumnId::Kind | ColumnId::Extension | ColumnId::Permissions => {
            SortDirection::Asc
        }
        ColumnId::Size | ColumnId::Modified | ColumnId::Created => SortDirection::Desc,
    }
}

fn kind_value(entry: &Entry) -> &'static str {
    if entry.is_dir {
        "folder"
    } else if entry.is_image {
        "image"
    } else {
        "file"
    }
}

pub(crate) fn sort_entries(entries: &mut [Entry], sort: SortDescriptor, folders_on_top: bool) {
    entries.sort_by(|a, b| {
        if folders_on_top {
            let folder_order = b.is_dir.cmp(&a.is_dir);
            if folder_order != Ordering::Equal {
                return folder_order;
            }
        }
        let primary = compare_entry_column(a, b, sort.column);
        let directed_primary = match sort.direction {
            SortDirection::Asc => primary,
            SortDirection::Desc => primary.reverse(),
        };
        directed_primary.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

fn compare_entry_column(a: &Entry, b: &Entry, column: ColumnId) -> Ordering {
    match column {
        ColumnId::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        ColumnId::Kind => kind_value(a).cmp(kind_value(b)),
        ColumnId::Size => a.size_bytes.unwrap_or(0).cmp(&b.size_bytes.unwrap_or(0)),
        ColumnId::Modified => a.modified.cmp(&b.modified),
        ColumnId::Created => a.created.cmp(&b.created),
        ColumnId::Extension => a.extension.cmp(&b.extension),
        ColumnId::Permissions => a.permissions.cmp(&b.permissions),
    }
}

/// A file size for a browser column: an em-dash when the size is unknown,
/// otherwise the shared human-readable rendering.
pub(crate) fn format_size(bytes: Option<u64>) -> String {
    match bytes {
        None => "\u{2014}".to_string(),
        Some(b) => crate::platform::format::human_size(b),
    }
}

pub(crate) fn format_modified(modified: Option<SystemTime>) -> String {
    let Some(modified) = modified else {
        return "\u{2014}".to_string();
    };
    let Ok(elapsed) = SystemTime::now().duration_since(modified) else {
        return "\u{2014}".to_string();
    };
    let secs = elapsed.as_secs();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 86400 * 7 {
        format!("{}d ago", secs / 86400)
    } else if secs < 86400 * 30 {
        format!("{}w ago", secs / (86400 * 7))
    } else {
        format!("{}mo ago", secs / (86400 * 30))
    }
}

#[cfg(test)]
mod media_bridge_tests {
    //! GUI↔Terminal media bridge routing (#79). The file browser opens
    //! recognised media in the in-plugin players instead of shelling out to
    //! the system default — these tests pin the classifier so a renamed
    //! manifest id or a dropped extension surfaces here, not in a smoke
    //! test halfway through release.
    use super::MediaKind;
    use std::path::PathBuf;

    #[test]
    fn open_image_file_routes_to_image_viewer_view() {
        for ext in &["png", "PNG", "jpg", "jpeg", "gif", "bmp", "tiff", "webp"] {
            let p = PathBuf::from(format!("/tmp/photo.{ext}"));
            assert_eq!(
                MediaKind::for_path(&p),
                MediaKind::Image,
                "extension {ext} should classify as Image"
            );
            assert_eq!(
                MediaKind::for_path(&p).player_plugin_id(),
                Some("image-viewer"),
                "image routes to image-viewer plugin"
            );
        }
    }

    #[test]
    fn open_video_file_routes_to_video_player_view() {
        for ext in &["mp4", "MP4", "mov", "mkv", "webm", "m4v", "avi"] {
            let p = PathBuf::from(format!("/tmp/clip.{ext}"));
            assert_eq!(
                MediaKind::for_path(&p),
                MediaKind::Video,
                "extension {ext} should classify as Video"
            );
            assert_eq!(
                MediaKind::for_path(&p).player_plugin_id(),
                Some("video-player"),
                "video routes to video-player plugin"
            );
        }
    }

    #[test]
    fn open_audio_file_routes_to_audio_player_view() {
        for ext in &["mp3", "MP3", "wav", "flac", "m4a", "aac", "ogg", "opus"] {
            let p = PathBuf::from(format!("/tmp/song.{ext}"));
            assert_eq!(
                MediaKind::for_path(&p),
                MediaKind::Audio,
                "extension {ext} should classify as Audio"
            );
            assert_eq!(
                MediaKind::for_path(&p).player_plugin_id(),
                Some("audio-player"),
                "audio routes to audio-player plugin"
            );
        }
    }

    #[test]
    fn unrecognized_extension_falls_back_to_system_open() {
        for path in &[
            "/tmp/notes.txt",
            "/tmp/archive.zip",
            "/tmp/Makefile",
            "/tmp/.dotfile",
            "/tmp/no-extension",
        ] {
            let p = PathBuf::from(path);
            assert_eq!(
                MediaKind::for_path(&p),
                MediaKind::Other,
                "{path} should fall through to system default"
            );
            assert_eq!(
                MediaKind::for_path(&p).player_plugin_id(),
                None,
                "{path} should not route to an in-plugin player"
            );
        }
    }
}

#[cfg(test)]
mod column_model_tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    fn entry(name: &str, is_dir: bool, size_bytes: Option<u64>, modified_secs: u64) -> Entry {
        let path = PathBuf::from(name);
        Entry {
            name: name.to_string(),
            extension: path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase()),
            path,
            is_dir,
            is_image: false,
            size_bytes,
            modified: Some(UNIX_EPOCH + Duration::from_secs(modified_secs)),
            created: None,
            permissions: "rw".to_string(),
        }
    }

    #[test]
    fn column_model_defaults_sort_by_modified_desc_without_folders_on_top() {
        let model = ColumnModel::default();
        assert!(!model.prefs.folders_first);
        assert!(!model.prefs.show_hidden);
        assert_eq!(
            model.prefs.sort,
            SortDescriptor {
                column: ColumnId::Modified,
                direction: SortDirection::Desc,
            }
        );
        let visible_ids: Vec<ColumnId> = model.visible_columns().map(|c| c.id).collect();
        assert_eq!(
            visible_ids,
            vec![ColumnId::Name, ColumnId::Size, ColumnId::Modified]
        );
        assert!(ColumnId::from_key("tags").is_none());
    }

    #[test]
    fn sort_entries_uses_descriptor_and_keeps_folders_on_top() {
        let mut entries = vec![
            entry("tiny.txt", false, Some(1), 10),
            entry("z-folder", true, None, 1),
            entry("large.bin", false, Some(900), 20),
        ];
        sort_entries(
            &mut entries,
            SortDescriptor {
                column: ColumnId::Size,
                direction: SortDirection::Desc,
            },
            true,
        );
        let names = entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["z-folder", "large.bin", "tiny.txt"]);
    }

    #[test]
    fn sort_entries_can_disable_folders_on_top() {
        let mut entries = vec![
            entry("tiny.txt", false, Some(1), 10),
            entry("z-folder", true, None, 1),
            entry("large.bin", false, Some(900), 20),
        ];
        sort_entries(
            &mut entries,
            SortDescriptor {
                column: ColumnId::Name,
                direction: SortDirection::Asc,
            },
            false,
        );
        let names = entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["large.bin", "tiny.txt", "z-folder"]);
    }

    #[test]
    fn descending_metadata_sort_keeps_name_tiebreaker_ascending() {
        let mut entries = vec![
            entry("zeta.txt", false, Some(10), 20),
            entry("alpha.txt", false, Some(10), 20),
            entry("middle.txt", false, Some(1), 10),
        ];
        sort_entries(
            &mut entries,
            SortDescriptor {
                column: ColumnId::Modified,
                direction: SortDirection::Desc,
            },
            true,
        );
        let names = entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["alpha.txt", "zeta.txt", "middle.txt"]);
    }

    #[test]
    fn pane_layout_round_trips_order_and_widths_only() {
        let mut model = ColumnModel::default();
        model.prefs.toggle_sort(ColumnId::Extension);
        model.prefs.set_column_visible(ColumnId::Created, true);
        model.prefs.folders_first = true;
        model.prefs.show_hidden = true;
        model.resize_column(ColumnId::Name, 333.0);
        model.move_column(ColumnId::Created, -1);

        let mut restored = ColumnModel::default();
        restored.restore_layout(&model.layout_json());

        assert_eq!(restored.prefs, ExplorerPrefs::default());
        assert_eq!(
            restored
                .columns
                .iter()
                .find(|column| column.id == ColumnId::Name)
                .map(|column| column.width),
            Some(333.0)
        );
        let created_index = restored
            .columns
            .iter()
            .position(|column| column.id == ColumnId::Created)
            .expect("created column");
        let modified_index = restored
            .columns
            .iter()
            .position(|column| column.id == ColumnId::Modified)
            .expect("modified column");
        assert!(
            created_index < modified_index,
            "column order should survive serialization"
        );
    }
}
