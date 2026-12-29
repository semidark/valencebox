//! §2 gate tests: meta load, base refusal, boot marker, config-error record.

use std::path::{Path, PathBuf};

use vb_hash::Arch;
use vb_model::dto::last_exit::parse_last_exit;
use vb_workerd::gates::{base_gate, load_meta, record_config_error, write_boot_generation};

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("vb-workerd-gates-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn meta_json(id: &str, base: &str) -> String {
    format!(
        "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
         \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{base}\",\
         \"guest\":\"x86_64\",\"workspaceDir\":\"/ws\",\"generation\":\"gen-1\",\
         \"workspaceMb\":1024,\"spec\":null}}"
    )
}

fn write_meta(dir: &Path, id: &str, base: &str) {
    std::fs::write(dir.join("meta.json"), meta_json(id, base)).unwrap();
}

/// A content-attested base dir: root.qcow2 + manifest self-attesting `hash`.
fn stage_base(bases: &Path, hash: &str) {
    let dir = bases.join(hash);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("root.qcow2"), "fake").unwrap();
    std::fs::write(
        dir.join("base-manifest.json"),
        format!("{{\"hash\":\"{hash}\",\"version\":\"1.0\"}}"),
    )
    .unwrap();
}

#[test]
fn meta_load_checks_schema_and_id() {
    let dir = temp_dir("meta");
    write_meta(&dir, "demo", HASH);
    let meta = load_meta(&dir, "demo").unwrap();
    assert_eq!(meta.base_hash, HASH);
    assert_eq!(meta.generation, "gen-1");
    let err = load_meta(&dir, "other").unwrap_err();
    assert!(err.to_string().contains("!= vm id"), "{err}");
    std::fs::write(dir.join("meta.json"), "{ not json").unwrap();
    assert!(load_meta(&dir, "demo").is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn base_gate_passes_on_attested_matching_base() {
    let dir = temp_dir("base-ok");
    let bases = dir.join("bases");
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    stage_base(&bases, HASH);
    std::fs::write(
        images.join("base-manifest.json"),
        format!("{{\"hash\":\"{HASH}\"}}"),
    )
    .unwrap();
    assert_eq!(
        base_gate(&bases, &images, HASH, false, Arch::X86_64).unwrap(),
        None
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn base_gate_refuses_missing_base_and_override_warns() {
    let dir = temp_dir("base-missing");
    let bases = dir.join("bases");
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    std::fs::write(images.join("base-manifest.json"), format!("{{\"hash\":\"{HASH}\"}}")).unwrap();
    let err = base_gate(&bases, &images, HASH, false, Arch::X86_64).unwrap_err();
    assert!(err.to_string().contains("root.qcow2 missing"), "{err}");
    assert!(err.to_string().contains("--allow-base-mismatch"), "{err}");
    let warn = base_gate(&bases, &images, HASH, true, Arch::X86_64)
        .unwrap()
        .unwrap();
    assert!(warn.starts_with("WARNING:"), "{warn}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn base_gate_refuses_upgrade_available() {
    let dir = temp_dir("base-upgrade");
    let bases = dir.join("bases");
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    stage_base(&bases, HASH);
    let new_hash = "b".repeat(64);
    std::fs::write(
        images.join("base-manifest.json"),
        format!("{{\"hash\":\"{new_hash}\",\"version\":\"2.0\"}}"),
    )
    .unwrap();
    let err = base_gate(&bases, &images, HASH, false, Arch::X86_64).unwrap_err();
    assert!(err.to_string().contains("upgrade available"), "{err}");
    assert!(err.to_string().contains("1.0 → 2.0"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn base_gate_refuses_upgrade_available_arm64_suffixed_manifest() {
    // build-guest.sh stages `base-manifest-arm64.json` for arm64 images;
    // the gate must read the per-arch name (it was silently dead on
    // arm64 staging when only the suffix-free name was read).
    let dir = temp_dir("base-upgrade-arm");
    let bases = dir.join("bases");
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    stage_base(&bases, HASH);
    let new_hash = "c".repeat(64);
    std::fs::write(
        images.join("base-manifest-arm64.json"),
        format!("{{\"hash\":\"{new_hash}\",\"version\":\"2.0\"}}"),
    )
    .unwrap();
    let err = base_gate(&bases, &images, HASH, false, Arch::Aarch64).unwrap_err();
    assert!(err.to_string().contains("upgrade available"), "{err}");
    assert!(err.to_string().contains("1.0 → 2.0"), "{err}");
    // The suffix-free name stays as fallback for hand-assembled dirs.
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn base_gate_arm64_falls_back_to_suffix_free_manifest() {
    let dir = temp_dir("base-upgrade-arm-fallback");
    let bases = dir.join("bases");
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    stage_base(&bases, HASH);
    let new_hash = "d".repeat(64);
    std::fs::write(
        images.join("base-manifest.json"),
        format!("{{\"hash\":\"{new_hash}\",\"version\":\"2.0\"}}"),
    )
    .unwrap();
    let err = base_gate(&bases, &images, HASH, false, Arch::Aarch64).unwrap_err();
    assert!(err.to_string().contains("upgrade available"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn boot_generation_marker_shape() {
    let dir = temp_dir("marker");
    write_boot_generation(&dir, "gen-7", "0123456789abcdef0123456789abcdef").unwrap();
    let m = std::fs::read_to_string(dir.join("boot-generation")).unwrap();
    assert_eq!(m, "gen-7:boot-01234567\n");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn config_error_records_failed_last_exit() {
    let dir = temp_dir("cfgerr");
    record_config_error(&dir, "meta.json: boom", "2026-01-01T00:00:00.000Z").unwrap();
    let text = std::fs::read_to_string(dir.join("state/last-exit")).unwrap();
    let le = parse_last_exit(&text).expect("parses");
    match le {
        vb_model::dto::last_exit::LastExit::Failed { failure, .. } => {
            assert_eq!(failure, vb_model::domain::FailureKind::ConfigError);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    std::fs::remove_dir_all(&dir).ok();
}
