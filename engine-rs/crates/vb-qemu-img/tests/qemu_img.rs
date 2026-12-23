//! Integration tests for the [`QemuImg`] adapter.
//!
//! Real-binary tests use the staged `qemu-img` under
//! `sandbox/resources/qemu/linux/` (read-only usage; fixtures are throwaway
//! qcow2 files under a unique `/tmp` dir removed on drop). `sandbox/images/`
//! and `~/.local/share/valencebox` are never touched. If the staged binary
//! is absent, the real-binary tests skip with a printed reason (recorded as
//! a gap in the crate README).
//!
//! Env hygiene: NO test in this file mutates process env or calls
//! `std::env::*` at runtime (binary discovery uses the compile-time
//! `CARGO_MANIFEST_DIR`; temp dirs use a hard-coded `/tmp` base), so the
//! process-env-mutating test lives in its own test binary
//! (`tests/env_hygiene.rs`) to keep `set_var` uncontended.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vb_qemu_img::{CheckOutcome, QemuImg, QemuImgError};

/// Hard-coded `/tmp` base (no `std::env::temp_dir()`: that calls getenv, and
/// the env-hygiene test binary must not race getenv/setenv — see file docs).
/// Uniquified per test: pid + nanos + a per-process counter + tag.
static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from("/tmp").join(format!(
        "vb-qemu-img-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Removes the temp dir on drop (including on test failure).
struct Guard(PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The staged binary, resolved from the compile-time crate dir (repo-root
/// relative). No runtime env is consulted.
fn staged_qemu_img() -> Option<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidate = manifest.join("../../../sandbox/resources/qemu/linux/qemu-img");
    candidate.exists().then_some(candidate)
}

/// Real-binary tests start with this: skip (with a printed reason) when the
/// staged build is absent.
macro_rules! staged_or_skip {
    () => {
        match staged_qemu_img() {
            Some(path) => path,
            None => {
                eprintln!(
                    "vb-qemu-img: SKIP real-binary test: staged qemu-img not found \
                     (expected sandbox/resources/qemu/linux/qemu-img; run \
                     ./scripts/build-qemu.sh from the repo root)"
                );
                return;
            }
        }
    };
}

/// Fixture helper: plain qcow2 base image (the adapter only creates backed
/// overlays; bases are test-fixture setup, so this uses std::process
/// directly — same binary, same flags as the oracle's workspace create).
fn make_qcow2(bin: &Path, path: &Path, size: &str) {
    let status = std::process::Command::new(bin)
        .args(["create", "-f", "qcow2"])
        .arg(path)
        .arg(size)
        .status()
        .expect("spawn qemu-img fixture");
    assert!(status.success(), "fixture create failed for {}", path.display());
}

#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake script");
    path
}

#[tokio::test]
async fn info_reports_fresh_qcow2_sizes_and_format() {
    let bin = staged_or_skip!();
    let dir = temp_dir("info-fresh");
    let _guard = Guard(dir.clone());
    let base = dir.join("base.qcow2");
    make_qcow2(&bin, &base, "64M");

    let info = QemuImg::new(&bin).info(&base).await.expect("info");
    assert_eq!(info.virtual_size, 64 * 1024 * 1024);
    assert!(info.actual_size > 0, "fresh image should occupy host blocks");
    assert_eq!(info.format.as_deref(), Some("qcow2"));
    assert_eq!(info.backing_filename, None);
}

#[tokio::test]
async fn create_overlay_then_info_shows_backing_file() {
    let bin = staged_or_skip!();
    let dir = temp_dir("overlay-backing");
    let _guard = Guard(dir.clone());
    let base = dir.join("base.qcow2");
    let overlay = dir.join("overlay.qcow2");
    make_qcow2(&bin, &base, "64M");

    let qemu = QemuImg::new(&bin);
    qemu.create_overlay(&overlay, &base)
        .await
        .expect("create_overlay");
    assert!(overlay.exists(), "overlay file must exist after create");

    let info = qemu.info(&overlay).await.expect("info(overlay)");
    assert_eq!(info.virtual_size, 64 * 1024 * 1024);
    let backing = info
        .backing_filename
        .as_deref()
        .expect("overlay must report a backing file");
    assert!(
        Path::new(backing).ends_with("base.qcow2"),
        "unexpected backing path: {backing}"
    );
}

#[tokio::test]
async fn create_overlay_with_missing_backing_is_typed_nonzero_exit() {
    let bin = staged_or_skip!();
    let dir = temp_dir("overlay-missing-backing");
    let _guard = Guard(dir.clone());
    let overlay = dir.join("overlay.qcow2");

    let err = QemuImg::new(&bin)
        .create_overlay(&overlay, &dir.join("missing-base.qcow2"))
        .await
        .expect_err("create over a missing backing file must fail");
    match err {
        QemuImgError::Failed { action, code, stderr } => {
            assert_eq!(action, "create");
            assert_eq!(code, Some(1));
            assert!(
                stderr.contains("Could not open"),
                "stderr should explain the failure: {stderr}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!overlay.exists(), "failed create must not leave an overlay");
}

#[tokio::test]
async fn check_fresh_image_is_clean() {
    let bin = staged_or_skip!();
    let dir = temp_dir("check-clean");
    let _guard = Guard(dir.clone());
    let base = dir.join("base.qcow2");
    make_qcow2(&bin, &base, "64M");

    let report = QemuImg::new(&bin)
        .check_report(&base)
        .await
        .expect("check");
    assert_eq!(report.outcome, CheckOutcome::Clean);
    assert_eq!(report.exit_code, Some(0));
    assert!(report.stdout.contains("No errors were found"));
}

#[tokio::test]
async fn check_truncated_image_is_unfixable() {
    let bin = staged_or_skip!();
    let dir = temp_dir("check-truncated");
    let _guard = Guard(dir.clone());
    let base = dir.join("base.qcow2");
    make_qcow2(&bin, &base, "64M");

    // Truncating below the metadata leaves structures check cannot repair
    // (layout-independent corruption: exit 2 on the pinned build).
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&base)
        .expect("open base for truncation");
    file.set_len(100_000).expect("truncate base");

    let outcome = QemuImg::new(&bin).check(&base).await.expect("check");
    assert_eq!(outcome, CheckOutcome::Unfixable);
}

#[tokio::test]
async fn check_corrupt_refcount_table_is_unclean() {
    let bin = staged_or_skip!();
    let dir = temp_dir("check-unclean");
    let _guard = Guard(dir.clone());
    let base = dir.join("base.qcow2");
    make_qcow2(&bin, &base, "64M");

    // Byte 0x10000 of a freshly created 64M qcow2 holds the refcount table
    // (deterministic for the pinned staged build); corrupting it yields
    // "errors were found" with exit 1 — the NET-R1 dirty-gating signal.
    let mut bytes = std::fs::read(&base).expect("read base");
    assert!(bytes.len() > 0x10000);
    bytes[0x10000] = 0xFF;
    std::fs::write(&base, &bytes).expect("write corrupted base");

    let report = QemuImg::new(&bin)
        .check_report(&base)
        .await
        .expect("check");
    assert_eq!(report.outcome, CheckOutcome::Unclean);
    assert_eq!(report.exit_code, Some(1));
    assert!(report.stdout.contains("errors were found"));
}

#[tokio::test]
async fn check_missing_file_is_not_clean() {
    let bin = staged_or_skip!();
    let dir = temp_dir("check-missing");
    let _guard = Guard(dir.clone());

    // qemu-img check exits 1 for unopenable files too; the gate must treat
    // that as blocking (oracle: any non-zero => clean: false). Documented
    // conflation in the check module docs.
    let outcome = QemuImg::new(&bin)
        .check(&dir.join("does-not-exist.qcow2"))
        .await
        .expect("check");
    assert_eq!(outcome, CheckOutcome::Unclean);
}

#[tokio::test]
async fn check_non_qcow2_file_maps_to_error_outcome() {
    let bin = staged_or_skip!();
    let dir = temp_dir("check-not-qcow2");
    let _guard = Guard(dir.clone());
    let junk = dir.join("junk.bin");
    std::fs::write(&junk, b"not a qcow2 at all").expect("write junk");

    // "This image format does not support checks" exits 63 on the staged
    // build -> Error outcome (callers treat non-Clean as blocking).
    let outcome = QemuImg::new(&bin).check(&junk).await.expect("check");
    assert_eq!(outcome, CheckOutcome::Error);
}

#[tokio::test]
async fn missing_binary_is_typed_error() {
    // No staged binary needed: spawn ENOENT must surface as MissingBinary,
    // never a $PATH fallback or a panic.
    let bogus = PathBuf::from("/definitely/not/staged/qemu-img-vb-test");
    let qemu = QemuImg::new(&bogus);
    assert_eq!(qemu.binary(), bogus);

    let err = qemu.info(&PathBuf::from("/tmp/whatever.qcow2")).await.expect_err("info");
    match &err {
        QemuImgError::MissingBinary { path, .. } => assert_eq!(path, &bogus),
        other => panic!("expected MissingBinary, got {other:?}"),
    }

    let err = qemu
        .create_overlay(&PathBuf::from("/tmp/o.qcow2"), &PathBuf::from("/tmp/b.qcow2"))
        .await
        .expect_err("create");
    assert!(matches!(err, QemuImgError::MissingBinary { .. }), "got {err:?}");

    let err = qemu.check(&PathBuf::from("/tmp/o.qcow2")).await.expect_err("check");
    assert!(matches!(err, QemuImgError::MissingBinary { .. }), "got {err:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_kills_hanging_child() {
    // A fake "binary" that sleeps far past the deadline: the call must
    // return Timeout promptly and the child must be killed (no 30 s wait).
    let dir = temp_dir("timeout");
    let _guard = Guard(dir.clone());
    let script = write_script(&dir, "hang.sh", "sleep 30");

    let start = Instant::now();
    let err = QemuImg::with_timeout(&script, Duration::from_millis(250))
        .info(&dir.join("whatever.qcow2"))
        .await
        .expect_err("must time out");
    let elapsed = start.elapsed();
    assert!(
        matches!(err, QemuImgError::Timeout { timeout, .. } if timeout == Duration::from_millis(250)),
        "expected Timeout, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout path must not wait for the child (elapsed {elapsed:?})"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn malformed_json_is_typed_error() {
    // Fake "binary" printing non-JSON with exit 0: info must fail as
    // Malformed (fail-closed), not default to zeros.
    let dir = temp_dir("malformed");
    let _guard = Guard(dir.clone());
    let script = write_script(&dir, "badjson.sh", "printf 'not json\\n'\nexit 0");

    let err = QemuImg::new(&script)
        .info(&dir.join("whatever.qcow2"))
        .await
        .expect_err("must reject malformed JSON");
    assert!(matches!(err, QemuImgError::Malformed { .. }), "got {err:?}");
}