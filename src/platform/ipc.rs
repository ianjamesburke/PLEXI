//! Platform transport for host ↔ CLI IPC.
//!
//! One host process listens on a per-channel endpoint; every `plexi <cmd>`
//! invocation connects to it, writes one newline-delimited JSON request, and
//! either exits (fire-and-forget) or keeps reading an NDJSON stream back.
//!
//! - **Unix** — an `AF_UNIX` socket at `<config_dir>/notify.sock`.
//!   `IpcListener` / `IpcStream` are plain aliases for the std types, so the
//!   Unix build pays nothing for this abstraction.
//! - **Windows** — a Win32 named pipe, `\\.\pipe\plexi-<channel>`. There is no
//!   filesystem entry, so nothing to unlink on shutdown and nothing a stale
//!   file can shadow.
//!
//! [`endpoint`] is the single source of truth for the address on both
//! platforms and is what lands in `PLEXI_SOCKET` inside a pane.
//!
//! The surface here is deliberately only what the call sites use — connect,
//! bind/incoming, `Read`/`Write`, `try_clone`, `shutdown`, and read/write
//! timeouts. It is not a general socket library.

use std::path::{Path, PathBuf};

/// Address of this channel's IPC endpoint.
///
/// On Unix this is a filesystem path. On Windows it is a named-pipe name,
/// which is *not* a path — never join it, create its parent, or stat it.
/// Both are returned as `String` because that is what `PLEXI_SOCKET` carries.
pub fn endpoint() -> String {
    endpoint_path().to_string_lossy().into_owned()
}

/// `endpoint()` as a `PathBuf`, for the call sites that still thread a
/// `&Path` through (`--socket`, the spawn gate, `Display` in error text).
///
/// On Windows a pipe name survives a `PathBuf` round-trip unchanged — it is
/// only ever handed back to `CreateFileW`, never to the filesystem.
pub fn endpoint_path() -> PathBuf {
    plexi_distribution::host_presence::endpoint_in(&crate::config::config_dir())
}

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as IpcListener, UnixStream as IpcStream};

/// Check whether a retained reply stream still has a peer without consuming data.
#[cfg(unix)]
pub(crate) fn peer_connected(stream: &IpcStream) -> bool {
    use std::io::ErrorKind;
    use std::os::fd::AsRawFd;
    // Hangup first: a peer that wrote and then closed still leaves bytes to
    // peek, and those do not make it connected. A failed probe is gone.
    let mut poll = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one valid pollfd for an fd the stream owns; zero timeout.
        if unsafe { libc::poll(&mut poll, 1, 0) } >= 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return false;
        }
    }
    if poll.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return false;
    }
    let mut byte = 0u8;
    loop {
        // SAFETY: the buffer is valid for one byte and the fd is owned by stream.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                &mut byte as *mut u8 as *mut _,
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n >= 0 {
            return n > 0;
        }
        match std::io::Error::last_os_error().kind() {
            ErrorKind::Interrupted => continue,
            ErrorKind::WouldBlock => return true,
            _ => return false,
        }
    }
}

#[cfg(windows)]
pub(crate) fn peer_connected(stream: &IpcStream) -> bool {
    stream.peer_connected()
}

/// Hand `stream` to a child process as its stdin; the child reopens it with
/// [`inherited_stdin`].
#[cfg(unix)]
pub(crate) fn into_child_stdin(stream: IpcStream) -> std::process::Stdio {
    std::os::fd::OwnedFd::from(stream).into()
}

/// The connection a parent handed over with [`into_child_stdin`]. A stdin that
/// is not a connection fails its first read.
#[cfg(unix)]
pub(crate) fn inherited_stdin() -> std::io::Result<IpcStream> {
    use std::os::fd::AsFd as _;
    Ok(std::io::stdin().as_fd().try_clone_to_owned()?.into())
}

/// Unlink a leftover socket file before binding.
///
/// A previous host that died without unlinking leaves a socket inode that
/// `bind` refuses with `EADDRINUSE`, so the new host must clear it first.
///
/// There is no Windows counterpart — a named pipe has no filesystem entry, so
/// a dead host leaves nothing behind — but the call site is shared, so both
/// platforms answer it.
#[cfg(unix)]
pub fn remove_stale_endpoint(endpoint: &Path) {
    let _ = std::fs::remove_file(endpoint);
}

#[cfg(windows)]
pub use windows_impl::{connect_timeout, IpcListener, IpcStream};

#[cfg(windows)]
pub(crate) use windows_impl::{inherited_stdin, into_child_stdin};

/// See the Unix counterpart. A named pipe has no filesystem entry, so there is
/// nothing for a dead host to leave behind.
#[cfg(windows)]
pub fn remove_stale_endpoint(_endpoint: &Path) {}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PeekNamedPipe,
        SetNamedPipeHandleState, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    /// Both directions of a duplex instance live in one 64 KiB buffer pair.
    /// Requests are single JSON lines and responses are NDJSON, so this only
    /// has to absorb a burst, not a bulk transfer.
    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

    /// Poll interval for the timeout-bounded read path. Small enough that a
    /// 500 ms CLI read timeout still has ~50 chances to observe data.
    const READ_POLL_INTERVAL: Duration = Duration::from_millis(10);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn endpoint_str(endpoint: &Path) -> String {
        endpoint.to_string_lossy().into_owned()
    }

    /// One connected named-pipe instance.
    ///
    /// Wraps `std::fs::File` so `Read`/`Write` come from std; the extra state
    /// is the optional read timeout, which named pipes cannot express natively
    /// without overlapped I/O.
    #[derive(Debug)]
    pub struct IpcStream {
        file: std::fs::File,
        /// `Cell` so the setters can take `&self`, matching `UnixStream`'s
        /// signatures exactly — otherwise every call site would need a `cfg`.
        /// Not `Sync`, but a stream is moved between threads, never shared.
        read_timeout: std::cell::Cell<Option<Duration>>,
        /// True on the handle returned by `IpcListener::accept`. Only a server
        /// handle may call `DisconnectNamedPipe`; a client calling it is an
        /// error, so `shutdown` branches on this.
        is_server: bool,
    }

    /// See the Unix counterpart.
    pub(crate) fn into_child_stdin(stream: IpcStream) -> std::process::Stdio {
        stream.file.into()
    }

    /// See the Unix counterpart.
    pub(crate) fn inherited_stdin() -> io::Result<IpcStream> {
        use std::os::windows::io::AsHandle as _;
        Ok(IpcStream {
            file: std::io::stdin().as_handle().try_clone_to_owned()?.into(),
            read_timeout: std::cell::Cell::new(None),
            is_server: false,
        })
    }

    impl IpcStream {
        pub(super) fn peer_connected(&self) -> bool {
            self.peek_available().is_ok()
        }
        /// Connect to an existing named pipe, blocking until one instance is
        /// free or the pipe is gone.
        pub fn connect(endpoint: impl AsRef<Path>) -> io::Result<Self> {
            // Matches the Unix `connect` contract: wait for a free instance
            // rather than failing fast when the host is merely busy.
            Self::connect_deadline(endpoint.as_ref(), Instant::now() + Duration::from_secs(5))
        }

        fn connect_deadline(endpoint: &Path, deadline: Instant) -> io::Result<Self> {
            let name = endpoint_str(endpoint);
            let wide_name = wide(&name);
            loop {
                // SAFETY: `wide_name` is a NUL-terminated wide string that
                // outlives the call; the remaining arguments are plain flags.
                let raw = unsafe {
                    CreateFileW(
                        wide_name.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if raw != INVALID_HANDLE_VALUE {
                    // SAFETY: `raw` is a valid handle CreateFileW just returned
                    // and is not owned anywhere else.
                    let owned = unsafe { OwnedHandle::from_raw_handle(raw as _) };
                    return Ok(Self {
                        file: std::fs::File::from(owned),
                        read_timeout: std::cell::Cell::new(None),
                        is_server: false,
                    });
                }

                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
                    return Err(error);
                }
                // All instances busy. Wait for one to free up, then retry.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out waiting for a free instance of {name}"),
                    ));
                }
                let wait_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
                // SAFETY: same NUL-terminated wide string as above.
                if unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }

        /// A second handle to the same pipe instance.
        ///
        /// Used where one thread owns a `BufReader` over the read side while
        /// another writes replies. A duplex instance supports concurrent read
        /// and write, so the duplicated handle is safe to use that way.
        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                file: self.file.try_clone()?,
                read_timeout: std::cell::Cell::new(self.read_timeout.get()),
                is_server: self.is_server,
            })
        }

        /// Bound how long a `read` waits for the peer.
        ///
        /// Named pipes have no `SO_RCVTIMEO`; honoring this without overlapped
        /// I/O means polling `PeekNamedPipe` and only issuing a `ReadFile` once
        /// bytes are known to be buffered. `None` restores blocking reads.
        pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.read_timeout.set(timeout);
            Ok(())
        }

        /// Accepted for parity with `UnixStream`; named-pipe writes to a live
        /// reader complete into the kernel buffer, so there is no blocking
        /// window for a timeout to cover. Recorded as a no-op rather than an
        /// error so callers do not need a `cfg`.
        pub fn set_write_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
            Ok(())
        }

        /// End the conversation.
        ///
        /// `std::net::Shutdown` has no named-pipe equivalent: the server side
        /// flushes and disconnects the instance, the client side flushes and
        /// lets `Drop` close the handle. Either way the peer's next read sees
        /// EOF, which is the only property callers rely on.
        pub fn shutdown(&self, _how: std::net::Shutdown) -> io::Result<()> {
            let handle = self.file.as_raw_handle() as _;
            // SAFETY: `self.file` owns a live pipe handle for the call's duration.
            unsafe {
                FlushFileBuffers(handle);
                if self.is_server {
                    DisconnectNamedPipe(handle);
                }
            }
            Ok(())
        }

        /// Bytes currently buffered on the read side, without consuming them.
        fn peek_available(&self) -> io::Result<u32> {
            let mut available: u32 = 0;
            // SAFETY: `self.file` owns a live pipe handle; every out-pointer
            // either points at a local or is null (meaning "don't report").
            let ok = unsafe {
                PeekNamedPipe(
                    self.file.as_raw_handle() as _,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(available)
        }
    }

    impl AsRawHandle for IpcStream {
        fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
            self.file.as_raw_handle()
        }
    }

    impl io::Read for IpcStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(timeout) = self.read_timeout.get() else {
                return io::Read::read(&mut self.file, buf);
            };
            let deadline = Instant::now() + timeout;
            loop {
                match self.peek_available() {
                    // Peek reports a closed pipe as an error; surface it as
                    // clean EOF so `BufRead::lines` terminates normally.
                    Err(_) => return Ok(0),
                    Ok(0) => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "named pipe read timed out",
                            ));
                        }
                        std::thread::sleep(READ_POLL_INTERVAL);
                    }
                    Ok(available) => {
                        // Never ask for more than is buffered — a larger
                        // ReadFile would block past the deadline.
                        let take = buf.len().min(available as usize);
                        return io::Read::read(&mut self.file, &mut buf[..take]);
                    }
                }
            }
        }
    }

    impl io::Write for IpcStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            io::Write::write(&mut self.file, buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            io::Write::flush(&mut self.file)
        }
    }

    /// Server side of a named pipe.
    ///
    /// Unlike `UnixListener` there is no persistent listening object: each
    /// accepted client consumes one *instance*.  Each outstanding instance
    /// therefore has its own blocking `ConnectNamedPipe` worker and completed
    /// connections are delivered to `accept` over a channel.
    ///
    /// It is tempting to retain several bare `CreateNamedPipeW` handles and
    /// call `ConnectNamedPipe` on them one at a time.  That is not a backlog:
    /// Windows is free to assign a `CreateFileW` client to *any* available
    /// instance, while the serial acceptor can be blocked waiting on a
    /// different one.  A pane spawn can then claim every bare instance and
    /// make the pipe name disappear, even with a four-handle queue.  Keeping
    /// every instance actively accepting removes that ordering race.
    const PENDING_PIPE_BACKLOG: usize = 4;

    #[derive(Debug)]
    pub struct IpcListener {
        /// `Receiver` is not `Sync`; keep it behind a mutex so this retains
        /// the `&self` accept signature of `UnixListener`.
        accepted: std::sync::Mutex<std::sync::mpsc::Receiver<io::Result<IpcStream>>>,
    }

    impl IpcListener {
        pub fn bind(endpoint: impl AsRef<Path>) -> io::Result<Self> {
            let name = endpoint_str(endpoint.as_ref());
            // Fails here, not inside the accept loop, when another host on
            // this channel already owns the name — the analogue of
            // `UnixListener::bind` reporting `EADDRINUSE`.
            let (sender, receiver) = std::sync::mpsc::channel();
            for _ in 0..PENDING_PIPE_BACKLOG {
                // Create the instance synchronously so `bind` still reports a
                // name collision before saying the listener is live.  The
                // worker owns this first instance and immediately begins its
                // connect, rather than leaving it as an unarmed spare.
                let handle = Self::create_instance(&name)?;
                Self::spawn_accept_worker(name.clone(), handle, sender.clone())?;
            }
            Ok(Self {
                accepted: std::sync::Mutex::new(receiver),
            })
        }

        fn spawn_accept_worker(
            name: String,
            handle: OwnedHandle,
            sender: std::sync::mpsc::Sender<io::Result<IpcStream>>,
        ) -> io::Result<()> {
            std::thread::Builder::new()
                .name("plexi-pipe-accept".to_string())
                .spawn(move || Self::accept_worker(name, handle, sender))
                .map(|_| ())
        }

        fn accept_worker(
            name: String,
            handle: OwnedHandle,
            sender: std::sync::mpsc::Sender<io::Result<IpcStream>>,
        ) {
            let raw = handle.as_raw_handle() as _;
            // SAFETY: `handle` owns this live server-side pipe instance. A
            // null OVERLAPPED intentionally makes this worker wait for just
            // this instance; other workers keep the rest connectable.
            let connected = unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) };
            if connected == 0 {
                let error = io::Error::last_os_error();
                // A client can win the small window before ConnectNamedPipe.
                if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
                    // A cancelled/short-lived client consumes this instance.
                    // Replace its worker before reporting the failed accept;
                    // otherwise a few abandoned CLI connects would silently
                    // drain every instance and recreate ERROR_FILE_NOT_FOUND.
                    if let Ok(replacement) = Self::create_instance(&name) {
                        let _ = Self::spawn_accept_worker(name, replacement, sender.clone());
                    }
                    let _ = sender.send(Err(error));
                    return;
                }
            }

            // Publish a fresh armed instance before handing this connection
            // to the application.  If a transient thread/pipe creation error
            // occurs, the other workers remain live and the error is visible
            // in the host accept loop rather than silently dropping the name.
            match Self::create_instance(&name).and_then(|replacement| {
                Self::spawn_accept_worker(name, replacement, sender.clone())
            }) {
                Ok(()) => {}
                Err(error) => {
                    let _ = sender.send(Err(error));
                }
            }

            // Byte mode, blocking — matches the stream semantics callers
            // already have on Unix.
            // SAFETY: `handle` is live; both out-params point at locals.
            unsafe {
                let mode = PIPE_READMODE_BYTE | PIPE_WAIT;
                SetNamedPipeHandleState(raw, &mode, std::ptr::null_mut(), std::ptr::null_mut());
            }
            // SAFETY: re-wrapping the handle we still exclusively own.
            let owned = unsafe { OwnedHandle::from_raw_handle(handle.into_raw_handle()) };
            let _ = sender.send(Ok(IpcStream {
                file: std::fs::File::from(owned),
                read_timeout: std::cell::Cell::new(None),
                is_server: true,
            }));
        }

        fn create_instance(name: &str) -> io::Result<OwnedHandle> {
            let wide_name = wide(name);
            // SAFETY: NUL-terminated wide string; a null security descriptor
            // gives the default ACL, which grants access only to this user.
            let raw = unsafe {
                CreateNamedPipeW(
                    wide_name.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    PIPE_BUFFER_BYTES,
                    PIPE_BUFFER_BYTES,
                    0,
                    std::ptr::null(),
                )
            };
            if raw == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw` is a fresh valid handle owned by nobody else.
            Ok(unsafe { OwnedHandle::from_raw_handle(raw as _) })
        }

        /// Block until one of the armed instances connects.
        pub fn accept(&self) -> io::Result<IpcStream> {
            let accepted = self
                .accepted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            accepted.recv().unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "all named-pipe accept workers stopped",
                ))
            })
        }

        /// Endless accept iterator, mirroring `UnixListener::incoming`.
        pub fn incoming(&self) -> Incoming<'_> {
            Incoming { listener: self }
        }
    }

    pub struct Incoming<'a> {
        listener: &'a IpcListener,
    }

    impl Iterator for Incoming<'_> {
        type Item = io::Result<IpcStream>;

        fn next(&mut self) -> Option<Self::Item> {
            Some(self.listener.accept())
        }
    }

    /// Connect, giving up after `timeout`.
    pub fn connect_timeout(endpoint: &Path, timeout: Duration) -> io::Result<IpcStream> {
        IpcStream::connect_deadline(endpoint, Instant::now() + timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    /// A peer that wrote bytes the host has not read and then closed is
    /// gone: unread data must not make it look connected (stint 2034).
    #[cfg(unix)]
    #[test]
    fn a_closed_peer_with_unread_bytes_is_not_connected() {
        let (host, mut client) = IpcStream::pair().unwrap();
        assert!(peer_connected(&host));
        client.write_all(b"x").unwrap();
        assert!(peer_connected(&host), "open with unread data");
        drop(client);
        assert!(!peer_connected(&host), "closed after writing");
    }

    /// A forked child holds inherited descriptors until exec, so the peer can
    /// still look connected after the original client closes.
    #[cfg(unix)]
    #[test]
    fn peer_stays_connected_until_the_last_client_descriptor_closes() {
        use std::time::{Duration, Instant};
        let (server, client) = IpcStream::pair().unwrap();
        let duplicate = client.try_clone().unwrap();
        drop(client);
        assert!(peer_connected(&server));

        drop(duplicate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while peer_connected(&server) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the peer to disconnect"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A client's line reaches the listener on whichever transport this
    /// platform uses — the one property every call site depends on.
    #[test]
    fn round_trips_a_line() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("test.sock");
        #[cfg(windows)]
        let endpoint = {
            let _ = &dir;
            PathBuf::from(format!(r"\\.\pipe\plexi-test-{}", std::process::id()))
        };

        let listener = IpcListener::bind(&endpoint).expect("bind");
        let server = std::thread::spawn(move || {
            let stream = listener.incoming().next().unwrap().expect("accept");
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).expect("read");
            line
        });

        let mut client = IpcStream::connect(&endpoint).expect("connect to the listener");
        client.write_all(b"{\"hello\":1}\n").expect("write");
        client.flush().expect("flush");
        drop(client);

        assert_eq!(server.join().unwrap().trim(), "{\"hello\":1}");
    }

    /// `endpoint_in` and `endpoint_path` must agree for the running channel;
    /// a drift here sends the CLI to one address and the host to another.
    #[test]
    fn endpoint_path_matches_endpoint_in_for_the_running_channel() {
        assert_eq!(
            endpoint_path(),
            plexi_distribution::host_presence::endpoint_in(&crate::config::config_dir())
        );
    }

    /// Windows named pipes have no kernel listen backlog. Once `accept`
    /// returns its connected instance, a burst of clients must still be able
    /// to open the name before the caller starts another `accept` call.
    #[cfg(windows)]
    #[test]
    fn accept_workers_keep_every_backlog_slot_reachable() {
        let endpoint = PathBuf::from(format!(r"\\.\pipe\plexi-ipc-spare-{}", std::process::id()));
        let listener = IpcListener::bind(&endpoint).expect("bind");

        let first_client = IpcStream::connect(&endpoint).expect("first client connects");
        let first_server = listener.accept().expect("first accept");

        // No second accept is in progress here. Each successful `CreateFileW`
        // consumes an available instance immediately, so a single spare only
        // protects the first follow-up CLI command; the rest would see
        // ERROR_FILE_NOT_FOUND before the accept loop got to run again.
        let clients: Vec<_> = (0..PENDING_PIPE_BACKLOG)
            .map(|_| {
                connect_timeout(&endpoint, std::time::Duration::from_millis(250))
                    .expect("backlog instance")
            })
            .collect();

        // More importantly, these are not merely bare instances which a
        // client can claim while the serial acceptor waits on another handle.
        // Every connection is accepted without relying on pipe-instance
        // selection order.
        let servers: Vec<_> = (0..PENDING_PIPE_BACKLOG)
            .map(|_| listener.accept().expect("worker accepts backlog client"))
            .collect();

        drop(clients);
        drop(servers);
        drop(first_server);
        drop(first_client);
    }
}
