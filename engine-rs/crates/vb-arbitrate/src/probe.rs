//! [`HostProbe`] — the platform abstraction for the two host reads the
//! arbitration needs (port of the TS `interface HostProbe` +
//! `defaultHostProbe`, `sandbox/src/core/arbitration.ts:40-54`).
//!
//! The TS default reads `fs.statfsSync(path)` for free bytes and
//! `os.totalmem()` for RAM. Neither has a `std`-only, `unsafe`-free
//! equivalent in Rust (`std::fs` exposes no `statvfs`/`statfs`, and reading
//! it would need FFI, which `#![forbid(unsafe_code)]` forbids). So
//! [`SystemProbe`] below is a documented **stand-in** built from portable
//! userland sources on every host OS (C-16,
//! `docs/REVIEW-2026-12-28-pre-merge.md`): `df` on Linux/macOS, WMI via
//! PowerShell on win32 (the same tool-probe pattern as `kill`/`tasklist`/
//! `taskkill` elsewhere in the engine — no FFI, no new dependencies).
//! Callers that need exact `statvfs` semantics can still inject a native
//! [`HostProbe`] through this trait.
//!
//! C-16 also fixed the fresh-install blocker: arbitration runs BEFORE
//! `state_dir` exists, so [`SystemProbe::free_bytes`] probes the nearest
//! EXISTING ancestor of the given path instead of the (missing) path
//! itself — `df <nonexistent>` used to return 0 and refuse `vb create`
//! with exit 3 on every first run.

use std::path::Path;
use std::process::Command;

/// win32 `CREATE_NO_WINDOW`: suppress the console window a console-subsystem
/// child would allocate when spawned by the detached, console-less worker
/// (std-only twin of the oracle's `windowsHide: true`; same rationale as
/// `vb-workerd`'s constant of the same name). Only win32 spawn sites call it.
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    cmd.creation_flags(0x0800_0000);
}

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

/// The default [`HostProbe`]: a std-only stand-in for `statvfs` + total RAM
/// on every host OS (C-16).
///
/// * **Free disk** — Linux/macOS: `df -kP <anchor>` (the POSIX `statvfs`
///   stand-in; the `Available` column is 1024-byte blocks available to
///   unprivileged users, matching `bavail * bsize`). win32: WMI
///   `Win32_LogicalDisk.FreeSpace` for the path's drive (the
///   `GetDiskFreeSpaceExW` stand-in — direct FFI would need `unsafe`, which
///   this workspace forbids; the CIM tool probe carries the same numbers).
///   The probe target is the nearest EXISTING ancestor of `at_path` (POSIX)
///   — arbitration runs before `state_dir` is created, and probing a missing
///   path fails closed with 0 (C-16 fresh-install blocker). On failure it
///   returns `0`, which makes the free-disk check fail CLOSED (refuse) rather
///   than silently pass.
/// * **Total RAM** — Linux `/proc/meminfo` `MemTotal`; macOS/BSD
///   `sysctl -n hw.memsize`; win32 WMI `Win32_OperatingSystem.TotalVisibleMemorySize`
///   (the `GlobalMemoryStatusEx` stand-in, same rationale). Returns `0` if
///   the source is unavailable.
///
/// This is a convenience default, not a libc binding: it shells out to the
/// platform's own tools (the engine's established probe pattern). Callers
/// that need exact `statvfs` semantics inject their own [`HostProbe`].
pub struct SystemProbe;

/// Static instance so callers can hand out a `&'static dyn HostProbe` default.
pub static DEFAULT_HOST_PROBE: SystemProbe = SystemProbe;

impl HostProbe for SystemProbe {
    fn free_bytes(&self, at_path: &Path) -> u64 {
        // R2-H12 (C-16 residual): absolutize first. A relative `--state-dir`
        // breaks every leg otherwise: win32 `drive_letter_from_display`
        // yields None for a bare relative name, and POSIX
        // `nearest_existing_ancestor` walks a single-component nonexistent
        // relative path's `parent()` straight to `""` (exists() == false),
        // so the walk dies before finding the CWD's filesystem.
        let at_path = std::path::absolute(at_path).unwrap_or_else(|_| at_path.to_path_buf());
        let at_path = at_path.as_path();
        #[cfg(windows)]
        {
            windows_free_bytes(at_path)
        }
        #[cfg(not(windows))]
        {
            // C-16: `vb create` arbitrates BEFORE the state dir exists;
            // `df <nonexistent>` fails → 0 → exit 3 on every fresh install.
            // Probe the nearest existing ancestor instead — the filesystem
            // that will host the state dir (same mount, same free space).
            let anchor = nearest_existing_ancestor(at_path).unwrap_or(at_path);
            df_available_bytes(anchor)
        }
    }

    fn total_mem_mb(&self) -> i64 {
        #[cfg(windows)]
        {
            windows_total_mem_mb()
        }
        #[cfg(not(windows))]
        {
            total_mem_mb()
        }
    }
}

/// `df -kP -- <path>` → the `Available` column (1024-byte blocks) × 1024,
/// parsed by [`parse_df_available_kb`].
///
/// POSIX `-P` guarantees one data line per filesystem with the columns
/// `Filesystem 1024-blocks Used Available Capacity% Mounted-on`. R2-H12
/// (C-16 residual): `LC_ALL=C` pins the English tool output, `--` ends
/// option parsing so a path beginning with `-` (or a macOS automount
/// entry) cannot be misparsed, and the column is located relative to the
/// `Capacity%` token rather than by fixed index — macOS SMB/automount
/// `Filesystem` fields can contain spaces, which shift the early columns.
/// Any failure (missing `df`, unreadable path, unparsable output) yields
/// `0` so the caller fails closed.
#[cfg(not(windows))]
fn df_available_bytes(path: &Path) -> u64 {
    let out = match Command::new("df")
        .env("LC_ALL", "C")
        .args(["-kP", "--"])
        .arg(path)
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return 0,
    };
    parse_df_available_kb(&String::from_utf8_lossy(&out.stdout)).saturating_mul(1024)
}

/// Parse `df -kP` stdout: the last non-empty line's `Available` column —
/// the cell immediately before the `Capacity%` cell (the mount point may
/// contain spaces, shifting the early cells; the capacity cell is the
/// first token ending in `%`). Pure — compiled and unit-tested on every
/// platform (C-16 / R2-H12).
#[cfg(any(test, not(windows)))]
fn parse_df_available_kb(stdout: &str) -> u64 {
    let Some(data) = stdout.lines().rev().find(|l| !l.trim().is_empty()) else {
        return 0;
    };
    let mut prev: Option<&str> = None;
    for token in data.split_whitespace() {
        if token.ends_with('%') {
            // `Available` is the cell before the capacity cell. When a
            // filesystem reports it as `-` (unavailable), fail closed.
            return prev.and_then(|t| t.parse().ok()).unwrap_or(0);
        }
        prev = Some(token);
    }
    0
}

/// Total RAM in MiB: Linux `/proc/meminfo` `MemTotal` (kB), else macOS/BSD
/// `sysctl -n hw.memsize` (bytes). `0` when neither source is readable.
#[cfg(not(windows))]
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

/// Nearest existing ancestor of `path` (inclusive), walking `Path::parent()`
/// upward (C-16). `None` only when the walk leaves the root without finding
/// anything (e.g. a bare relative name with no existing parent) — the caller
/// then fails closed. An existing path is its own anchor.
///
/// Compiled on every platform (pure path math) so the unit test runs on the
/// host gate; only the POSIX `free_bytes` leg consumes it (the win32 CIM
/// probe resolves by drive letter and needs no walk).
#[cfg(any(test, not(windows)))]
fn nearest_existing_ancestor(path: &Path) -> Option<&Path> {
    let mut cur = path;
    loop {
        if cur.exists() {
            return Some(cur);
        }
        cur = cur.parent()?;
    }
}

/// Drive letter (`"C"`) from a win32 path display string: `C:\...` and the
/// verbatim `\\?\C:\...` form both yield the letter; UNC (`\\server\share`),
/// relative and letterless paths yield `None` (the caller fails closed — no
/// drive to query). Pure — compiled and unit-tested on every platform (C-16);
/// the component-based `Prefix` route is untestable off-Windows, this string
/// form is stable everywhere.
#[cfg(any(test, windows))]
fn drive_letter_from_display(display: &str) -> Option<String> {
    // Verbatim prefix: `\\?\C:\...` → the letter follows the `?\`.
    let s = display.strip_prefix(r"\\?\").unwrap_or(display);
    let mut chars = s.chars();
    let letter = chars.next()?;
    if !letter.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    Some(letter.to_string())
}

/// win32 free bytes (C-16): WMI `Win32_LogicalDisk.FreeSpace` (bytes) for the
/// drive the path lives on — the std-only stand-in for `GetDiskFreeSpaceExW`
/// (direct FFI would need `unsafe`, which this workspace forbids; the CIM
/// tool probe is the engine's established pattern). R2-H12: the drive is
/// selected with a WMI `-Filter` (server-side) instead of enumerating every
/// `Win32_LogicalDisk` instance — offline SMB/network mappings make that
/// enumeration stall (each dead mapping blocks on a reconnect timeout).
/// The filter string splices only the drive letter, validated `[A-Za-z]` by
/// [`drive_letter_from_display`], so no quoting can escape. Any failure (no
/// drive, no PowerShell, no instance) yields `0` → the free-disk check
/// fails closed.
#[cfg(windows)]
fn windows_free_bytes(at_path: &Path) -> u64 {
    let Some(letter) = drive_letter_from_display(&at_path.display().to_string()) else {
        return 0;
    };
    let script = windows_free_space_script(&letter);
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    hide_console(&mut cmd);
    let Ok(out) = cmd.output() else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
}

/// The PowerShell one-liner behind [`windows_free_bytes`], split out so the
/// `-Filter` shape is pinned by a test on every platform (R2-H12).
#[cfg(any(test, windows))]
fn windows_free_space_script(letter: &str) -> String {
    format!(
        "Get-CimInstance Win32_LogicalDisk -Filter \"DeviceID='{letter}:'\" \
         | Select-Object -ExpandProperty FreeSpace"
    )
}

/// win32 total RAM in MiB (C-16): WMI `Win32_OperatingSystem.TotalVisibleMemorySize`
/// (KiB) — the std-only stand-in for `GlobalMemoryStatusEx`, same tool-probe
/// rationale as [`windows_free_bytes`]. Semantics match the oracle's
/// `Math.floor(os.totalmem()/1MiB)`: total physical RAM, floored to MiB.
/// `0` when the source is unavailable (fails the memory warning closed —
/// the check only WARNs on overcommit, never refuses).
#[cfg(windows)]
fn windows_total_mem_mb() -> i64 {
    const SCRIPT: &str = "Get-CimInstance Win32_OperatingSystem \
                          | Select-Object -ExpandProperty TotalVisibleMemorySize";
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
    hide_console(&mut cmd);
    let Ok(out) = cmd.output() else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let kib: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    (kib / 1024) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_existing_ancestor_walks_up_past_missing_dirs() {
        // C-16 regression: `vb create` arbitrates BEFORE the state dir
        // exists; the walk must land on the first existing ancestor (the
        // filesystem that will host it), not fail on the missing tail.
        let root = std::env::temp_dir().join(format!("vb-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let missing = root.join("a").join("b").join("c");
        assert!(!missing.exists(), "precondition: tail missing");
        assert_eq!(
            nearest_existing_ancestor(&missing).unwrap(),
            root.as_path(),
            "walk stops at the first existing ancestor"
        );
        // An existing path is its own anchor.
        assert_eq!(nearest_existing_ancestor(&root).unwrap(), root.as_path());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drive_letter_from_display_handles_plain_and_verbatim() {
        // C-16: the win32 free-disk probe resolves its CIM query by drive
        // letter; plain and `\\?\` verbatim forms both yield it.
        assert_eq!(drive_letter_from_display(r"C:\Users\x").as_deref(), Some("C"));
        assert_eq!(drive_letter_from_display(r"\\?\C:\Users\x").as_deref(), Some("C"));
        // The letter is returned verbatim (WMI `-eq` is case-insensitive,
        // so no normalization is needed).
        assert_eq!(drive_letter_from_display(r"d:\state").as_deref(), Some("d"));
        // UNC, relative, POSIX and empty paths have no drive: None (fail
        // closed at the call site).
        assert_eq!(drive_letter_from_display(r"\\server\share\x"), None);
        assert_eq!(drive_letter_from_display(r"state\vm"), None);
        assert_eq!(drive_letter_from_display("/home/x"), None);
        assert_eq!(drive_letter_from_display(""), None);
        assert_eq!(drive_letter_from_display(r"1:\x"), None, "digit is not a drive");
    }

    #[test]
    fn df_parser_locates_available_via_capacity_column() {
        // R2-H12: plain GNU shape — Available is the token before `67%`
        // (the parser returns the raw 1024-block count; the caller scales).
        let plain = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n\
                     /dev/sda1      40000000 25000000  12345000      67% /\n";
        assert_eq!(parse_df_available_kb(plain), 12345000);
        // macOS SMB/automount: the Filesystem field contains spaces, which
        // shifts a fixed-index parse; the Capacity-relative parse is stable.
        let spaced = "Filesystem          1024-blocks     Used  Available Capacity Mounted on\n\
                      //user@host/my share  999999999 888888888  42424242      42% /Volumes/my share\n";
        assert_eq!(parse_df_available_kb(spaced), 42424242);
        // Garbage / empty → 0 (fail closed).
        assert_eq!(parse_df_available_kb(""), 0);
        assert_eq!(parse_df_available_kb("df: nope\n"), 0);
    }

    #[test]
    fn free_bytes_accepts_relative_state_dir() {
        // R2-H12 regression: a relative `--state-dir` whose tail does not
        // exist yet (the fresh-install shape) must still report the CWD's
        // filesystem — before the absolutize fix this walked parent() to
        // `""`, failed the anchor walk, and returned 0 → exit 3.
        let free = DEFAULT_HOST_PROBE.free_bytes(std::path::Path::new(
            "vb-arb-relative-missing-dir",
        ));
        assert!(free > 0, "relative missing path must resolve to the CWD fs");
    }

    #[test]
    fn windows_free_space_script_pushes_wmi_filter() {
        // R2-H12: the drive must be selected server-side with `-Filter` —
        // enumerating all Win32_LogicalDisk instances stalls on offline
        // SMB/network mappings (each dead mapping blocks on reconnect).
        let script = windows_free_space_script("C");
        assert!(
            script.contains(r#"-Filter "DeviceID='C:'""#),
            "script must push the DeviceID filter into WMI: {script}"
        );
        assert!(
            !script.contains("Where-Object"),
            "no client-side enumeration: {script}"
        );
    }
}
