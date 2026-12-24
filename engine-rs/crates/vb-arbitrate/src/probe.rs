//! [`HostProbe`] — the platform abstraction for the two host reads the
//! arbitration needs (port of the TS `interface HostProbe` +
//! `defaultHostProbe`, `sandbox/src/core/arbitration.ts:40-54`).
//!
//! The TS default reads `fs.statfsSync(path)` for free bytes and
//! `os.totalmem()` for RAM. Neither has a `std`-only, `unsafe`-free equivalent
//! in Rust (`std::fs` exposes no `statvfs`/`statfs`, and reading it would need
//! FFI, which `#![forbid(unsafe_code)]` forbids). So [`SystemProbe`] below is a
//! documented **stand-in** built from portable userland sources; production
//! (the worker / CLI) is expected to inject a native probe (a `libc::statvfs`
//! / `sysctl` binding) through this same trait.

use std::path::Path;
use std::process::Command;

/// The two host reads the arbitration performs, behind one injectable seam so
/// tests (and future platforms) supply their own numbers — exactly the TS
/// `HostProbe` contract.
pub trait HostProbe {
    /// Free bytes available to an unprivileged writer at `at_path`
    /// (TS `freeBytes`: `statfs.bavail * statfs.bsize`).
    fn free_bytes(&self, at_path: &Path) -> u64;

    /// Total host RAM in MiB (TS `totalMemMb`: `Math.floor(os.totalmem()/1MiB)`).
    fn total_mem_mb(&self) -> i64;
}

/// The default [`HostProbe`]: a std-only stand-in for `statvfs` + total RAM.
///
/// * **Free disk** — parses `df -kP <path>` (the POSIX `statvfs` stand-in; the
///   `Available` column is 1024-byte blocks available to unprivileged users,
///   matching `bavail * bsize`). Works on Linux and macOS. On failure it
///   returns `0`, which makes the free-disk check fail CLOSED (refuse) rather
///   than silently pass.
/// * **Total RAM** — parses `/proc/meminfo` `MemTotal` on Linux; falls back to
///   `sysctl -n hw.memsize` on macOS/BSD. Returns `0` if neither is available.
///
/// This is a convenience default, not the production probe: it shells out and
/// is POSIX-only (no Windows path). Callers that need exact `statvfs`
/// semantics or Windows support inject their own [`HostProbe`].
pub struct SystemProbe;

/// Static instance so callers can hand out a `&'static dyn HostProbe` default.
pub static DEFAULT_HOST_PROBE: SystemProbe = SystemProbe;

impl HostProbe for SystemProbe {
    fn free_bytes(&self, at_path: &Path) -> u64 {
        df_available_bytes(at_path)
    }

    fn total_mem_mb(&self) -> i64 {
        total_mem_mb()
    }
}

/// `df -kP <path>` → the `Available` column (1024-byte blocks) × 1024.
///
/// POSIX `-P` guarantees one data line per filesystem with the columns
/// `Filesystem 1024-blocks Used Available Capacity Mounted-on`; `Available` is
/// the 4th field. Any failure (missing `df`, unreadable path, unparsable
/// output) yields `0` so the caller fails closed.
fn df_available_bytes(path: &Path) -> u64 {
    let out = match Command::new("df").arg("-kP").arg(path).output() {
        Ok(out) if out.status.success() => out,
        _ => return 0,
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    // `-P` prints a header line then exactly one data line; take the last.
    let avail_kb: u64 = stdout
        .lines()
        .last()
        .unwrap_or("")
        .split_whitespace()
        .nth(3)
        .and_then(|field| field.parse().ok())
        .unwrap_or(0);
    avail_kb.saturating_mul(1024)
}

/// Total RAM in MiB: Linux `/proc/meminfo` `MemTotal` (kB), else macOS/BSD
/// `sysctl -n hw.memsize` (bytes). `0` when neither source is readable.
fn total_mem_mb() -> i64 {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                return (kb / 1024) as i64;
            }
        }
    }
    if let Ok(out) = Command::new("sysctl").arg("-n").arg("hw.memsize").output() {
        if out.status.success() {
            let bytes: u64 = String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .unwrap_or(0);
            return (bytes / (1024 * 1024)) as i64;
        }
    }
    0
}
