//! The four arbitration checks and the `run_arbitration` entry point (port of
//! `sandbox/src/core/arbitration.ts:92-246`).
//!
//! Ordering inside [`run_arbitration`] matters and mirrors the TS: cheap
//! uniqueness first, then the confirmation gate (skipped in the worker), then
//! the free-disk refusal (exit 3), then the memory warning (never fatal).

use std::path::Path;

use vb_cli::exit::ExitCode;
use vb_model::domain::VmState;
use vb_model::json::Value;
use vb_paths::{Paths, Platform};
use vb_qemu_img::QemuImg;
use vb_registry::{Registry, RegistryStore};

use crate::error::ArbitrationError;
use crate::pathutil::{canonical_workspace, workspace_conflict, ConflictKind};
use crate::probe::{HostProbe, DEFAULT_HOST_PROBE};
use crate::FREE_DISK_FLOOR_BYTES;

// ---- 1. workspace uniqueness -------------------------------------------------

/// Reject equal/nested workspace dirs across VMs on canonical paths (TS
/// `checkWorkspaceUniqueness`, lines 100-115). The VM being created/started is
/// excluded by id (its own dir is not a conflict — the start path re-checks).
///
/// Deviation: the TS input also carries `paths` but never reads it here; this
/// takes the [`Platform`] it needs for canonicalization instead.
pub fn check_workspace_uniqueness<S: RegistryStore>(
    registry: &Registry<S>,
    vm_id: &str,
    workspace_dir: &Path,
    platform: Platform,
) -> Result<(), ArbitrationError> {
    let mine = canonical_workspace(workspace_dir, platform);
    let entries = registry
        .list()
        .map_err(|e| ArbitrationError::generic(e.to_string()))?;
    for entry in entries {
        if entry.id == vm_id {
            continue;
        }
        let Some(meta) = entry.meta.as_ref() else {
            continue;
        };
        let other = canonical_workspace(Path::new(&meta.workspace_dir), platform);
        if let Some(kind) = workspace_conflict(&mine, &other) {
            let relation = match kind {
                ConflictKind::Equal => "is the same dir as",
                ConflictKind::Nested => "nests/contains",
            };
            let ws = workspace_dir.display();
            let other_ws = &meta.workspace_dir;
            let other_id = &entry.id;
            return Err(ArbitrationError::with_code(
                ExitCode::WorkspaceConflict,
                format!(
                    "workspace '{ws}' {relation} vm '{other_id}' (workspace '{other_ws}'); \
VMs must use disjoint host directories"
                ),
            ));
        }
    }
    Ok(())
}

// ---- 2. free-disk floor ------------------------------------------------------

/// Inputs to [`check_free_disk`] (TS `DiskCheckInput`, lines 117-124).
pub struct DiskCheckInput<'p> {
    /// Where the VM's disks live (the filesystem the overlay grows on).
    pub state_dir: &'p Path,
    /// Overlay actual size in bytes (growth reserve); 0 when unknown/absent.
    pub overlay_actual_bytes: u64,
    /// Host probe; `None` → [`DEFAULT_HOST_PROBE`].
    pub probe: Option<&'p dyn HostProbe>,
    /// Refusal floor; `None` → [`FREE_DISK_FLOOR_BYTES`].
    pub floor_bytes: Option<u64>,
}

/// Refuse below `floor + overlay growth reserve` free bytes (TS
/// `checkFreeDisk`, lines 126-139). Refusal carries exit code 3.
pub fn check_free_disk(input: DiskCheckInput<'_>) -> Result<(), ArbitrationError> {
    let probe: &dyn HostProbe = match input.probe {
        Some(p) => p,
        None => &DEFAULT_HOST_PROBE,
    };
    let floor = input.floor_bytes.unwrap_or(FREE_DISK_FLOOR_BYTES);
    let free = probe.free_bytes(input.state_dir);
    let required = floor + input.overlay_actual_bytes;
    if free < required {
        let dir = input.state_dir.display();
        return Err(ArbitrationError::with_code(
            ExitCode::DiskFloor,
            format!(
                "insufficient free disk on {dir}: {} GiB free, need >= {} GiB ({} GiB floor + {} GiB overlay growth reserve)",
                gib(free),
                gib(required),
                gib(floor),
                gib(input.overlay_actual_bytes),
            ),
        ));
    }
    Ok(())
}

/// `(n / 1GiB).toFixed(2)` — the TS `gib` formatter (line 132).
fn gib(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Overlay ACTUAL size in bytes for the growth reserve, via `qemu-img info`
/// (the caller-side bridge the TS worker inlines at
/// `worker-main.ts:358-363` / `main.ts:283-288` / `vb.ts:410-414`):
/// `Registry.imageInfo(overlay)["actual-size"]`, treated as `0` on ANY failure
/// so the floor still applies when the overlay can't be inspected.
///
/// `async` because `vb-qemu-img`'s `info` is; the caller awaits it in its own
/// runtime (this crate adds no tokio dependency of its own).
pub async fn overlay_actual_bytes(qemu: &QemuImg, overlay: &Path) -> u64 {
    match qemu.info(overlay).await {
        Ok(info) => info.actual_size,
        Err(_) => 0,
    }
}

// ---- 3. memory overcommit (warning only) ------------------------------------

/// One VM's memory contribution (TS `{ memMb, balloonFloorMb }`).
#[derive(Clone, Copy, Debug)]
pub struct MemSpec {
    /// Committed memory in MiB.
    pub mem_mb: i64,
    /// Cooperative balloon floor in MiB (subtracted from the commitment).
    pub balloon_floor_mb: i64,
}

/// Overcommit is allowed; the warning is the contract (TS
/// `checkMemoryCommitment`, lines 147-159). `committed = Σ max(0, memMb −
/// balloonFloor)` vs host RAM; returns the warning text when overcommitted,
/// `None` otherwise. The warning tail is deliberately NOT the TS text: the
/// Option B host-pressure balloon controller landed (default-on), so
/// reclamation down to the floors IS enforced host-side; the balloon remains
/// guest-cooperative, so overcommit still risks swap/thrash. See
/// `docs/designs/host-memory-overcommit-ballooning.md` ("The arbitration
/// warning is revised once the controller lands").
pub fn check_memory_commitment(committed_specs: &[MemSpec], probe: &dyn HostProbe) -> Option<String> {
    let committed: i64 = committed_specs
        .iter()
        .map(|s| (s.mem_mb - s.balloon_floor_mb).max(0))
        .sum();
    let ram = probe.total_mem_mb();
    if committed > ram {
        // NOTE: `Σ` (U+03A3), `−` (U+2212 MINUS SIGN, not ASCII hyphen) and
        // `—` (U+2014 EM DASH) are copied byte-for-byte from the TS oracle.
        // The tail is the deliberate revision the design doc deferred until the
        // Option B controller landed: the controller enforces reclamation down
        // to the floors, but the balloon is still guest-cooperative.
        return Some(format!(
            "memory overcommit: committed VM memory {committed} MiB (Σ memMb − balloon floors) exceeds host RAM {ram} MiB; the default-on host-pressure balloon controller reclaims down to the configured floors, but the balloon is guest-cooperative — a guest can refuse, so overcommit still risks swap/thrash"
        ));
    }
    None
}

// ---- 4. workspaceDir confirmation gate --------------------------------------

/// The default allowlist (TS `runArbitration`'s `allowlist ??` fallback,
/// `arbitration.ts:226`): `[<state-dir>/workspaces]` — the parent of the
/// per-VM default workspace root. A workspace nested inside it never needs
/// confirmation; callers that only want the gate (the CLI's create, where
/// uniqueness/disk/memory run separately) use this so the safe-root policy
/// stays here, not in the caller.
pub fn default_allowlist(paths: &Paths<'_>) -> Vec<String> {
    vec![paths
        .state_dir()
        .join("workspaces")
        .to_string_lossy()
        .into_owned()]
}

/// Inputs to [`gate_workspace_dir`] (TS `WorkspaceGateInput`, lines 161-170).
pub struct GateInput<'c> {
    /// The workspace dir being created/started.
    pub workspace_dir: &'c Path,
    /// Canonical prefixes considered safe without confirmation.
    pub allowlist: Vec<String>,
    /// Whether stdin is a TTY (TS `stdinIsTty`; injected, not probed here).
    pub stdin_is_tty: bool,
    /// `--yes`: the gate's only non-interactive bypass.
    pub yes: bool,
    /// Interactive confirmation; the caller wires it to the terminal/UI. The TS
    /// confirm is `async`; this is the synchronous decision it resolves to.
    pub confirm: Option<&'c dyn Fn(&str) -> bool>,
    /// Platform for canonicalization (case-insensitivity rule).
    pub platform: Platform,
}

/// Allowlist/confirmation gate; fails closed on non-TTY without `--yes` (TS
/// `gateWorkspaceDir`, lines 172-191). A workspace strictly nested inside an
/// allowlist prefix passes silently; anything else needs `--yes` or a TTY
/// confirmation.
pub fn gate_workspace_dir(input: GateInput<'_>) -> Result<(), ArbitrationError> {
    let dir = canonical_workspace(input.workspace_dir, input.platform);
    let inside = input.allowlist.iter().any(|prefix| {
        workspace_conflict(&dir, &canonical_workspace(Path::new(prefix), input.platform))
            == Some(ConflictKind::Nested)
    });
    if inside {
        return Ok(());
    }
    let joined = input.allowlist.join(", ");
    // TS `allowlist.join(", ") || "(none)"`: an empty join is falsy.
    let shown = if joined.is_empty() { "(none)" } else { &joined };
    let ws = input.workspace_dir.display();
    let question = format!(
        "vm workspace '{ws}' is outside the allowed roots [{shown}] — the host dir is the canonical copy and guest edits land in it. Proceed?"
    );
    if input.yes {
        return Ok(());
    }
    if !input.stdin_is_tty {
        return Err(ArbitrationError::generic(format!(
            "{question}\nrefusing: stdin is not a TTY (pass --yes to confirm non-interactively)"
        )));
    }
    let confirm = input.confirm.ok_or_else(|| {
        ArbitrationError::generic(format!("{question}\nrefusing: no confirmation handler available"))
    })?;
    if !confirm(&question) {
        return Err(ArbitrationError::generic(
            "aborted: workspace confirmation declined",
        ));
    }
    Ok(())
}

// ---- the full pre-start pass -------------------------------------------------

/// Inputs to [`run_arbitration`] (TS `ArbitrationInput`, lines 193-209).
///
/// `paths` is passed positionally to [`run_arbitration`] (the TS keeps it in
/// this struct; it is only read for `stateDir()` + platform).
pub struct ArbitrationInput<'a, S: RegistryStore> {
    /// The VM being created/started (its own dir is excluded from uniqueness).
    pub registry: &'a Registry<S>,
    pub vm_id: &'a str,
    pub workspace_dir: &'a Path,
    pub mem_mb: i64,
    pub balloon_floor_mb: i64,
    /// Overlay actual size for the growth reserve (start path); 0 on create.
    pub overlay_actual_bytes: u64,
    /// Safe prefixes; `None` → `[<state-dir>/workspaces]`.
    pub allowlist: Option<Vec<String>>,
    pub stdin_is_tty: bool,
    pub yes: bool,
    pub confirm: Option<&'a dyn Fn(&str) -> bool>,
    pub probe: Option<&'a dyn HostProbe>,
    /// Skip the confirmation gate (worker context: the gate ran at create).
    pub skip_gate: bool,
}

/// The outcome of a successful pass (TS `ArbitrationResult`, lines 211-213).
#[derive(Clone, Debug, Default)]
pub struct ArbitrationResult {
    /// Non-fatal warnings (currently only the memory-overcommit warning).
    pub warnings: Vec<String>,
}

/// The full pre-start pass (TS `runArbitration`, lines 219-246). Cheap
/// uniqueness first, then the gate (unless `skip_gate`), then the disk refusal
/// (exit 3), then the memory warning (never fatal).
pub fn run_arbitration<S: RegistryStore>(
    paths: &Paths<'_>,
    input: ArbitrationInput<'_, S>,
) -> Result<ArbitrationResult, ArbitrationError> {
    let platform = paths.platform();
    let probe: &dyn HostProbe = match input.probe {
        Some(p) => p,
        None => &DEFAULT_HOST_PROBE,
    };

    check_workspace_uniqueness(input.registry, input.vm_id, input.workspace_dir, platform)?;

    if !input.skip_gate {
        let allowlist = input
            .allowlist
            .clone()
            .unwrap_or_else(|| default_allowlist(paths));
        gate_workspace_dir(GateInput {
            workspace_dir: input.workspace_dir,
            allowlist,
            stdin_is_tty: input.stdin_is_tty,
            yes: input.yes,
            confirm: input.confirm,
            platform,
        })?;
    }

    check_free_disk(DiskCheckInput {
        state_dir: paths.state_dir(),
        overlay_actual_bytes: input.overlay_actual_bytes,
        probe: Some(probe),
        floor_bytes: None,
    })?;

    // Committed memory: this VM plus every other VM that is not terminal.
    let mut committed = vec![MemSpec {
        mem_mb: input.mem_mb,
        balloon_floor_mb: input.balloon_floor_mb,
    }];
    let entries = input
        .registry
        .list()
        .map_err(|e| ArbitrationError::generic(e.to_string()))?;
    for entry in entries {
        if entry.id == input.vm_id {
            continue;
        }
        let Some(meta) = entry.meta.as_ref() else {
            continue;
        };
        if matches!(
            entry.status.state,
            VmState::Starting | VmState::Running | VmState::Stopping | VmState::Orphaned
        ) {
            committed.push(MemSpec {
                mem_mb: spec_number(&meta.spec, "memMb"),
                balloon_floor_mb: spec_number(&meta.spec, "balloonFloorMb"),
            });
        }
    }

    let mut warnings = Vec::new();
    if let Some(warn) = check_memory_commitment(&committed, probe) {
        warnings.push(warn);
    }
    Ok(ArbitrationResult { warnings })
}

/// Read an integer field out of a VM's opaque resolved-spec payload. A missing
/// or non-numeric value is treated as `0` (the TS would yield `NaN` and
/// silently drop the contribution; clamping to `0` is the safe equivalent).
fn spec_number(spec: &Value, key: &str) -> i64 {
    spec.get(key)
        .and_then(Value::as_f64)
        .map(|n| n as i64)
        .unwrap_or(0)
}
