//! Process-group signalling for the force-stop ladder (unix only).
//!
//! tokio's `Child::kill()` signals a *single* process (SIGKILL on unix)
//! and `Child::start_kill()` likewise; neither can signal a process
//! *group*. QEMU is spawned with `process_group(0)` (its own group,
//! pgid == child pid) so force-stop reaches every process QEMU may have
//! started in the group. The only way to signal a group without pulling
//! in libc/nix (not in the allowed dependency set) is a raw `kill(2)`
//! declaration — this is the single `unsafe` boundary in the crate
//! (documented RS-07 deviation: the workspace forbids `unsafe_code`, this
//! standalone manifest re-declares it as `warn` and confines unsafe to
//! [`kill_group`] below).
//!
//! Signal numbers: SIGTERM = 15, SIGKILL = 9 — fixed by POSIX for every
//! unix platform (Linux, macOS); no platform-specific values involved.

/// POSIX SIGTERM (graceful-terminate request; default action: terminate).
#[cfg(unix)]
pub(crate) const SIGTERM: i32 = 15;

/// POSIX SIGKILL (uncatchable termination).
#[cfg(unix)]
pub(crate) const SIGKILL: i32 = 9;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Send `sig` to the process group whose group leader has pid `pgid`
/// (negative pid = process group, per kill(2)).
///
/// `pgid` must be the pid of a live process spawned with
/// `process_group(0)` (the QEMU child). Returns `Err` carrying the OS
/// error when the call fails — e.g. `ESRCH` when the group is already
/// gone, which the force-stop ladder treats as "nothing left to kill"
/// (the subsequent `wait()` stays the source of truth for the exit).
#[cfg(unix)]
#[allow(unsafe_code)]
pub(crate) fn kill_group(pgid: u32, sig: i32) -> std::io::Result<()> {
    let pid = i32::try_from(pgid).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("pid {pgid} outside kill(2) pid_t range"),
        )
    })?;
    // SAFETY (documented RS-07 deviation): `kill(2)` with a negative pid
    // signals process group `pid`. The signal numbers are POSIX-fixed,
    // `pid` was range-checked above, and `pgid` is the pid tokio reported
    // for the child this crate spawned with `process_group(0)` — so the
    // only hazard (signalling an unintended group) is unreachable here.
    let rc = unsafe { kill(-pid, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}