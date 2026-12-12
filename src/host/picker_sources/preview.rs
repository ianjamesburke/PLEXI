//! The palette's file classifier and the preview worker shared by the
//! palette and notes picker. It reads text and decodes images off the UI thread
//! (`docs/palette-picker.md`, Preview). No egui types: an image arrives as
//! pixels and the host uploads its texture in `App::logic`.

use crate::editor::highlight::{highlight_text, syntax_name};
use crate::file_browser::helpers::{
    decode_image_preview, is_image_extension, read_text_preview, TextPreviewError,
};
use crossbeam_queue::ArrayQueue;
use plexi_host_model::highlight::HighlightSpan;
use plexi_host_model::picker::{PreviewBody, PreviewRef, RowKey};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// An image file larger than this is not decoded: "Too large to preview".
pub(crate) const PREVIEW_IMAGE_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// A preview still loading after this shows "Preview timed out".
pub(crate) const PREVIEW_TIMEOUT: Duration = Duration::from_secs(3);

const TOO_LARGE: &str = "Too large to preview";

/// The preview kind of a file of `size` bytes: an image by extension, else
/// text (a NUL byte in what is read then says "Binary file").
pub(crate) fn classify(path: &Path, size: Option<u64>) -> PreviewRef {
    let image = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| is_image_extension(&ext.to_ascii_lowercase()));
    if !image {
        return PreviewRef::Text;
    }
    if size.is_some_and(|size| size > PREVIEW_IMAGE_MAX_BYTES) {
        return PreviewRef::Unsupported(TOO_LARGE);
    }
    PreviewRef::Image
}

/// One finished preview: its body, and an image's pixels for upload.
pub(crate) struct LoadedPreview {
    pub row: RowKey,
    pub body: PreviewBody,
    pub pixels: Option<image::RgbaImage>,
    /// The thread that read the file, for the UI-thread test.
    #[cfg(test)]
    pub read_on: thread::ThreadId,
}

enum Request {
    File(FileRequest),
    Note(Box<dyn FnOnce() -> bool + Send>),
}

struct FileRequest {
    row: RowKey,
    path: PathBuf,
    kind: PreviewRef,
}

/// One active read and one replaceable request per picker. The worker owns
/// the slot so a worker exit also disconnects any pending note reply.
pub(crate) struct PreviewLoader {
    latest: Weak<ArrayQueue<Request>>,
    notify: SyncSender<()>,
    loaded: Receiver<LoadedPreview>,
    pending: Option<(RowKey, Instant)>,
}

impl PreviewLoader {
    pub(crate) fn spawn(wake: Arc<dyn crate::app::ui_mailbox::UiWake>) -> Result<Self, String> {
        let requests = Arc::new(ArrayQueue::new(1));
        let latest = Arc::downgrade(&requests);
        let (notify, inbox) = mpsc::sync_channel(1);
        let (done, loaded) = mpsc::channel();
        thread::Builder::new()
            .name("plexi-palette-preview".to_owned())
            .spawn(move || {
                while inbox.recv().is_ok() {
                    let Some(request) = requests.pop() else {
                        continue;
                    };
                    match request {
                        Request::File(file) => {
                            if done.send(load(file)).is_err() {
                                return;
                            }
                            wake.wake("palette_preview");
                        }
                        Request::Note(read) => {
                            if read() {
                                wake.wake("notes_preview");
                            }
                        }
                    }
                }
            })
            .map_err(|err| format!("spawn palette preview worker: {err}"))?;
        Ok(Self {
            latest,
            notify,
            loaded,
            pending: None,
        })
    }

    fn queue(&self, request: Request) -> Result<(), String> {
        let slot = self.latest.upgrade().ok_or("preview worker stopped")?;
        slot.force_push(request);
        // A queued wake already covers the replacement.
        match self.notify.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => Err("preview worker stopped".into()),
        }
    }

    /// Ask for `row`'s preview of `path`. Never reads on the caller's thread.
    pub(crate) fn load(&mut self, row: RowKey, path: PathBuf, kind: PreviewRef) {
        self.pending = Some((row.clone(), Instant::now()));
        if self
            .queue(Request::File(FileRequest { row, path, kind }))
            .is_err()
        {
            log::warn!(
                "palette preview: worker is gone; the preview stays loading until it times out"
            );
        }
    }

    /// Notes keep their own stamp cache and per-selection reply channel.
    /// A cancelled read returns false so it does not wake the host.
    pub(crate) fn load_note(
        &self,
        read: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.queue(Request::Note(Box::new(read)))
    }

    /// Finished previews, plus a timed-out note for a request older than
    /// `PREVIEW_TIMEOUT`. Serviced from `App::logic`.
    pub(crate) fn poll(&mut self, now: Instant) -> Vec<LoadedPreview> {
        let mut out: Vec<LoadedPreview> = self.loaded.try_iter().collect();
        if let Some((row, since)) = &self.pending {
            if out.iter().any(|done| done.row == *row) {
                self.pending = None;
            } else if now.duration_since(*since) >= PREVIEW_TIMEOUT {
                log::warn!("palette preview: timed out after {PREVIEW_TIMEOUT:?}");
                out.push(LoadedPreview {
                    row: row.clone(),
                    body: PreviewBody::Note("Preview timed out".to_owned()),
                    pixels: None,
                    #[cfg(test)]
                    read_on: thread::current().id(),
                });
                self.pending = None;
            }
        }
        out
    }
}

impl Drop for PreviewLoader {
    fn drop(&mut self) {
        // Discard pending work and let the sender close. Never join a
        // worker that may be stuck in a filesystem call during shutdown.
        if let Some(slot) = self.latest.upgrade() {
            slot.pop();
        }
    }
}

/// The extensions the preview colors, each naming a bundled syntax.
const HIGHLIGHT_EXTENSIONS: &[&str] = &[
    "rs", "py", "md", "markdown", "yaml", "yml", "json", "toml", "sh", "bash", "zsh",
];

/// The syntax name and per-line spans for `text` read from `path`: plain
/// (`None`, no spans) for any other extension. Runs on the worker thread.
fn highlight(path: &Path, text: &str) -> (Option<&'static str>, Vec<Vec<HighlightSpan>>) {
    let Some(extension) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| HIGHLIGHT_EXTENSIONS.contains(&ext.as_str()))
    else {
        return (None, Vec::new());
    };
    let Some(language) = syntax_name(&extension) else {
        log::warn!("palette preview: no bundled syntax for '.{extension}'; showing plain text");
        return (None, Vec::new());
    };
    log::info!(
        "palette preview: highlighting '{}' as {language}",
        path.display()
    );
    (Some(language), highlight_text(text, &extension))
}

fn load(request: FileRequest) -> LoadedPreview {
    let FileRequest { row, path, kind } = request;
    let failed = |error: &dyn std::fmt::Display| {
        log::warn!(
            "palette preview: could not read '{}': {error}",
            path.display()
        );
        PreviewBody::Note(format!("Could not read: {error}"))
    };
    let (body, pixels) = match kind {
        PreviewRef::Text => match read_text_preview(&path) {
            Ok(text) => {
                let (language, spans) = highlight(&path, &text.body);
                (
                    PreviewBody::Text {
                        text: text.body,
                        truncated: text.truncated,
                        language,
                        spans,
                    },
                    None,
                )
            }
            Err(TextPreviewError::Binary) => (PreviewBody::Note("Binary file".to_owned()), None),
            Err(TextPreviewError::Io(error)) => (failed(&error), None),
        },
        PreviewRef::Image => match std::fs::metadata(&path) {
            // The file may have grown since the walk measured it.
            Ok(meta) if meta.len() > PREVIEW_IMAGE_MAX_BYTES => {
                (PreviewBody::Note(TOO_LARGE.to_owned()), None)
            }
            Ok(_) => match decode_image_preview(&path) {
                Ok(pixels) => (
                    PreviewBody::Image {
                        width: pixels.width(),
                        height: pixels.height(),
                    },
                    Some(pixels),
                ),
                Err(error) => (failed(&error), None),
            },
            Err(error) => (failed(&error), None),
        },
        PreviewRef::Unsupported(reason) => (PreviewBody::Note(reason.to_owned()), None),
    };
    log::debug!("palette preview: loaded one {kind:?} preview");
    LoadedPreview {
        row,
        body,
        pixels,
        #[cfg(test)]
        read_on: thread::current().id(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoWake;
    impl crate::app::ui_mailbox::UiWake for NoWake {
        fn wake(&self, _source: &'static str) {}
    }

    fn loader() -> PreviewLoader {
        PreviewLoader::spawn(Arc::new(NoWake)).expect("spawn preview worker")
    }

    fn stalled_note(loader: &PreviewLoader) -> mpsc::Sender<()> {
        let (started, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        loader
            .load_note(move || {
                started.send(()).unwrap();
                resume.recv().is_ok()
            })
            .unwrap();
        ready
            .recv_timeout(crate::testing::load_aware_timeout(Duration::from_secs(5)))
            .expect("note read never started");
        release
    }

    #[test]
    fn dropping_preview_loader_does_not_wait_for_stalled_note() {
        let loader = loader();
        let release = stalled_note(&loader);
        let (pending, discarded) = mpsc::channel();
        loader.load_note(move || pending.send(()).is_ok()).unwrap();
        let (dropped, done) = mpsc::channel();
        let shutdown = thread::spawn(move || {
            drop(loader);
            dropped.send(()).unwrap();
        });
        let result = done.recv_timeout(crate::testing::load_aware_timeout(Duration::from_secs(2)));
        let before_release = discarded.try_recv();
        drop(release);
        shutdown.join().unwrap();
        result.expect("shutdown waited for the stalled note");
        assert_eq!(before_release, Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn stalled_note_keeps_only_the_latest_pending_preview() {
        let loader = loader();
        let release = stalled_note(&loader);
        let (obsolete, discarded) = mpsc::channel();
        let (latest, received) = mpsc::channel();
        loader.load_note(move || obsolete.send(()).is_ok()).unwrap();
        loader.load_note(move || latest.send(()).is_ok()).unwrap();
        let before_release = discarded.try_recv();
        drop(release);
        assert_eq!(before_release, Err(mpsc::TryRecvError::Disconnected));
        received
            .recv_timeout(crate::testing::load_aware_timeout(Duration::from_secs(5)))
            .expect("latest preview was lost");
    }

    fn wait(loader: &mut PreviewLoader) -> LoadedPreview {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(done) = loader.poll(Instant::now()).pop() {
                return done;
            }
            assert!(Instant::now() < deadline, "no preview arrived");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn preview_never_loads_on_the_ui_thread() {
        let dir = tempfile::tempdir().expect("dir");
        let text = dir.path().join("notes.md");
        std::fs::write(&text, "# Title\nbody").expect("write text");
        let picture = dir.path().join("dot.png");
        image::RgbaImage::new(3, 2)
            .save(&picture)
            .expect("write png");
        let mut loader = loader();
        let ui_thread = thread::current().id();

        loader.load(RowKey::new("files", "notes"), text, PreviewRef::Text);
        let done = wait(&mut loader);
        assert_ne!(done.read_on, ui_thread, "text read on the calling thread");
        match &done.body {
            PreviewBody::Text {
                text, truncated, ..
            } => {
                assert_eq!(text, "# Title\nbody");
                assert!(!truncated);
            }
            other => panic!("expected text, got {other:?}"),
        }

        loader.load(RowKey::new("files", "dot"), picture, PreviewRef::Image);
        let done = wait(&mut loader);
        assert_ne!(
            done.read_on, ui_thread,
            "image decoded on the calling thread"
        );
        assert_eq!(
            done.body,
            PreviewBody::Image {
                width: 3,
                height: 2
            }
        );
        assert!(done.pixels.is_some());
    }

    #[test]
    fn oversized_image_shows_no_preview_with_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let big = dir.path().join("huge.png");
        assert_eq!(
            classify(&big, Some(PREVIEW_IMAGE_MAX_BYTES + 1)),
            PreviewRef::Unsupported("Too large to preview")
        );
        assert_eq!(
            classify(&big, Some(PREVIEW_IMAGE_MAX_BYTES)),
            PreviewRef::Image
        );
        assert_eq!(
            classify(&dir.path().join("a.rs"), Some(1)),
            PreviewRef::Text
        );

        // Grown past the limit after the walk measured it: the loader
        // refuses to decode it too.
        let file = std::fs::File::create(&big).expect("create");
        file.set_len(PREVIEW_IMAGE_MAX_BYTES + 1).expect("grow");
        let mut loader = loader();
        loader.load(RowKey::new("files", "huge"), big, PreviewRef::Image);
        let done = wait(&mut loader);
        assert_eq!(
            done.body,
            PreviewBody::Note("Too large to preview".to_owned())
        );
        assert!(done.pixels.is_none());
    }

    #[test]
    fn binary_and_unreadable_files_say_why() {
        let dir = tempfile::tempdir().expect("dir");
        let binary = dir.path().join("blob.bin");
        std::fs::write(&binary, b"ab\0cd").expect("write");
        let mut loader = loader();
        loader.load(RowKey::new("files", "blob"), binary, PreviewRef::Text);
        assert_eq!(
            wait(&mut loader).body,
            PreviewBody::Note("Binary file".to_owned())
        );
        loader.load(
            RowKey::new("files", "gone"),
            dir.path().join("missing.txt"),
            PreviewRef::Text,
        );
        match wait(&mut loader).body {
            PreviewBody::Note(note) => assert!(note.starts_with("Could not read: "), "{note}"),
            other => panic!("expected a note, got {other:?}"),
        }
    }

    #[test]
    fn a_stuck_preview_times_out() {
        let mut loader = loader();
        let row = RowKey::new("files", "slow");
        loader.pending = Some((row.clone(), Instant::now()));
        assert!(loader.poll(Instant::now()).is_empty());
        let late = loader.poll(Instant::now() + PREVIEW_TIMEOUT);
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].row, row);
        assert_eq!(
            late[0].body,
            PreviewBody::Note("Preview timed out".to_owned())
        );
    }

    #[test]
    fn source_files_arrive_with_language_and_spans_from_the_worker() {
        let dir = tempfile::tempdir().expect("dir");
        let mut loader = loader();
        for (name, body, language) in [
            ("a.rs", "fn main() {}\n", "Rust"),
            ("a.py", "def f():\n    pass\n", "Python"),
            ("a.md", "# Title\n", "Markdown"),
            ("a.yaml", "k: v\n", "YAML"),
            ("a.yml", "k: v\n", "YAML"),
            ("a.json", "{\"k\": [1, true]}\n", "JSON"),
            ("a.toml", "[package]\nname = \"x\" # c\n", "TOML"),
            ("a.sh", "echo \"hi\" # c\n", "Bourne Again Shell (bash)"),
            (
                "a.bash",
                "if true; then ls; fi\n",
                "Bourne Again Shell (bash)",
            ),
            ("a.zsh", "echo $HOME\n", "Bourne Again Shell (bash)"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write");
            loader.load(RowKey::new("files", name), path, PreviewRef::Text);
            let done = wait(&mut loader);
            assert_ne!(done.read_on, thread::current().id());
            match done.body {
                PreviewBody::Text {
                    language: got,
                    spans,
                    text,
                    ..
                } => {
                    assert_eq!(got, Some(language), "{name}");
                    assert_eq!(spans.len(), text.split('\n').count(), "{name}");
                    assert!(spans.iter().any(|line| !line.is_empty()), "{name}");
                }
                other => panic!("{name}: expected text, got {other:?}"),
            }
        }
    }

    #[test]
    fn other_extensions_and_long_lines_stay_plain() {
        let dir = tempfile::tempdir().expect("dir");
        let mut loader = loader();
        let txt = dir.path().join("a.txt");
        std::fs::write(&txt, "fn main() {}").expect("write");
        loader.load(RowKey::new("files", "txt"), txt, PreviewRef::Text);
        assert_eq!(
            wait(&mut loader).body,
            PreviewBody::plain_text("fn main() {}".to_owned(), false)
        );

        let long = dir.path().join("long.rs");
        std::fs::write(&long, "x".repeat(3000)).expect("write");
        loader.load(RowKey::new("files", "long"), long, PreviewRef::Text);
        match wait(&mut loader).body {
            PreviewBody::Text {
                language, spans, ..
            } => {
                assert_eq!(language, Some("Rust"));
                assert!(spans.iter().all(Vec::is_empty), "long line is plain");
            }
            other => panic!("expected text, got {other:?}"),
        }
    }
}
