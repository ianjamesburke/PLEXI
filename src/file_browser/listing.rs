//! Reading a folder for the Explorer, on its listing worker (stint 1935).

use super::helpers::{self, Entry};
use std::path::PathBuf;

/// One read of `dir`: every entry, hidden ones included, unsorted. The view
/// filters and sorts on its own thread, so a preference change needs no read.
pub(super) struct Listing {
    pub(super) dir: PathBuf,
    pub(super) entries: Result<Vec<Entry>, String>,
    #[cfg(test)]
    pub(super) read_on: std::thread::ThreadId,
}

/// The listing worker's job.
pub(super) fn list_dir(dir: PathBuf) -> Result<Listing, String> {
    let started = std::time::Instant::now();
    let entries = read_entries(&dir);
    match &entries {
        Ok(entries) => log::info!(
            "file_browser: listed cwd={} entries={} in {}ms",
            dir.display(),
            entries.len(),
            started.elapsed().as_millis()
        ),
        Err(error) => log::info!(
            "file_browser: listing failed to read directory cwd={}: {error}",
            dir.display()
        ),
    }
    Ok(Listing {
        dir,
        entries,
        #[cfg(test)]
        read_on: std::thread::current().id(),
    })
}

fn read_entries(dir: &std::path::Path) -> Result<Vec<Entry>, String> {
    let read = std::fs::read_dir(dir).map_err(|e| format!("Cannot read directory: {e}"))?;
    Ok(read
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name().to_string_lossy().to_string();
            let path = e.path();
            let is_dir = e.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            let meta = e.metadata().ok();
            let size_bytes = meta
                .as_ref()
                .and_then(|m| if is_dir { None } else { Some(m.len()) });
            let modified = meta.as_ref().and_then(|m| m.modified().ok());
            let created = meta.as_ref().and_then(|m| m.created().ok());
            let extension = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            let permissions = match &meta {
                Some(m) if m.permissions().readonly() => "ro",
                Some(_) => "rw",
                None => "?",
            };
            let is_image = extension
                .as_deref()
                .is_some_and(helpers::is_image_extension);
            Some(Entry {
                name,
                path,
                is_dir,
                is_image,
                size_bytes,
                modified,
                created,
                extension,
                permissions: permissions.to_string(),
            })
        })
        .collect())
}
