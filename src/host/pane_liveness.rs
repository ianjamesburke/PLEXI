//! Pane liveness: the host's own observation of a pane, kept structurally
//! separate from any claim the pane's occupant makes about itself.
//!
//! Stint 0665. A pane's `status` slot is a claim an agent writes about
//! itself (`state=running`, with a step token embedded in the value by
//! convention) — it is not liveness. A wedged head sat 3h10m with its own
//! status slot still reading `running` because the two facts shared one
//! field. `compute` is the single accessor for both: it
//! always returns the claim and the observation together, in one object, so
//! a caller cannot read one without the other.

use crate::host::pane::Pane;
use plexi_protocol::AgentState;

/// Read the pane's `status` slot (the agent-authored liveness claim), if one
/// has been written. The value is opaque to the host — an agent embeds its
/// own step token in it by convention (e.g. `"running:step-3"`); the host
/// never parses it, only reports it alongside its age.
fn claimed_state(pane: &Pane) -> Option<serde_json::Value> {
    let path = pane.slots()?.get("status")?;
    let value = std::fs::read_to_string(path).ok()?;
    let written_seconds_ago = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .map(|elapsed| elapsed.as_secs());
    Some(serde_json::json!({
        "value": value,
        "written_seconds_ago": written_seconds_ago,
    }))
}

/// True when `pid` names a live process. Best-effort: a `kill(pid, 0)` that
/// fails with `EPERM` (process exists, no permission) would misreport, but
/// every pid this module checks runs as the host's own user, so permission is
/// never the failure mode in practice.
///
/// `kill(pid, 0)` also succeeds for a zombie (exited, not yet reaped), so the
/// process state is read too. `waitid(WNOWAIT)` would answer only for the
/// host's own children; callers also ask about socket peers and other hosts.
#[cfg(unix)]
pub(crate) fn pid_is_alive(pid: u32) -> bool {
    pid != 0
        && unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        && !super::process_cleanup::process_is_zombie(pid)
}

/// Windows has no signal-0 probe. `OpenProcess` for the query-limited right
/// succeeds for a live process and for a zombie one whose handle is still
/// held, so the exit code is checked too: `STILL_ACTIVE` is the only answer
/// that counts as alive.
#[cfg(windows)]
pub(crate) fn pid_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: plain scalar arguments; a null return is the documented failure
    // signal and is checked before any use.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is live until the CloseHandle below; `exit_code` is a
    // local out-param.
    unsafe {
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

/// How long `pgrep -P` gets before the inventory is reported empty. The
/// liveness RPC is served on the host loop, so a hung pgrep must not hold it.
const PGREP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Direct children of `pid`, via `pgrep -P` — never `proc_listchildpids`,
/// which returns `EFAULT` on macOS 23.x/Sonoma (root `AGENTS.md` Traps).
fn child_pids_via_pgrep(pid: u32) -> Vec<u32> {
    child_pids_with("pgrep", pid, PGREP_LIMIT)
}

/// `pgrep` exits 1 with empty stdout when there are no children; that is
/// not a failure, just an empty inventory. A read-only probe, so any error
/// degrades to an empty inventory.
fn child_pids_with(pgrep: &str, pid: u32, limit: std::time::Duration) -> Vec<u32> {
    let run = plexi_distribution::bounded::Helper::new(pgrep)
        .arg("-P")
        .arg(pid.to_string())
        .run_any_exit("pgrep -P", limit);
    match run {
        Ok(exited) => String::from_utf8_lossy(&exited.output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(error) => {
            log::warn!("pane_liveness: pgrep -P {pid} failed: {error}");
            Vec::new()
        }
    }
}

/// Host-derived liveness observation. Never trusts any pane-authored value.
fn observed_state(pane: &Pane) -> serde_json::Value {
    match pane {
        Pane::Terminal(terminal) => {
            let shell_pid = terminal.backend.child_pid();
            let process_alive = !terminal.exited && pid_is_alive(shell_pid);
            let last_output_seconds_ago =
                terminal.last_pty_output_at.map(|at| at.elapsed().as_secs());
            let child_pids = if process_alive {
                child_pids_via_pgrep(shell_pid)
            } else {
                Vec::new()
            };
            let foreground_command = terminal
                .backend
                .foreground_pid()
                .filter(|fg| *fg != shell_pid as i32)
                .and_then(|fg| crate::host::shell::get_pid_name(fg as u32));
            serde_json::json!({
                "process_alive": process_alive,
                "last_output_seconds_ago": last_output_seconds_ago,
                "child_pids": child_pids,
                "foreground_command": foreground_command,
            })
        }
        Pane::View(view_pane) => {
            let (lifecycle, _) = view_pane.runtime.lifecycle();
            let process_alive = !matches!(lifecycle, "exited" | "failed" | "crashed");
            // App runtimes (in-process WASM/Python) have no OS child of their
            // own to inventory and no PTY output stream to time-stamp; a
            // future runtime with a real subprocess can extend this arm
            // without changing the shape callers see.
            serde_json::json!({
                "process_alive": process_alive,
                "last_output_seconds_ago": Option::<u64>::None,
                "child_pids": Vec::<u32>::new(),
                "foreground_command": Option::<String>::None,
            })
        }
        Pane::Portal(_) => serde_json::json!({
            "process_alive": false,
            "last_output_seconds_ago": Option::<u64>::None,
            "child_pids": Vec::<u32>::new(),
            "foreground_command": Option::<String>::None,
        }),
    }
}

/// Raise a typed `stale-claim` condition only when the caller supplied a
/// window (`--stale-after <s>` / a request field): no window means no
/// evaluation, never an invented default (per stint 0665's Ruling). Also
/// requires a claim to exist — an absent claim is a different condition,
/// not staleness — and requires the host to have an output timestamp to
/// compare against.
fn evaluate_stale_claim(
    claimed: &Option<serde_json::Value>,
    observed: &serde_json::Value,
    stale_after_secs: Option<u64>,
) -> Option<serde_json::Value> {
    let stale_after_secs = stale_after_secs?;
    claimed.as_ref()?;
    let idle_seconds = observed.get("last_output_seconds_ago")?.as_u64()?;
    if idle_seconds < stale_after_secs {
        return None;
    }
    log::info!(
        "pane_liveness: stale-claim raised: idle_seconds={idle_seconds} stale_after_seconds={stale_after_secs}"
    );
    Some(serde_json::json!({
        "idle_seconds": idle_seconds,
        "stale_after_seconds": stale_after_secs,
    }))
}

/// What the host's agent detector says about the pane's occupant, or `None`
/// when no agent is detected there (a plain shell, a view with no agent).
///
/// `in_turn` is true only for [`AgentState::Working`]. Every other state means
/// the agent is not currently doing work: it finished a turn, is waiting on
/// someone, or has stopped.
fn agent_activity(agent_state: Option<&AgentState>) -> Option<serde_json::Value> {
    let state = agent_state?;
    Some(serde_json::json!({
        "state": state.as_str(),
        "in_turn": *state == AgentState::Working,
    }))
}

/// Raise a typed `inactive_claim` condition when a `status` claim exists but
/// the host can see that nothing is acting on it: the pane's process is gone,
/// or the agent detector reports a state other than a working turn.
///
/// This is the worker that ends its turn and leaves `impl:working` in its
/// slot. The process is alive and the claim may be seconds old, so neither
/// `process_alive` nor `stale_claim` flags it; the agent's own lifecycle
/// report does. The host still never parses the claim: a caller holding a
/// claim that says finished or blocked reads this condition as agreement, and
/// a caller holding one that says working reads it as the contradiction it
/// is. With no detected agent and a live process the host has no second
/// opinion and raises nothing.
fn evaluate_inactive_claim(
    claimed: &Option<serde_json::Value>,
    observed: &serde_json::Value,
    agent_state: Option<&AgentState>,
) -> Option<serde_json::Value> {
    claimed.as_ref()?;
    let process_alive = observed
        .get("process_alive")
        .and_then(|alive| alive.as_bool());
    let reason = if process_alive == Some(false) {
        "process_exited"
    } else {
        match agent_state? {
            AgentState::Working => return None,
            AgentState::Idle => "agent_turn_ended",
            AgentState::Blocked | AgentState::NeedsYou => "agent_waiting",
            AgentState::Completed => "agent_completed",
            AgentState::Interrupted | AgentState::Failed | AgentState::ExitedUnreported => {
                "agent_stopped"
            }
        }
    };
    log::info!(
        "pane_liveness: inactive-claim raised: reason={reason} agent_state={:?}",
        agent_state.map(AgentState::as_str)
    );
    Some(serde_json::json!({
        "reason": reason,
        "agent_state": agent_state.map(AgentState::as_str),
    }))
}

/// The single accessor for a pane's liveness: the agent's own claim and the
/// host's observation, always together. `stale_after_secs` comes from
/// `plexi pane state --stale-after <secs>`; omit it (`None`) to skip
/// stale-claim evaluation entirely. `agent_activity` and `inactive_claim` need
/// no window: they compare the claim with the agent detector's current state.
pub fn compute(pane: &Pane, stale_after_secs: Option<u64>) -> serde_json::Value {
    let claimed = claimed_state(pane);
    let observed = observed_state(pane);
    let agent = pane.effective_agent();
    let agent_state = agent.as_ref().map(|agent| &agent.state);
    let stale = evaluate_stale_claim(&claimed, &observed, stale_after_secs);
    let inactive = evaluate_inactive_claim(&claimed, &observed, agent_state);
    log::info!(
        "pane_liveness: computed: claimed_present={} process_alive={} last_output_seconds_ago={} stale_claim={} agent_state={:?} inactive_claim={}",
        claimed.is_some(),
        observed["process_alive"],
        observed["last_output_seconds_ago"],
        stale.is_some(),
        agent_state.map(AgentState::as_str),
        inactive.is_some(),
    );
    serde_json::json!({
        "claimed_state": claimed,
        "observed_state": observed,
        "stale_claim": stale,
        "agent_activity": agent_activity(agent_state),
        "inactive_claim": inactive,
    })
}

/// Block until `pid`, a child of this process, has exited, leaving it unreaped
/// (`WNOWAIT`). Panics if that takes longer than the load-aware limit.
#[cfg(all(test, unix))]
pub(crate) fn wait_until_exited_unreaped(pid: u32) {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid out-parameter; WNOWAIT reaps nothing.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                break Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                break Err(error);
            }
        };
        let _ = sender.send(result);
    });
    receiver
        .recv_timeout(crate::testing::load_aware_timeout(
            std::time::Duration::from_secs(10),
        ))
        .unwrap_or_else(|error| panic!("pid {pid} did not exit: {error}"))
        .unwrap_or_else(|error| panic!("waitid for pid {pid}: {error}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1826: a child that exited but is not reaped still answers
    /// signal 0, and is not alive.
    #[cfg(unix)]
    #[test]
    fn an_exited_unreaped_child_is_not_alive() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let running = pid_is_alive(pid);
        child.kill().unwrap();
        wait_until_exited_unreaped(pid);
        let answers_signal_zero = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
        let zombie = pid_is_alive(pid);
        child.wait().unwrap();
        assert!(running, "a running child is alive");
        assert!(answers_signal_zero, "the child must still be a zombie here");
        assert!(!zombie, "a zombie read as alive");
        assert!(!pid_is_alive(pid), "a reaped child is not alive");
    }

    /// Stint 1626: a pgrep that hangs is stopped at its limit and the
    /// inventory comes back empty, instead of holding the host loop.
    #[cfg(unix)]
    #[test]
    fn a_hung_pgrep_returns_an_empty_inventory_at_its_limit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("pgrep");
        std::fs::write(&fake, "#!/bin/sh\nsleep 5\necho 4242\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        let pids = child_pids_with(
            fake.to_str().unwrap(),
            std::process::id(),
            std::time::Duration::from_millis(300),
        );
        assert!(pids.is_empty(), "{pids:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "hung pgrep held the caller for {:?}",
            started.elapsed()
        );
    }

    /// The real pgrep still lists a direct child.
    #[cfg(unix)]
    #[test]
    fn pgrep_lists_a_direct_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pids = child_pids_via_pgrep(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(pids.contains(&child.id()), "{pids:?} lacks {}", child.id());
    }

    #[test]
    fn stale_claim_absent_without_a_window() {
        let claimed = Some(serde_json::json!({"value": "running", "written_seconds_ago": 1}));
        let observed = serde_json::json!({"last_output_seconds_ago": 10_000});
        assert!(evaluate_stale_claim(&claimed, &observed, None).is_none());
    }

    #[test]
    fn stale_claim_absent_without_a_claim() {
        let observed = serde_json::json!({"last_output_seconds_ago": 10_000});
        assert!(evaluate_stale_claim(&None, &observed, Some(60)).is_none());
    }

    #[test]
    fn stale_claim_absent_when_output_is_recent() {
        let claimed = Some(serde_json::json!({"value": "running", "written_seconds_ago": 1}));
        let observed = serde_json::json!({"last_output_seconds_ago": 5});
        assert!(evaluate_stale_claim(&claimed, &observed, Some(60)).is_none());
    }

    fn working_claim() -> Option<serde_json::Value> {
        Some(serde_json::json!({"value": "impl:working", "written_seconds_ago": 1}))
    }

    #[test]
    fn inactive_claim_absent_while_the_agent_is_in_a_turn() {
        let observed = serde_json::json!({"process_alive": true});
        assert!(
            evaluate_inactive_claim(&working_claim(), &observed, Some(&AgentState::Working))
                .is_none()
        );
    }

    #[test]
    fn inactive_claim_absent_without_a_claim_or_without_an_agent() {
        let observed = serde_json::json!({"process_alive": true});
        assert!(evaluate_inactive_claim(&None, &observed, Some(&AgentState::Idle)).is_none());
        assert!(
            evaluate_inactive_claim(&working_claim(), &observed, None).is_none(),
            "a live pane with no detected agent gives the host no second opinion"
        );
    }

    #[test]
    fn inactive_claim_names_why_the_agent_is_not_working() {
        let observed = serde_json::json!({"process_alive": true});
        for (state, reason) in [
            (AgentState::Idle, "agent_turn_ended"),
            (AgentState::Blocked, "agent_waiting"),
            (AgentState::NeedsYou, "agent_waiting"),
            (AgentState::Completed, "agent_completed"),
            (AgentState::Interrupted, "agent_stopped"),
            (AgentState::Failed, "agent_stopped"),
            (AgentState::ExitedUnreported, "agent_stopped"),
        ] {
            let raised = evaluate_inactive_claim(&working_claim(), &observed, Some(&state))
                .expect("inactive-claim");
            assert_eq!(raised["reason"], reason);
            assert_eq!(raised["agent_state"], state.as_str());
        }
    }

    #[test]
    fn inactive_claim_raised_for_a_dead_process_even_with_no_agent() {
        let observed = serde_json::json!({"process_alive": false});
        let raised =
            evaluate_inactive_claim(&working_claim(), &observed, None).expect("inactive-claim");
        assert_eq!(raised["reason"], "process_exited");
        assert!(raised["agent_state"].is_null());
    }

    #[test]
    fn agent_activity_marks_only_a_working_agent_as_in_turn() {
        assert!(agent_activity(None).is_none());
        assert_eq!(
            agent_activity(Some(&AgentState::Working)).expect("activity")["in_turn"],
            true
        );
        let idle = agent_activity(Some(&AgentState::Idle)).expect("activity");
        assert_eq!(idle["state"], "idle");
        assert_eq!(idle["in_turn"], false);
    }

    #[test]
    fn stale_claim_raised_when_output_exceeds_the_window() {
        let claimed = Some(serde_json::json!({"value": "running", "written_seconds_ago": 1}));
        let observed = serde_json::json!({"last_output_seconds_ago": 11_400});
        let stale = evaluate_stale_claim(&claimed, &observed, Some(60)).expect("stale-claim");
        assert_eq!(stale["idle_seconds"], 11_400);
        assert_eq!(stale["stale_after_seconds"], 60);
    }
}
