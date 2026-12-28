//! Structural validation of the authored M6 gate manifest
//! (`engine-rs/gates/m6-gates.json`).
//!
//! This test NEVER executes a gate command: it only parses the manifest with
//! the runner's own fail-closed loader and asserts the structural contract the
//! runner and `vb_accept::decide()` depend on. Executing the live-VM gates
//! here would boot QEMU and write scratch state, which is out of scope for a
//! unit-level gate-manifest check (PLAN.md §4 keeps real boot evidence in the
//! operator-run acceptance pass).
//!
//! What is asserted, and why:
//!
//! - parses with `parse_manifest_file` (unknown keys / malformed shapes are
//!   hard errors, so a green parse proves the manifest is runner-consumable);
//! - gate ids are unique and directory-name safe (`generate_run_id` sanitizes
//!   the name into the evidence path);
//! - every gate declares at least one prerequisite and at least one expected
//!   marker — a zero-marker success is a FAIL by definition, so a gate that
//!   can never produce named evidence is a manifest bug;
//! - every timeout is present and bounded inside the runner's accepted window
//!   (and above a floor that real cargo/boot suites need);
//! - every gate records engine identity, tool versions and effective settings
//!   — otherwise `decide()` BLOCKS it forever and the gate is dead weight;
//! - no gate is declared N/A (N-A is reserved for an approved platform
//!   applicability rule, never for missing assets — PLAN.md §4);
//! - the live-VM gates are the only disposable-scratch gates and they prereq
//!   KVM + staged QEMU + staged images + the native binaries they spawn;
//! - no gate command or environment can touch the live registry directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use vb_accept::EffectiveSettings;
use vb_accept_run::manifest::parse_manifest_file;
use vb_accept_run::spec::DEFAULT_GATE_TIMEOUT;

/// The authored manifest, resolved relative to this crate so the test works
/// from any cwd.
fn manifest_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("crate must live under engine-rs/crates/")
        .join("gates")
        .join("m6-gates.json")
}

/// The live-VM gates: the only ones that boot QEMU and own a scratch state dir.
const LIVE_GATES: [&str; 2] = ["strict-boot-native-kvm", "multi-vm-isolation-4x"];

/// Floor below which a timeout is certainly too small for the suite it gates
/// (a cold `cargo test` of one crate already needs minutes on slow hosts).
const MIN_TIMEOUT_MS: u64 = 60_000;

/// Ceiling mirrored from the manifest parser (24 h).
const MAX_TIMEOUT_MS: u64 = 86_400_000;

#[test]
fn manifest_parses_with_the_runner_loader() {
    let path = manifest_path();
    assert!(path.is_file(), "missing manifest {}", path.display());
    let plan = parse_manifest_file(&path).expect("m6-gates.json must parse");
    assert!(
        plan.evidence_dir.is_absolute(),
        "evidenceDir must be absolute, got {}",
        plan.evidence_dir.display()
    );
    assert!(plan.gates.len() >= 15, "expected the full M6 gate set");
}

#[test]
fn gate_ids_are_unique_and_directory_safe() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    let mut seen = HashSet::new();
    for gate in &plan.gates {
        assert!(
            seen.insert(gate.name.as_str()),
            "duplicate gate id '{}'",
            gate.name
        );
        assert!(
            gate.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
            "gate id '{}' must stay inside the run-id sanitizer's safe set",
            gate.name
        );
    }
}

#[test]
fn every_gate_declares_prerequisites_and_markers() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    for gate in &plan.gates {
        assert!(
            !gate.prerequisites.is_empty(),
            "gate '{}' declares no prerequisites",
            gate.name
        );
        assert!(
            gate.expected_markers.iter().all(|m| !m.trim().is_empty()),
            "gate '{}' has a blank marker",
            gate.name
        );
        for prereq in &gate.prerequisites {
            assert!(
                !prereq.name().trim().is_empty(),
                "gate '{}' has a nameless prerequisite",
                gate.name
            );
        }
    }
}

#[test]
fn every_gate_declares_a_bounded_nonzero_timeout() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    for gate in &plan.gates {
        let ms = gate.timeout.as_millis() as u64;
        assert!(
            gate.timeout != DEFAULT_GATE_TIMEOUT,
            "gate '{}' must declare its own timeout, not inherit the 30 s default",
            gate.name
        );
        assert!(
            (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms),
            "gate '{}' timeout {ms} ms is outside {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}",
            gate.name
        );
    }
}

#[test]
fn every_gate_records_engine_identity_and_effective_settings() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    for gate in &plan.gates {
        let digest = gate.engine_digest.clone().unwrap_or_default();
        assert!(
            !digest.trim().is_empty(),
            "gate '{}' has no engineDigest; decide() would block it forever",
            gate.name
        );
        assert!(
            !gate.tool_versions.is_empty(),
            "gate '{}' records no tool versions; decide() would block it forever",
            gate.name
        );
        assert!(
            matches!(gate.effective_settings, EffectiveSettings::Known(_)),
            "gate '{}' has missing/unknown effective settings; decide() would block it forever",
            gate.name
        );
    }
}

#[test]
fn no_gate_is_declared_not_applicable() {
    // PLAN.md §4: N-A comes from an approved milestone/platform applicability
    // rule only — never from absent Cargo/QEMU/KVM/tooling or missing assets.
    // The native Linux set therefore declares zero N-A gates; a platform
    // matrix run adds them explicitly with a rule text.
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    for gate in &plan.gates {
        assert!(
            gate.approved_exclusion().is_none(),
            "gate '{}' must not be N-A in the native Linux set",
            gate.name
        );
    }
}

#[test]
fn commands_are_absolute_argv_and_host_free() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    for gate in &plan.gates {
        assert!(!gate.command.is_empty(), "gate '{}' has an empty argv", gate.name);
        // The committed gate set is the native-Linux layout: commands spawn
        // by unix absolute path (`/bin/sh`, `/work/checkout/…`). That shape
        // only satisfies `is_absolute` on unix — on Windows a leading `/` is
        // root-relative, not absolute, so this arm is unix-only (hosted CI).
        #[cfg(unix)]
        assert!(
            Path::new(&gate.command[0]).is_absolute(),
            "gate '{}' must spawn by absolute path (env_clear removes PATH lookup)",
            gate.name
        );
        let joined = gate.command_line();
        assert!(
            !joined.contains(".local/share/valencebox"),
            "gate '{}' must never touch the live registry state dir",
            gate.name
        );
        for (key, value) in &gate.env {
            assert!(!key.is_empty(), "gate '{}' has an empty env key", gate.name);
            assert!(
                !value.contains(".local/share/valencebox"),
                "gate '{}' env {key} points at the live registry state dir",
                gate.name
            );
        }
    }
}

#[test]
fn live_vm_gates_prereq_the_assets_they_spawn_against() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    let names: Vec<&str> = plan.gates.iter().map(|g| g.name.as_str()).collect();
    for live in LIVE_GATES {
        assert!(names.contains(&live), "missing live gate '{live}'");
    }
    for gate in &plan.gates {
        let is_live = LIVE_GATES.contains(&gate.name.as_str());
        assert_eq!(
            gate.scratch_disposable, is_live,
            "gate '{}' must be the only kind of gate with a disposable scratch",
            gate.name
        );
        if !is_live {
            continue;
        }
        let prereqs: String = gate
            .prerequisites
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join("\n");
        for needle in ["/dev/kvm", "qemu-system-x86_64", "root.qcow2"] {
            assert!(
                prereqs.contains(needle),
                "live gate '{}' must prereq {needle}; prereqs were:\n{prereqs}",
                gate.name
            );
        }
        // The native worker entry does not exist yet: the prereq is what makes
        // the gate BLOCK (not FAIL) until it is staged.
        assert!(
            prereqs.contains("vb-workerd"),
            "live gate '{}' must prereq the native worker binary it needs",
            gate.name
        );
        assert!(
            gate.prerequisites.iter().all(|p| p.required),
            "live gate '{}' must declare every prerequisite required (fail-closed)",
            gate.name
        );
    }
}

#[test]
fn cargo_gates_run_only_in_the_workspace_under_test() {
    let plan = parse_manifest_file(&manifest_path()).expect("parses");
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("engine-rs root");
    for gate in &plan.gates {
        let script = gate
            .command
            .iter()
            .find(|arg| arg.starts_with("cd ") || arg.contains("cargo test"))
            .map(String::as_str)
            .unwrap_or_default();
        if !script.contains("cargo test") {
            continue;
        }
        assert_eq!(
            gate.cwd.as_deref(),
            Some(engine),
            "cargo gate '{}' must pin cwd to the engine workspace",
            gate.name
        );
        assert!(
            script.contains("cargo test -p "),
            "cargo gate '{}' must name its package(s) explicitly",
            gate.name
        );
    }
}
