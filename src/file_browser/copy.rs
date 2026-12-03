//! The Explorer's copy chain, handle-relative (stint 1510). Every create and
//! every removal goes through an open folder descriptor (`openat`,
//! `mkdirat`, `symlinkat`, `fclonefileat`, `unlinkat`), never through a path
//! resolved again later, and no step follows a symlink (`O_NOFOLLOW`,
//! `AT_SYMLINK_NOFOLLOW`). A copy records the identity (device and inode) of
//! everything it read and made, so removing a partial copy, or the original
//! of a verified cross-volume move, removes exactly those items: whatever
//! took one of their names since is left in place.
//!
//! Every create is exclusive (stint 1496): a folder with `mkdirat`, a link
//! with `symlinkat`, a file with `O_CREAT | O_EXCL` or `fclonefileat`. None
//! replaces, truncates or follows anything already at the name; a name taken
//! in the meantime fails with `AlreadyExists`.

use super::{CopyError, PasteStepError};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn c_string(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))
}

/// `Ok` for a non-negative status, else the OS error the call set.
fn check(status: libc::c_int) -> io::Result<libc::c_int> {
    if status < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(status)
    }
}

/// What a folder entry is, read without following a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Folder,
    File,
    Link,
    Other,
}

/// Which item an entry is: its device and inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    fn of_stat(stat: &libc::stat) -> (Self, Kind) {
        let kind = match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => Kind::Folder,
            libc::S_IFREG => Kind::File,
            libc::S_IFLNK => Kind::Link,
            _ => Kind::Other,
        };
        // As `MetadataExt::dev` widens it.
        let dev = stat.st_dev as u64;
        (
            Self {
                dev,
                ino: stat.st_ino,
            },
            kind,
        )
    }

    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

/// An open folder: the anchor for every create and removal inside it.
#[derive(Debug)]
pub(super) struct Dir(OwnedFd);

impl Dir {
    /// Open the folder at `path`. Only the folders a job starts from are
    /// opened by path; everything inside them is reached from a handle.
    fn open(path: &Path) -> io::Result<Self> {
        let path = c_string(path.as_os_str())?;
        // SAFETY: `path` is a valid NUL-terminated string for the call.
        let fd = check(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: `open` returned a new descriptor nothing else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// `openat` relative to this folder, never following a link at `name`:
    /// `O_NOFOLLOW` unless the caller passes `O_NOFOLLOW_ANY`, which already
    /// refuses a link anywhere in the path, the last part included. macOS
    /// refuses the two together with `EINVAL` (measured, stint 1510).
    fn open_at(&self, name: &OsStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
        let no_follow = if flags & libc::O_NOFOLLOW_ANY != 0 {
            0
        } else {
            libc::O_NOFOLLOW
        };
        let name = c_string(name)?;
        // SAFETY: the descriptor is open and `name` is NUL-terminated.
        let fd = check(unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                flags | no_follow | libc::O_CLOEXEC,
                libc::c_uint::from(mode),
            )
        })?;
        // SAFETY: `openat` returned a new descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The folder at the relative `path` beneath this one, refusing a link
    /// anywhere along it.
    fn open_beneath(&self, path: &Path) -> io::Result<Self> {
        self.open_at(
            path.as_os_str(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY,
            0,
        )
        .map(Self)
    }

    fn open_dir(&self, name: &OsStr) -> io::Result<Self> {
        self.open_at(name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map(Self)
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        self.open_at(name, libc::O_RDONLY, 0).map(File::from)
    }

    /// A new file at `name` with `mode` (before the umask). Fails with
    /// `AlreadyExists` if anything, a link included, holds the name.
    fn create_file(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<File> {
        self.open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode)
            .map(File::from)
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        let name = c_string(name)?;
        // SAFETY: the descriptor is open and `name` is NUL-terminated.
        check(unsafe { libc::mkdirat(self.0.as_raw_fd(), name.as_ptr(), 0o777) }).map(drop)
    }

    fn symlink(&self, link: &Path, name: &OsStr) -> io::Result<()> {
        let (link, name) = (c_string(link.as_os_str())?, c_string(name)?);
        // SAFETY: the descriptor is open and both strings are NUL-terminated.
        check(unsafe { libc::symlinkat(link.as_ptr(), self.0.as_raw_fd(), name.as_ptr()) })
            .map(drop)
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let name = c_string(name)?;
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        loop {
            // SAFETY: the descriptor is open, `name` is NUL-terminated and
            // `buffer` is writable for its whole length.
            let read = unsafe {
                libc::readlinkat(
                    self.0.as_raw_fd(),
                    name.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            let Ok(read) = usize::try_from(read) else {
                return Err(io::Error::last_os_error());
            };
            if read < buffer.len() {
                buffer.truncate(read);
                return Ok(PathBuf::from(OsString::from_vec(buffer)));
            }
            buffer.resize(buffer.len() * 2, 0);
        }
    }

    /// What holds `name` now, without following a link.
    fn stat(&self, name: &OsStr) -> io::Result<(Identity, Kind)> {
        self.lstat(name).map(|stat| Identity::of_stat(&stat))
    }

    /// The status of `name`, without following a link.
    fn lstat(&self, name: &OsStr) -> io::Result<libc::stat> {
        let name = c_string(name)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the descriptor is open, `name` is NUL-terminated and `stat`
        // is writable.
        check(unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        // SAFETY: `fstatat` succeeded, so it filled `stat`.
        Ok(unsafe { stat.assume_init() })
    }

    /// Give `name` itself the access and modification times of `like`,
    /// never following a link at `name`.
    fn set_own_times(&self, name: &OsStr, like: &libc::stat) -> io::Result<()> {
        let name = c_string(name)?;
        let times = [
            libc::timespec {
                tv_sec: like.st_atime,
                tv_nsec: like.st_atime_nsec,
            },
            libc::timespec {
                tv_sec: like.st_mtime,
                tv_nsec: like.st_mtime_nsec,
            },
        ];
        // SAFETY: the descriptor is open, `name` is NUL-terminated and
        // `times` holds the two timespecs `utimensat` reads.
        check(unsafe {
            libc::utimensat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
        .map(drop)
    }

    fn metadata(&self) -> io::Result<fs::Metadata> {
        File::from(self.0.try_clone()?).metadata()
    }

    /// This folder's identity, read from its own descriptor: no new
    /// descriptor is needed, so it cannot fail for want of one.
    fn identity(&self) -> io::Result<Identity> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the descriptor is open and `stat` is writable.
        check(unsafe { libc::fstat(self.0.as_raw_fd(), stat.as_mut_ptr()) })?;
        // SAFETY: `fstat` succeeded, so it filled `stat`.
        Ok(Identity::of_stat(&unsafe { stat.assume_init() }).0)
    }

    /// The names this folder holds, `.` and `..` left out.
    fn names(&self) -> io::Result<Vec<OsString>> {
        // `fdopendir` owns the descriptor it is given, so it gets a copy.
        let raw = self.0.try_clone()?.into_raw_fd();
        // SAFETY: `raw` is an open folder descriptor nothing else owns.
        let stream = unsafe { libc::fdopendir(raw) };
        if stream.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `raw` is still ours to close.
            unsafe { libc::close(raw) };
            return Err(err);
        }
        // The copy shares the read offset; start from the first entry.
        // SAFETY: `stream` is the open stream `fdopendir` returned.
        unsafe { libc::rewinddir(stream) };
        let mut names = Vec::new();
        let result = loop {
            // SAFETY: `__error` returns this thread's errno; `readdir`
            // reports the end and a failure alike with null, told apart by
            // errno.
            unsafe { *libc::__error() = 0 };
            // SAFETY: `stream` is open.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let err = io::Error::last_os_error();
                break match err.raw_os_error() {
                    Some(0) => Ok(std::mem::take(&mut names)),
                    _ => Err(err),
                };
            }
            // SAFETY: a non-null entry holds a NUL-terminated name, valid
            // until the next `readdir` on the stream.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        };
        // SAFETY: `stream` is open; closing it closes `raw`.
        unsafe { libc::closedir(stream) };
        result
    }

    fn unlink(&self, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
        let name = c_string(name)?;
        // SAFETY: the descriptor is open and `name` is NUL-terminated.
        check(unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
    }
}

/// How a regular file's bytes reach its new copy. Tests substitute these to
/// fail a copy part way through the production chain.
#[derive(Clone, Copy)]
pub(super) struct ByteCopy {
    /// Make `name` in the folder an APFS clone of the file: `AlreadyExists`
    /// if anything holds the name; any other error falls back to `contents`.
    pub(super) clone: fn(&File, &Dir, &OsStr) -> io::Result<()>,
    /// The data and metadata, into a new, empty file.
    pub(super) contents: fn(&mut File, &mut File) -> io::Result<()>,
}

impl ByteCopy {
    pub(super) const PRODUCTION: Self = Self {
        clone: clone_file,
        contents: copy_contents,
    };
}

/// A clone that is never available, so tests reach the byte copy.
#[cfg(test)]
pub(super) fn no_clone(_: &File, _: &Dir, _: &OsStr) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

/// An APFS clone of `input` at `name` in `dir`, as `fs::copy` makes one.
fn clone_file(input: &File, dir: &Dir, name: &OsStr) -> io::Result<()> {
    let name = c_string(name)?;
    // SAFETY: both descriptors are open for the call and `name` is
    // NUL-terminated; flags 0 asks for a plain clone.
    check(unsafe { libc::fclonefileat(input.as_raw_fd(), dir.0.as_raw_fd(), name.as_ptr(), 0) })
        .map(drop)
}

/// Data and metadata, as `fs::copy` copies them, between open files.
pub(super) fn copy_contents(input: &mut File, output: &mut File) -> io::Result<()> {
    // SAFETY: both descriptors are open for the duration of the call and
    // owned by `input` and `output`; a null state asks fcopyfile for none.
    let status = unsafe {
        libc::fcopyfile(
            input.as_raw_fd(),
            output.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_DATA | libc::COPYFILE_METADATA,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// One item a copy read or made, with the identity it had then.
#[derive(Debug)]
struct Entry {
    name: OsString,
    identity: Identity,
    /// What a folder held, as far as the copy got; `None` for anything else.
    children: Option<Vec<Entry>>,
}

impl Entry {
    fn new(name: &OsStr, identity: Identity, folder: bool) -> Self {
        Self {
            name: name.to_os_string(),
            identity,
            children: folder.then(Vec::new),
        }
    }
}

/// The top of one side of a copy: the folder it sits in, what it is, and
/// for a folder its own open handle, which still reaches it if it is
/// renamed or swapped away.
#[derive(Debug)]
struct Item {
    path: PathBuf,
    parent: Dir,
    entry: Entry,
    own: Option<Dir>,
}

impl Item {
    /// Whether `path`'s name still holds this item.
    fn still_here(&self) -> Result<(), String> {
        still_holds(&self.parent, &self.entry, &self.path)
    }

    /// Remove what this item recorded: its contents through its own handle,
    /// then the item itself while its name still holds it.
    fn remove(&self) -> Result<(), String> {
        if let (Some(own), Some(children)) = (&self.own, &self.entry.children) {
            remove_children(own, children, &self.path)?;
        }
        remove_named(&self.parent, &self.entry, &self.path)
    }
}

/// A finished copy: what it read and what it made, by identity.
#[derive(Debug)]
pub(super) struct Copied {
    source: Item,
    target: Item,
}

impl Copied {
    /// Remove the copy, and only what this copy made (a copy that failed
    /// verification).
    pub(super) fn remove_copy(&self) -> Result<(), String> {
        self.target.remove()
    }

    /// Remove the original of a verified move: nothing unless its name
    /// still holds the item copied, and within it only what was copied.
    pub(super) fn remove_original(&self) -> Result<(), String> {
        self.source.still_here()?;
        self.source.remove()
    }
}

/// Whether `entry`'s name in `dir` still holds the item recorded.
fn still_holds(dir: &Dir, entry: &Entry, path: &Path) -> Result<(), String> {
    match dir.stat(&entry.name) {
        Ok((identity, _)) if identity == entry.identity => Ok(()),
        Ok(_) => Err(format!(
            "'{}' is no longer the item the copy recorded, so it was left in place",
            path.display()
        )),
        Err(err) => Err(format!("cannot read '{}': {err}", path.display())),
    }
}

/// Remove each of `children` from `folder`, going on past one that cannot
/// be removed; the first failure is returned.
fn remove_children(folder: &Dir, children: &[Entry], path: &Path) -> Result<(), String> {
    let mut first_failure = None;
    for child in children {
        if let Err(why) = remove_entry(folder, child, &path.join(&child.name)) {
            first_failure.get_or_insert(why);
        }
    }
    first_failure.map_or(Ok(()), Err)
}

/// Remove `entry` from `dir`, deepest first, each item only while its name
/// still holds what was recorded.
fn remove_entry(dir: &Dir, entry: &Entry, path: &Path) -> Result<(), String> {
    if let Some(children) = &entry.children {
        still_holds(dir, entry, path)?;
        let folder = dir
            .open_dir(&entry.name)
            .map_err(|err| format!("cannot open folder '{}': {err}", path.display()))?;
        if folder.identity().ok() != Some(entry.identity) {
            return Err(format!(
                "'{}' is no longer the item the copy recorded, so it was left in place",
                path.display()
            ));
        }
        remove_children(&folder, children, path)?;
    }
    remove_named(dir, entry, path)
}

/// Unlink `entry`'s name from `dir` once it is checked to still hold the
/// item recorded. A folder is removed only if empty.
fn remove_named(dir: &Dir, entry: &Entry, path: &Path) -> Result<(), String> {
    still_holds(dir, entry, path)?;
    let flags = if entry.children.is_some() {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    dir.unlink(&entry.name, flags).map_err(|err| {
        if err.raw_os_error() == Some(libc::ENOTEMPTY) {
            format!(
                "folder '{}' holds items that were not part of the copy, so it was left in place",
                path.display()
            )
        } else {
            format!("cannot remove '{}': {err}", path.display())
        }
    })
}

/// The open folder `path` sits in, and its name there.
fn open_parent(path: &Path) -> Result<(Dir, &OsStr), PasteStepError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(PasteStepError::Failed(format!(
            "'{}' has no folder to copy in",
            path.display()
        )));
    };
    Dir::open(parent).map(|dir| (dir, name)).map_err(|err| {
        PasteStepError::Failed(format!(
            "Unable to open folder '{}': {err}",
            parent.display()
        ))
    })
}

/// The open handles of a folder copy's top, kept for cleanup and removal.
#[derive(Default)]
struct Roots {
    source: Option<Dir>,
    target: Option<Dir>,
}

/// Copy `source` to `target`, a name nothing held when the paste chose it.
/// If the copy fails after making `target`, remove what this copy made, and
/// only that, and say so (stints 1468 and 1510).
pub(super) fn copy_to_new_path(
    bytes: ByteCopy,
    source: &Path,
    target: &Path,
) -> Result<Copied, PasteStepError> {
    let (from, name) = open_parent(source)?;
    let (to, new_name) = open_parent(target)?;
    let (mut read, mut made, mut roots) = (Vec::new(), Vec::new(), Roots::default());
    let result = copy_item(
        bytes,
        Side {
            dir: &from,
            name,
            path: source,
        },
        Side {
            dir: &to,
            name: new_name,
            path: target,
        },
        &mut read,
        &mut made,
        &mut roots,
    );
    let Err(error) = result else {
        return match (read.pop(), made.pop()) {
            (Some(read), Some(made)) => Ok(Copied {
                source: Item {
                    path: source.to_path_buf(),
                    parent: from,
                    entry: read,
                    own: roots.source,
                },
                target: Item {
                    path: target.to_path_buf(),
                    parent: to,
                    entry: made,
                    own: roots.target,
                },
            }),
            _ => Err(PasteStepError::Failed(format!(
                "Copying '{}' to '{}' recorded nothing it made",
                source.display(),
                target.display()
            ))),
        };
    };
    let Some(entry) = made.pop() else {
        if error.kind == io::ErrorKind::AlreadyExists {
            return Err(PasteStepError::NameTaken);
        }
        return Err(PasteStepError::Failed(error.message));
    };
    let partial = Item {
        path: target.to_path_buf(),
        parent: to,
        entry,
        own: roots.target,
    };
    let err = error.message;
    let message = match partial.remove() {
        Ok(()) => {
            log::info!(
                "file_browser: removed partial copy '{}' after a failed paste",
                target.display()
            );
            format!("{err}. Removed the partial copy '{}'.", target.display())
        }
        Err(why) => {
            log::error!(
                "file_browser: could not fully remove partial copy '{}': {why}",
                target.display()
            );
            format!(
                "{err}. The partial copy '{}' could not be fully removed: {why}",
                target.display()
            )
        }
    };
    Err(PasteStepError::Failed(message))
}

/// One end of a copy step: a name in an open folder, and the path it stands
/// for in messages.
#[derive(Clone, Copy)]
struct Side<'a> {
    dir: &'a Dir,
    name: &'a OsStr,
    path: &'a Path,
}

/// Copy `from` to `to`. What it reads is pushed onto `read` and what it makes
/// onto `made` the moment it exists, so a failure part way still knows
/// exactly what to remove. A symlink is copied as a link, never followed, so
/// a link back to an ancestor cannot make the copy recurse.
fn copy_item(
    bytes: ByteCopy,
    from: Side,
    to: Side,
    read: &mut Vec<Entry>,
    made: &mut Vec<Entry>,
    roots: &mut Roots,
) -> Result<(), CopyError> {
    let read_error = |err| CopyError::new(format!("Unable to read '{}'", from.path.display()), err);
    let status = from.dir.lstat(from.name).map_err(read_error)?;
    let (identity, kind) = Identity::of_stat(&status);
    match kind {
        Kind::Link => {
            let link_error = |err| {
                CopyError::new(
                    format!(
                        "Unable to copy link '{}' to '{}'",
                        from.path.display(),
                        to.path.display()
                    ),
                    err,
                )
            };
            let link = from.dir.read_link(from.name).map_err(link_error)?;
            to.dir.symlink(&link, to.name).map_err(link_error)?;
            read.push(Entry::new(from.name, identity, false));
            let (made_identity, _) = to.dir.stat(to.name).map_err(link_error)?;
            made.push(Entry::new(to.name, made_identity, false));
            // The link's own times, as files and folders keep theirs.
            to.dir.set_own_times(to.name, &status).map_err(link_error)
        }
        // Only the copy's top folder comes here; the folders inside it are
        // copied by `copy_folder`, which lets go of their handles.
        Kind::Folder => {
            let source = from.dir.open_dir(from.name).map_err(read_error)?;
            let read_children =
                push_folder(read, from.name, source.identity().map_err(read_error)?);
            let top = &*roots.source.insert(source);
            let target = &*roots.target.insert(make_folder(to, made)?);
            let made_children = last_children(made);
            let source = SourceFolder {
                top,
                beneath: PathBuf::new(),
                identity,
                handle: None,
            };
            copy_folder(
                bytes,
                source,
                from.path,
                target,
                to.path,
                read_children,
                made_children,
            )
        }
        Kind::File | Kind::Other => copy_file(bytes, from, to, kind, read, made),
    }
}

/// A folder being copied from. Its handle is let go while one of its
/// subfolders copies, so a copy holds one descriptor per level, on the
/// target side. It is opened again from the copy's top folder by a path in
/// which no link is followed (`O_NOFOLLOW_ANY`), and refused unless it is
/// still the folder that was copied from.
struct SourceFolder<'a> {
    top: &'a Dir,
    /// This folder's path beneath `top`; empty for `top` itself.
    beneath: PathBuf,
    identity: Identity,
    handle: Option<Dir>,
}

impl SourceFolder<'_> {
    fn dir(&mut self) -> io::Result<&Dir> {
        if self.beneath.as_os_str().is_empty() {
            return Ok(self.top);
        }
        if self.handle.is_none() {
            let dir = self.top.open_beneath(&self.beneath)?;
            if dir.identity()? != self.identity {
                return Err(io::Error::other(
                    "the folder was replaced while it was being copied",
                ));
            }
            self.handle = Some(dir);
        }
        self.handle
            .as_ref()
            .ok_or_else(|| io::Error::other("the folder could not be opened again"))
    }
}

/// Make the new folder `to` and open it. It is recorded in `made` before
/// anything that can fail for want of a descriptor (`fstatat` takes none),
/// so cleanup always knows it.
fn make_folder(to: Side, made: &mut Vec<Entry>) -> Result<Dir, CopyError> {
    let create_error = |err| {
        CopyError::new(
            format!("Unable to create copied folder '{}'", to.path.display()),
            err,
        )
    };
    to.dir.create_dir(to.name).map_err(create_error)?;
    let (identity, _) = to.dir.stat(to.name).map_err(create_error)?;
    made.push(Entry::new(to.name, identity, true));
    let target = to.dir.open_dir(to.name).map_err(create_error)?;
    if target.identity().map_err(create_error)? != identity {
        return Err(create_error(io::Error::other(
            "the new folder was replaced before it could be opened",
        )));
    }
    Ok(target)
}

/// Copy what the folder `source` holds into the new folder `target`, then
/// give `target` the source's times.
fn copy_folder(
    bytes: ByteCopy,
    mut source: SourceFolder,
    from: &Path,
    target: &Dir,
    to: &Path,
    read: &mut Vec<Entry>,
    made: &mut Vec<Entry>,
) -> Result<(), CopyError> {
    let read_error =
        |err| CopyError::new(format!("Unable to read folder '{}'", from.display()), err);
    let metadata = source
        .dir()
        .and_then(|dir| dir.metadata())
        .map_err(read_error)?;
    let names = source
        .dir()
        .and_then(|dir| dir.names())
        .map_err(read_error)?;
    for name in names {
        let (from, to) = (from.join(&name), to.join(&name));
        let child_error = |err| CopyError::new(format!("Unable to read '{}'", from.display()), err);
        let dir = source.dir().map_err(read_error)?;
        let (identity, kind) = dir.stat(&name).map_err(child_error)?;
        if kind != Kind::Folder {
            copy_item(
                bytes,
                Side {
                    dir,
                    name: &name,
                    path: &from,
                },
                Side {
                    dir: target,
                    name: &name,
                    path: &to,
                },
                read,
                made,
                &mut Roots::default(),
            )?;
            continue;
        }
        let opened = dir.open_dir(&name).map_err(child_error)?;
        if opened.identity().map_err(child_error)? != identity {
            return Err(child_error(io::Error::other(
                "the folder was replaced while it was being copied",
            )));
        }
        let read_children = push_folder(read, &name, identity);
        // Let go of this folder while the subfolder copies.
        source.handle = None;
        let child_target = make_folder(
            Side {
                dir: target,
                name: &name,
                path: &to,
            },
            made,
        )?;
        let child = SourceFolder {
            top: source.top,
            beneath: source.beneath.join(&name),
            identity,
            handle: Some(opened),
        };
        copy_folder(
            bytes,
            child,
            &from,
            &child_target,
            &to,
            read_children,
            last_children(made),
        )?;
    }
    // Last, once its entries are written: each one moves the folder's time.
    // Files keep theirs through clone or fcopyfile.
    copy_folder_times(&metadata, target).map_err(|err| {
        CopyError::new(
            format!(
                "Unable to set the times of copied folder '{}'",
                to.display()
            ),
            err,
        )
    })
}

/// Record a folder in `list` and return its child list, which fills as the
/// copy goes.
fn push_folder<'a>(
    list: &'a mut Vec<Entry>,
    name: &OsStr,
    identity: Identity,
) -> &'a mut Vec<Entry> {
    list.push(Entry::new(name, identity, true));
    last_children(list)
}

/// The child list of the folder recorded last in `list`.
fn last_children(list: &mut [Entry]) -> &mut Vec<Entry> {
    let index = list.len() - 1;
    list[index].children.get_or_insert_with(Vec::new)
}

/// Give the copied folder the modification and access times of its source.
fn copy_folder_times(source: &fs::Metadata, target: &Dir) -> io::Result<()> {
    let mut times = fs::FileTimes::new();
    if let Ok(modified) = source.modified() {
        times = times.set_modified(modified);
    }
    if let Ok(accessed) = source.accessed() {
        times = times.set_accessed(accessed);
    }
    File::from(target.0.try_clone()?).set_times(times)
}

/// Copy a regular file into a file this call creates: an APFS clone where
/// the volume allows one, else an exclusively created file the bytes are
/// copied into. Never `fs::copy`, whose fallback opens an existing target
/// and truncates it. Like `fs::copy`, anything but a regular file is
/// refused before anything is created.
fn copy_file(
    bytes: ByteCopy,
    from: Side,
    to: Side,
    kind: Kind,
    read: &mut Vec<Entry>,
    made: &mut Vec<Entry>,
) -> Result<(), CopyError> {
    let copy_error = |err| {
        CopyError::new(
            format!(
                "Unable to copy '{}' to '{}'",
                from.path.display(),
                to.path.display()
            ),
            err,
        )
    };
    let not_regular = || {
        copy_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the source is not a regular file",
        ))
    };
    // Checked before opening, so a device or a pipe is never opened.
    if kind != Kind::File {
        return Err(not_regular());
    }
    let mut input = from.dir.open_file(from.name).map_err(copy_error)?;
    let metadata = input.metadata().map_err(copy_error)?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    read.push(Entry::new(from.name, Identity::of(&metadata), false));
    match (bytes.clone)(&input, to.dir, to.name) {
        Ok(()) => {
            let (identity, _) = to.dir.stat(to.name).map_err(copy_error)?;
            made.push(Entry::new(to.name, identity, false));
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(copy_error(err)),
        // Not clonable here (another volume, not APFS): copy into an
        // exclusively created file instead.
        Err(err) => log::debug!(
            "file_browser: clone of '{}' unavailable, copying: {err}",
            from.path.display()
        ),
    }
    // Created with the source's mode, narrowed by the umask, then given
    // exactly the source's bits before any byte is written: a private file is
    // never readable by others while it copies, and the copy never has more
    // permission than its source (stint 1510).
    let mode = metadata.permissions().mode() & 0o7777;
    let mut output = to
        .dir
        .create_file(to.name, mode as libc::mode_t)
        .map_err(copy_error)?;
    made.push(Entry::new(
        to.name,
        Identity::of(&output.metadata().map_err(copy_error)?),
        false,
    ));
    output
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(copy_error)?;
    (bytes.contents)(&mut input, &mut output).map_err(copy_error)
}
