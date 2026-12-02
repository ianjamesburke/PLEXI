use super::helpers::{decode_image_preview, read_text_preview, DirStats, TextPreview};
use std::path::{Path, PathBuf};

const DIR_PREVIEW_CAP: usize = 500;

/// A preview reader's answer, with a failure logged against its path.
fn logged<T>(path: &Path, result: Result<T, String>) -> Result<T, String> {
    if let Err(error) = &result {
        log::warn!(
            "file_browser: preview failed for {}: {error}",
            path.display()
        );
    }
    result
}

pub(super) fn read_image(path: PathBuf) -> Result<egui::ColorImage, String> {
    logged(&path, decode_image_preview(&path)).map(|rgba| {
        let size = [rgba.width() as usize, rgba.height() as usize];
        egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
    })
}

pub(super) fn read_text(path: PathBuf) -> Result<TextPreview, String> {
    logged(
        &path,
        read_text_preview(&path).map_err(|error| error.to_string()),
    )
}

pub(super) fn read_dir(path: PathBuf) -> Result<DirStats, String> {
    logged(&path, dir_stats(&path))
}

fn dir_stats(path: &Path) -> Result<DirStats, String> {
    let mut stats = DirStats {
        file_count: 0,
        dir_count: 0,
        total_bytes: 0,
        truncated: false,
    };
    let entries = std::fs::read_dir(path).map_err(|error| error.to_string())?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::debug!(
                    "file_browser: directory preview entry in {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        if stats.file_count + stats.dir_count >= DIR_PREVIEW_CAP {
            stats.truncated = true;
            break;
        }
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => stats.dir_count += 1,
            Ok(meta) => {
                stats.file_count += 1;
                stats.total_bytes += meta.len();
            }
            Err(error) => {
                stats.file_count += 1;
                log::debug!(
                    "file_browser: directory preview metadata for {}: {error}",
                    entry.path().display()
                );
            }
        }
    }
    Ok(stats)
}
