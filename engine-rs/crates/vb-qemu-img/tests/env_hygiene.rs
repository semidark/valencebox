//! Env-hygiene test for the [`QemuImg`] adapter — isolated in its own test
//! binary on purpose.
//!
//! `std::env::set_var` is process-global: this is the ONLY test that mutates
//! process env, and no other test in this binary runs concurrently with it
//! (single `#[tokio::test]`). The main suite (`tests/qemu_img.rs`) therefore
//! never calls `std::env::*` at runtime — binary discovery uses the
//! compile-time `CARGO_MANIFEST_DIR` and temp dirs use a hard-coded `/tmp`
//! base — so there is no getenv/setenv race between test binaries' threads.
//!
//! POSIX-only (fake `/bin/sh` script); the whole file is cfg'd out elsewhere.

#![cfg(unix)]

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use vb_qemu_img::QemuImg;

const LEAK_MARKER: &str = "vb-qemu-img-env-leak-marker";

#[cfg(unix)]
#[tokio::test]
async fn spawn_clears_inherited_proxy_env() {
    // Arrange: a fake "binary" whose stdout is a dump of its own environment
    // (POSIX `set` lists every inherited variable as NAME=value).
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = PathBuf::from("/tmp").join(format!(
        "vb-qemu-img-env-hygiene-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let script = dir.join("envdump.sh");
    std::fs::write(&script, "#!/bin/sh\nset\n").expect("write fake script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake script");
    }

    // Poison the parent env with proxy variables; env_clear() must keep them
    // from reaching the child.
    for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy"] {
        std::env::set_var(var, LEAK_MARKER);
    }

    // Act: check() runs the child and captures its stdout even though the
    // exit-0 output lacks the clean marker (outcome is irrelevant here).
    let report = QemuImg::new(&script)
        .check_report(&dir.join("whatever.qcow2"))
        .await
        .expect("fake binary must run");

    // Assert: the child saw a working shell env (dash sets PWD) but none of
    // the poisoned proxy variables.
    assert!(
        report.stdout.contains("PWD="),
        "env dump ran but is missing PWD: {}",
        report.stdout
    );
    assert!(
        !report.stdout.contains(LEAK_MARKER),
        "proxy variables leaked into the child env: {}",
        report.stdout
    );

    let _ = std::fs::remove_dir_all(&dir);
}