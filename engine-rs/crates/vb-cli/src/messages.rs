//! Refusal / status message builders pinning the STABLE CLI contract
//! (oracle: `vb.ts` verb bodies + `arbitration.ts` + `docs/vb-cli.md`,
//! asserted by `sandbox/test/cli.test.ts`).
//!
//! Every builder returns a [`CliError`] carrying the exact exit code the TS
//! path reports: 2 base mismatch/upgrade, 3 disk floor, 4 workspace
//! conflict, 5 already running, 6 protocol mismatch, 1 for gates/errors.
//! They are pure string work — a real [`crate::dispatch::VmCommand`]
//! implementation returns these from its methods and the top-level handler
//! prints `error: <message>` and exits with the code.

use alloc::format;
use alloc::string::{String, ToString};

use crate::exit::{CliError, ExitCode};
use crate::validate::ConflictKind;

/// The `vb ls` empty-state hint (asserted: exit 0, output contains
/// `no vms`).
pub fn no_vms_hint() -> String {
    "no vms — create one: vb create <id> --workspace <dir>".to_string()
}

/// The `vb stop` no-op line (asserted: exit 0, output contains
/// `not running`).
pub fn stop_noop(id: &str) -> String {
    format!("vm '{id}' not running (no-op)")
}

/// The `vm '…' is already <state>` refusal (exit 5) — `vb.ts` `verbStart`,
/// including the worker pid suffix when known.
pub fn refuse_already_running(id: &str, state: &str, worker_pid: Option<u64>) -> CliError {
    let pid = match worker_pid {
        Some(p) => format!(" (worker pid {p})"),
        None => String::new(),
    };
    CliError::with_code(
        ExitCode::AlreadyRunning,
        format!("vm '{id}' is already {state}{pid}"),
    )
}

/// `vb.ts` `verbRebuild` running refusal (exit 5).
pub fn refuse_rebuild_running(id: &str, state: &str) -> CliError {
    CliError::with_code(
        ExitCode::AlreadyRunning,
        format!("vm '{id}' is {state}; refusing to rebuild a running VM (use --force to stop it first)"),
    )
}

/// `vb.ts` `verbRm` running refusal (exit 5).
pub fn refuse_remove_running(id: &str, state: &str) -> CliError {
    CliError::with_code(
        ExitCode::AlreadyRunning,
        format!("vm '{id}' is {state}; refusing to delete a running VM (use --force)"),
    )
}

/// M6-R1 destructive-op data preservation refusal (exit 1). The last shutdown
/// path could not confirm the final guest→host sync, so the workspace disk may
/// hold the only copy of recent guest edits; the VM dir (and its recoverable
/// disks) stay untouched until an explicit override.
pub fn refuse_uncertain_sync(id: &str, detail: &str) -> CliError {
    CliError::generic(format!(
        "vm '{id}': {detail}; the final guest-edit sync is unconfirmed and the workspace disk may hold unsynced edits. \
         Refusing to destroy (VM dir preserved). Establish a clean stop first, or override with --force-after-uncertain-sync"
    ))
}

/// The `ssh` state gate — `vb.ts` `verbSsh`: "start it first" (exit 1).
pub fn refuse_not_running(id: &str, state_line: &str) -> CliError {
    CliError::generic(format!("vm '{id}' is {state_line} — start it first"))
}

/// Base-image hash mismatch refusal (exit 2) — `verbStart` when
/// `verifyBaseImage` fails; the message names the override.
pub fn refuse_base_mismatch(reason: &str, id: &str) -> CliError {
    CliError::with_code(
        ExitCode::BaseMismatch,
        format!(
            "base image check failed: {reason} — run 'vb rebuild {id}' to adopt the current base, or --allow-base-mismatch to keep the registered base"
        ),
    )
}

/// Base-upgrade-available refusal (CUJ 4, exit 2): the images changed since
/// the VM was registered, so start refuses and names rebuild + the override
/// (both substrings asserted by `cli.test.ts`).
pub fn refuse_base_upgrade(upgrade_desc: &str, id: &str, base_hash12: &str) -> CliError {
    CliError::with_code(
        ExitCode::BaseMismatch,
        format!(
            "base upgrade available ({upgrade_desc}): vm '{id}' is registered to base {base_hash12} — run 'vb rebuild {id}' to adopt the current base, or --allow-base-mismatch to keep the registered base"
        ),
    )
}

/// Workspace conflict / nesting refusal (exit 4) — `arbitration.ts`
/// `checkWorkspaceUniqueness`.
pub fn refuse_workspace_conflict(
    requested: &str,
    other_id: &str,
    other_workspace: &str,
    kind: ConflictKind,
) -> CliError {
    let relation = match kind {
        ConflictKind::Equal => "is the same dir as",
        ConflictKind::Nested => "nests/contains",
    };
    CliError::with_code(
        ExitCode::WorkspaceConflict,
        format!(
            "workspace '{requested}' {relation} vm '{other_id}' (workspace '{other_workspace}'); VMs must use disjoint host directories"
        ),
    )
}

/// Free-disk floor refusal (exit 3) — `arbitration.ts` `checkFreeDisk`
/// (10 GiB default floor + overlay growth reserve).
pub fn refuse_disk_floor(state_dir: &str, free_gib: f64, floor_gib: f64, overlay_gib: f64) -> CliError {
    let needed = floor_gib + overlay_gib;
    CliError::with_code(
        ExitCode::DiskFloor,
        format!(
            "insufficient free disk on {state_dir}: {free_gib:.2} GiB free, need >= {needed:.2} GiB ({floor_gib:.2} GiB floor + {overlay_gib:.2} GiB overlay growth reserve)"
        ),
    )
}

/// The interactive gate fails closed when stdin is not a TTY (exit 1) —
/// `vb.ts` `confirm`; `--yes` is the non-interactive path.
pub fn refuse_gate_not_tty(question: &str) -> CliError {
    CliError::generic(format!(
        "{question} — refusing: stdin is not a TTY (pass --yes to confirm non-interactively)"
    ))
}

/// Worker protocol-version mismatch (exit 6) — `vm.stop` stays available as
/// the escape hatch; every other RPC throws this.
pub fn protocol_mismatch(msg: &str) -> CliError {
    CliError::with_code(ExitCode::ProtocolMismatch, msg.to_string())
}

/// The `__sshbridge` data-path failure, one clean line (exit 1; the
/// top-level handler prefixes `error: `, giving the asserted
/// `error: ssh bridge: connect ENOENT` shape).
pub fn bridge_error(cause: &str) -> CliError {
    CliError::generic(format!("ssh bridge: {cause}"))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn hints_match_oracle_shapes() {
        assert_eq!(
            no_vms_hint(),
            "no vms — create one: vb create <id> --workspace <dir>"
        );
        assert_eq!(stop_noop("t1"), "vm 't1' not running (no-op)");
    }

    #[test]
    fn already_running_codes_and_shapes() {
        let e = refuse_already_running("t1", "running", Some(1234));
        assert_eq!(e.code, ExitCode::AlreadyRunning);
        assert_eq!(e.message, "vm 't1' is already running (worker pid 1234)");
        assert_eq!(
            refuse_already_running("t1", "starting", None).message,
            "vm 't1' is already starting"
        );
    }

    #[test]
    fn rebuild_rm_running_refusals() {
        let e = refuse_rebuild_running("t1", "stopping");
        assert_eq!(e.code, ExitCode::AlreadyRunning);
        assert!(e.message.contains("refusing to rebuild a running VM (use --force"));
        let e = refuse_remove_running("t1", "running");
        assert_eq!(e.code, ExitCode::AlreadyRunning);
        assert!(e.message.contains("refusing to delete a running VM (use --force)"));
    }

    #[test]
    fn base_refusals_name_both_paths() {
        let e = refuse_base_mismatch("hash mismatch", "t1");
        assert_eq!(e.code, ExitCode::BaseMismatch);
        assert!(e.message.contains("vb rebuild 't1'") || e.message.contains("vb rebuild t1"));
        assert!(e.message.contains("--allow-base-mismatch"));
        let e = refuse_base_upgrade("images v2", "tu", "0123456789ab");
        assert_eq!(e.code, ExitCode::BaseMismatch);
        assert!(e.message.contains("vb rebuild") && e.message.contains("--allow-base-mismatch"));
        assert!(e.message.contains("registered to base 0123456789ab"));
    }

    #[test]
    fn workspace_conflict_exit_4() {
        let e = refuse_workspace_conflict("/a/ws", "t2", "/a/ws", ConflictKind::Equal);
        assert_eq!(e.code, ExitCode::WorkspaceConflict);
        assert!(e.message.contains("is the same dir as vm 't2'"));
        let e = refuse_workspace_conflict("/a/ws/x", "t2", "/a/ws", ConflictKind::Nested);
        assert!(e.message.contains("nests/contains vm 't2'"));
        assert!(e.message.contains("disjoint host directories"));
    }

    #[test]
    fn disk_floor_and_gate() {
        let e = refuse_disk_floor("/state", 4.25, 10.0, 0.5);
        assert_eq!(e.code, ExitCode::DiskFloor);
        assert!(e.message.contains("4.25 GiB free, need >= 10.50 GiB"), "{}", e.message);
        let e = refuse_gate_not_tty("create vm 't3'?");
        assert_eq!(e.code, ExitCode::Generic);
        assert!(e.message.contains("not a TTY") && e.message.contains("--yes"));
    }

    #[test]
    fn bridge_and_protocol() {
        let e = bridge_error("connect ENOENT");
        assert_eq!(e.code, ExitCode::Generic);
        assert_eq!(e.message, "ssh bridge: connect ENOENT");
        assert_eq!(
            protocol_mismatch("protocol mismatch: got v1, need v2").code,
            ExitCode::ProtocolMismatch
        );
    }
}
