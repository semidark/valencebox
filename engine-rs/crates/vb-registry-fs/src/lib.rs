//! The real-filesystem [`RegistryStore`] adapter (the production seam
//! `vb-registry` documents as a gap).
//!
//! Layout (oracle `sandbox/src/core/registry.ts`):
//!   - `<state>/vms/<id>/meta.json`, `state/last-exit`, `boot-generation`,
//!     `logs/`, `overlay.qcow2`
//!   - `<runtime>/<id>/worker.pid` (JSON `{pid, nonce}`), `worker.sock`
//!   - `<state>/bases/<hash>/root.qcow2` (content-addressed bases)
//!
//! Platform liveness and enumeration (C-15,
//! `docs/REVIEW-2026-12-28-pre-merge.md`): pid liveness probes per OS
//! (Linux `/proc`, macOS/BSD `kill -0` ESRCH-vs-EPERM, win32 `tasklist`),
//! QEMU enumeration per OS (Linux `/proc` walker, macOS/BSD
//! `ps -axo pid=,uid=,command=`, win32 WMI `Win32_Process` command lines),
//! worker liveness on the POSIX `worker.sock` connect / win32 scoped
//! named-pipe open (`ERROR_PIPE_BUSY` = reachable), and the full
//! TERM→wait→KILL escalation ladder in `kill_worker` on every host OS.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use vb_registry::store::{QemuProcess, RegistryStore, StoreError, TmpRoot};

/// win32 `CREATE_NO_WINDOW`: the worker is spawned detached (no console), so
/// every console-subsystem child it spawns (powershell/tasklist/taskkill
/// probes) allocates a new visible console window unless this flag is set
/// (std-only twin of the oracle's `windowsHide: true`; same rationale as
/// `vb-workerd`'s constant of the same name).
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    cmd.creation_flags(0x0800_0000);
}

/// Oracle `killWorker` deadlines (`registry.ts:1007-1014`): SIGTERM budget,
/// poll cadence and the post-SIGKILL grace.
const KILL_TERM_BUDGET: Duration = Duration::from_secs(15);
const KILL_POLL: Duration = Duration::from_millis(100);
const KILL_GRACE: Duration = Duration::from_millis(500);

/// The three normalized base files (oracle `baseFiles`, mirrored by
/// `vb-hash::base::BASE_FILES` / `vb-bin`'s `base_files`): a content-addressed
/// base dir is only attestable with all three plus `base-manifest.json`.
const BASE_FILES: [&str; 3] = ["root.qcow2", "vmlinuz.bin", "initramfs.bin"];

/// Per-process monotonic counter for `last-exit.tmp-*` names (M-23): a bare
/// PID collides when the same process writes twice, so the temp name is
/// `<final>.tmp-<pid>-<seq>` — unique within the process and across the pid
/// space. The doctor tmp sweep only scans top-level `vms/`/`bases/` entries,
/// so this nested name is never swept.
static LAST_EXIT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// POSIX `worker.sock` connect probe (fail-closed: any error means
/// unreachable). The win32 twin is [`pipe_connects`] — win32 workers answer
/// on a scoped named pipe, not a filesystem socket (C-15).
#[cfg(not(windows))]
fn socket_connects(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// win32 ADDR-01 control-pipe name for one VM's worker
/// (`\\.\pipe\valencebox-<scope16>-worker`), `<scope16>` = first 16 hex
/// chars of SHA-256 of the **lowercased** runtime dir (oracle `sock.ts`).
/// Mirror of the worker's private `vb-workerd/src/lock.rs::pipe_scope_hex16`
/// — the source of truth, whose ADDR-01 vectors the unit tests below pin
/// (`vb-bin/tests/sshbridge_win32.rs` pins the forward-pipe twin). Compiled
/// on every platform (pure string math) so the vector tests run on the host
/// gate (C-15).
#[cfg(any(test, windows))]
fn worker_pipe_name(runtime_dir: &Path) -> String {
    let digest = vb_hash::sha256_hex(runtime_dir.display().to_string().to_lowercase().as_bytes());
    format!(r"\\.\pipe\valencebox-{}-worker", &digest[..16])
}

/// win32 pipe liveness probe (C-15): synchronous CreateFileW via std's
/// `OpenOptions` — the std-only twin of `vb-rpc-io`'s tokio pipe probe, with
/// the same bounded block (an armed instance answers immediately, a dead
/// name fails immediately, an all-instances-busy pipe waits the pipe's
/// default timeout ~50 ms). `ERROR_PIPE_BUSY` (231) means the pipe exists
/// with every instance busy — something LIVE owns the name (reachable). Any
/// other error is unreachable (fail-closed).
#[cfg(windows)]
fn pipe_connects(pipe_name: &str) -> bool {
    match std::fs::OpenOptions::new().read(true).open(pipe_name) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(231), // ERROR_PIPE_BUSY
    }
}

/// Mirror of the TS `QEMU_ARG_RE` = `/(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/`.
/// The match must end at the string's end (optionally after `.exe`), so the
/// last `qemu-system-` occurrence is the only candidate (an earlier one's
/// tail would contain the later one's `-`, which is not in the class).
fn is_qemu_arg(arg: &str) -> bool {
    let s = arg.strip_suffix(".exe").unwrap_or(arg);
    let Some(idx) = s.rfind("qemu-system-") else {
        return false;
    };
    if idx != 0 {
        let prev = s.as_bytes()[idx - 1];
        if prev != b'/' && prev != b'\\' {
            return false;
        }
    }
    let rest = &s[idx + "qemu-system-".len()..];
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Oracle `enumerateQemuLinux`: one `/proc/<pid>` pass — numeric dirs,
/// NUL-split cmdline, staged-or-not qemu-system argv, owner uid from the
/// proc dir's stat. A process that vanishes mid-walk is skipped (the TS
/// `catch` does the same).
#[cfg(target_os = "linux")]
fn enumerate_qemu() -> Vec<QemuProcess> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{name}/cmdline")) else {
            continue;
        };
        let args: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if !args.iter().any(|a| is_qemu_arg(a)) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(format!("/proc/{name}")) else {
            continue;
        };
        #[cfg(unix)]
        let uid = {
            use std::os::unix::fs::MetadataExt;
            meta.uid()
        };
        #[cfg(not(unix))]
        let uid = 0u32;
        out.push(QemuProcess {
            pid,
            uid: Some(uid),
            cmdline: args.join(" "),
            args,
        });
    }
    out
}

/// darwin/BSD (C-15): `ps -axwwo pid=,uid=,command=` — one line per process,
/// numeric uid, full command line (macOS has no `/proc`). The `w` flag is
/// repeated (R2-H11): one `w` only widens to the terminal width, and a
/// piped `ps` (no tty) truncates `command=` at 79 columns, cutting off the
/// `-blockdev ...,filename=<vm_dir>/overlay.qcow2` tail that `find_owner`
/// matches on — orphans would be missed. `-ww` removes the limit.
/// `ps` gives no
/// NUL-separated argv, so argv is whitespace-split: a staged path with
/// spaces degrades the staged-binary guard fail-closed to `NotStagedBinary`
/// (orphan not reaped), never a false reap.
#[cfg(all(unix, not(target_os = "linux")))]
fn enumerate_qemu() -> Vec<QemuProcess> {
    let Ok(out) = Command::new("ps").args(PS_ARGS).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_ps_output(&String::from_utf8_lossy(&out.stdout))
}

/// darwin/BSD `ps` argv (R2-H11): `-ww` lifts the piped-output truncation
/// (`command=` is cut at 79 columns otherwise, hiding the `-blockdev`
/// filename tail `find_owner` matches). Pinned by
/// `tests::darwin_ps_args_use_unlimited_width`.
#[cfg(all(unix, not(target_os = "linux")))]
const PS_ARGS: [&str; 2] = ["-axwwo", "pid=,uid=,command="];

/// win32 (C-15): WMI `Win32_Process` via PowerShell — the only safe surface
/// that carries command lines (`tasklist` does not). One `pid|commandline`
/// line per process whose exe name looks like `qemu-system-*`; the parser
/// re-filters on the oracle's argv match. Processes with no readable command
/// line (other users' processes) are filtered PowerShell-side: identity
/// unverifiable → fail-closed (never reported, never reaped).
///
/// The script uses only string literals and core cmdlets (works under
/// Constrained Language Mode); `-NoProfile -NonInteractive` keeps it fast.
/// R2-M11: the name filter is pushed into WMI (`-Filter`, server-side, so
/// only QEMU rows cross the pipe), and `[Console]::OutputEncoding` is set
/// to UTF-8 so command lines survive redirection instead of riding the
/// console code page — the assignment is `try`-wrapped because Constrained
/// Language Mode rejects it (then the old code-page residual remains: a
/// mangled row fails the argv match, never a false reap).
#[cfg(windows)]
fn enumerate_qemu() -> Vec<QemuProcess> {
    const SCRIPT: &str = "try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }; \
        Get-CimInstance Win32_Process -Filter \"Name LIKE 'qemu-system-%'\" \
        | Where-Object { $_.CommandLine } \
        | ForEach-Object { $_.ProcessId.ToString() + '|' + $_.CommandLine }";
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
    hide_console(&mut cmd);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_win_enum_output(&String::from_utf8_lossy(&out.stdout))
}

/// Exotic targets without a ported enumerator: empty (fail-closed — the
/// derivation then carries liveness on the socket-probe half).
#[cfg(not(any(target_os = "linux", all(unix, not(target_os = "linux")), windows)))]
fn enumerate_qemu() -> Vec<QemuProcess> {
    Vec::new()
}

/// Parse `ps -axo pid=,uid=,command=` output: `<pid> <uid> <command...>`
/// lines (columns right-aligned; the command is everything after the second
/// column, original spacing preserved). Pure — compiled and unit-tested on
/// every platform (C-15), used only on macOS/BSD.
#[cfg(any(test, all(unix, not(target_os = "linux"))))]
fn parse_ps_output(text: &str) -> Vec<QemuProcess> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(ws) = trimmed.find(|c: char| c.is_whitespace()) else {
            continue;
        };
        let Ok(pid) = trimmed[..ws].parse::<i64>() else {
            continue;
        };
        let rest = trimmed[ws..].trim_start();
        let Some(ws2) = rest.find(|c: char| c.is_whitespace()) else {
            continue;
        };
        let Ok(uid) = rest[..ws2].parse::<u32>() else {
            continue;
        };
        let cmd = rest[ws2..].trim_start();
        if cmd.is_empty() {
            continue;
        }
        let args: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        if !args.iter().any(|a| is_qemu_arg(a)) {
            continue;
        }
        out.push(QemuProcess {
            pid,
            uid: Some(uid),
            cmdline: cmd.to_string(),
            args,
        });
    }
    out
}

/// Split a WMI command line into argv tokens honouring double-quoted spans
/// (the `CommandLineToArgvW` rule this crate needs: argv elements with spaces
/// arrive quoted, e.g. `"C:\Program Files\vb\qemu-system-x86_64.exe"`).
/// Backslash runs are literal EXCEPT immediately before a `"`: `2n`
/// backslashes collapse to `n` and the quote toggles the quoted span,
/// `2n+1` collapse to `n` plus one literal `"` (R2-M11 — WMI hands back the
/// raw command line, so an argv element containing a quoted string arrives
/// with `\"` escapes that a naive split shreds). Pure — unit-tested on every
/// platform (C-15).
#[cfg(any(test, windows))]
fn split_win_command_line(cmd: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut backslashes = 0usize;
    let flush_backslashes = |cur: &mut String, n: &mut usize| {
        if *n > 0 {
            cur.push_str(&"\\".repeat(*n));
            *n = 0;
        }
    };
    for ch in cmd.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Half the run is literal; an odd run escapes the quote,
                // an even one toggles the quoted span (the trailing quote
                // of a path like `C:\dir\"` is the even case).
                cur.push_str(&"\\".repeat(backslashes / 2));
                if backslashes % 2 == 1 {
                    cur.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
                backslashes = 0;
                started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                flush_backslashes(&mut cur, &mut backslashes);
                if started {
                    tokens.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                flush_backslashes(&mut cur, &mut backslashes);
                cur.push(c);
                started = true;
            }
        }
    }
    flush_backslashes(&mut cur, &mut backslashes);
    if started {
        tokens.push(cur);
    }
    tokens
}

/// Parse the win32 enumerator's `pid|commandline` output (one line per
/// matching process — the shape the PowerShell script emits). Pure —
/// compiled and unit-tested on every platform (C-15). argv is
/// quote-aware-tokenized (paths with spaces survive) and re-filtered on the
/// oracle's `QEMU_ARG_RE` argv match; `uid` stays `None` (WMI carries no
/// owner uid without a per-process `GetOwner` invocation — the uid guard
/// then sees two unknown sides, which is not "foreign").
#[cfg(any(test, windows))]
fn parse_win_enum_output(text: &str) -> Vec<QemuProcess> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((pid_s, cmd)) = line.split_once('|') else {
            continue;
        };
        let Ok(pid) = pid_s.trim().parse::<i64>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let args = split_win_command_line(cmd);
        if !args.iter().any(|a| is_qemu_arg(a)) {
            continue;
        }
        out.push(QemuProcess {
            pid,
            uid: None,
            cmdline: cmd.to_string(),
            args,
        });
    }
    out
}

/// Home directory (`HOME`, `/` fallback so the uid probe never panics on a
/// bare environment). Unix-only: its sole consumer is the unix leg of
/// `current_uid` (win32 has no uid to probe — `current_uid` returns `None`
/// there, so the helper would be dead code on win32).
#[cfg(unix)]
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Real store over a state dir + per-VM runtime root.
#[derive(Clone)]
pub struct FsRegistryStore {
    state_dir: PathBuf,
    runtime_root: PathBuf,
    /// Staged `qemu-img` (from `vb-paths`); `None` → overlay checks fail
    /// closed with "not staged" instead of a `$PATH` fallback.
    qemu_img: Option<PathBuf>,
    /// Staged QEMU platform dir for the reconcile staged-path guard.
    staged_qemu_dir: Option<PathBuf>,
}

impl FsRegistryStore {
    pub fn new(
        state_dir: impl Into<PathBuf>,
        runtime_root: impl Into<PathBuf>,
        qemu_img: Option<PathBuf>,
        staged_qemu_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            state_dir: state_dir.into(),
            runtime_root: runtime_root.into(),
            qemu_img,
            staged_qemu_dir,
        }
    }

    pub fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("vms").join(id)
    }

    pub fn vm_runtime_dir(&self, id: &str) -> PathBuf {
        self.runtime_root.join(id)
    }

    fn worker_sock(&self, id: &str) -> PathBuf {
        self.vm_runtime_dir(id).join("worker.sock")
    }

    fn pidfile(&self, id: &str) -> PathBuf {
        self.vm_runtime_dir(id).join("worker.pid")
    }

    fn remove_path(path: &Path) -> Result<(), StoreError> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            // R2-M10 (M-17 gap): Windows `remove_dir_all` fails with
            // `PermissionDenied` on read-only files — and a crashed base
            // import leaves exactly those (`.tmp-<pid>-*` staging trees
            // written read-only by `vb-bin`'s `set_read_only`), so `vb
            // doctor` could not reap them. Clear the attribute tree-wide
            // and retry once (mirrors `vb-bin/src/base.rs`
            // `remove_dir_all_force`); on POSIX unlink consults the
            // directory's write bit, not the file's, so the first attempt
            // already succeeds and the retry never runs.
            Err(_first) => {
                clear_read_only_tree(path);
                match std::fs::remove_dir_all(path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(StoreError::Io(format!("{path:?}: {e}"))),
                }
            }
        }
    }
}

/// Walk `root` and clear the read-only attribute on every entry under it
/// (the root itself is not touched), best-effort: unreadable members and
/// attribute failures are skipped so the caller's retry always runs
/// (R2-M10; ported from `vb-bin/src/base.rs::clear_read_only_tree`). The
/// attribute write is `cfg(windows)`-gated: on Unix `set_readonly(false)`
/// rewrites the mode (ORs write bits back in) — a surprising side effect
/// for entries POSIX can already delete (same rationale as clippy's
/// `permissions_set_readonly_false`, allowed here: on Windows clearing
/// FILE_ATTRIBUTE_READONLY is the desired primitive).
#[allow(clippy::permissions_set_readonly_false)]
fn clear_read_only_tree(root: &Path) -> usize {
    let mut visited = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Unreadable or not a directory: leave it to `remove_dir_all`.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            let path = entry.path();
            // symlink_metadata: never follow symlinks (`remove_dir_all`
            // does not either), so a symlinked directory cannot loop.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            #[cfg(windows)]
            if meta.permissions().readonly() {
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&path, perms);
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    visited
}

/// `process.kill(pid, 0)` without libc (C-15): Linux `/proc/<pid>` exists;
/// macOS/BSD `kill -0` (ESRCH vs EPERM); win32 `tasklist` PID filter.
/// Platforms without a probe report `false` (fail-closed).
fn pid_alive(pid: i64) -> bool {
    pid_liveness(pid).unwrap_or(false)
}

/// The POSIX `kill` tool with its locale pinned (R2-M09): the EPERM/ESRCH
/// classifiers below match the fixed English errno(3) strings, so every
/// `kill` call must run under `LC_ALL=C` — a localized macOS/BSD stderr
/// would otherwise misread EPERM ("exists, other user") as "already dead"
/// or a real ESRCH as a signal failure. Pinned by
/// `tests::kill_command_pins_lc_all_c`.
#[cfg(not(windows))]
fn kill_command() -> Command {
    let mut cmd = Command::new("kill");
    cmd.env("LC_ALL", "C");
    cmd
}

/// macOS/BSD `kill -0 <pid>` liveness: exit 0 = alive; EPERM ("Operation not
/// permitted") = the pid exists but belongs to another user = alive; ESRCH
/// ("No such process") = dead. (C-15: macOS had no probe — `pid_alive`
/// returned `false` for every live worker, so `vb doctor --repair` deleted
/// live `.tmp-<pid>-*` staging dirs and reconcile never saw the orphan.)
#[cfg(all(unix, not(target_os = "linux")))]
fn kill_zero_alive(pid: i64) -> bool {
    match kill_command().args(["-0", &pid.to_string()]).output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => is_eperm_text(&out.stderr),
        Err(_) => false,
    }
}

/// win32 `tasklist /FI "PID eq <pid>" /NH /FO CSV` liveness. **The exit code
/// is not a liveness signal**: `tasklist` returns 0 whenever the filter ran,
/// even when nothing matched — the no-match `INFO:` line is informational.
/// Hosted windows run `52439525378` proved it: taskkill exit 0 on both the
/// TERM and KILL legs while the probe still reported the pid "alive" for the
/// whole 15 s TERM budget + KILL grace, so the ladder — correctly fail-closed
/// — returned `survived SIGKILL`. The CSV row is the truth: every matched row
/// opens with the quoted image name and carries the pid as its second quoted
/// field (`"ping.exe","3064","Console",...`), so a line starting with `"` that
/// contains `,"<pid>",` proves the pid exists. (C-15: win32 had no probe —
/// every running VM derived `Stopped(WorkerCrash)`/`HostShutdown`, `vb start`
/// spawned duplicate workers and `vb rm` touched live files.) No safe
/// `OpenProcess` exists in std; the tool is the safe surface (same pattern as
/// `taskkill` in [`signal`]).
#[cfg(windows)]
fn tasklist_alive(pid: i64) -> bool {
    let mut cmd = Command::new("tasklist");
    cmd.args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]);
    hide_console(&mut cmd);
    match cmd.output() {
        Ok(out) => tasklist_row_matches(&String::from_utf8_lossy(&out.stdout), pid),
        Err(_) => false,
    }
}

/// True when `text` holds a `tasklist /FO CSV /NH` row whose second quoted
/// field is exactly `pid` — the pid-exists test [`tasklist_alive`] shells out
/// for. Pure string matching so every platform's unit tests cover the row
/// semantics (C-17); no win32 required.
#[cfg(any(test, windows))]
fn tasklist_row_matches(text: &str, pid: i64) -> bool {
    // The pid field is quoted: `"ping.exe","3064","Console",...` — the
    // needle must include the surrounding quotes, not a bare `,3064,`.
    let field = format!(",\"{pid}\",");
    text.lines()
        .any(|line| line.starts_with('"') && line.contains(&field))
}

/// PID liveness with an "unknown" state: `Some(false)` = definitely dead,
/// `Some(true)` = alive, `None` = no probe on this platform (exotic targets
/// only — Linux, macOS/BSD and win32 all probe since C-15).
/// `kill_worker` treats `None` as alive-but-unobservable: the ladder's TERM
/// leg still fires and the wait sees `pid_alive == false` immediately (the
/// old fire-and-forget behaviour).
fn pid_liveness(pid: i64) -> Option<bool> {
    if pid <= 0 {
        return Some(false);
    }
    #[cfg(target_os = "linux")]
    {
        Some(Path::new(&format!("/proc/{pid}")).exists())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Some(kill_zero_alive(pid))
    }
    #[cfg(windows)]
    {
        Some(tasklist_alive(pid))
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Best-effort delivery of one signal to a worker/qemu pid via the platform
/// `kill` tool (no libc dependency): `sig` is `TERM` or `KILL`. win32 has no
/// SIGTERM equivalent — both spell `taskkill /F` (the only portable stop).
///
/// M-20: a pid that exited between the caller's liveness probe and this
/// signal is success, not an error — `vb rm --force` must not abort on a
/// worker that died one tick earlier. The proof of "already gone" is
/// platform-specific: Linux `/proc` liveness, win32 `taskkill`'s
/// process-not-found exit code, and the `kill` tool's ESRCH text elsewhere.
fn signal(pid: i64, sig: &str) -> Result<(), StoreError> {
    #[cfg(windows)]
    let out = {
        // `/T` kills the whole process tree (M-20): a worker's QEMU child
        // must not survive the worker as an orphaned process.
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        hide_console(&mut cmd);
        cmd.output()
    };
    #[cfg(not(windows))]
    let out = {
        // util-linux/procps `kill` need the signal spelled with a leading
        // dash (`kill -TERM <pid>`); the bare name is rejected.
        kill_command()
            .args([format!("-{sig}"), pid.to_string()])
            .output()
    };
    let out = out.map_err(|e| StoreError::Io(format!("kill {pid} (SIG{sig}): {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    // Already-exited race (M-20): when the target can be PROVEN gone
    // (`pid_liveness == Some(false)` — Linux `/proc`, macOS/BSD `kill -0`
    // ESRCH, win32 `tasklist` since C-15), the failed signal is success.
    if pid_liveness(pid) == Some(false) {
        return Ok(());
    }
    #[cfg(windows)]
    if out.status.code() == Some(128) {
        // taskkill's process-not-found exit code; no liveness probe exists on
        // win32, so the tool's own verdict is the proof.
        return Ok(());
    }
    #[cfg(not(windows))]
    if is_esrch_text(&out.stderr) {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&out.stderr);
    let detail = detail.trim();
    Err(StoreError::Io(if detail.is_empty() {
        format!("kill {pid} (SIG{sig}) failed: exit {}", out.status)
    } else {
        format!("kill {pid} (SIG{sig}) failed: exit {}: {detail}", out.status)
    }))
}

/// True when the platform `kill` tool's stderr is the ESRCH errno text
/// ("No such process" — the fixed errno(3) message of the Linux and macOS
/// `kill` tools; this crate has no libc, so the text is the portable ESRCH
/// probe). Only consulted after a failed signal.
#[cfg(not(windows))]
fn is_esrch_text(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("No such process")
}

/// True when the platform `kill` tool's stderr is the EPERM errno text
/// ("Operation not permitted" — the fixed errno(3) message of the Linux and
/// macOS `kill` tools). EPERM from `kill -0` proves the pid EXISTS (owned by
/// another user), so liveness is true (C-15).
#[cfg(all(unix, not(target_os = "linux")))]
fn is_eperm_text(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("Operation not permitted")
}

/// Write `json` to `tmp`, fsync it, then atomically rename onto `final_path`
/// (oracle `writeFileAtomic`). M-23: the fsync before the publish means a
/// crash cannot leave a zero-length or partial `last-exit`; the parent-dir
/// fsync is best-effort (unix only — Windows cannot open a directory for
/// fsync, hence "where feasible").
fn write_tmp_and_publish(state: &Path, final_path: &Path, tmp: &Path, json: &str) -> Result<(), StoreError> {
    let mut file = std::fs::File::create(tmp).map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
    file.write_all(json.as_bytes())
        .map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
    file.sync_all().map_err(|e| StoreError::Io(format!("{tmp:?} sync: {e}")))?;
    drop(file);
    std::fs::rename(tmp, final_path).map_err(|e| StoreError::Io(format!("{final_path:?}: {e}")))?;
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(state) {
        let _ = dir.sync_all();
    }
    // The directory-fsync leg is unix-only (win32 cannot open a directory
    // for fsync), so `state` is only read there — sink it explicitly on
    // win32 instead of renaming the parameter.
    #[cfg(not(unix))]
    let _ = state;
    Ok(())
}

/// Poll `alive` every [`KILL_POLL`] until it reports false or `budget`
/// elapses (the oracle's `killWorker` wait loop). `sleep` is injected so the
/// unit tests exercise the ladder without wall-clock.
fn wait_for_death(
    alive: &mut dyn FnMut() -> bool,
    sleep: &mut dyn FnMut(Duration),
    budget: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if !alive() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return !alive();
        }
        sleep(KILL_POLL);
    }
}

/// Oracle `killWorker` escalation (`registry.ts:996-1016`): SIGTERM, wait up
/// to `term_budget`, SIGKILL, wait `kill_grace`. `signal`/`alive`/`sleep` are
/// injected so tests exercise the full ladder with fake closures.
///
/// - `Ok(true)` — the pid died on SIGTERM (no escalation).
/// - `Ok(false)` — it needed the SIGKILL escalation and then died.
/// - `Err` — it was still alive after SIGKILL (fail-closed: the caller must
///   NOT proceed to delete the VM dir while the worker is still running).
fn escalate_worker(
    pid: i64,
    signal: &dyn Fn(&str) -> Result<(), StoreError>,
    alive: &mut dyn FnMut() -> bool,
    sleep: &mut dyn FnMut(Duration),
    term_budget: Duration,
    kill_grace: Duration,
) -> Result<bool, StoreError> {
    signal("TERM")?;
    if wait_for_death(alive, sleep, term_budget) {
        return Ok(true);
    }
    signal("KILL")?;
    if wait_for_death(alive, sleep, kill_grace) {
        return Ok(false);
    }
    Err(StoreError::Io(format!("worker pid {pid} survived SIGKILL")))
}

impl RegistryStore for FsRegistryStore {
    fn list_vm_ids(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.state_dir.join("vms");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(format!("{dir:?}: {e}"))),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| StoreError::Io(format!("{dir:?}: {e}")))?;
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(name.to_string());
                }
            }
        }
        Ok(ids)
    }

    fn vm_dir(&self, id: &str) -> String {
        self.vm_dir(id).display().to_string()
    }

    fn vm_dir_exists(&self, id: &str) -> bool {
        self.vm_dir(id).is_dir()
    }

    fn read_meta(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("meta.json")).ok()
    }

    fn read_last_exit_text(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("state").join("last-exit")).ok()
    }

    fn read_boot_generation(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("boot-generation")).ok()
    }

    fn read_pidfile_pid(&self, id: &str) -> Option<i64> {
        let raw = std::fs::read_to_string(self.pidfile(id)).ok()?;
        let value = vb_model::json::parse(&raw).ok()?;
        value.get("pid").and_then(vb_model::json::Value::as_f64).map(|p| p as i64)
    }

    fn base_image_ok(&self, hash: &str) -> Result<(), String> {
        let dir = self.state_dir.join("bases").join(hash);
        // H-30: the old gate only probed `root.qcow2.exists()` — a partial or
        // tampered base (missing kernel/initramfs, no manifest) passed. Verify
        // every staged file exists as a regular file AND is readable, then
        // require the manifest to self-attest the requested hash (oracle
        // `verifyBaseImage`: `manifest.hash !== hash` refuses).
        for name in BASE_FILES {
            let path = dir.join(name);
            let meta = std::fs::metadata(&path)
                .map_err(|e| format!("base image {} missing ({name}): {e}", dir.display()))?;
            if !meta.is_file() {
                return Err(format!("base image {} is not a regular file ({name})", dir.display()));
            }
            std::fs::File::open(&path)
                .map_err(|e| format!("base image {} unreadable ({name}): {e}", dir.display()))?;
        }
        let manifest = dir.join("base-manifest.json");
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| format!("base manifest unreadable in {}: {e}", dir.display()))?;
        let attested = vb_model::json::parse(&text)
            .ok()
            .and_then(|v| {
                v.get("hash")
                    .and_then(vb_model::json::Value::as_str)
                    .map(str::to_string)
            });
        if attested.as_deref() != Some(hash) {
            return Err(format!("base manifest hash mismatch in {}", dir.display()));
        }
        Ok(())
    }

    fn pid_alive(&self, pid: i64) -> bool {
        pid_alive(pid)
    }

    fn socket_reachable(&self, id: &str) -> bool {
        #[cfg(windows)]
        {
            // C-15: win32 workers answer on the scoped named pipe
            // (`\\.\pipe\valencebox-<scope16>-worker`), not a filesystem
            // socket — the name is re-derived from this store's runtime root
            // (ADDR-01, the same string the worker's lock hashes).
            pipe_connects(&worker_pipe_name(&self.vm_runtime_dir(id)))
        }
        #[cfg(not(windows))]
        {
            socket_connects(&self.worker_sock(id))
        }
    }

    fn socket_file_exists(&self, id: &str) -> bool {
        self.worker_sock(id).exists()
    }

    /// Per-OS QEMU enumeration (oracle `enumerateQemu*`): Linux `/proc`
    /// walker, macOS/BSD `ps -axo pid=,uid=,command=`, win32 WMI
    /// `Win32_Process` command lines (C-15 — all three host OSes; the pure
    /// decision layer in `vb-worker` stays injection-only).
    fn qemu_processes(&self) -> Result<Vec<QemuProcess>, StoreError> {
        Ok(enumerate_qemu())
    }

    fn staged_qemu_dir(&self) -> Option<String> {
        self.staged_qemu_dir
            .as_ref()
            .map(|p| p.display().to_string())
    }

    /// Without libc there is no `getuid()`: the owner uid of the home
    /// directory is the same user for every realistic layout; `None` when
    /// even that is unavailable (Windows).
    fn current_uid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(home_dir()).ok().map(|m| m.uid())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn arg_is_staged_qemu(&self, arg: &str, staged_dir: &str) -> bool {
        let Ok(arg_abs) = std::fs::canonicalize(arg) else {
            return false;
        };
        let Some(name) = arg_abs.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return false;
        };
        // H-30: canonicalize the staged dir too. The arg arrives from a live
        // process's argv and is canonicalized here, so a staged dir given
        // through a symlink (`/var` → `/private/var` on macOS) or a verbatim
        // Windows path (`\\?\`) would never equal the canonicalized arg. Both
        // sides must be canonical before the join (oracle compares
        // realpath(argv[0]) to the realpath'd staged dir).
        let Ok(staged_abs) = std::fs::canonicalize(staged_dir) else {
            return false;
        };
        arg_abs == staged_abs.join(name)
    }

    /// Oracle `killWorker` (`registry.ts:996-1016`): SIGTERM → bounded wait
    /// (≤ 15 s, 100 ms polls) → SIGKILL, then succeed or fail. The caller
    /// (`Registry::destroy --force`) deletes the VM dir only when this
    /// returns `Ok`, so a worker that survives escalation is never unlinked
    /// under. C-15: the full ladder now runs on every host OS — macOS and
    /// win32 used to deliver SIGTERM (`taskkill /F` on win32) and return
    /// without waiting or escalating, so `vb rm --force` deleted the VM dir
    /// while QEMU was still writing `overlay.qcow2`. A platform without a
    /// liveness probe degrades gracefully: the TERM leg fires, the wait sees
    /// `pid_alive == false` immediately, and the outcome matches the old
    /// fire-and-forget behaviour. A `None` pid falls back to re-reading the
    /// pidfile (oracle: `killWorker` re-reads `worker.pid` when the snapshot
    /// carried no pid); no pid anywhere → nothing to do (success).
    fn kill_worker(&self, id: &str, pid: Option<i64>) -> Result<(), StoreError> {
        let mut pid = pid;
        if pid.is_none() {
            pid = self.read_pidfile_pid(id);
        }
        let Some(pid) = pid else {
            return Ok(());
        };
        // Oracle early-return: an already-dead pid is success
        // (`if (!pidAlive(target)) return`, registry.ts:1005).
        if pid_liveness(pid) == Some(false) {
            return Ok(());
        }
        let mut alive = || pid_alive(pid);
        let mut sleep = std::thread::sleep;
        let _ = escalate_worker(
            pid,
            &|sig| signal(pid, sig),
            &mut alive,
            &mut sleep,
            KILL_TERM_BUDGET,
            KILL_GRACE,
        )?;
        Ok(())
    }

    /// Orphan reap: SIGKILL directly, like the oracle (`registry.ts:842`
    /// `process.kill(p.pid, "SIGKILL")`) — no escalation leg. The normal-stop
    /// path (which wants the guest flush to run first) lives in
    /// [`Self::kill_worker`].
    fn kill_qemu(&self, pid: i64) -> Result<(), StoreError> {
        signal(pid, "KILL")
    }

    fn remove_vm(&self, id: &str) -> Result<(), StoreError> {
        Self::remove_path(&self.vm_dir(id))
    }

    fn remove_runtime(&self, id: &str) -> Result<(), StoreError> {
        Self::remove_path(&self.vm_runtime_dir(id))
    }

    fn remove_runtime_file(&self, id: &str, name: &str) -> Result<(), StoreError> {
        match std::fs::remove_file(self.vm_runtime_dir(id).join(name)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(e.to_string())),
        }
    }

    fn write_last_exit(&self, id: &str, json: &str) -> Result<(), StoreError> {
        let state = self.vm_dir(id).join("state");
        std::fs::create_dir_all(&state).map_err(|e| StoreError::Io(format!("{state:?}: {e}")))?;
        let final_path = state.join("last-exit");
        // Unique temp name (M-23): pid + per-process counter, so two racing
        // writers can never share a temp name.
        let tmp = state.join(format!(
            "last-exit.tmp-{}-{}",
            std::process::id(),
            LAST_EXIT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let result = write_tmp_and_publish(&state, &final_path, &tmp, json);
        if result.is_err() {
            // M-23: a failed publish must never leak the temp file.
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn check_overlay(&self, id: &str, repair: bool) -> Result<String, String> {
        let img = self
            .qemu_img
            .as_ref()
            .ok_or_else(|| "qemu-img not staged — overlay check unavailable".to_string())?;
        let overlay = self.vm_dir(id).join("overlay.qcow2");
        let mut cmd = Command::new(img);
        cmd.arg("check");
        if repair {
            cmd.args(["-r", "all"]);
        }
        cmd.arg(&overlay);
        let output = cmd.output().map_err(|e| format!("qemu-img check: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn tmp_entries(&self, root: TmpRoot) -> Vec<String> {
        let dir = match root {
            TmpRoot::Vms => self.state_dir.join("vms"),
            TmpRoot::Bases => self.state_dir.join("bases"),
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    }

    fn remove_tmp_entry(&self, root: TmpRoot, name: &str) -> Result<(), StoreError> {
        let dir = match root {
            TmpRoot::Vms => self.state_dir.join("vms"),
            TmpRoot::Bases => self.state_dir.join("bases"),
        };
        Self::remove_path(&dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escalation_dead_on_term_never_sends_kill() {
        // The fake pid is already dead when the ladder starts: the first TERM
        // probe reports false and no KILL is ever sent (oracle early-return:
        // `if (!pidAlive(target)) return`).
        let (sent, result) = run_fake_escalation(Some(Duration::ZERO));
        assert_eq!(result, Ok(true), "died on TERM");
        assert_eq!(sent, vec!["TERM"]);
    }

    #[test]
    fn escalation_ignores_term_then_kills() {
        // The fake pid ignores TERM (outlives term_budget) and dies shortly
        // after SIGKILL lands (before kill_grace elapses): escalated → Ok(false).
        let (sent, result) = run_fake_escalation(Some(FAKE_TERM_BUDGET + Duration::from_millis(10)));
        assert_eq!(result, Ok(false), "escalated then died");
        assert_eq!(sent, vec!["TERM", "KILL"]);
    }

    #[test]
    fn escalation_refuses_when_pid_survives_sigkill() {
        // Still alive after the KILL grace → Err (fail-closed): the caller
        // must NOT delete the VM dir under a live worker.
        let (sent, result) = run_fake_escalation(None);
        assert!(
            matches!(result, Err(StoreError::Io(ref m)) if m.contains("survived SIGKILL")),
            "must refuse to delete under a live worker: {result:?}"
        );
        assert_eq!(sent, vec!["TERM", "KILL"]);
    }

    /// Real budgets (tens of ms) so the escalation ladder is exercised against
    /// wall-clock without a 15 s test. Must stay well below the 100 ms
    /// [`KILL_POLL`] so a single injected-sleep-free poll passes the deadline
    /// check deterministically.
    const FAKE_TERM_BUDGET: Duration = Duration::from_millis(40);
    const FAKE_KILL_GRACE: Duration = Duration::from_millis(200);

    /// Drive [`escalate_worker`] with an injected signal record and a fake pid
    /// that "dies" `death_after` after the ladder starts — `None` = never
    /// dies. The injected sleep is a no-op, so liveness is wall-clock-bounded
    /// by the budgets and every test finishes in well under a second. Returns
    /// (signals sent, outcome).
    fn run_fake_escalation(death_after: Option<Duration>) -> (Vec<String>, Result<bool, StoreError>) {
        let start = std::time::Instant::now();
        let sent: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let result = escalate_worker(
            42,
            &|sig| {
                sent.borrow_mut().push(sig.to_string());
                Ok(())
            },
            &mut move || death_after.is_none_or(|d| start.elapsed() < d),
            &mut |_d: Duration| {},
            FAKE_TERM_BUDGET,
            FAKE_KILL_GRACE,
        );
        (sent.into_inner(), result)
    }

    /// Spawn a real detached sleeper that is reparented to init (shell
    /// double-fork), so when it dies there is no unreaped zombie left in this
    /// process — exactly how a detached worker behaves in production. Returns
    /// the sleeper's pid. Unix-only (`/bin/sh` + `nohup`): the win32 ladder
    /// test spawns its child directly instead.
    #[cfg(unix)]
    fn spawn_detached_sleeper() -> i64 {
        let script = "nohup /bin/sleep 30 >/dev/null 2>&1 </dev/null & echo $!";
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .output()
            .expect("sh -c");
        let pid = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<i64>()
            .expect("child pid on stdout");
        // Give the parent shell time to exit so init owns the sleeper before
        // the liveness assertions below start probing /proc.
        std::thread::sleep(Duration::from_millis(50));
        pid
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_worker_terms_a_real_child_within_budget() {
        // Real-path TERM: a cooperative detached child dies fast; the
        // fake-signal tests above cover the escalation ordering and the
        // fail-closed refusal.
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_worker("vm", Some(pid)).expect("kill_worker ok");
        assert!(!pid_alive(pid), "TERM must reap the child");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_qemu_sigkills_a_real_child() {
        // Reap path (W4-3): SIGKILL directly, no escalation (oracle
        // `registry.ts:842`).
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_qemu(pid).expect("kill_qemu ok");
        // `signal` returns when the `kill` tool exits — the dying task may not
        // have been torn down from /proc yet. Poll briefly (the production
        // kill_qemu is oracle-faithful fire-and-forget; the poll is test-side).
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "SIGKILL must reap the child");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_worker_none_pid_falls_back_to_pidfile() {
        // No pid in the snapshot → the adapter re-reads worker.pid (oracle
        // `killWorker`). A real child whose pid lives in the pidfile is
        // reaped even though `pid: None` was passed.
        let runtime_root = std::env::temp_dir().join(format!(
            "vb-registry-fs-pidfile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&runtime_root);
        std::fs::create_dir_all(runtime_root.join("vm")).unwrap();
        let pid = spawn_detached_sleeper();
        std::fs::write(
            runtime_root.join("vm").join("worker.pid"),
            format!("{{\"pid\":{pid},\"nonce\":\"x\"}}"),
        )
        .unwrap();
        let store = FsRegistryStore::new("/tmp", &runtime_root, None, None);
        store
            .kill_worker("vm", None)
            .expect("kill_worker via pidfile fallback");
        assert!(
            !pid_alive(pid),
            "pidfile fallback must reap the child"
        );
        let _ = std::fs::remove_dir_all(&runtime_root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signal_already_exited_pid_is_success_not_abort() {
        // M-20 regression: the worker/qemu died between the caller's liveness
        // probe and the signal. `signal` must report Ok (the pid is provably
        // gone), not the ESRCH error that aborts `vb rm --force`.
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        signal(pid, "KILL").expect("first kill ok");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "sleeper must be reaped");
        // Already gone: this is the ESRCH race — success, not abort.
        signal(pid, "KILL").expect("already-exited pid must be Ok");
    }

    // ---- C-15: win32 pipe naming + enumeration parsers (pure, host-tested) ----

    #[test]
    fn win32_worker_pipe_name_matches_the_addr01_vectors() {
        // Mirror of the worker lock's ADDR-01 vectors (vb-workerd lock.rs,
        // the source of truth): the registry re-derives the SAME scoped pipe
        // name from its own runtime root, so `socket_reachable` probes the
        // pipe the worker actually created. `Path::display()` keeps the
        // backslashes verbatim on every host, so the vector is stable.
        assert_eq!(
            worker_pipe_name(std::path::Path::new(r"c:\state\runtime\vm-1")),
            r"\\.\pipe\valencebox-81a601f9fea1bd72-worker"
        );
        // The digest lowercases the runtime dir first (Windows paths are
        // case-insensitive): mixed case must hash identically.
        assert_eq!(
            worker_pipe_name(std::path::Path::new(r"C:\State\Runtime\Vm-1")),
            r"\\.\pipe\valencebox-81a601f9fea1bd72-worker"
        );
    }

    #[test]
    fn ps_output_parser_filters_qemu_rows() {
        // macOS/BSD `ps -axwwo pid=,uid=,command=` sample: right-aligned
        // numeric columns, a kernel row, a foreign-user GUI row and one QEMU
        // row. Only the QEMU row survives the oracle's argv match.
        let text = "    1     0 /sbin/launchd\n\
                    501   501 /Applications/Foo.app/Contents/MacOS/Foo\n\
                     42     0 qemu-system-x86_64 -machine microvm -nic none\n\
                     99     1 /usr/libexec/x\n";
        let procs = parse_ps_output(text);
        assert_eq!(procs.len(), 1, "only the qemu row survives: {procs:?}");
        assert_eq!(procs[0].pid, 42);
        assert_eq!(procs[0].uid, Some(0));
        assert_eq!(procs[0].cmdline, "qemu-system-x86_64 -machine microvm -nic none");
        assert_eq!(
            procs[0].args,
            vec!["qemu-system-x86_64", "-machine", "microvm", "-nic", "none"]
        );
    }

    /// R2-H11: darwin/BSD `ps` must carry `-ww` — a single `w` (or none)
    /// truncates `command=` when piped (79 columns), cutting off the
    /// `-blockdev ...,filename=<vm_dir>/overlay.qcow2` tail `find_owner`
    /// matches, so real orphans would never be reaped. The constant is
    /// darwin-gated; this test executes on macOS CI.
    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn darwin_ps_args_use_unlimited_width() {
        assert_eq!(PS_ARGS[0], "-axwwo", "ps must not truncate command= (R2-H11)");
        assert_eq!(PS_ARGS[1], "pid=,uid=,command=");
    }

    #[test]
    fn win_command_line_tokenizer_handles_quoted_spans() {
        // WMI command lines quote argv elements containing spaces; the
        // staged path with spaces must survive as ONE token (a plain
        // whitespace split would shred it and fail the staged guard).
        let toks = split_win_command_line(
            r#""C:\Program Files\vb\qemu-system-x86_64.exe" -machine microvm -nic none"#,
        );
        assert_eq!(toks[0], r"C:\Program Files\vb\qemu-system-x86_64.exe");
        assert_eq!(toks.len(), 5);
        // Unquoted spans split on whitespace; empty/blank input → no tokens.
        assert!(split_win_command_line("   ").is_empty());
        assert!(split_win_command_line("").is_empty());
    }

    #[test]
    fn win_command_line_tokenizer_honours_backslash_runs() {
        // R2-M11: `CommandLineToArgvW` backslash rules. A `\"` after a path
        // (e.g. a `-fw_cfg name=...,value=...` arg quoting a name with a
        // space) must yield ONE token containing a literal quote, not two
        // shredded tokens.
        let toks = split_win_command_line(r#"-fw_cfg name=\"str\",value=x y"#);
        assert_eq!(toks, vec![r#"-fw_cfg"#, r#"name="str",value=x"#, "y"]);
        // 2n backslashes before a quote: n literal, quote closes the span.
        let toks = split_win_command_line(r#""C:\dir\\" tail"#);
        assert_eq!(toks, vec![r"C:\dir\", "tail"]);
        // Backslashes not before a quote stay literal, including a trailing
        // run at end of token.
        let toks = split_win_command_line(r"C:\a\\b c:\\");
        assert_eq!(toks, vec![r"C:\a\\b", r"c:\\"]);
        // Odd run mid-token: `a\\\"b` → `a\"b` (one literal backslash +
        // literal quote, span NOT toggled — the following text is unquoted).
        let toks = split_win_command_line(r#"a\\\"b c"#);
        assert_eq!(toks, vec![r#"a\"b"#, "c"]);
    }

    #[test]
    fn win_enum_output_parser_filters_and_keeps_uid_none() {
        // The win32 enumerator emits `pid|commandline` rows; the parser
        // re-filters on the oracle's argv match, rejects junk pids, and
        // keeps uid None (WMI carries no owner without GetOwner — the uid
        // guard then sees two unknowns, which is not "foreign").
        let text = "1234|qemu-system-x86_64 -machine microvm\n\
                    5678|C:\\Windows\\System32\\cmd.exe\n\
                    junk|qemu-system-x86_64\n\
                    0|qemu-system-x86_64\n";
        let procs = parse_win_enum_output(text);
        assert_eq!(procs.len(), 1, "only the qemu row survives: {procs:?}");
        assert_eq!(procs[0].pid, 1234);
        assert_eq!(procs[0].uid, None);
        assert_eq!(procs[0].args, vec!["qemu-system-x86_64", "-machine", "microvm"]);
    }

    #[test]
    fn tasklist_row_match_requires_an_actual_csv_row() {
        // Hosted windows run 52439525378: `tasklist` exits 0 even when the
        // filter matches nothing (the INFO: line is informational), so the
        // liveness signal must be the CSV row itself — second quoted field
        // is the pid — never the exit code.
        assert!(tasklist_row_matches(r#""ping.exe","3064","Console","1","5,824 K""#, 3064));
        // Same row, wrong pid → no match (and no false positive from the
        // image name or the mem-usage field).
        assert!(!tasklist_row_matches(r#""ping.exe","3064","Console","1","5,824 K""#, 3065));
        // A no-match invocation still exits 0 with only the INFO: line.
        assert!(!tasklist_row_matches(
            "INFO: No tasks are running which match the specified criteria.",
            3064
        ));
        // INFO: to stderr → empty stdout → also "no match".
        assert!(!tasklist_row_matches("", 3064));
    }

    // ---- C-15: real-child ladder probes per platform ----

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn kill_worker_ladder_on_a_real_bsd_child() {
        // C-15 regression: macOS had no liveness probe — `pid_alive` was
        // false for every live worker, so `vb doctor --repair` deleted live
        // `.tmp-<pid>-*` staging dirs and `kill_worker` fire-and-forgot. The
        // full TERM→wait→KILL ladder now runs via `kill -0` (EPERM counts
        // as alive; a dead pid is ESRCH).
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive (kill -0)");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_worker("vm", Some(pid)).expect("kill_worker ok");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "TERM must reap the child");
    }

    #[cfg(windows)]
    #[test]
    fn kill_worker_ladder_on_a_real_windows_child() {
        // C-15 regression: win32 used to deliver `taskkill /F` and return
        // without waiting or escalating, so `vb rm --force` deleted the VM
        // dir while QEMU was still writing. The ladder now runs on win32
        // too: tasklist liveness + taskkill, TERM→wait→KILL.
        //
        // The `Child` handle MUST be dropped before the ladder: `taskkill /F`
        // exits as soon as TerminateProcess succeeds, but the terminated
        // process OBJECT only stops appearing in tasklist once its last
        // handle is closed. A held handle pins the entry, so tasklist keeps
        // reporting the (dead) pid "alive" for the whole TERM budget + KILL
        // grace and the ladder — correctly fail-closed — returns
        // `survived SIGKILL`, exactly what burned hosted windows run
        // 52435642401 (pid was the ping at :1141; taskkill exit 0 on both
        // legs). Production never holds such a handle (`kill_worker` targets
        // a pidfile pid of a detached worker), and the unix twins
        // (`spawn_detached_sleeper`'s reparented `/bin/sleep`) never do
        // either — so this is test-only; the 500 ms `KILL_GRACE` is
        // untouched. With the handle closed the object is unlinked the
        // instant taskkill terminates it and the tasklist probe sees truth.
        let child = std::process::Command::new("ping.exe")
            .args(["-n", "60", "127.0.0.1"])
            .spawn()
            .expect("spawn ping child");
        let pid = child.id() as i64;
        drop(child);
        assert!(pid_alive(pid), "precondition: child alive (tasklist)");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_worker("vm", Some(pid)).expect("kill_worker ok");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!pid_alive(pid), "ladder must reap the child");
    }

    #[cfg(windows)]
    #[test]
    fn pipe_connects_refuses_a_dead_pipe_name() {
        // Fail-closed: a scoped name nobody listens on must report
        // unreachable (ERROR_FILE_NOT_FOUND, not PIPE_BUSY 231). The
        // positive path (a live worker's pipe answers) is exercised by the
        // live Windows boot gate.
        assert!(!pipe_connects(r"\\.\pipe\valencebox-0000000000000000-nobody"));
    }

    #[test]
    fn base_image_ok_requires_all_files_and_manifest() {
        // H-30 regression: the attestation gate must reject a base that is
        // missing ANY of the three staged files, the manifest, or whose
        // manifest does not self-attest the requested hash.
        let root = std::env::temp_dir().join(format!("vb-fs-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hash = "a".repeat(64);
        let dir = root.join("bases").join(&hash);
        std::fs::create_dir_all(&dir).unwrap();
        for name in BASE_FILES {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("base-manifest.json"), format!(r#"{{"hash":"{hash}"}}"#)).unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        assert!(
            store.base_image_ok(&hash).is_ok(),
            "complete base must attest: {:?}",
            store.base_image_ok(&hash)
        );

        // Manifest missing (the regression): must fail attestation.
        std::fs::remove_file(dir.join("base-manifest.json")).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "manifest-missing base must fail attestation"
        );
        std::fs::write(dir.join("base-manifest.json"), format!(r#"{{"hash":"{hash}"}}"#)).unwrap();

        // One of the three base files missing: must fail.
        std::fs::remove_file(dir.join("vmlinuz.bin")).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "file-missing base must fail attestation"
        );
        std::fs::write(dir.join("vmlinuz.bin"), b"x").unwrap();

        // Manifest that does not self-attest the requested hash: must fail.
        std::fs::write(dir.join("base-manifest.json"), r#"{"hash":"deadbeef"}"#).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "hash-mismatch manifest must fail attestation"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staged_qemu_arg_matches_through_symlink() {
        // H-30 regression: the arg (a live process's argv) is canonicalized
        // here; the staged dir given through a symlink must canonicalize to
        // the same real path (the macOS `/var` → `/private/var` shape).
        let root = std::env::temp_dir().join(format!("vb-fs-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real = root.join("real-staged");
        let sym = root.join("sym-staged");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        std::fs::write(real.join("qemu-system-x86_64"), b"x").unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        let arg = format!("{}/qemu-system-x86_64", sym.display());
        let staged = sym.display().to_string();
        assert!(
            store.arg_is_staged_qemu(&arg, &staged),
            "canonicalized staged dir must match the canonicalized arg"
        );
        // A foreign absolute path is still refused.
        let foreign = std::env::temp_dir().join("vb-fs-staged-foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        assert!(!store.arg_is_staged_qemu("/bin/ls", &staged));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&foreign);
    }

    #[test]
    fn write_last_exit_publishes_and_leaves_no_tmp() {
        // M-23 regression: write → read back, no `.tmp` leak.
        let root = std::env::temp_dir().join(format!("vb-fs-lastexit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = FsRegistryStore::new(&root, &root, None, None);
        let json = "{\"status\":\"stopped\",\"reason\":\"stop-requested\"}";
        store.write_last_exit("vm", json).expect("write_last_exit ok");
        let state = root.join("vms").join("vm").join("state");
        assert_eq!(std::fs::read_to_string(state.join("last-exit")).unwrap(), json);
        let tmps = tmp_names(&state);
        assert!(tmps.is_empty(), "no .tmp file may survive the publish: {tmps:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_last_exit_failed_rename_leaves_no_tmp() {
        // M-23 regression: a failed publish must not leak the temp file.
        // Poison: `last-exit` exists as a DIRECTORY, so the atomic rename
        // (regular file → existing dir) fails with EISDIR on every platform.
        let root = std::env::temp_dir().join(format!("vb-fs-lastexit-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("vms").join("vm").join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir(state.join("last-exit")).unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        let result = store.write_last_exit("vm", "{}");
        assert!(result.is_err(), "rename onto a directory must fail");
        let tmps = tmp_names(&state);
        assert!(tmps.is_empty(), "failed rename leaked temps: {tmps:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// File names under `dir` (test helper for the tmp-leak assertions).
    fn tmp_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("state dir readable")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect()
    }

    #[test]
    fn qemu_arg_matches_the_ts_regex() {
        // Golden cases for /(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/.
        assert!(is_qemu_arg("qemu-system-x86_64"));
        assert!(is_qemu_arg("/usr/bin/qemu-system-x86_64"));
        assert!(is_qemu_arg("/opt/vb/resources/qemu/linux/qemu-system-aarch64"));
        assert!(is_qemu_arg("C:\\tools\\qemu-system-x86_64.exe"));
        assert!(is_qemu_arg("qemu-system-x86_64.exe"));
        assert!(!is_qemu_arg("xqemu-system-x86_64"));
        assert!(!is_qemu_arg("qemu-img"));
        assert!(!is_qemu_arg("qemu-system-"));
        assert!(!is_qemu_arg("qemu-system-X86"));
        assert!(!is_qemu_arg("qemu-system-x86_64 --foo"));
        assert!(!is_qemu_arg("/bin/qemu-system-x86_64.log"));
        assert!(!is_qemu_arg("node"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn walker_finds_a_live_qemu_named_process() {
        // A copy of /bin/sleep named like QEMU: the walker keys on argv,
        // exactly like the oracle.
        // R2-M11 flake hardening (1): unique per-run dir — a fixed
        // `<pid>` name collides with a leftover dir from a killed run
        // (stale binary → ETXTBSY churn) and with sibling test binaries
        // sharing pid values across parallel CI jobs' namespaces.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "vb-proc-walk-{}-{nonce:x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("qemu-system-fake");
        std::fs::copy("/bin/sleep", &fake).unwrap();
        // Freshly written binaries can transiently exec with ETXTBSY: close()
        // defers the final fput, and the inode keeps a write reference until
        // the writeback worker drops it (visible under parallel-test load).
        // Bounded: a persistent ETXTBSY is a real failure, not a wait.
        let mut child = None;
        for attempt in 0..50 {
            match std::process::Command::new(&fake).arg("30").spawn() {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(26) /* ETXTBSY */ && attempt < 49 => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("spawn fake qemu: {e}"),
            }
        }
        let mut child = child.expect("spawn retried within budget");
        // R2-M11 flake hardening (2): `spawn()` returns after fork — the
        // child's exec of the fake lands microseconds later, and until then
        // `/proc/<pid>/cmdline` still carries the TEST binary's argv (no
        // qemu args), so a single walk can legitimately miss the process
        // under parallel load. Poll briefly; on final failure dump what the
        // walker saw (diagnostic — a persistent miss still fails hard).
        let mut procs = Vec::new();
        let mut found = None;
        for _ in 0..50 {
            procs = enumerate_qemu();
            if let Some(p) = procs.iter().find(|p| p.pid == i64::from(child.id())) {
                found = Some(p.clone());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Reap first so a failing assert cannot leak the fake process or dir.
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let p = found.unwrap_or_else(|| {
            let seen: Vec<(i64, &str)> =
                procs.iter().map(|p| (p.pid, p.cmdline.as_str())).collect();
            panic!(
                "walker missed pid {} after the exec settle window; \
                 walker saw {} rows: {seen:?}",
                child.id(),
                procs.len()
            )
        });
        assert_eq!(p.args[0], fake.display().to_string());
        assert!(p.cmdline.contains("qemu-system-fake"));
        assert!(p.uid.is_some());
    }

    /// R2-M09: the EPERM/ESRCH classifiers match fixed English errno(3)
    /// strings, so every `kill` call must pin `LC_ALL=C` — a localized
    /// macOS/BSD stderr would misread EPERM ("exists, other user") as
    /// "already dead". Runs on Linux and macOS CI.
    #[cfg(not(windows))]
    #[test]
    fn kill_command_pins_lc_all_c() {
        let pinned = kill_command()
            .get_envs()
            .any(|(k, v)| k == std::ffi::OsStr::new("LC_ALL") && v == Some(std::ffi::OsStr::new("C")));
        assert!(pinned, "kill_command must pin LC_ALL=C (R2-M09)");
    }

    /// R2-M10: the read-only clear walk must reach every nested entry
    /// (the Windows retry in `remove_path` depends on the walk being
    /// complete; the attribute write itself is `cfg(windows)`, the walk
    /// is the platform-independent part under test here). Ported from
    /// `vb-bin/src/base.rs`'s twin test.
    #[test]
    fn clear_read_only_tree_visits_every_nested_entry() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("vb-fs-roclear-{}-{nonce:x}", std::process::id()));
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/ro.qcow2"), b"x").unwrap();
        std::fs::write(dir.join("a/b/c.img"), b"y").unwrap();
        assert_eq!(clear_read_only_tree(&dir), 4, "two files + two subdirs");
        // Missing root: best-effort, no panic, nothing visited.
        assert_eq!(clear_read_only_tree(&dir.join("nope")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
