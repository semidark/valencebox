//! H-25 end-to-end stderr contract: `vb start` runs `vb_arbitrate::
//! run_arbitration` PRE-spawn, so the memory-overcommit warning reaches the
//! CLI's stderr (oracle `verbStart`: `for (const w of arb.warnings)
//! console.error("warning: " + w)`) before any worker launch is attempted.
//!
//! The in-process `tests/cli.rs` suite proves the refusal legs (exit 3 /
//! exit 4 happen with zero spawn calls), but `RunOutput` only captures
//! `CliError` messages — `eprintln!` warnings ride the process stderr. This
//! file therefore runs the COMPILED `vb` binary as a child (the
//! `tests/ls_foreign.rs` pattern) with a real `SystemProbe`: the fixture VM
//! commits more memory than any plausible host has, so the warning leg fires
//! for real. The worker binary is pointed at a nonexistent path so the
//! post-arbitration spawn fails instantly — the warning must already be on
//! stderr at that point.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Hex-shaped base hash; the start gate only requires the staged files to
/// exist and the manifest to self-attest this hash (no content re-hash).
const BASE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("vb-bin-start-arb-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["state/vms", "state/bases", "runtime", "images", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    root
}

/// A never-booted VM whose spec commits ~1 PB of guest memory (guaranteed
/// overcommit against any real host probe).
fn vm_with_mem(root: &Path, id: &str, mem_mb: u64) {
    let dir = root.join("state").join("vms").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = root.join("ws");
    // JSON-escape the workspace path: on Windows `display()` yields
    // `C:\…`, a raw `\` is an invalid JSON escape and `parse_meta` fails
    // closed (same shape as the vb-arbitrate meta_json fix, run
    // 52389775526). The parsed value is byte-identical on every platform.
    let ws_escaped = ws
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    std::fs::write(
        dir.join("meta.json"),
        format!(
            "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
             \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{BASE_HASH}\",\
             \"guest\":\"x86_64\",\"workspaceDir\":\"{ws_escaped}\",\
             \"generation\":\"gen-1\",\"workspaceMb\":1024,\"spec\":{{\"memMb\":{mem_mb}}}}}",
        ),
    )
    .unwrap();
    std::fs::write(dir.join("boot-generation"), "never").unwrap();
    let base = root.join("state").join("bases").join(BASE_HASH);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("root.qcow2"), "fake-base").unwrap();
    std::fs::write(base.join("vmlinuz.bin"), "fake-kernel").unwrap();
    std::fs::write(base.join("initramfs.bin"), "fake-initramfs").unwrap();
    std::fs::write(base.join("base-manifest.json"), format!("{{\"hash\":\"{BASE_HASH}\"}}")).unwrap();
}

#[test]
fn start_prints_memory_overcommit_warning_to_stderr_before_spawn() {
    let root = scratch("memwarn");
    vm_with_mem(&root, "demo", 1_000_000_000);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vb-bin"));
    cmd.args(["start", "demo"])
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--runtime-dir")
        .arg(root.join("runtime"))
        .arg("--images-root")
        .arg(root.join("images"))
        .arg("--resources-root")
        .arg(root.join("resources"))
        .env_clear()
        .env("HOME", &root)
        // Post-arbitration spawn must fail instantly (no real workerd).
        .env("VALENCEBOX_WORKERD", "/nonexistent/vb-workerd-test-absent");
    // The C-16 `SystemProbe` shells out to the platform's own tools to
    // measure free disk (win32: `powershell` WMI). `.env_clear()` above
    // strips PATH — POSIX `execvp` falls back to `/usr/bin:/bin` so the
    // Linux `df` leg still resolves, but Windows `CreateProcess` has NO
    // default search path: with PATH gone, `powershell.exe` (reachable
    // only via the PATH entries in `%SystemRoot%\System32\WindowsPowerShell\v1.0`)
    // is unresolvable, the probe reads 0, and `check_free_disk` refuses
    // with exit 3 BEFORE the memory-overcommit warning stage ever prints
    // (hosted windows run 52407501237). A real `vb start` always inherits
    // the shell's PATH + system roots, so restore them here to mirror a
    // real invocation; the hermetic env base (nothing else) is kept.
    #[cfg(windows)]
    {
        cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
        if let Ok(sys) = std::env::var("SystemRoot") {
            cmd.env("SystemRoot", &sys);
            cmd.env("windir", &sys);
        }
        if let Ok(comspec) = std::env::var("ComSpec") {
            cmd.env("ComSpec", &comspec);
        }
    }
    let out = cmd.output().expect("run vb-bin");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    // The warning fired pre-spawn on the real stderr…
    assert!(
        stderr.contains("warning: memory overcommit"),
        "stderr: {stderr}"
    );
    // …and the run still ended in the (fast) worker-spawn failure, exit 1.
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(&root);
}
