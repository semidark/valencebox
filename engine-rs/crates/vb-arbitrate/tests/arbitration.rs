//! Port of the TS arbitration suite (`sandbox/test/arbitration.unit.ts`) to
//! Rust. The TS builds a real registry via `qemu-img` (and SKIPS the registry
//! tests when no staged `qemu-img` exists); this port uses `vb-registry`'s
//! deterministic in-memory `MemoryStore` as the fake registry, so every case
//! runs unconditionally. All filesystem paths live under a disposable temp dir
//! (never `~/.local/share/valencebox`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use vb_arbitrate::{
    check_free_disk, check_memory_commitment, check_workspace_uniqueness, default_workspace_dir,
    gate_workspace_dir, run_arbitration, ArbitrationError, ArbitrationInput, DiskCheckInput,
    GateInput, HostProbe, MemSpec, SystemProbe, FREE_DISK_FLOOR_BYTES,
};
// Unix-only: the symlink-canonicalization test below is the sole consumer
// (win32 has no unprivileged symlinks), so the import is dead there.
#[cfg(unix)]
use vb_arbitrate::canonical_workspace;
use vb_cli::exit::ExitCode;
use vb_paths::{EnvContext, Exists, Paths, PathsOptions, Platform};
use vb_registry::{MemoryStore, Registry};

// ---- test scaffolding --------------------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A disposable temp directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("vb-arb-{}-{}-{}", tag, std::process::id(), n));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn subdir(&self, name: &str) -> PathBuf {
        let p = self.0.join(name);
        std::fs::create_dir_all(&p).expect("create subdir");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Fixed-number probe (TS `probe(free, ramMb)`).
struct FakeProbe {
    free: u64,
    ram: i64,
}

impl HostProbe for FakeProbe {
    fn free_bytes(&self, _at: &Path) -> u64 {
        self.free
    }
    fn total_mem_mb(&self) -> i64 {
        self.ram
    }
}

/// Existence probe that reports nothing staged (the arbitration never resolves
/// staged binaries, so `Paths` only needs a placeholder `Exists`).
struct NoExists;

impl Exists for NoExists {
    fn exists(&self, _path: &Path) -> bool {
        false
    }
}

static NO_EXISTS: NoExists = NoExists;

fn make_paths(state_root: &Path) -> Paths<'static> {
    let ctx = EnvContext {
        platform: Platform::Linux,
        home_dir: state_root.to_path_buf(),
        uid: Some(1000),
        tmp_dir: std::env::temp_dir(),
        local_app_data: None,
        xdg_data_home: None,
        xdg_runtime_dir: None,
    };
    let opts = PathsOptions {
        resource_root: PathBuf::from("/res"),
        images_root: PathBuf::from("/img"),
        state_root: Some(state_root.to_path_buf()),
        runtime_root: None,
    };
    Paths::new(opts, &ctx, &NO_EXISTS).expect("paths")
}

/// A minimal `meta.json` with a resolved-spec payload carrying memMb/balloonFloorMb.
/// Build a valid `meta.json` fixture. The workspace path is JSON-escaped:
/// on Windows `display()` yields `C:\Users\…`, and a raw `\U`/`\A` is an
/// invalid JSON escape — `parse_meta` would reject the fixture
/// (`entry.meta = None`) and every conflict/overcommit check would silently
/// skip the VM. The suite only reached the Windows CI leg once the earlier
/// test binaries were green (run 52389775526 was the first).
fn meta_json(id: &str, workspace_dir: &Path, mem_mb: i64, balloon_floor_mb: i64) -> String {
    let workspace = workspace_dir
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        r#"{{"schemaVersion":1,"id":"{id}","name":"{id}","created":"2026-12-16T00:00:00Z","baseHash":"{}","guest":"x86_64","spec":{{"memMb":{mem_mb},"balloonFloorMb":{balloon_floor_mb}}},"workspaceDir":"{}","generation":"gen-x","workspaceMb":1024}}"#,
        "a".repeat(64),
        workspace,
    )
}

/// A registry with two VMs: `one` → ws-a, `two` → ws-b (both terminal).
fn two_vm_registry(ws_a: &Path, ws_b: &Path) -> Registry<MemoryStore> {
    let mut store = MemoryStore::new();
    store.with_meta("one", &meta_json("one", ws_a, 4096, 512));
    store.with_meta("two", &meta_json("two", ws_b, 4096, 512));
    Registry::new(store)
}

// ---- pure path logic (TS lines 43-58) ---------------------------------------

#[test]
fn workspace_conflict_relations() {
    let tmp = TempDir::new("conflict");
    let a = tmp.subdir("proj");
    let sub = tmp.subdir("proj/sub");
    assert_eq!(
        vb_arbitrate::workspace_conflict(&a, &a),
        Some(vb_arbitrate::ConflictKind::Equal),
        "equal detected"
    );
    let nested = vb_arbitrate::ConflictKind::Nested;
    assert_eq!(vb_arbitrate::workspace_conflict(&sub, &a), Some(nested));
    assert_eq!(vb_arbitrate::workspace_conflict(&a, &sub), Some(nested));
    assert_eq!(vb_arbitrate::workspace_conflict(&tmp.subdir("other"), &a), None);
    // A shared string prefix that is not a real nesting is NOT a conflict.
    assert_eq!(vb_arbitrate::workspace_conflict(&tmp.subdir("projx"), &a), None);
}

#[test]
#[cfg(unix)]
fn canonical_workspace_resolves_symlink() {
    let tmp = TempDir::new("canon");
    let target = tmp.subdir("proj");
    let link = tmp.path().join("link-to-proj");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    assert_eq!(
        canonical_workspace(&link, Platform::Linux),
        canonical_workspace(&target, Platform::Linux),
        "symlink canonicalizes to target"
    );
}

#[test]
fn default_workspace_dir_under_state() {
    let paths = make_paths(Path::new("/s"));
    assert_eq!(
        default_workspace_dir(&paths, "vm1"),
        PathBuf::from("/s/workspaces/vm1"),
        "default workspace under state dir"
    );
}

// ---- registry-backed uniqueness (TS lines 60-102) ---------------------------

#[test]
fn uniqueness_disjoint_ok() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    check_workspace_uniqueness(&reg, "three", &tmp.subdir("ws-c"), Platform::Linux)
        .expect("disjoint workspace ok");
}

#[test]
fn uniqueness_own_id_excluded() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    // A VM's own workspace is excluded by id (start path).
    check_workspace_uniqueness(&reg, "one", &ws_a, Platform::Linux).expect("own dir ok");
}

#[test]
fn uniqueness_other_vm_dir_conflicts_even_for_own_id() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    let err = check_workspace_uniqueness(&reg, "one", &ws_b, Platform::Linux)
        .expect_err("other VM's dir conflicts even for own id");
    assert!(err.message.contains("two"), "names the conflicting vm: {err}");
    assert_eq!(err.exit_code, ExitCode::WorkspaceConflict);
}

#[test]
fn uniqueness_equal_rejected() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    let err = check_workspace_uniqueness(&reg, "three", &ws_a, Platform::Linux)
        .expect_err("equal workspace rejected");
    assert!(err.message.contains("same dir"), "equal msg: {err}");
    assert_eq!(err.exit_code, ExitCode::WorkspaceConflict);
}

#[test]
fn uniqueness_nested_rejected() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    check_workspace_uniqueness(&reg, "three", &ws_a.join("nested"), Platform::Linux)
        .expect_err("nested workspace rejected");
}

#[test]
fn uniqueness_parent_of_workspace_rejected() {
    let tmp = TempDir::new("uniq");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let reg = two_vm_registry(&ws_a, &ws_b);
    let parent = ws_a.parent().unwrap();
    check_workspace_uniqueness(&reg, "three", parent, Platform::Linux)
        .expect_err("parent-of-workspace rejected");
}

// ---- free disk (TS lines 104-117) -------------------------------------------

#[test]
fn free_disk_ok_at_floor_plus_one() {
    let tmp = TempDir::new("disk");
    let probe = FakeProbe {
        free: FREE_DISK_FLOOR_BYTES + 1,
        ram: 1 << 20,
    };
    check_free_disk(DiskCheckInput {
        state_dir: tmp.path(),
        overlay_actual_bytes: 0,
        probe: Some(&probe),
        floor_bytes: None,
    })
    .expect("just above the floor passes");
}

#[test]
fn free_disk_refuses_below_floor_plus_reserve() {
    let tmp = TempDir::new("disk");
    let probe = FakeProbe {
        free: 11 * 1024u64.pow(3),
        ram: 1 << 20,
    };
    let err = check_free_disk(DiskCheckInput {
        state_dir: tmp.path(),
        overlay_actual_bytes: 2 * 1024u64.pow(3),
        probe: Some(&probe),
        floor_bytes: None,
    })
    .expect_err("floor + reserve refusal");
    assert_eq!(err.exit_code, ExitCode::DiskFloor, "exit code 3");
    assert!(err.message.contains("GiB free"), "numbers in message: {err}");
    assert!(err.message.contains("growth reserve"), "reserve in message: {err}");
}

#[test]
fn default_probe_answers_free_bytes() {
    let tmp = TempDir::new("disk");
    // The real probe (df stand-in) must at least answer (TS `statvfs` check).
    assert!(SystemProbe.free_bytes(tmp.path()) > 0, "real statvfs stand-in answers");
    // C-16 regression: `vb create` arbitrates BEFORE the state dir exists —
    // a missing tail must walk up to the nearest existing ancestor instead
    // of failing closed with 0 (the fresh-install exit-3 blocker). On win32
    // the CIM probe resolves by drive letter and never needed the walk.
    let missing = tmp.path().join("not-yet").join("created");
    assert!(!missing.exists(), "precondition: tail missing");
    assert!(
        SystemProbe.free_bytes(&missing) > 0,
        "missing path probes its nearest existing ancestor"
    );
}

// ---- memory commitment (TS lines 119-128) -----------------------------------

#[test]
fn memory_under_ram_silent() {
    let probe = FakeProbe { free: 0, ram: 8192 };
    assert!(
        check_memory_commitment(&[MemSpec { mem_mb: 4096, balloon_floor_mb: 512 }], &probe).is_none(),
        "under RAM: silent"
    );
}

#[test]
fn memory_overcommit_warns() {
    let probe = FakeProbe { free: 0, ram: 4096 };
    let warn = check_memory_commitment(
        &[
            MemSpec { mem_mb: 4096, balloon_floor_mb: 512 },
            MemSpec { mem_mb: 4096, balloon_floor_mb: 512 },
        ],
        &probe,
    )
    .expect("overcommit warns");
    assert!(warn.contains("overcommit"), "overcommit warns: {warn}");
    // The tail was revised when the Option B balloon controller landed
    // (docs/designs/host-memory-overcommit-ballooning.md): reclamation down to
    // the floors is enforced host-side, but the balloon stays guest-cooperative.
    assert!(
        warn.contains("default-on host-pressure balloon controller reclaims down to the configured floors")
            && warn.contains("guest-cooperative")
            && warn.contains("swap/thrash"),
        "warning reflects the landed balloon controller: {warn}"
    );
    assert!(
        !warn.contains("unenforced"),
        "stale pre-controller tail must not return: {warn}"
    );
}

// ---- confirmation gate (TS lines 130-144) -----------------------------------

#[test]
fn gate_inside_allowlist_ok() {
    let tmp = TempDir::new("gate");
    let allowed = tmp.subdir("allowed");
    gate_workspace_dir(GateInput {
        workspace_dir: &allowed.join("vm"),
        allowlist: vec![allowed.display().to_string()],
        stdin_is_tty: false,
        yes: false,
        confirm: None,
        platform: Platform::Linux,
    })
    .expect("inside allowlist needs no confirmation");
}

#[test]
fn gate_outside_nontty_fails_closed() {
    let tmp = TempDir::new("gate");
    let allowed = tmp.subdir("allowed");
    let ws_a = tmp.subdir("ws-a");
    let err = gate_workspace_dir(GateInput {
        workspace_dir: &ws_a,
        allowlist: vec![allowed.display().to_string()],
        stdin_is_tty: false,
        yes: false,
        confirm: None,
        platform: Platform::Linux,
    })
    .expect_err("non-TTY fails closed");
    assert!(err.message.contains("--yes"), "names --yes: {err}");
}

#[test]
fn gate_outside_yes_ok() {
    let tmp = TempDir::new("gate");
    let allowed = tmp.subdir("allowed");
    let ws_a = tmp.subdir("ws-a");
    gate_workspace_dir(GateInput {
        workspace_dir: &ws_a,
        allowlist: vec![allowed.display().to_string()],
        stdin_is_tty: false,
        yes: true,
        confirm: None,
        platform: Platform::Linux,
    })
    .expect("--yes bypasses the gate");
}

#[test]
fn gate_declined_confirmation_errors() {
    let tmp = TempDir::new("gate");
    let allowed = tmp.subdir("allowed");
    let ws_a = tmp.subdir("ws-a");
    let decline = |_q: &str| false;
    let err = gate_workspace_dir(GateInput {
        workspace_dir: &ws_a,
        allowlist: vec![allowed.display().to_string()],
        stdin_is_tty: true,
        yes: false,
        confirm: Some(&decline),
        platform: Platform::Linux,
    })
    .expect_err("declined confirmation");
    assert!(err.message.contains("declined"), "declined msg: {err}");
}

#[test]
fn gate_confirmed_ok() {
    let tmp = TempDir::new("gate");
    let allowed = tmp.subdir("allowed");
    let ws_a = tmp.subdir("ws-a");
    let accept = |_q: &str| true;
    gate_workspace_dir(GateInput {
        workspace_dir: &ws_a,
        allowlist: vec![allowed.display().to_string()],
        stdin_is_tty: true,
        yes: false,
        confirm: Some(&accept),
        platform: Platform::Linux,
    })
    .expect("confirmed proceeds");
}

// ---- full pass (TS lines 146-161) -------------------------------------------

#[test]
fn run_arbitration_surfaces_overcommit_warning() {
    let tmp = TempDir::new("full");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let paths = make_paths(tmp.path());
    let reg = two_vm_registry(&ws_a, &ws_b);
    let probe = FakeProbe {
        free: FREE_DISK_FLOOR_BYTES + 1,
        ram: 1024,
    };
    let res = run_arbitration(
        &paths,
        ArbitrationInput {
            registry: &reg,
            vm_id: "three",
            workspace_dir: &tmp.subdir("ws-c"),
            mem_mb: 1 << 20, // absurd: forces the overcommit warning
            balloon_floor_mb: 512,
            overlay_actual_bytes: 0,
            allowlist: None,
            stdin_is_tty: false,
            yes: false,
            confirm: None,
            probe: Some(&probe),
            skip_gate: true,
        },
    )
    .expect("full pass ok");
    assert_eq!(res.warnings.len(), 1, "one warning: {:?}", res.warnings);
    assert!(res.warnings[0].contains("overcommit"), "warning surfaced: {:?}", res.warnings);
}

#[test]
fn run_arbitration_uniqueness_inside_full_pass() {
    let tmp = TempDir::new("full");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let paths = make_paths(tmp.path());
    let reg = two_vm_registry(&ws_a, &ws_b);
    let probe = FakeProbe {
        free: FREE_DISK_FLOOR_BYTES + 1,
        ram: 1 << 20,
    };
    let err = run_arbitration(
        &paths,
        ArbitrationInput {
            registry: &reg,
            vm_id: "three",
            workspace_dir: &ws_a, // conflicts with vm 'one'
            mem_mb: 512,
            balloon_floor_mb: 512,
            overlay_actual_bytes: 0,
            allowlist: None,
            stdin_is_tty: false,
            yes: false,
            confirm: None,
            probe: Some(&probe),
            skip_gate: true,
        },
    )
    .expect_err("uniqueness inside full pass");
    assert_eq!(err.exit_code, ExitCode::WorkspaceConflict);
}

#[test]
fn run_arbitration_counts_running_vm_memory() {
    // A non-terminal (running) VM's spec contributes to the committed total,
    // even when the starting VM itself is small — the branch the TS suite does
    // not directly exercise (it forces overcommit via the primary's memMb).
    let tmp = TempDir::new("full");
    let ws_a = tmp.subdir("ws-a");
    let ws_b = tmp.subdir("ws-b");
    let paths = make_paths(tmp.path());
    let mut store = MemoryStore::new();
    store.with_meta("one", &meta_json("one", &ws_a, 4096, 512));
    store.with_meta("two", &meta_json("two", &ws_b, 4096, 512));
    store.live_sockets.insert("two".to_string()); // 'two' is running
    let reg = Registry::new(store);
    let probe = FakeProbe {
        free: FREE_DISK_FLOOR_BYTES + 1,
        ram: 1024,
    };
    let res = run_arbitration(
        &paths,
        ArbitrationInput {
            registry: &reg,
            vm_id: "three",
            workspace_dir: &tmp.subdir("ws-c"),
            mem_mb: 512, // small on its own
            balloon_floor_mb: 512,
            overlay_actual_bytes: 0,
            allowlist: None,
            stdin_is_tty: false,
            yes: false,
            confirm: None,
            probe: Some(&probe),
            skip_gate: true,
        },
    )
    .expect("full pass ok");
    // committed = max(0,512-512) + max(0,4096-512) = 3584 > 1024 → warning.
    assert_eq!(res.warnings.len(), 1, "running VM drives overcommit: {:?}", res.warnings);
    assert!(res.warnings[0].contains("3584"), "committed sums the running VM: {:?}", res.warnings);
}

// ---- error type sanity -------------------------------------------------------

#[test]
fn arbitration_error_display_is_message() {
    let err = ArbitrationError::generic("boom");
    assert_eq!(err.to_string(), "boom");
    assert_eq!(err.exit_code, ExitCode::Generic);
}
