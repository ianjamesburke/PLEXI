//! Stint 1935: listing, paste, cut and duplicate run on workers drained in
//! host logic, and a cut onto another volume copies, verifies, then removes.

use super::jobs::{FileJob, JobKind};
use super::{FileBrowserView, FileOperation, FileOperationClipboard};
use crate::file_browser::ExplorerPrefs;
use std::path::{Path, PathBuf};

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn listed_names(view: &FileBrowserView) -> Vec<String> {
    let mut names: Vec<String> = view.entries.iter().map(|e| e.name.clone()).collect();
    names.sort();
    names
}

fn exdev(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::EXDEV))
}

fn mismatch(_: &Path, _: &Path) -> Result<(), String> {
    Err("the sizes differ".to_string())
}

/// Opening and navigating never read the folder on the calling thread: the
/// pane shows the new folder with nothing listed yet, and the entries arrive
/// from a worker thread when host logic drains it.
#[test]
fn listing_never_runs_on_the_ui_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("top.txt"), b"x").expect("write top");
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).expect("mkdir sub");
    std::fs::write(sub.join("inner.txt"), b"x").expect("write inner");

    let mut view = FileBrowserView::with_prefs(dir.path().to_path_buf(), &ExplorerPrefs::default());
    assert!(
        view.entries.is_empty(),
        "opening read the folder synchronously"
    );
    assert!(view.is_loading(), "a new folder shows its loading state");
    view.settle();
    assert_eq!(listed_names(&view), vec!["sub", "top.txt"]);
    let reader = view.last_listing_thread.expect("listing thread recorded");
    assert_ne!(
        reader,
        std::thread::current().id(),
        "listing ran on the UI thread"
    );

    view.navigate_into(sub.clone());
    assert_eq!(view.cwd, dir.path(), "the folder shown stays until the listing lands");
    assert_eq!(
        listed_names(&view),
        vec!["sub", "top.txt"],
        "navigating keeps the rows shown until the listing lands"
    );
    assert!(view.is_loading());
    view.settle();
    assert_eq!(view.cwd, sub);
    assert_eq!(listed_names(&view), vec!["inner.txt"]);
    assert_ne!(
        view.last_listing_thread.expect("listing thread recorded"),
        std::thread::current().id()
    );

    view.navigate_up();
    assert_eq!(listed_names(&view), vec!["inner.txt"]);
    assert!(view.is_loading());
    view.settle();
    assert_eq!(
        view.selected_entry().map(|entry| entry.name.clone()),
        Some("sub".to_string()),
        "Up still selects the folder it left once the listing lands"
    );
}

/// A listing that finishes after the Explorer moved on is dropped: the
/// newer folder's entries are never replaced by the older folder's.
#[test]
fn a_late_listing_never_replaces_a_newer_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let older = dir.path().join("older");
    let newer = dir.path().join("newer");
    std::fs::create_dir(&older).expect("mkdir older");
    std::fs::create_dir(&newer).expect("mkdir newer");
    std::fs::write(older.join("old.txt"), b"x").expect("write old");
    std::fs::write(newer.join("new.txt"), b"x").expect("write new");

    let mut view = FileBrowserView::new(dir.path().to_path_buf());
    view.navigate_into(older);
    let late = view
        .listing_task
        .take_worker_for_test()
        .expect("the older listing started at once");
    view.navigate_into(newer.clone());
    late.join().expect("older listing thread");
    // The older listing's answer is waiting; draining must drop it.
    view.settle();
    assert_eq!(view.cwd, newer);
    assert_eq!(listed_names(&view), vec!["new.txt"]);
}

/// Paste starts a worker and returns at once with its in-progress state; the
/// copy runs on another thread and its result is applied when drained. A
/// second paste while the first runs is refused with a reason.
#[test]
fn paste_never_runs_on_the_ui_thread() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("folder");
    std::fs::create_dir(&folder).expect("mkdir folder");
    for index in 0..20 {
        std::fs::write(folder.join(format!("{index}.txt")), b"data").expect("write");
    }
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Copy,
        paths: vec![folder.clone()],
    });

    view.start_paste().expect("paste starts");
    assert_eq!(view.operation_running(), Some(JobKind::Copy));
    assert!(
        view.status_note()
            .is_some_and(|note| note.starts_with("Pasting")),
        "{:?}",
        view.status_note()
    );
    let refused = view.start_paste().expect_err("a second paste waits");
    assert!(refused.contains("still running"), "{refused}");
    let duplicate = view
        .start_duplicate(vec![folder.clone()])
        .expect_err("duplicate waits too");
    assert!(duplicate.contains("still running"), "{duplicate}");

    view.settle();
    assert_eq!(view.operation_running(), None);
    assert_ne!(
        view.last_operation_thread
            .expect("operation thread recorded"),
        std::thread::current().id(),
        "the copy ran on the UI thread"
    );
    assert_eq!(names_in(&dst.path().join("folder")).len(), 20);
    assert_eq!(listed_names(&view), vec!["folder"]);
    assert_eq!(
        view.selected_entry().map(|entry| entry.path.clone()),
        Some(dst.path().join("folder"))
    );
}

/// Closing the pane while an operation runs neither crashes nor strands the
/// worker: the thread finishes the operation and exits.
#[test]
fn closing_the_pane_mid_operation_lets_the_worker_finish_and_exit() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    std::fs::write(src.path().join("doc.txt"), b"mine").expect("write");
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Copy,
        paths: vec![src.path().join("doc.txt")],
    });
    let (open_gate, gate) = std::sync::mpsc::channel();
    view.job_gate = Some(gate);
    view.start_paste().expect("paste starts");
    let worker = view
        .operation_task
        .take_worker_for_test()
        .expect("the paste started at once");
    drop(view);
    open_gate.send(()).expect("the worker waits on the gate");
    worker.join().expect("the worker exits cleanly");
    assert_eq!(std::fs::read(dst.path().join("doc.txt")).unwrap(), b"mine");
}

/// A cut whose rename fails with EXDEV (another volume) copies the item,
/// verifies the copy, then removes the source.
#[test]
fn exdev_cut_copies_verifies_then_removes() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    std::fs::write(src.path().join("doc.txt"), b"mine").expect("write doc");
    let folder = src.path().join("proj");
    std::fs::create_dir_all(folder.join("nested")).expect("mkdir");
    std::fs::write(folder.join("a.txt"), b"aaa").expect("write a");
    std::fs::write(folder.join("nested").join("b.txt"), b"bb").expect("write b");

    let mut job = FileJob::paste(
        FileOperation::Cut,
        vec![src.path().join("doc.txt"), folder.clone()],
        dst.path().to_path_buf(),
    );
    job.rename = exdev;
    let outcome = job.run(&mut |_| {});

    assert_eq!(outcome.failure, None);
    assert_eq!(
        outcome.created,
        vec![dst.path().join("doc.txt"), dst.path().join("proj")]
    );
    assert_eq!(std::fs::read(dst.path().join("doc.txt")).unwrap(), b"mine");
    assert_eq!(
        std::fs::read(dst.path().join("proj").join("nested").join("b.txt")).unwrap(),
        b"bb"
    );
    assert!(names_in(src.path()).is_empty(), "both sources removed");
}

/// An EXDEV cut of a nested folder keeps every folder's modification time,
/// as it keeps the files' (stint 1965 item 7).
#[test]
fn exdev_cut_keeps_every_folders_modification_time() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("proj");
    let folders = ["", "nested", "nested/deeper", "empty"];
    for rel in folders {
        std::fs::create_dir_all(folder.join(rel)).expect("mkdir");
    }
    std::fs::write(folder.join("nested/deeper/c.txt"), b"c").expect("write c");
    // Distinct old times, set deepest first so writing a child cannot move a
    // parent's time afterwards.
    let mut expected = Vec::new();
    for (i, rel) in folders.iter().enumerate().rev() {
        let when = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(1_000_000_000 + 86_400 * i as u64);
        std::fs::File::open(folder.join(rel))
            .and_then(|dir| dir.set_modified(when))
            .expect("set folder time");
        expected.push((*rel, when));
    }

    let mut job = FileJob::paste(FileOperation::Cut, vec![folder], dst.path().to_path_buf());
    job.rename = exdev;
    let outcome = job.run(&mut |_| {});

    assert_eq!(outcome.failure, None);
    for (rel, when) in expected {
        let moved = dst.path().join("proj").join(rel);
        let got = std::fs::metadata(&moved)
            .and_then(|m| m.modified())
            .expect("moved folder time");
        assert_eq!(got, when, "folder '{rel}' lost its modification time");
    }
}

/// The same EXDEV cut through the Explorer's own worker: the clipboard is
/// emptied and the moved item is listed and selected.
#[test]
fn exdev_cut_through_the_worker_moves_the_item() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    std::fs::write(src.path().join("doc.txt"), b"mine").expect("write doc");
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Cut,
        paths: vec![src.path().join("doc.txt")],
    });
    view.rename_for_jobs = exdev;
    let moved = view.paste_into_current_dir().expect("cut lands");
    assert_eq!(moved, vec![dst.path().join("doc.txt")]);
    assert!(!src.path().join("doc.txt").exists());
    assert!(view.operation_clipboard.is_none(), "nothing left to paste");
    assert_eq!(listed_names(&view), vec!["doc.txt"]);
}

/// A copy that fails verification is removed and the source stays where it
/// was, still on the clipboard for a retry.
#[test]
fn failed_verify_leaves_source() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("proj");
    std::fs::create_dir(&folder).expect("mkdir");
    std::fs::write(folder.join("a.txt"), b"aaa").expect("write a");

    let mut job = FileJob::paste(
        FileOperation::Cut,
        vec![folder.clone()],
        dst.path().to_path_buf(),
    );
    job.rename = exdev;
    job.verify = mismatch;
    let outcome = job.run(&mut |_| {});

    let failure = outcome.failure.expect("verify failed");
    assert!(failure.contains("did not match"), "{failure}");
    assert!(failure.contains("original is untouched"), "{failure}");
    assert!(outcome.created.is_empty());
    assert!(
        outcome.done_sources.is_empty(),
        "the source stays on the clipboard"
    );
    assert!(
        names_in(dst.path()).is_empty(),
        "the partial copy was removed"
    );
    assert_eq!(std::fs::read(folder.join("a.txt")).unwrap(), b"aaa");
}

/// The real verification catches a size change and a missing entry, and
/// accepts an identical tree.
#[test]
fn verify_copy_compares_sizes_and_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let make = |name: &str, files: &[(&str, &[u8])]| -> PathBuf {
        let root = dir.path().join(name);
        std::fs::create_dir(&root).expect("mkdir");
        for (file, body) in files {
            std::fs::write(root.join(file), body).expect("write");
        }
        root
    };
    let original = make("original", &[("a.txt", b"aaa"), ("b.txt", b"bb")]);
    let same = make("same", &[("a.txt", b"xyz"), ("b.txt", b"yy")]);
    let shorter = make("shorter", &[("a.txt", b"aa"), ("b.txt", b"bb")]);
    let missing = make("missing", &[("a.txt", b"aaa")]);

    FileJob::verify_copy(&original, &same).expect("same sizes and names verify");
    let size = FileJob::verify_copy(&original, &shorter).expect_err("size differs");
    assert!(size.contains("a.txt"), "{size}");
    let count = FileJob::verify_copy(&original, &missing).expect_err("entry missing");
    assert!(count.contains("2") && count.contains("1"), "{count}");
}

/// A cut whose verified copy cannot remove its source reports that both now
/// exist and drops the source from the clipboard so a retry cannot copy it
/// a second time.
#[cfg(unix)]
#[test]
fn exdev_cut_that_cannot_remove_the_source_says_both_exist() {
    use std::os::unix::fs::PermissionsExt;
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let locked = src.path().join("locked");
    std::fs::create_dir(&locked).expect("mkdir locked");
    std::fs::write(locked.join("doc.txt"), b"mine").expect("write");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");

    let mut job = FileJob::paste(
        FileOperation::Cut,
        vec![locked.join("doc.txt")],
        dst.path().to_path_buf(),
    );
    job.rename = exdev;
    let outcome = job.run(&mut |_| {});
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let failure = outcome.failure.expect("removal failed");
    assert!(
        failure.contains("could not remove the original"),
        "{failure}"
    );
    assert_eq!(outcome.created, vec![dst.path().join("doc.txt")]);
    assert_eq!(outcome.done_sources, vec![locked.join("doc.txt")]);
    assert_eq!(std::fs::read(dst.path().join("doc.txt")).unwrap(), b"mine");
    assert!(locked.join("doc.txt").exists());
}

/// Staging a new Copy or Cut while a cut runs keeps the new staging: the
/// finished cut only trims the clipboard it started from.
#[test]
fn a_cut_finishing_late_keeps_a_newer_staging() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    std::fs::write(src.path().join("doc.txt"), b"mine").expect("write");
    std::fs::write(src.path().join("other.txt"), b"other").expect("write");
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Cut,
        paths: vec![src.path().join("doc.txt")],
    });
    view.start_paste().expect("cut starts");
    view.stage_paths(FileOperation::Copy, vec![src.path().join("other.txt")]);
    view.settle();
    assert_eq!(
        view.staged_paths(),
        Some(vec![src.path().join("other.txt")]),
        "the newer staging survives"
    );
}

// ── Stint 1510: removal and creates go by identity, not by name ────────────

/// The path an open file has now, as macOS reports it (`F_GETPATH`).
fn path_of(file: &std::fs::File) -> PathBuf {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: the descriptor is open and `buffer` holds PATH_MAX bytes.
    let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) };
    assert_eq!(status, 0, "F_GETPATH: {}", std::io::Error::last_os_error());
    let end = buffer.iter().position(|&byte| byte == 0).expect("NUL");
    PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..end]))
}

/// The byte copy for the swap test. The first file it fills swaps the
/// folder being copied into for another folder holding a user's file, as a
/// rename by another app would; the next file fails, as a full disk would.
fn swap_folder_then_fail(
    input: &mut std::fs::File,
    output: &mut std::fs::File,
) -> std::io::Result<()> {
    let path = path_of(output);
    let folder = path.parent().expect("folder");
    let moved = folder.with_file_name("moved");
    if moved.exists() {
        return Err(std::io::Error::other("disk full"));
    }
    std::fs::rename(folder, &moved)?;
    std::fs::create_dir(folder)?;
    std::fs::write(folder.join("keep.txt"), b"theirs")?;
    std::io::copy(input, output).map(drop)
}

/// A folder copy whose new folder is swapped for another mid-copy writes
/// nothing into the swapped-in folder, and its cleanup removes only what the
/// copy made: the user's folder and file at that name survive.
#[test]
fn folder_swapped_mid_copy_gets_no_stray_file_and_survives_cleanup() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("proj");
    std::fs::create_dir(&folder).expect("mkdir");
    std::fs::write(folder.join("a.txt"), b"aaa").expect("write a");
    std::fs::write(folder.join("b.txt"), b"bbb").expect("write b");

    let mut job = FileJob::paste(
        FileOperation::Copy,
        vec![folder.clone()],
        dst.path().to_path_buf(),
    );
    job.bytes = super::copy::ByteCopy {
        clone: super::copy::no_clone,
        contents: swap_folder_then_fail,
    };
    let outcome = FileJob::work(job).expect("the job runs");

    let failure = outcome.failure.expect("the second file fails");
    assert!(failure.contains("disk full"), "{failure}");
    assert_eq!(names_in(dst.path()), vec!["moved", "proj"]);
    assert_eq!(
        names_in(&dst.path().join("proj")),
        vec!["keep.txt"],
        "no stray file in the swapped-in folder, and its file survives"
    );
    assert_eq!(
        std::fs::read(dst.path().join("proj").join("keep.txt")).unwrap(),
        b"theirs"
    );
    assert!(
        names_in(&dst.path().join("moved")).is_empty(),
        "what the copy made inside its own folder is removed: {failure}"
    );
    assert!(failure.contains("left in place"), "{failure}");
    assert_eq!(
        names_in(&folder),
        vec!["a.txt", "b.txt"],
        "source untouched"
    );
}

/// Verification that swaps the original for another folder before it is
/// removed, as a rename by another app would.
fn swap_source_then_pass(source: &Path, _: &Path) -> Result<(), String> {
    std::fs::rename(source, source.with_file_name("moved")).map_err(|e| e.to_string())?;
    std::fs::create_dir(source).map_err(|e| e.to_string())?;
    std::fs::write(source.join("keep.txt"), b"theirs").map_err(|e| e.to_string())
}

/// Verification that adds a file to the original after it was copied.
fn add_to_source_then_pass(source: &Path, _: &Path) -> Result<(), String> {
    std::fs::write(source.join("new.txt"), b"new").map_err(|e| e.to_string())
}

fn exdev_cut_of_proj(
    verify: fn(&Path, &Path) -> Result<(), String>,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    super::jobs::JobOutcome,
) {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let folder = src.path().join("proj");
    std::fs::create_dir(&folder).expect("mkdir");
    std::fs::write(folder.join("a.txt"), b"aaa").expect("write a");
    let mut job = FileJob::paste(FileOperation::Cut, vec![folder], dst.path().to_path_buf());
    job.rename = exdev;
    job.verify = verify;
    let outcome = FileJob::work(job).expect("the job runs");
    (src, dst, outcome)
}

/// A cross-volume cut never removes a source that is no longer the item it
/// copied: the folder now at the original's name is left as it is.
#[test]
fn exdev_cut_never_removes_a_source_swapped_after_the_copy() {
    let (src, dst, outcome) = exdev_cut_of_proj(swap_source_then_pass);
    let failure = outcome.failure.expect("the original is not removed");
    assert!(
        failure.contains("could not remove the original"),
        "{failure}"
    );
    assert!(failure.contains("left in place"), "{failure}");
    assert_eq!(names_in(&src.path().join("proj")), vec!["keep.txt"]);
    assert_eq!(names_in(&src.path().join("moved")), vec!["a.txt"]);
    assert_eq!(
        std::fs::read(dst.path().join("proj").join("a.txt")).unwrap(),
        b"aaa"
    );
}

/// A cross-volume cut removes only what it copied from the original: a file
/// that appeared in the folder after the copy is kept, with the folder.
#[test]
fn exdev_cut_removes_only_what_it_copied_from_the_source() {
    let (src, _dst, outcome) = exdev_cut_of_proj(add_to_source_then_pass);
    let failure = outcome.failure.expect("the folder is not empty");
    assert!(
        failure.contains("could not remove the original"),
        "{failure}"
    );
    assert!(failure.contains("not part of the copy"), "{failure}");
    assert_eq!(names_in(&src.path().join("proj")), vec!["new.txt"]);
}

/// The byte copy for the mode test: the new file must already carry the
/// source's exact permission bits when its bytes start, whatever the umask.
fn check_mode_then_copy(
    input: &mut std::fs::File,
    output: &mut std::fs::File,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let wanted = input.metadata()?.permissions().mode() & 0o7777;
    let mode = output.metadata()?.permissions().mode() & 0o7777;
    if mode != wanted {
        return Err(std::io::Error::other(format!(
            "created with mode {mode:o}; the source has {wanted:o}"
        )));
    }
    super::copy::copy_contents(input, output)
}

/// A pasted file has exactly the source's permission bits from the moment
/// it exists, so a private file is never readable by others while it copies,
/// and a read-only source still copies. A create that let the umask narrow
/// the mode fails here: 0o666 under the default umask 022, every source
/// under umask 077 (stint 1510).
#[test]
fn exclusive_copy_creates_the_file_with_the_source_mode() {
    use std::os::unix::fs::PermissionsExt;
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let sources = [
        ("secret.txt", 0o640),
        ("readonly.txt", 0o444),
        ("shared.txt", 0o666),
    ];
    for (name, mode) in sources {
        let path = src.path().join(name);
        std::fs::write(&path, name.as_bytes()).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Copy,
        paths: sources
            .iter()
            .map(|(name, _)| src.path().join(name))
            .collect(),
    });
    view.bytes_for_jobs = super::copy::ByteCopy {
        clone: super::copy::no_clone,
        contents: check_mode_then_copy,
    };
    view.paste_into_current_dir()
        .expect("copy with the mode checked at create");
    for (name, mode) in sources {
        let copy = dst.path().join(name);
        assert_eq!(std::fs::read(&copy).unwrap(), name.as_bytes());
        let got = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o7777;
        assert_eq!(got, mode, "{name}");
    }
}

/// Writes part of the file, then fails, as a full disk or an I/O error would.
fn half_then_fail(_: &mut std::fs::File, output: &mut std::fs::File) -> std::io::Result<()> {
    use std::io::Write;
    output.write_all(b"half")?;
    Err(std::io::Error::other("disk full"))
}

/// A single-file paste that fails after creating its target leaves no
/// truncated file and says what it removed. It runs the production chain end
/// to end: the Explorer's paste, the worker job, the copy and its cleanup
/// (stint 1510).
#[test]
fn single_file_copy_failing_mid_write_removes_its_partial_file() {
    let src = tempfile::tempdir().expect("src");
    let dst = tempfile::tempdir().expect("dst");
    let source = src.path().join("source.txt");
    std::fs::write(&source, b"the whole file").expect("write source");
    let mut view = FileBrowserView::new(dst.path().to_path_buf());
    view.operation_clipboard = Some(FileOperationClipboard {
        operation: FileOperation::Copy,
        paths: vec![source.clone()],
    });
    view.bytes_for_jobs = super::copy::ByteCopy {
        clone: super::copy::no_clone,
        contents: half_then_fail,
    };
    let err = view
        .paste_into_current_dir()
        .expect_err("the byte copy fails part way");
    assert!(
        view.last_operation_thread
            .is_some_and(|thread| thread != std::thread::current().id()),
        "the copy ran on the operation worker"
    );
    assert!(
        names_in(dst.path()).is_empty(),
        "no partial file is left behind"
    );
    assert!(err.contains("disk full"), "{err}");
    assert!(err.contains("Removed the partial copy"), "{err}");
    assert_eq!(std::fs::read(&source).unwrap(), b"the whole file");
}

/// Lets a low-descriptor test run: it lowers the process's open-file limit,
/// so it runs only alone, in a child process its parent test starts.
const LOW_FD_CHILD: &str = "PLEXI_TEST_LOW_FD_CHILD";

/// Run the ignored test `name` alone in a child process of this test binary.
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: reruns this test binary for one test, waited on with output()"
)]
fn run_low_fd_child(name: &str) {
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            name,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOW_FD_CHILD, "1")
        .output()
        .expect("run the child test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
}

/// How many descriptors this process has open.
fn open_descriptors() -> u64 {
    std::fs::read_dir("/dev/fd").expect("/dev/fd").count() as u64
}

/// Paste `proj` from `src` with the open-file limit `limit` for the length of
/// the job.
fn paste_with_descriptor_limit(src: &Path, limit: u64) -> (tempfile::TempDir, Option<String>) {
    let dst = tempfile::tempdir().expect("dst");
    let job = FileJob::paste(
        FileOperation::Copy,
        vec![src.join("proj")],
        dst.path().to_path_buf(),
    );
    let mut saved = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `saved` is a writable rlimit.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut saved) },
        0
    );
    let lowered = libc::rlimit {
        rlim_cur: limit,
        rlim_max: saved.rlim_max,
    };
    // SAFETY: both point at valid rlimits.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
    let outcome = FileJob::work(job).expect("the job runs");
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &saved) }, 0);
    (dst, outcome.failure)
}

/// A deep folder copy that runs out of descriptors part way removes
/// everything it made: no new folder is left untracked between its create
/// and the step that records it (stint 1510).
#[test]
fn deep_copy_out_of_descriptors_cleans_up_everything_it_made() {
    run_low_fd_child("file_browser::worker_tests::deep_copy_out_of_descriptors_child");
}

#[test]
#[ignore = "lowers the open-file limit; run by deep_copy_out_of_descriptors_cleans_up_everything_it_made"]
fn deep_copy_out_of_descriptors_child() {
    if std::env::var_os(LOW_FD_CHILD).is_none() {
        return;
    }
    let src = tempfile::tempdir().expect("src");
    let mut deepest = src.path().join("proj");
    for _ in 0..60 {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).expect("mkdir");
    std::fs::write(deepest.join("leaf.txt"), b"leaf").expect("write leaf");
    // Every limit from a handful of spare descriptors up, so the copy runs
    // out at each step of a folder's create in turn.
    let base = open_descriptors();
    for spare in 4..16 {
        let (dst, failure) = paste_with_descriptor_limit(src.path(), base + spare);
        let failure = failure.expect("the copy runs out of descriptors");
        assert!(
            names_in(dst.path()).is_empty(),
            "{spare} spare: the copy left part of itself: {failure}"
        );
    }
}

/// A deep folder copy holds at most one descriptor per level, as the copy
/// before stint 1510 did, so a deep tree copies within a GUI app's default
/// open-file limit (stint 1510).
#[test]
fn deep_copy_holds_one_descriptor_per_level() {
    run_low_fd_child("file_browser::worker_tests::deep_copy_holds_one_descriptor_per_level_child");
}

#[test]
#[ignore = "lowers the open-file limit; run by deep_copy_holds_one_descriptor_per_level"]
fn deep_copy_holds_one_descriptor_per_level_child() {
    if std::env::var_os(LOW_FD_CHILD).is_none() {
        return;
    }
    const DEPTH: u64 = 60;
    let src = tempfile::tempdir().expect("src");
    let mut deepest = src.path().join("proj");
    for _ in 0..DEPTH {
        deepest.push("d");
    }
    std::fs::create_dir_all(&deepest).expect("mkdir");
    std::fs::write(deepest.join("leaf.txt"), b"leaf").expect("write leaf");
    let (dst, failure) = paste_with_descriptor_limit(src.path(), open_descriptors() + DEPTH + 12);
    assert_eq!(failure, None);
    let mut copied = dst.path().join("proj");
    for _ in 0..DEPTH {
        copied.push("d");
    }
    assert_eq!(std::fs::read(copied.join("leaf.txt")).unwrap(), b"leaf");
}

/// One entry of a tree, as the comparison below sees it.
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Folder,
    File(Vec<u8>),
    Link(PathBuf),
}

/// Every entry under `root` by its path beneath it, links read as links.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Node> {
    fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Node>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            let rel = path.strip_prefix(root).expect("beneath").to_path_buf();
            let kind = std::fs::symlink_metadata(&path).expect("lstat").file_type();
            if kind.is_symlink() {
                out.insert(rel, Node::Link(std::fs::read_link(&path).expect("link")));
            } else if kind.is_dir() {
                out.insert(rel, Node::Folder);
                walk(root, &path, out);
            } else {
                out.insert(rel, Node::File(std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Build `shape` under `root`: "x/" is a folder, "x->t" a link to `t`,
/// anything else a file holding its own path.
fn build(root: &Path, shape: &[&str]) {
    std::fs::create_dir_all(root).expect("mkdir root");
    for spec in shape {
        if let Some(folder) = spec.strip_suffix('/') {
            std::fs::create_dir_all(root.join(folder)).expect("mkdir");
        } else if let Some((link, target)) = spec.split_once("->") {
            let link = root.join(link);
            std::fs::create_dir_all(link.parent().expect("parent")).expect("mkdir");
            std::os::unix::fs::symlink(target, link).expect("symlink");
        } else {
            let file = root.join(spec);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            std::fs::write(file, spec.as_bytes()).expect("write");
        }
    }
}

/// Copy, then cut across volumes (EXDEV), the folder `X` built from `shape`;
/// each lands as an entry-by-entry match of the source.
fn assert_copies_and_moves(shape: &[&str]) {
    for operation in [FileOperation::Copy, FileOperation::Cut] {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        let folder = src.path().join("X");
        build(&folder, shape);
        let before = tree(&folder);
        let mut job = FileJob::paste(operation, vec![folder.clone()], dst.path().to_path_buf());
        job.rename = exdev;
        let outcome = FileJob::work(job).expect("the job runs");
        assert_eq!(outcome.failure, None, "{operation:?} {shape:?}");
        assert_eq!(
            tree(&dst.path().join("X")),
            before,
            "{operation:?} {shape:?}"
        );
        match operation {
            FileOperation::Copy => assert_eq!(tree(&folder), before, "source untouched"),
            FileOperation::Cut => assert!(!folder.exists(), "{shape:?}: the original stays"),
        }
    }
}

/// A folder holding a deep subfolder and then a sibling folder copies: the
/// tester's X/a/{b1/c, b2} (stint 1510).
#[test]
fn folder_with_a_sibling_after_a_deep_subfolder_copies() {
    assert_copies_and_moves(&["a/b1/c/", "a/b2/"]);
}

/// Varied tree shapes, up to six deep, with files, empty folders, links and
/// siblings after deep subfolders, copy and move entry by entry (stint 1510).
#[test]
fn varied_tree_shapes_copy_and_move_entry_by_entry() {
    let shapes: &[&[&str]] = &[
        &[
            "a/b1/c/d/e/f.txt",
            "a/b1/x.txt",
            "a/b2/y.txt",
            "a/z.txt",
            "top.txt",
        ],
        &["e1/", "e2/e3/", "a/b/c/d/e/f/"],
        &[
            "top.txt",
            "a/up->../top.txt",
            "a/b/dangling->nowhere",
            "a/b/c/",
            "a/sib/",
            "self->.",
        ],
        &[
            "a/b/c/d/e/f/g.txt",
            "a/b/c/d/e2/",
            "a/b/c/d2/h.txt",
            "a/b/c2/",
            "a/b2/i.txt",
            "a2/",
        ],
    ];
    for shape in shapes {
        assert_copies_and_moves(shape);
    }
    // Seeded random shapes: the same trees on every run.
    let mut seed: u64 = 0x1510;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % bound
    };
    for _ in 0..24 {
        let mut specs = Vec::new();
        for index in 0..(4 + next(16)) {
            let depth = next(6);
            let mut path = String::new();
            for _ in 0..depth {
                path.push_str(["a/", "b/", "c/"][next(3) as usize]);
            }
            specs.push(match next(4) {
                0 => format!("{path}f{index}/"),
                1 => format!("{path}l{index}->t{}", next(3)),
                _ => format!("{path}f{index}.txt"),
            });
        }
        let shape: Vec<&str> = specs.iter().map(String::as_str).collect();
        assert_copies_and_moves(&shape);
    }
}

/// "café.txt" precomposed (NFC), as most apps write it.
const CAFE_NFC: &str = "caf\u{e9}.txt";
/// The same name decomposed (NFD), as exFAT and FAT32 return it (measured,
/// stint 1510).
const CAFE_NFD: &str = "cafe\u{301}.txt";

/// A copy whose volume hands a name back in another Unicode normalization
/// form verifies: the names are the same name. A genuinely different name
/// still fails (stint 1510).
#[test]
fn verify_copy_matches_names_that_differ_only_by_unicode_normalization() {
    let dir = tempfile::tempdir().expect("tempdir");
    let make = |folder: &str, name: &str| -> PathBuf {
        let root = dir.path().join(folder);
        std::fs::create_dir(&root).expect("mkdir");
        std::fs::write(root.join(name), b"x").expect("write");
        root
    };
    let original = make("original", CAFE_NFC);
    let decomposed = make("decomposed", CAFE_NFD);
    let different = make("different", "cafe.txt");
    FileJob::verify_copy(&original, &decomposed).expect("the same name in another form");
    let err = FileJob::verify_copy(&original, &different).expect_err("a different name");
    assert!(err.contains("different names"), "{err}");
}

/// Two source names that differ only by normalization are never paired with
/// one copy: a copy holding one of them fails, naming both (stint 1510).
#[test]
fn verify_copy_never_merges_two_source_names_that_differ_only_by_normalization() {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    let wanted: BTreeSet<OsString> = [CAFE_NFC, CAFE_NFD]
        .into_iter()
        .map(OsString::from)
        .collect();
    let found: BTreeSet<OsString> = [CAFE_NFD].into_iter().map(OsString::from).collect();
    let err = FileJob::pair_names(Path::new("/x"), &wanted, &found).expect_err("collapsed");
    assert!(err.contains("Unicode normalization"), "{err}");
    let both: BTreeSet<OsString> = wanted.clone();
    let pairs = FileJob::pair_names(Path::new("/x"), &wanted, &both).expect("kept apart");
    assert!(
        pairs.iter().all(|(source, copy)| source == copy),
        "{pairs:?}"
    );
}

/// An exFAT disk image attached in a temp folder, detached on drop.
struct ExfatImage {
    _dir: tempfile::TempDir,
    mount: PathBuf,
}

impl ExfatImage {
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: hdiutil makes and attaches a disposable disk image"
    )]
    fn attach() -> Self {
        let dir = tempfile::tempdir().expect("image dir");
        let (image, mount) = (dir.path().join("p.dmg"), dir.path().join("mnt"));
        for args in [
            vec![
                "create", "-size", "16m", "-fs", "ExFAT", "-volname", "P1510", "-quiet",
            ],
            vec!["attach", "-nobrowse", "-quiet", "-mountpoint"],
        ] {
            let mut command = std::process::Command::new("hdiutil");
            command.args(&args);
            match args[0] {
                "create" => command.arg("-o").arg(&image),
                _ => command.arg(&mount).arg(&image),
            };
            assert!(
                command.status().expect("hdiutil").success(),
                "hdiutil {args:?}"
            );
        }
        Self { _dir: dir, mount }
    }
}

impl Drop for ExfatImage {
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: detaches the disposable disk image"
    )]
    fn drop(&mut self) {
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.mount)
            .status();
    }
}

/// A real cut from APFS onto exFAT of precomposed accented names, which the
/// volume hands back decomposed, verifies and moves (stint 1510).
#[test]
#[ignore = "disk-image: attaches an exFAT image with hdiutil"]
fn disk_image_exfat_cut_moves_accented_names() {
    let image = ExfatImage::attach();
    let src = tempfile::tempdir().expect("src");
    build(
        &src.path().join("X"),
        &[
            CAFE_NFC,
            "dossier \u{e9}t\u{e9}/\u{fc}n\u{ef}c\u{f8}d\u{e9}.txt",
        ],
    );
    let before = tree(&src.path().join("X"));
    let job = FileJob::paste(
        FileOperation::Cut,
        vec![src.path().join("X")],
        image.mount.clone(),
    );
    let outcome = FileJob::work(job).expect("the job runs");
    assert_eq!(outcome.failure, None);
    assert!(!src.path().join("X").exists(), "the original moved");
    assert_eq!(tree(&image.mount.join("X")).len(), before.len());
    assert_eq!(
        std::fs::read(image.mount.join("X").join(CAFE_NFD)).unwrap(),
        CAFE_NFC.as_bytes()
    );
}

/// Give the link at `path` itself (not its target) the times `when`.
fn set_link_times(path: &Path, when: std::time::SystemTime) {
    use std::os::unix::ffi::OsStrExt;
    let since = when
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970");
    let time = libc::timespec {
        tv_sec: since.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(since.subsec_nanos()),
    };
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
    // SAFETY: `path` is NUL-terminated and `times` holds two timespecs.
    let status = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            [time, time].as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
}

/// A copied, duplicated or moved symlink keeps the link's own modification
/// time, as files and folders keep theirs (stint 1510).
#[test]
fn copied_symlink_keeps_its_own_modification_time() {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let link_time = |path: &Path| {
        std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .expect("link time")
    };
    for operation in [FileOperation::Copy, FileOperation::Cut] {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        build(&src.path().join("X"), &["target.txt", "link->target.txt"]);
        let top = src.path().join("top");
        std::os::unix::fs::symlink("X/target.txt", &top).expect("top link");
        for link in [src.path().join("X").join("link"), top.clone()] {
            set_link_times(&link, when);
        }
        let mut job = FileJob::paste(
            operation,
            vec![src.path().join("X"), top],
            dst.path().to_path_buf(),
        );
        job.rename = exdev;
        let outcome = FileJob::work(job).expect("the job runs");
        assert_eq!(outcome.failure, None, "{operation:?}");
        for link in [dst.path().join("X").join("link"), dst.path().join("top")] {
            assert_eq!(link_time(&link), when, "{operation:?} {}", link.display());
        }
    }
    let dir = tempfile::tempdir().expect("dir");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink("nowhere", &link).expect("link");
    set_link_times(&link, when);
    let mut view = FileBrowserView::new(dir.path().to_path_buf());
    let copies = view.duplicate_paths(vec![link]).expect("duplicate");
    assert_eq!(link_time(&copies[0]), when, "duplicate");
}
