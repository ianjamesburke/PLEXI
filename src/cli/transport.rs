//! Finding the host and sending it one request.

use super::{host, reply, OutputMode};

/// Resolve the command socket endpoint from target-routing inputs.
///
/// Precedence: explicit `--socket` > target profile (an explicit `--profile`,
/// else the binary channel identity `plexi-<channel>`) > ambient
/// `PLEXI_SOCKET` (bare `plexi` with no `--profile` only) > `None`.
///
/// See `src/cli/AGENTS.md` ("Environment classification (`self-identity` vs
/// `target-routing`)") for the canonical precedence table. Self-identity env
/// vars (`PLEXI_PANE_ID`, `PLEXI_CONTEXT_ID`, `PLEXI_CONTEXT_ROOT`,
/// `PLEXI_RUNNING`) are never consulted for socket routing.
fn resolve_command_socket_from(
    explicit_socket: Option<&std::path::Path>,
    channel: Option<&str>,
    profile: Option<&str>,
    ambient_socket: Option<&std::ffi::OsStr>,
    home: impl FnOnce() -> std::path::PathBuf,
) -> Option<std::path::PathBuf> {
    if let Some(socket) = explicit_socket {
        return Some(socket.to_path_buf());
    }
    // An explicit `--profile` or the binary's own channel outranks inherited
    // routing env: the CLI addresses that profile's endpoint and ignores an
    // ambient PLEXI_SOCKET stamped by whichever host spawned the pane.
    if channel.is_some() || profile.is_some() {
        let target = host::HostTarget::resolve(
            channel.map(str::to_owned),
            profile.map(str::to_owned),
            &home(),
        );
        return Some(target.socket());
    }
    ambient_socket.map(std::path::PathBuf::from)
}

/// How the calling process relates to the host this invocation addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerRelation {
    /// The caller's own host (`PLEXI_SOCKET`) is the target host.
    Same,
    /// The caller belongs to another host.
    Different,
    /// The relationship cannot be established (no source endpoint, or one
    /// that cannot be inspected). Identity defaults are withheld and
    /// destructive own-host decisions refuse.
    Unknown,
}

/// Compare a caller's source endpoint with the target endpoint by the object
/// they name, never by spelling: on a case-insensitive volume `.plexi-Team`
/// and `.plexi-team` are one socket.
pub(crate) fn endpoint_relation(
    source: Option<&std::path::Path>,
    target: &std::path::Path,
) -> CallerRelation {
    let Some(source) = source else {
        return CallerRelation::Unknown;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity =
            |path: &std::path::Path| std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
        match (identity(source), identity(target)) {
            (Ok(a), Ok(b)) => {
                if a == b {
                    CallerRelation::Same
                } else {
                    CallerRelation::Different
                }
            }
            // A live source and no target cannot be one object.
            (Ok(_), Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                CallerRelation::Different
            }
            (source_result, target_result) => {
                log::warn!(
                    "cli: caller endpoint identity unknown source={source:?} ({:?}) target={target:?} ({:?})",
                    source_result.err(),
                    target_result.err()
                );
                CallerRelation::Unknown
            }
        }
    }
    #[cfg(windows)]
    {
        // Named-pipe names are case-insensitive and carry no file identity.
        if source
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy())
        {
            CallerRelation::Same
        } else {
            CallerRelation::Different
        }
    }
}

static CALLER_RELATION: std::sync::OnceLock<Option<CallerRelation>> = std::sync::OnceLock::new();

/// The relation computed once by [`settle_caller_identity`]; `None` for a
/// caller that is not a Plexi pane.
pub(crate) fn caller_relation() -> Option<CallerRelation> {
    CALLER_RELATION.get().copied().flatten()
}

/// Compute the caller's relation to the effective endpoint once, before any
/// pane default or trace reads inherited identity, and remove that identity
/// unless the caller is a pane of the target host. Lifecycle commands pass
/// their validated host's socket (`host::host_target`); every other command
/// addresses its command socket, an explicit `--socket` included, compared
/// by endpoint object like any other target.
pub(crate) fn settle_caller_identity(
    explicit_socket: Option<&std::path::Path>,
    lifecycle_socket: Option<&std::path::Path>,
) -> Vec<String> {
    let pane = std::env::var("PLEXI_PANE_ID").is_ok_and(|id| !id.is_empty());
    let source = std::env::var_os("PLEXI_SOCKET").map(std::path::PathBuf::from);
    let lifecycle = lifecycle_socket.is_some();
    let target = if let Some(socket) = lifecycle_socket {
        Some(socket.to_path_buf())
    } else {
        resolve_command_socket_from(
            explicit_socket,
            command_binary_channel().as_deref(),
            crate::config::explicit_profile(),
            None,
            command_profile_home,
        )
    };
    // Without a target of its own, bare `plexi` addresses the caller's own
    // socket.
    let relation = match &target {
        Some(target) => endpoint_relation(source.as_deref(), target),
        None => CallerRelation::Same,
    };
    log::info!(
        "cli: caller relation={relation:?} pane={pane} source={source:?} target={target:?} lifecycle={lifecycle}"
    );
    if CALLER_RELATION.set(pane.then_some(relation)).is_err() {
        log::error!("cli: caller relation was already settled; keeping the first");
    }
    if relation == CallerRelation::Same || (source.is_none() && !pane) {
        return Vec::new();
    }
    const IDENTITY: &[&str] = &[
        "PLEXI_PANE_ID",
        "PLEXI_CONTEXT_ID",
        "PLEXI_CONTEXT_ROOT",
        "PLEXI_CONTEXT_NAME",
        "PLEXI_CONTEXT_DESCRIPTION",
        "PLEXI_CONTEXT_DEPTH",
        "PLEXI_RUNNING",
        "PLEXI_CALL_CREDENTIAL",
        "PLEXI_HOST_SESSION",
    ];
    let mut dropped = Vec::new();
    for key in IDENTITY {
        if std::env::var_os(key).is_some() {
            std::env::remove_var(key);
            dropped.push((*key).to_string());
        }
    }
    dropped
}

static COMMAND_SOCKET_OVERRIDE: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

pub fn set_command_socket_override(path: std::path::PathBuf) {
    if let Ok(mut guard) = COMMAND_SOCKET_OVERRIDE.lock() {
        log::info!("cli: set explicit command socket override path={path:?}");
        *guard = Some(path);
    }
}

#[cfg(test)]
pub fn clear_command_socket_override() {
    if let Ok(mut guard) = COMMAND_SOCKET_OVERRIDE.lock() {
        *guard = None;
    }
}



pub(super) fn poll_reply(
    response_file: &str,
    timeout: Option<std::time::Duration>,
) -> reply::HostReply {
    reply::HostReply::decode(crate::rpc::poll_string(response_file, timeout))
}


fn send_request_connected(
    mut payload: serde_json::Value,
    prefix: &str,
    label: &str,
) -> Result<(String, crate::platform::ipc::IpcStream), i32> {
    let response_file = crate::rpc::response_file(prefix, "json");
    let Some(fields) = payload.as_object_mut() else {
        log::error!("{label}:cli: request payload is not a JSON object");
        eprintln!("error: internal: {label} request payload is not a JSON object");
        return Err(1);
    };
    fields.insert(
        "response_file".to_string(),
        serde_json::Value::String(response_file.clone()),
    );
    log::info!("{label}:cli: request sent to reply transport");
    let stream = send_connected(payload)?;
    Ok((response_file, stream))
}

/// Send a request and wait for the host's reply: the standard CLI round trip.
/// `label` names the command in the timeout and poll error messages.
pub(super) fn request(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    mode: OutputMode,
) -> Result<String, i32> {
    request_with(payload, prefix, label, crate::rpc::DEFAULT_TIMEOUT, mode)
}

/// [`request`] with an explicit poll window, for verbs the host answers on its
/// own longer deadline.
pub(super) fn request_with(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    timeout: std::time::Duration,
    mode: OutputMode,
) -> Result<String, i32> {
    request_reply(payload, prefix, label, timeout)?.payload_or_report(label, mode)
}

pub(super) fn request_reply(
    payload: serde_json::Value,
    prefix: &str,
    label: &str,
    timeout: std::time::Duration,
) -> Result<reply::HostReply, i32> {
    // Keep the connection alive through the reply for peer attribution.
    let (response_file, _stream) = send_request_connected(payload, prefix, label)?;
    Ok(poll_reply(&response_file, Some(timeout)))
}

fn command_binary_channel() -> Option<String> {
    let channel = crate::config::build_channel();
    #[cfg(test)]
    {
        let is_cargo_test_artifact = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(|parent| parent.ends_with("deps")))
            .unwrap_or(false);
        if is_cargo_test_artifact {
            return None;
        }
    }
    channel
}

fn command_profile_home() -> std::path::PathBuf {
    crate::config::profile_home_or_exit()
}

/// The host this command talks to. Outside a pane that is the host of this
/// binary's own profile.
pub(super) fn resolve_command_socket() -> std::path::PathBuf {
    let channel = command_binary_channel();
    let named = crate::config::explicit_profile();
    let profile = named.or(channel.as_deref());
    let ambient = std::env::var_os("PLEXI_SOCKET");
    let explicit = COMMAND_SOCKET_OVERRIDE.lock().ok().and_then(|g| g.clone());
    let socket = resolve_command_socket_from(
        explicit.as_deref(),
        channel.as_deref(),
        named,
        ambient.as_deref(),
        command_profile_home,
    );
    if let Some(path) = socket.as_ref() {
        let source = if explicit.is_some() {
            "--socket"
        } else if crate::config::explicit_profile().is_some() {
            "--profile"
        } else if profile.is_some() {
            "binary-channel"
        } else {
            "PLEXI_SOCKET"
        };
        if explicit.is_none() && profile.is_some() {
            if let Some(ignored) = ambient.as_ref() {
                if ignored.as_os_str() != path.as_os_str() {
                    log::info!(
                        "cli: ignored ambient PLEXI_SOCKET={ignored:?} because {source} names profile {profile:?}"
                    );
                }
            }
        }
        log::info!(
            "cli: resolved command socket source={source} profile={profile:?} path={path:?}"
        );
    }
    socket.unwrap_or_else(|| {
        host::HostTarget::resolve(channel, None, &command_profile_home()).socket()
    })
}

const SOCKET_TRANSPORT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug)]
pub(super) enum SocketTransportError {
    ConnectTimeout,
    Connect(std::io::Error),
    /// Only the Unix raw-fd transport can stop part-way through a frame and
    /// report how far it got; the Windows path hands the whole line to the
    /// pipe buffer in one call.
    #[cfg(unix)]
    WriteTimeout {
        bytes_written: usize,
    },
    Write {
        source: std::io::Error,
        bytes_written: usize,
    },
}

/// Bounded connect + write for a fire-and-forget CLI request.
///
/// Unix takes the raw-fd path below rather than `UnixStream`: std offers no
/// `connect_timeout` for `AF_UNIX`, and a plain `connect` against a listener
/// with a full backlog blocks forever — a hung terminal for the caller. A
/// non-blocking socket driven by `poll` is the only way to hold a deadline
/// across both the connect and the write.
#[cfg(unix)]
fn wait_for_socket(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    deadline: std::time::Instant,
) -> std::io::Result<bool> {
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().max(1).min(i32::MAX as u128) as i32;
        let mut poll_fd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn classify_connect_wait(result: std::io::Result<bool>) -> Result<(), SocketTransportError> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(SocketTransportError::ConnectTimeout),
        Err(error) => Err(SocketTransportError::Connect(error)),
    }
}

#[cfg(unix)]
fn connect_unix_deadline(
    socket_path: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<std::os::fd::OwnedFd, SocketTransportError> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    let path = socket_path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= addr.sun_path.len() {
        return Err(SocketTransportError::Connect(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unix socket path is too long",
        )));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        addr.sun_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as u8;
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(path.iter().copied()) {
        *dst = src as libc::c_char;
    }

    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as libc::socklen_t;

    // A full accept queue is answered with EAGAIN, not EINPROGRESS, and the
    // difference matters: EINPROGRESS means the connect started and will
    // complete, while EAGAIN means it never started and must be reissued
    // (unix(7)). Waiting for POLLOUT on a socket that is not connecting
    // returns immediately — writable, with SO_ERROR 0 — so treating EAGAIN
    // like EINPROGRESS hands back an unconnected fd whose first write fails
    // ENOTCONN, reporting a saturated host as a write-phase failure. Each
    // retry gets a fresh socket; the loop is bounded by the caller's
    // deadline.
    let mut backlog_retries = 0u32;
    loop {
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_fd) };
        let fd_flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        if fd_flags < 0
            || unsafe { libc::fcntl(raw_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
        {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }

        let rc = unsafe {
            libc::connect(
                raw_fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc == 0 {
            return Ok(fd);
        }
        let error = std::io::Error::last_os_error();
        let code = error.raw_os_error();
        if code.is_some_and(|code| code == libc::EAGAIN || code == libc::EWOULDBLOCK) {
            if std::time::Instant::now() >= deadline {
                log::info!(
                    "cli_transport: listener backlog full at {} after {backlog_retries} retries — connect deadline expired",
                    socket_path.display()
                );
                return Err(SocketTransportError::ConnectTimeout);
            }
            backlog_retries += 1;
            drop(fd);
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        if code != Some(libc::EINPROGRESS) {
            return Err(SocketTransportError::Connect(error));
        }

        classify_connect_wait(wait_for_socket(raw_fd, libc::POLLOUT, deadline))?;
        let mut socket_error: libc::c_int = 0;
        let mut socket_error_len = std::mem::size_of_val(&socket_error) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                raw_fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut socket_error as *mut _ as *mut libc::c_void,
                &mut socket_error_len,
            )
        };
        if rc < 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::last_os_error(),
            ));
        }
        if socket_error != 0 {
            return Err(SocketTransportError::Connect(
                std::io::Error::from_raw_os_error(socket_error),
            ));
        }
        return Ok(fd);
    }
}

#[cfg(unix)]
pub(super) fn send_line_to_socket(
    socket_path: &std::path::Path,
    line: &[u8],
    timeout: std::time::Duration,
) -> Result<crate::platform::ipc::IpcStream, SocketTransportError> {
    use std::os::fd::AsRawFd as _;

    let deadline = std::time::Instant::now() + timeout;
    let fd = connect_unix_deadline(socket_path, deadline)?;
    let raw_fd = fd.as_raw_fd();
    let mut written = 0;
    while written < line.len() {
        if std::time::Instant::now() >= deadline {
            return Err(SocketTransportError::WriteTimeout {
                bytes_written: written,
            });
        }
        let rc = unsafe {
            libc::write(
                raw_fd,
                line[written..].as_ptr() as *const libc::c_void,
                line.len() - written,
            )
        };
        if rc > 0 {
            written += rc as usize;
            continue;
        }
        if rc == 0 {
            return Err(SocketTransportError::Write {
                source: std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "socket accepted zero bytes",
                ),
                bytes_written: written,
            });
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if error
            .raw_os_error()
            .is_some_and(|code| code == libc::EAGAIN || code == libc::EWOULDBLOCK)
        {
            match wait_for_socket(raw_fd, libc::POLLOUT, deadline) {
                Ok(true) => continue,
                Ok(false) => {
                    return Err(SocketTransportError::WriteTimeout {
                        bytes_written: written,
                    });
                }
                Err(source) => {
                    return Err(SocketTransportError::Write {
                        source,
                        bytes_written: written,
                    });
                }
            }
        }
        return Err(SocketTransportError::Write {
            source: error,
            bytes_written: written,
        });
    }
    let stream: crate::platform::ipc::IpcStream = fd.into();
    let _ = stream.set_nonblocking(false);
    if let Ok(text) = std::str::from_utf8(line) {
        if let Some(token) = crate::rpc::extract_response_file_token(text) {
            if let Ok(cloned) = stream.try_clone() {
                crate::rpc::register_client_stream(token, cloned);
            }
        }
    }
    Ok(stream)
}

/// Windows counterpart of the raw-fd path above.
///
/// `ipc::connect_timeout` already bounds the connect (`WaitNamedPipeW` with
/// the remaining budget), so only the write needs covering here. A request is
/// one JSON line — far under the pipe's 64 KiB buffer — so the write lands in
/// the kernel buffer and returns without waiting for the host to read it.
/// There is therefore no blocking window for a write deadline to police, and
/// `WriteTimeout` is unreachable on this path.
#[cfg(windows)]
pub(super) fn send_line_to_socket(
    socket_path: &std::path::Path,
    line: &[u8],
    timeout: std::time::Duration,
) -> Result<crate::platform::ipc::IpcStream, SocketTransportError> {
    use std::io::Write as _;

    let mut stream = crate::platform::ipc::connect_timeout(socket_path, timeout).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            SocketTransportError::ConnectTimeout
        } else {
            SocketTransportError::Connect(e)
        }
    })?;
    stream
        .write_all(line)
        .and_then(|()| stream.flush())
        .map_err(|source| SocketTransportError::Write {
            source,
            // `write_all` does not report a partial count; the frame either
            // landed whole or the caller must retry the whole thing.
            bytes_written: 0,
        })?;
    if let Ok(text) = std::str::from_utf8(line) {
        if let Some(token) = crate::rpc::extract_response_file_token(text) {
            if let Ok(cloned) = stream.try_clone() {
                crate::rpc::register_client_stream(token, cloned);
            }
        }
    }
    Ok(stream)
}

/// Print an error without dying if stderr is gone.
fn complain(message: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Send a request that has no reply.
pub(super) fn send(payload: serde_json::Value) -> i32 {
    send_connected(payload).map_or_else(|code| code, |_| 0)
}

fn send_connected(payload: serde_json::Value) -> Result<crate::platform::ipc::IpcStream, i32> {
    let socket_path = resolve_command_socket();
    let line = format!("{}\n", payload);
    let started = std::time::Instant::now();
    match send_line_to_socket(&socket_path, line.as_bytes(), SOCKET_TRANSPORT_DEADLINE) {
        Ok(stream) => {
            log::info!(
                "cli: socket transport complete path={socket_path:?} bytes={} elapsed_ms={}",
                line.len(),
                started.elapsed().as_millis()
            );
            Ok(stream)
        }
        Err(SocketTransportError::Connect(e))
            if e.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            log::warn!("cli: socket connect failed path={socket_path:?}: {e}");
            crate::platform::ipc::remove_stale_endpoint(&socket_path);
            complain(format_args!(
                "error: Plexi is not responding (stale socket removed). Is Plexi running?"
            ));
            Err(1)
        }
        Err(SocketTransportError::ConnectTimeout) => {
            log::warn!(
                "cli: socket connect timed out path={socket_path:?} deadline_ms={}",
                SOCKET_TRANSPORT_DEADLINE.as_millis()
            );
            complain(format_args!(
                "error: timed out connecting to Plexi at {socket_path:?}; request was not delivered"
            ));
            Err(1)
        }
        Err(SocketTransportError::Connect(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            log::warn!("cli: no host socket path={socket_path:?}");
            complain(format_args!(
                "error: Plexi is not running (no socket at {}). Start it with `plexi host start`.",
                socket_path.display()
            ));
            Err(1)
        }
        Err(SocketTransportError::Connect(e)) => {
            log::warn!("cli: socket connect failed path={socket_path:?}: {e}");
            complain(format_args!(
                "error: could not connect to Plexi at {socket_path:?}: {e}"
            ));
            Err(1)
        }
        #[cfg(unix)]
        Err(SocketTransportError::WriteTimeout { bytes_written }) => {
            log::warn!(
                "cli: socket write timed out path={socket_path:?} bytes_written={bytes_written} payload_bytes={} deadline_ms={}",
                line.len(),
                SOCKET_TRANSPORT_DEADLINE.as_millis()
            );
            if bytes_written == 0 {
                complain(format_args!(
                    "error: timed out writing request to Plexi at {socket_path:?}; the incomplete frame was not delivered and is safe to retry"
                ));
            } else {
                complain(format_args!(
                    "error: timed out writing request to Plexi at {socket_path:?} after {bytes_written}/{} bytes; the incomplete frame was not delivered and is safe to retry",
                    line.len()
                ));
            }
            Err(1)
        }
        Err(SocketTransportError::Write {
            source,
            bytes_written,
        }) => {
            log::warn!(
                "cli: socket write failed path={socket_path:?} bytes_written={bytes_written} payload_bytes={}: {source}",
                line.len()
            );
            if bytes_written == 0 {
                complain(format_args!("error: could not write request to socket: {source}"));
            } else {
                complain(format_args!(
                    "error: socket write failed after {bytes_written}/{} bytes: {source}; the incomplete frame was not delivered and is safe to retry",
                    line.len()
                ));
            }
            Err(1)
        }
    }
}

#[cfg(all(test, unix))]
mod transport_deadline_tests {
    use super::{connect_unix_deadline, send_line_to_socket, SocketTransportError};
    use std::io::{BufRead as _, BufReader};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    fn unique_socket_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pxt-{label}-{:08x}",
            uuid::Uuid::new_v4().as_fields().0
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// Upper bound for "the call hung", far above any transport deadline in
    /// this module. Starved CI runners deschedule a test for seconds, so
    /// these tests prove deadlines by event order and use this bound only to
    /// turn a hang into a failure.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    #[test]
    fn connected_socket_is_closed_on_exec() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let fd = connect_unix_deadline(&socket, Instant::now() + HANG_GUARD).unwrap();
        let raw_fd = fd.as_raw_fd();

        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD: {}", std::io::Error::last_os_error());
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "test -e /dev/fd/$0"])
            .arg(raw_fd.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(1), "child tested fd {raw_fd}: {status}");
    }

    #[test]
    fn stalled_write_returns_with_phase_and_partial_byte_count() {
        let dir = unique_socket_dir("write");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // The peer accepts and never reads until the client has returned, so a
        // call that returns `WriteTimeout` with bytes still unsent proves the
        // deadline fired without the peer's help. Only if the client has not
        // returned within HANG_GUARD does the peer drain, which unblocks a
        // write that ignored its deadline so it finishes with `Ok` and fails
        // `expect_err`. No assertion compares wall-clock durations, so a
        // starved runner cannot flip the verdict.
        let peer = std::thread::spawn(move || {
            use std::io::Read;
            let (mut stream, _) = listener.accept().expect("accept");
            if release_rx.recv_timeout(HANG_GUARD).is_err() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut sink = vec![0u8; 1 << 20];
                while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
            }
        });

        // The deadline covers connect plus write, so a starved run may spend
        // it all before the first byte; zero written is still a valid timeout.
        let line = vec![b'x'; 32 * 1024 * 1024];
        let error = send_line_to_socket(&socket, &line, Duration::from_millis(100))
            .expect_err("stalled write must time out");
        // A peer that already gave up has dropped its receiver.
        let _ = release_tx.send(());
        peer.join().expect("peer");

        assert!(
            matches!(
                error,
                SocketTransportError::WriteTimeout { bytes_written }
                    if bytes_written < line.len()
            ),
            "expected WriteTimeout with an incomplete byte count, got {error:?}"
        );
    }

    #[test]
    fn saturated_listener_returns_connect_phase_within_deadline() {
        let dir = unique_socket_dir("connect");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        // How many connects a kernel queues before refusing is not portable:
        // `UnixListener::bind` picks its own backlog hint, and Linux caps it
        // at `net.core.somaxconn` (4096 by default), so the queue here is far
        // deeper than the 512 probes below. Re-`listen` with the smallest
        // backlog so saturation is a property of this test rather than of the
        // host kernel.
        let rc = unsafe { libc::listen(listener.as_raw_fd(), 0) };
        assert_eq!(
            rc,
            0,
            "shrinking the listen backlog: {}",
            std::io::Error::last_os_error()
        );
        let mut queued = Vec::new();
        let started = Instant::now();
        let error = loop {
            match connect_unix_deadline(&socket, Instant::now() + Duration::from_millis(25)) {
                Ok(fd) => queued.push(fd),
                Err(error) => break error,
            }
            assert!(queued.len() < 512, "listener backlog did not saturate");
        };
        assert!(matches!(
            error,
            SocketTransportError::ConnectTimeout | SocketTransportError::Connect(_)
        ));
        assert!(
            started.elapsed() < HANG_GUARD,
            "connect saturation probe hung past {HANG_GUARD:?}"
        );
    }

    #[test]
    fn connect_poll_expiry_is_typed_as_connect_timeout() {
        let error = super::classify_connect_wait(Ok(false)).expect_err("timeout");
        assert!(matches!(error, SocketTransportError::ConnectTimeout));
    }

    #[test]
    fn normal_listener_receives_exact_payload_once() {
        let dir = unique_socket_dir("exact");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(stream)
                .read_line(&mut line)
                .expect("read request");
            line
        });
        let payload = b"{\"type\":\"transport_exactly_once\"}\n";
        send_line_to_socket(&socket, payload, Duration::from_secs(1)).expect("send");
        assert_eq!(
            handle.join().expect("listener"),
            String::from_utf8_lossy(payload)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn connected_request_preserves_peer_pid_until_reply() {
        use std::os::fd::AsRawFd;
        let dir = unique_socket_dir("peer-pid");
        let socket = dir.join("notify.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = send_line_to_socket(&socket, b"{}\n", Duration::from_secs(1)).unwrap();
        // Deliberately accept after the complete frame has been sent: this was
        // ENOTCONN when the sender dropped its descriptor before reply polling.
        let (server, _) = listener.accept().unwrap();
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                server.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(pid as u32, std::process::id());
        drop(client);
    }
}

