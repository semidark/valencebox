// Reconcile decisions — the pure guard/decision half of
// `sandbox/src/core/registry.ts` (`reconcile`, `QemuProcess`, the reaped /
// foreign / recorded / skipped report shape).
//
// Contracts CD-11 (reconcile matches VM-dir paths in QEMU argv — NEVER the
// nonce — checks worker liveness, boot-generation marker presence, staged
// binary identity and available UID; preserves readable last-exit and only
// writes `reaped` when that read fails; refuses foreign/uncertain identity)
// and LIFE-01 (QEMU survives worker crash; reconcile owns reaping; foreign
// processes are never killed).
//
// The process enumeration, `realpath` staged-binary resolution, uid probe and
// last-exit reads are INJECTED observations (`QemuProcess` rows, per-process
// `staged_binary` flags, etc.). This module decides: which QEMU argv entries
// belong to which VM (by dir path), which orphans pass every reap guard, and
// which unclean-host-shutdown reasons to record. It performs no kills and no
// file writes.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use vb_model::domain::{StopReason, VmState};

use crate::derive::is_worker_state;
use crate::marker::BootMarker;

/// A live QEMU process observation (`registry.ts` `QemuProcess`). `uid` is
/// `None` where the platform probe cannot tell (Linux reads `/proc/<pid>` —
/// absent on error; macOS supplies it from `ps -o uid=`; the win32 WMI probe
/// cannot — `uid` stays `None` there, and the uid guard then sees two unknown
/// sides, which is not "foreign").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemuProcess {
    pub pid: u32,
    pub uid: Option<u32>,
    /// Space-joined argv (`cmdline` in the TS matcher).
    pub cmdline: String,
    /// argv elements (`args`), used by the staged-binary guard.
    pub args: Vec<String>,
}

/// Final path element across BOTH separators (`/` POSIX, `\` win32 —
/// including canonical/verbatim `\\?\` paths). H-20: the basename must be
/// extracted BEFORE any suffix handling, or dots in parent dirs
/// (`C:\Users\j.doe\...`) are mistaken for the `.exe` split point.
fn path_basename(arg: &str) -> &str {
    arg.rsplit(['/', '\\']).next().unwrap_or("")
}

/// True when `arg` looks like a QEMU binary name — the pure part of
/// `QEMU_ARG_RE` `/(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/`: the final path
/// element is `qemu-system-<arch>` with an optional `.exe` suffix.
pub fn is_qemu_binary_arg(arg: &str) -> bool {
    // H-20: basename first, THEN the optional `.exe`. The old
    // `arg.split_once('.')` split on the first dot ANYWHERE, so a dotted
    // parent dir (`C:\Users\j.doe\stage\qemu-system-x86_64.exe`) consumed
    // the split before the basename existed and the charset check rejected
    // the still-`.exe`-attached name.
    let base = path_basename(arg);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    base.starts_with("qemu-system-")
        && base.len() > "qemu-system-".len()
        && base["qemu-system-".len()..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// First-match owner lookup: `registry.ts:799` `entries.find((e) =>
/// p.cmdline.includes(vmDir(e.id) + path.sep))`. Returns the index of the
/// first VM whose `vm_dir` (+ `sep`) appears in the cmdline. The dir path —
/// content-addressed, not guessable by a bystander — is the identity; the
/// nonce never leaves the pidfile so it can never be the matcher (CD-11).
pub fn match_owner(cmdline: &str, vms: &[&str], sep: char) -> Option<usize> {
    vms.iter()
        .position(|vm_dir| cmdline.contains(&format!("{vm_dir}{sep}")))
}

/// The staged-binary guard per argv element (`registry.ts:825-836`): `arg`
/// must (a) name a `qemu-system-*` binary, (b) be an absolute path
/// (`path.isAbsolute(a)`), and (c) resolve to a file inside the staged
/// platform dir — `fs.realpathSync(a) === path.join(stagedDir,
/// path.basename(a))`. `resolved` is the injected realpath result
/// (`None` = could not resolve — fails the guard).
pub fn is_staged_binary_arg(arg: &str, staged_dir: Option<&str>, resolved: Option<&str>) -> bool {
    if !is_qemu_binary_arg(arg) || !is_absolute_path(arg) {
        return false;
    }
    let staged = match staged_dir {
        Some(s) => s,
        None => return false,
    };
    if staged.is_empty() {
        return false;
    }
    match resolved {
        Some(r) => {
            let basename = path_basename(arg);
            // H-20: separator-agnostic equality. The canonicalized staged dir
            // and the injected realpath carry native separators (`\` on
            // win32, including inside `\\?\` verbatim prefixes), so the
            // literal `format!("{staged}/{basename}")` join never matched
            // there. Compare `/`-and-`\`-split components instead.
            staged_path_eq(staged, basename, r)
        }
        None => false,
    }
}

/// `staged_dir + basename == resolved`, compared component-wise across both
/// separators (H-20): empty components are dropped (leading `//`, `\\?\`
/// verbatim prefixes, trailing separators), so the comparison is the pure
/// stand-in for the oracle's `path.join(stagedDir, path.basename(a)) ===
/// realpath(a)` on native-canonicalized inputs.
fn staged_path_eq(staged_dir: &str, basename: &str, resolved: &str) -> bool {
    let mut it = resolved.split(['/', '\\']).filter(|c| !c.is_empty());
    for comp in staged_dir.split(['/', '\\']).filter(|c| !c.is_empty()) {
        if it.next() != Some(comp) {
            return false;
        }
    }
    it.next() == Some(basename) && it.next().is_none()
}

/// `path.isAbsolute`: POSIX leading `/`, win32 leading `\` or `<drive>:`.
fn is_absolute_path(arg: &str) -> bool {
    arg.starts_with('/')
        || arg.starts_with('\\')
        || (arg.len() >= 3 && arg.as_bytes()[0].is_ascii_alphabetic() && arg.as_bytes()[1] == b':')
}

/// Why an orphan-reap was refused (CD-11 guards, registry.ts:805-840).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReapSkip {
    /// The VM's derived state is starting/running/stopping — a live worker
    /// owns it; reconcile never touches it.
    WorkerLive,
    /// The `boot-generation` marker file is missing: refuse to reap (a
    /// marker is required before reaping).
    NoBootMarker,
    /// The QEMU row's uid differs from the reconciler's (and both are known).
    ForeignUid,
    /// No argv element resolves to the staged QEMU binary (or the staged dir
    /// is unavailable): refuse — this could be an unrelated QEMU.
    NotStagedBinary,
    /// `reap: false` was passed (e.g. `vb ls` triggers a scan-only pass).
    ReapDisabled,
}

/// The reap verdict for one QEMU row matched to a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReapVerdict {
    /// Every guard passed: the orphan is reaped (the table records `reaped`
    /// and, only if the last-exit read failed, `recorded(reaped)`).
    Reap,
    Reject(ReapSkip),
}

/// Injected facts one row's reap guard needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReapInputs {
    /// Derived vm state (worker liveness is carried inside the state).
    pub state: VmState,
    /// Parsed `boot-generation` marker (None = marker missing/unreadable).
    pub marker: Option<BootMarker>,
    pub proc_uid: Option<u32>,
    pub own_uid: Option<u32>,
    /// Whether some argv element resolves to the staged QEMU binary — the
    /// injected *result* of `is_staged_binary_arg` over the args (the native
    /// layer computes the per-arg realpath; the pure port takes the boolean).
    pub staged_binary_present: bool,
    pub reap: bool,
}

/// The reap guard order (registry.ts:805-840) — one table reproducing the TS
/// sequence of `continue`-guards.
pub fn decide_reap(inputs: &ReapInputs) -> ReapVerdict {
    if is_worker_state(inputs.state) {
        return ReapVerdict::Reject(ReapSkip::WorkerLive);
    }
    if inputs.marker.is_none() {
        return ReapVerdict::Reject(ReapSkip::NoBootMarker);
    }
    if let (Some(p), Some(o)) = (inputs.proc_uid, inputs.own_uid) {
        if p != o {
            return ReapVerdict::Reject(ReapSkip::ForeignUid);
        }
    }
    if !inputs.staged_binary_present {
        return ReapVerdict::Reject(ReapSkip::NotStagedBinary);
    }
    if !inputs.reap {
        return ReapVerdict::Reject(ReapSkip::ReapDisabled);
    }
    ReapVerdict::Reap
}

/// "Mark the reason unless a more specific hint already exists"
/// (`registry.ts:847-856`): the `reaped` last-exit is written only when the
/// existing `state/last-exit` read failed. `last_exit_readable` is the
/// injected result of that read.
pub fn record_reaped_reason(last_exit_readable: bool) -> bool {
    !last_exit_readable
}

/// Unclean-host-shutdown reason decision (`registry.ts:859-882`) for a
/// `stopped(worker-crash)` entry with no matched QEMU:
///
///   | marker view                  | reason written   |
///   |------------------------------|------------------|
///   | unread (`None`) or `Missing` | `unknown`        |
///   | booted (`marker !== never`)  | `host-shutdown`  |
///   | `never`                      | none (plain stop)|
pub fn unclean_reason(marker: Option<&BootMarker>) -> Option<StopReason> {
    match marker {
        None => Some(StopReason::Unknown),
        Some(BootMarker::Never) => None,
        Some(BootMarker::Booted { .. }) => Some(StopReason::HostShutdown),
        Some(BootMarker::Missing) => Some(StopReason::Unknown),
    }
}

/// One VM's reconcile input view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmView<'a> {
    pub id: &'a str,
    /// The VM dir path used for argv matching (`paths.vmDir(id)`).
    pub vm_dir: &'a str,
    /// Derived state (`Registry.status()`), which carries worker liveness.
    pub state: VmState,
    /// Derived `stopped` reason (the `worker-crash` guard needs it).
    pub stopped_reason: Option<StopReason>,
    pub marker: Option<BootMarker>,
    /// Whether `state/last-exit` reads successfully (drives `recorded(reaped)`).
    pub last_exit_readable: bool,
}

/// The reconcile report (`registry.ts` `ReconcileReport`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileOutcomes {
    /// Orphaned QEMUs killed: (vm id, pid).
    pub reaped: Vec<(String, u32)>,
    /// QEMUs matching no VM dir — reported, NEVER killed (LIFE-01: foreign
    /// processes are not ours to touch).
    pub foreign: Vec<(u32, String)>,
    /// last-exit reasons written by this pass.
    pub recorded: Vec<(String, StopReason)>,
    /// Guard refusals: (vm id, why).
    pub skipped: Vec<(String, ReapSkip)>,
}

/// Run one reconcile pass over injected entries and process rows.
///
/// `staged_status` is aligned with `procs`: whether each process runs the
/// staged QEMU binary (native layer computed `realpath` per argv element).
/// `own_uid` is the reconciler's uid, `reap` the scan vs kill switch, `sep`
/// the OS path separator (`path.sep` in the TS join).
pub fn run_reconcile(
    vms: &[VmView],
    procs: &[QemuProcess],
    staged_status: &[bool],
    own_uid: Option<u32>,
    reap: bool,
    sep: char,
) -> ReconcileOutcomes {
    assert_eq!(procs.len(), staged_status.len(), "one staged flag per process");
    let mut out = ReconcileOutcomes::default();
    let mut matched: Vec<bool> = vec![false; vms.len()];
    let dirs: Vec<&str> = vms.iter().map(|v| v.vm_dir).collect();

    for (p, staged) in procs.iter().zip(staged_status.iter()) {
        let Some(idx) = match_owner(&p.cmdline, &dirs, sep) else {
            out.foreign.push((p.pid, p.cmdline.clone()));
            continue;
        };
        matched[idx] = true;
        let vm = &vms[idx];
        let verdict = decide_reap(&ReapInputs {
            state: vm.state,
            marker: vm.marker.clone(),
            proc_uid: p.uid,
            own_uid,
            staged_binary_present: *staged,
            reap,
        });
        match verdict {
            ReapVerdict::Reap => {
                out.reaped.push((vm.id.to_string(), p.pid));
                if record_reaped_reason(vm.last_exit_readable) {
                    out.recorded.push((vm.id.to_string(), StopReason::Reaped));
                }
            }
            ReapVerdict::Reject(why) => {
                out.skipped.push((vm.id.to_string(), why));
            }
        }
    }

    // Unclean host shutdown: dead worker, no QEMU, no exit hint
    // (registry.ts:859-882).
    for (idx, vm) in vms.iter().enumerate() {
        if matched[idx] {
            continue;
        }
        if vm.state != VmState::Stopped || vm.stopped_reason != Some(StopReason::WorkerCrash) {
            continue;
        }
        if let Some(reason) = unclean_reason(vm.marker.as_ref()) {
            out.recorded.push((vm.id.to_string(), reason));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, cmdline: &str) -> QemuProcess {
        QemuProcess {
            pid,
            uid: None,
            cmdline: cmdline.to_string(),
            args: cmdline.split(' ').map(str::to_string).collect(),
        }
    }

    #[test]
    fn qemu_binary_arg_matcher() {
        assert!(is_qemu_binary_arg("qemu-system-x86_64"));
        assert!(is_qemu_binary_arg("/opt/vb/resources/qemu/linux/qemu-system-x86_64"));
        assert!(is_qemu_binary_arg("C:\\qemu\\qemu-system-aarch64.exe"));
        assert!(is_qemu_binary_arg("qemu-system-aarch64.exe"));
        assert!(!is_qemu_binary_arg("qemu-img"));
        assert!(!is_qemu_binary_arg("libqemu-system.so"));
        assert!(!is_qemu_binary_arg("qemu-system-"));
        assert!(!is_qemu_binary_arg("qemu-system-X86"));
    }

    #[test]
    fn owner_match_is_dir_path_based() {
        let vms = ["/state/vms/vm-a", "/state/vms/vm-b"];
        // The dir + separator must appear in argv (matches the TS join).
        assert_eq!(
            match_owner("/opt/qemu -drive file=/state/vms/vm-b/overlay.qcow2", &vms, '/'),
            Some(1)
        );
        // First match wins.
        assert_eq!(
            match_owner(
                "-drive file=/state/vms/vm-a/overlay.qcow2 -drive file=/state/vms/vm-b/overlay.qcow2",
                &vms,
                '/'
            ),
            Some(0)
        );
        // A prefix that is NOT a dir boundary does not match (the `+ sep`
        // guard): "vm-balt" is not "vm-b".
        assert_eq!(match_owner("/state/vms/vm-balt-overlay.qcow2", &vms, '/'), None);
        assert_eq!(match_owner("unrelated", &vms, '/'), None);
    }

    #[test]
    fn reap_guard_order_table() {
        let marker = Some(BootMarker::Booted {
            generation: "g".to_string(),
            boot_tag: None,
        });
        let base = ReapInputs {
            state: VmState::Stopped,
            marker: marker.clone(),
            proc_uid: Some(1000),
            own_uid: Some(1000),
            staged_binary_present: true,
            reap: true,
        };
        // Worker live beats everything.
        let mut live = base.clone();
        live.state = VmState::Running;
        assert_eq!(decide_reap(&live), ReapVerdict::Reject(ReapSkip::WorkerLive));
        // Missing marker refuses.
        let mut no_marker = base.clone();
        no_marker.marker = None;
        assert_eq!(decide_reap(&no_marker), ReapVerdict::Reject(ReapSkip::NoBootMarker));
        // Foreign uid refuses.
        let mut foreign = base.clone();
        foreign.proc_uid = Some(4242);
        assert_eq!(decide_reap(&foreign), ReapVerdict::Reject(ReapSkip::ForeignUid));
        // Either unknown uid is not "foreign" (like the TS `!==` on both
        // known values).
        let mut one_unknown = base.clone();
        one_unknown.own_uid = None;
        assert_eq!(decide_reap(&one_unknown), ReapVerdict::Reap);
        // Not the staged binary refuses.
        let mut not_staged = base.clone();
        not_staged.staged_binary_present = false;
        assert_eq!(decide_reap(&not_staged), ReapVerdict::Reject(ReapSkip::NotStagedBinary));
        // Scan-only pass.
        let mut scan = base.clone();
        scan.reap = false;
        assert_eq!(decide_reap(&scan), ReapVerdict::Reject(ReapSkip::ReapDisabled));
    }

    #[test]
    fn staged_binary_resolution() {
        // Absolute staged path resolving into the staged dir passes.
        assert!(is_staged_binary_arg(
            "/staged/qemu-system-x86_64",
            Some("/staged"),
            Some("/staged/qemu-system-x86_64")
        ));
        // Wrong resolved target (e.g. a symlinked other binary) fails.
        assert!(!is_staged_binary_arg(
            "/staged/qemu-system-x86_64",
            Some("/staged"),
            Some("/other/qemu-system-x86_64")
        ));
        // Unresolvable args are never staged.
        assert!(!is_staged_binary_arg(
            "/staged/qemu-system-x86_64",
            Some("/staged"),
            None
        ));
        // Missing staged dir fails everything.
        assert!(!is_staged_binary_arg("/staged/qemu", None, Some("/staged/qemu")));
        // A relative argv element is never a staged binary (path.isAbsolute).
        assert!(!is_staged_binary_arg(
            "qemu-system-x86_64",
            Some("/staged"),
            Some("/staged/qemu-system-x86_64")
        ));
    }

    #[test]
    fn qemu_binary_arg_windows_paths_with_dots_and_backslashes() {
        // H-20 regression: the basename must be extracted across
        // `['/', '\\']` BEFORE the `.exe` suffix is considered — dots in
        // parent dirs (`j.doe`) used to consume the `split_once('.')` split
        // and the backslash-joined name was then rejected.
        assert!(is_qemu_binary_arg(r"C:\Users\j.doe\stage\qemu-system-x86_64.exe"));
        assert!(is_qemu_binary_arg(r"C:\j.doe\qemu-system-aarch64.exe"));
        assert!(is_qemu_binary_arg("/opt/j.doe/qemu-system-x86_64"));
        assert!(is_qemu_binary_arg(r"dir.exe\qemu-system-x86_64.exe"));
        assert!(is_qemu_binary_arg(r"\\?\C:\j.doe\stage\qemu-system-x86_64.exe"));
        // Still rejected: a second `.exe` (only one optional suffix),
        // non-lowercase arch, empty arch part.
        assert!(!is_qemu_binary_arg("qemu-system-x86_64.exe.exe"));
        assert!(!is_qemu_binary_arg(r"C:\j.doe\qemu-system-X86.exe"));
        assert!(!is_qemu_binary_arg(r"C:\j.doe\qemu-system-.exe"));
    }

    #[test]
    fn staged_binary_arg_is_separator_agnostic() {
        // H-20 regression: win32 canonical paths use `\` (and `\\?\`
        // verbatim prefixes); the old literal `{staged}/{basename}` join
        // never matched them.
        assert!(is_staged_binary_arg(
            r"C:\stage\qemu-system-x86_64.exe",
            Some(r"C:\stage"),
            Some(r"C:\stage\qemu-system-x86_64.exe")
        ));
        assert!(is_staged_binary_arg(
            r"\\?\C:\stage\qemu-system-x86_64.exe",
            Some(r"\\?\C:\stage"),
            Some(r"\\?\C:\stage\qemu-system-x86_64.exe")
        ));
        // Mixed separators between the two injected sides still compare
        // equal (component-wise); a trailing sep on the staged dir is
        // tolerated; a root staged dir matches a root-level file.
        assert!(is_staged_binary_arg(
            r"C:\stage\qemu-system-x86_64.exe",
            Some("C:/stage"),
            Some(r"C:\stage\qemu-system-x86_64.exe")
        ));
        assert!(is_staged_binary_arg(
            "/staged/qemu-system-x86_64",
            Some("/staged/"),
            Some("/staged/qemu-system-x86_64")
        ));
        assert!(is_staged_binary_arg(
            "/qemu-system-x86_64",
            Some("/"),
            Some("/qemu-system-x86_64")
        ));
        // A resolved path outside the staged dir still fails.
        assert!(!is_staged_binary_arg(
            r"C:\stage\qemu-system-x86_64.exe",
            Some(r"C:\stage"),
            Some(r"C:\other\qemu-system-x86_64.exe")
        ));
        // An empty staged dir is not a directory: refuse.
        assert!(!is_staged_binary_arg(
            "/qemu-system-x86_64",
            Some(""),
            Some("/qemu-system-x86_64")
        ));
    }

    #[test]
    fn unclean_reason_table() {
        assert_eq!(unclean_reason(None), Some(StopReason::Unknown));
        assert_eq!(
            unclean_reason(Some(&BootMarker::Booted {
                generation: "g".into(),
                boot_tag: Some("abc".into()),
            })),
            Some(StopReason::HostShutdown)
        );
        // A `never` marker means nothing ever booted: clean plain stop, no
        // unclean reason is recorded (registry.ts:875 skip).
        assert_eq!(unclean_reason(Some(&BootMarker::Never)), None);
    }

    #[test]
    fn record_reaped_only_when_hint_missing() {
        assert!(record_reaped_reason(false)); // read failed → write "reaped"
        assert!(!record_reaped_reason(true)); // readable hint preserved
    }

    #[test]
    fn full_pass_reaps_guarded_foreign_untouched() {
        let vms = [
            VmView {
                id: "vm-a",
                vm_dir: "/s/vms/vm-a",
                state: VmState::Running, // live worker
                stopped_reason: None,
                marker: None,
                last_exit_readable: true,
            },
            VmView {
                id: "vm-b",
                vm_dir: "/s/vms/vm-b",
                state: VmState::Stopped,
                stopped_reason: Some(StopReason::WorkerCrash),
                marker: Some(BootMarker::Booted {
                    generation: "g".into(),
                    boot_tag: None,
                }),
                last_exit_readable: false, // no hint → reconcile writes "reaped"
            },
            VmView {
                id: "vm-c",
                vm_dir: "/s/vms/vm-c",
                state: VmState::Stopped,
                stopped_reason: Some(StopReason::WorkerCrash),
                marker: Some(BootMarker::Never), // clean, nothing recorded
                last_exit_readable: false,
            },
            VmView {
                id: "vm-d",
                vm_dir: "/s/vms/vm-d",
                state: VmState::Stopped,
                stopped_reason: Some(StopReason::WorkerCrash),
                marker: None, // missing marker → "unknown" (CD-11)
                last_exit_readable: false,
            },
        ];
        let procs = [
            proc(111, "/staged/qemu-system-x86_64 -drive file=/s/vms/vm-a/overlay.qcow2"),
            proc(222, "/staged/qemu-system-x86_64 -drive file=/s/vms/vm-b/overlay.qcow2"),
            proc(333, "/usr/bin/python3 -m http.server"), // foreign
        ];
        // vm-a and vm-b run the staged binary; vm-c/vm-d have no QEMU.
        let staged = [true, true, false];
        let out = run_reconcile(&vms, &procs, &staged, Some(1000), true, '/');

        // vm-a: live owner → skipped "worker live" (LIFE-01: touch nothing).
        assert!(out.skipped.iter().any(|(id, why)| id == "vm-a" && *why == ReapSkip::WorkerLive));
        // vm-b: every guard passes → reaped + recorded(reaped) (no hint).
        assert_eq!(out.reaped, vec![("vm-b".to_string(), 222)]);
        assert!(out.recorded.contains(&("vm-b".to_string(), StopReason::Reaped)));
        // vm-d: no QEMU, no marker → "unknown".
        assert!(out.recorded.contains(&("vm-d".to_string(), StopReason::Unknown)));
        // vm-c: QEMU-free stale stop with `never` marker → nothing recorded.
        assert!(!out.recorded.iter().any(|(id, _)| id == "vm-c"));
        // Foreign proc reported, never killed.
        assert_eq!(out.foreign.len(), 1);
        assert_eq!(out.foreign[0].0, 333);
    }

    #[test]
    fn reap_respects_uid_and_staged_flags() {
        let vms = [VmView {
            id: "vm-e",
            vm_dir: "/s/vms/vm-e",
            state: VmState::Stopped,
            stopped_reason: Some(StopReason::WorkerCrash),
            marker: Some(BootMarker::Booted {
                generation: "g".into(),
                boot_tag: None,
            }),
            last_exit_readable: true,
        }];
        // Non-staged binary that still contains the vm dir → rejected.
        let bad = proc(1, "/usr/bin/qemu-system-x86_64 -drive file=/s/vms/vm-e/disk.qcow2");
        let out = run_reconcile(&vms, &[bad], &[false], Some(1000), true, '/');
        assert!(out.reaped.is_empty());
        assert!(out.skipped.iter().any(|(id, why)| id == "vm-e" && *why == ReapSkip::NotStagedBinary));

        // Staged binary but foreign uid → rejected as foreign (both uids
        // known; registry.ts:821-824).
        let good = proc(2, "/staged/qemu-system-x86_64 -drive file=/s/vms/vm-e/disk.qcow2");
        let good = QemuProcess { uid: Some(4242), ..good };
        let out = run_reconcile(&vms, &[good], &[true], Some(1000), true, '/');
        assert!(out.reaped.is_empty());
        assert!(out.skipped.iter().any(|(id, why)| id == "vm-e" && *why == ReapSkip::ForeignUid));

        // Both uids known and matching, staged → reap succeeds.
        let good = proc(3, "/staged/qemu-system-x86_64 -drive file=/s/vms/vm-e/disk.qcow2");
        let good = QemuProcess { uid: Some(1000), ..good };
        let out = run_reconcile(&vms, &[good], &[true], Some(1000), true, '/');
        assert_eq!(out.reaped, vec![("vm-e".to_string(), 3)]);
    }
}
