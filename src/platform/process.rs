//! Kernel facts about a process: its parent and its start time (stint 1285).
//!
//! A pid alone names a process only while it lives; the kernel reuses it.
//! The start time read with the same call fixes which incarnation of that pid
//! a fact belongs to, so a pid matched later can be checked against the
//! process the host actually spawned.

/// When a process started, as the kernel reports it, in microseconds since
/// the Unix epoch (macOS), clock ticks since boot (Linux) or 100 ns units
/// since 1601 (Windows). Only equality between two readings on one machine is
/// meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcStart(u64);

impl ProcStart {
    /// A start time for a synthetic lineage in tests.
    #[cfg(test)]
    pub fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// A live process's parent and start time, read in one kernel call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcInfo {
    pub ppid: u32,
    pub start: ProcStart,
}

/// `pid`'s parent and start time, or `None` when the process is gone or the
/// platform has no supported lookup.
#[cfg(target_os = "macos")]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a correctly sized, writable proc_bsdinfo buffer.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if rc != size {
        log::warn!("process_info: proc_pidinfo failed for pid {pid} (rc={rc})");
        return None;
    }
    Some(ProcInfo {
        ppid: info.pbi_ppid,
        start: ProcStart(
            info.pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        ),
    })
}

/// `/proc/<pid>/stat`: the comm field is parenthesized and may hold spaces
/// or parens, so fields are counted after the last `)`. ppid is the second
/// field there and starttime the twentieth.
#[cfg(target_os = "linux")]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    let contents = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(contents) => contents,
        Err(error) => {
            log::warn!("process_info: read /proc/{pid}/stat failed: {error}");
            return None;
        }
    };
    let rest = contents.get(contents.rfind(')')? + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(ProcInfo {
        ppid: fields.get(1)?.parse().ok()?,
        start: ProcStart(fields.get(19)?.parse().ok()?),
    })
}

/// Windows keeps the parent pid a process was created with even after that
/// parent exits, and may since have given the pid to another process. Such an
/// orphan reads parent 0, as macOS hands one to launchd. A parent that is
/// running but may not be opened keeps its pid, so a walk up the lineage stops
/// there as a failed lookup and never as a complete one.
#[cfg(windows)]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    let start = windows_start(pid)?;
    let parents = windows_parents()?;
    let created_by = *parents.get(&pid)?;
    let reused = || windows_start(created_by).is_some_and(|parent| parent > start);
    let orphaned = !parents.contains_key(&created_by) || reused();
    Some(ProcInfo {
        ppid: if orphaned { 0 } else { created_by },
        start: ProcStart(start),
    })
}

/// When the running process `pid` was created.
#[cfg(windows)]
fn windows_start(pid: u32) -> Option<u64> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };
    // SAFETY: scalar arguments; a null return is checked before any use.
    let raw =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        log::warn!(
            "process_info: OpenProcess failed for pid {pid}: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    // SAFETY: OpenProcess returned a distinct owned handle.
    let _owned = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    // An exited process stays readable while anyone holds a handle to it.
    // SAFETY: `raw` is live for the call; a zero timeout only polls.
    if unsafe { WaitForSingleObject(raw, 0) } != WAIT_TIMEOUT {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `raw` is live and the four out-params are writable locals.
    if unsafe { GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        log::warn!(
            "process_info: GetProcessTimes failed for pid {pid}: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// Every running process and the parent pid it was created with.
#[cfg(windows)]
fn windows_parents() -> Option<std::collections::HashMap<u32, u32>> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: scalar arguments; the invalid handle is checked before any use.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        log::warn!(
            "process_info: process snapshot failed: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    // SAFETY: the snapshot is a distinct owned handle.
    let _owned = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    // SAFETY: zero is valid for every field; dwSize is set as the API requires.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut parents = std::collections::HashMap::new();
    // SAFETY: `raw` is live and `entry` is an initialized, writable entry.
    let mut more = unsafe { Process32FirstW(raw, &mut entry) };
    while more != 0 {
        parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
        // SAFETY: as above.
        more = unsafe { Process32NextW(raw, &mut entry) };
    }
    Some(parents)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    let _ = pid;
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn own_process_has_a_stable_start_and_its_real_parent() {
        let me = std::process::id();
        let first = process_info(me).expect("own process is readable");
        let second = process_info(me).expect("own process is readable");
        assert_eq!(first.start, second.start);
        assert_eq!(first.ppid, std::os::unix::process::parent_id());
    }

    #[test]
    fn a_new_process_on_a_reused_pid_reads_a_different_start() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let child_start = process_info(child.id()).expect("child readable").start;
        let own_start = process_info(std::process::id()).expect("own").start;
        assert_ne!(child_start, own_start);
        child.kill().expect("kill sleep");
        child.wait().expect("reap sleep");
        assert!(process_info(child.id()).is_none(), "a reaped pid reads nothing");
    }
}
