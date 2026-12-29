//! Option B host-pressure balloon controller (design
//! `docs/designs/host-memory-overcommit-ballooning.md` §Option B "Controller
//! task"; the product's first Rust-only feature — no TS counterpart).
//!
//! Every `poll_ms` the worker's per-VM controller reads host memory pressure
//! in-process, reads the guest's balloon stats from QEMU over the worker's
//! single-client QMP chardev, and drives the virtio-balloon device through
//! the pure `vb_balloon::next_target` policy:
//!
//! 1. host pressure — the same policy on every OS, only the source differs
//!    (C-17): `/proc/meminfo` `MemAvailable/MemTotal` on Linux, `vm_stat` +
//!    `sysctl hw.memsize` on macOS, WMI `Win32_OperatingSystem` via
//!    PowerShell on win32 (the C-16 tool-probe pattern — no FFI, no new
//!    deps); an unreadable source is `None` and the controller holds;
//! 2. `guest_stats()` (`qom-get guest-stats`, primary path
//!    `/machine/peripheral/vb-balloon`, fallback `vb-balloon`) — a sample is
//!    only usable when fresh (last update within `3 × poll_ms`,
//!    [`GuestStats::is_fresh`]) and carries `stats.stat-available-memory`;
//! 3. `query_balloon` — the guest RAM QEMU currently leaves it;
//! 4. `vb_balloon::next_target(cfg, floor, mem, current, host, guest)` with
//!    `current` = the last applied target (initial: the spec `memMb`, the
//!    balloon is unset at boot, so the guest keeps everything);
//! 5. on `MoveTo`: `set_balloon`, armed for confirmation next cycle —
//!    `query-balloon` `actual` within ≥ 16 MB (QEMU page rounding) after the
//!    bounded retry budget confirms the move; on persistent mismatch the
//!    controller logs, self-heals `current` to the reported `actual` and
//!    holds.
//!
//! The controller is a detached `tokio::spawn` task like `stats_task`: it
//! never blocks the worker's stop paths (it is never awaited; `process::exit`
//! kills it with the worker) and it ends by itself when the QMP run loop is
//! torn down (`IoError::Shutdown`/`NotConnected` — this layer never
//! reconnects). No daemon, no extra IPC, no new trust surface.
//!
//! The task consumes `vb-balloon` (state machine) — it implements none of
//! the policy itself; host reading (the [`HostPressure`] trait) is the only
//! sampling logic in this file.

use std::sync::Arc;
use std::time::Duration;

use vb_balloon::{next_target, BalloonAction, BalloonConfig, GuestSample, HostSample};
use vb_qmp_io::{IoError, QmpIo};

use crate::assembly::epoch_ms;

/// Per-command QMP timeout for the balloon reads/writes (the QMP io layer's
/// default command timeout, `IoConfig::default().command_timeout_ms`).
const QMP_TIMEOUT_MS: u64 = 5_000;
/// Confirmation tolerance between an applied `set_balloon` target and the
/// next `query-balloon` `actual` (design §Option B "Controller task": ≥ 16 MB
/// — QEMU rounds balloon targets to host pages).
const CONFIRM_TOLERANCE_MB: u64 = 16;
/// Consecutive unconformed cycles before the controller gives up on a target
/// (design: "bounded retries, else Hold").
const CONFIRM_RETRIES: u32 = 3;
/// Hard budget for one host-pressure probe (R2-H09): `sample` spawns
/// subprocesses (`vm_stat` + `sysctl` on macOS, `powershell.exe` WMI on
/// win32) that can stall arbitrarily; without the timeout an unresponsive
/// host wedges the controller cycle and, on win32, holds a blocking-pool
/// thread in a 50–100 MiB CLR spike *during OOM*. On timeout the probe reads
/// as unavailable — the policy holds (the same fail-closed branch as a
/// failed read).
const PRESSURE_SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Host memory pressure source (design §Option B "Signals"). Each supported
/// OS has a default implementation (C-17: Linux `/proc/meminfo`, macOS
/// `vm_stat` + `sysctl hw.memsize`, win32 WMI via PowerShell); integration
/// tests inject scripted samples through this trait. `None` means "no host
/// signal" — the policy holds rather than inflating blind.
pub trait HostPressure {
    /// Current host pressure sample, or `None` when unreadable/unavailable.
    fn sample(&self) -> Option<HostSample>;
}

/// Run one host-pressure probe off the async runtime (R2-H09): every default
/// `sample` spawns a subprocess with an unbounded wait (`vm_stat`, `sysctl`,
/// `powershell.exe`), and on win32 the probe is a 50–100 MiB CLR spike *on
/// top of the memory pressure it is supposed to measure*. `spawn_blocking`
/// keeps the blocking subprocess off the Tokio worker threads (the QMP io
/// run loop, stop/attach paths and the worker heartbeat all keep making
/// progress while a probe hangs), and the strict [`PRESSURE_SAMPLE_TIMEOUT`]
/// turns a hung host into the same fail-closed "hold" as a failed read. The
/// probe runs to completion on the blocking pool even after the timeout —
/// it is never cancelled, only abandoned (none of the sources can wedge the
/// pool: the blocking pool has many threads).
async fn sample_pressure_async<P>(pressure: Arc<P>) -> Option<HostSample>
where
    P: HostPressure + Send + Sync + 'static,
{
    match tokio::time::timeout(
        PRESSURE_SAMPLE_TIMEOUT,
        tokio::task::spawn_blocking(move || pressure.sample()),
    )
    .await
    {
        Ok(Ok(sample)) => sample,
        // Budget exhausted (or the join errored: the blocking task
        // panicked inside `sample`) — fail-closed, identical to `None`.
        Err(_) | Ok(Err(_)) => None,
    }
}

/// Default Linux source: `/proc/meminfo` `MemTotal`/`MemAvailable` (kB).
#[cfg(target_os = "linux")]
pub struct ProcMemInfo;

#[cfg(target_os = "linux")]
impl HostPressure for ProcMemInfo {
    fn sample(&self) -> Option<HostSample> {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| meminfo_sample(&text))
    }
}

/// Default macOS source (C-17): `vm_stat` page counters + `sysctl
/// hw.memsize` (total RAM). `host_statistics64` would need FFI (`unsafe`),
/// which this workspace forbids (RS-07), so the pressure input is the
/// platform's own tool output — the same std-only tool-probe pattern as the
/// C-16 arbitration probe (`vb-arbitrate::probe::SystemProbe`). Available ≈
/// (free + inactive) pages: both are reclaimable without swapping;
/// speculative/purgeable pages stay out of the estimate so availability is
/// slightly under-reported (delaying reclaim, never inflating blind).
/// `hw.memsize` is constant for the process lifetime and cached.
#[cfg(any(test, target_os = "macos"))]
pub struct VmStatPressure;

#[cfg(any(test, target_os = "macos"))]
impl HostPressure for VmStatPressure {
    fn sample(&self) -> Option<HostSample> {
        let total_kb = sysctl_total_kb()?;
        let out = std::process::Command::new("vm_stat").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (page_size, free, inactive) = vm_stat_pages(&text)?;
        Some(HostSample {
            mem_total_kb: total_kb,
            mem_available_kb: vm_stat_available_kb(page_size, free, inactive),
        })
    }
}

/// `sysctl -n hw.memsize` → kB. The value never changes for the process
/// lifetime, so a successful read is cached; a failed read is NOT cached (the
/// source is either there or it is not — retrying costs one cheap subprocess
/// per cycle only while it stays broken).
///
/// R2-H09: the cache lock is released BEFORE the subprocess spawn — the old
/// code held `TOTAL_KB` while `Command::output()` blocked, so one stalled
/// `sysctl` wedged every other reader of the same cache (the probe runs on
/// the blocking pool, but a cache lock is process-global). A benign
/// double-probe race remains (two threads may query concurrently when the
/// cache is cold); both write the same value, so it is idempotent.
#[cfg(any(test, target_os = "macos"))]
fn sysctl_total_kb() -> Option<u64> {
    static TOTAL_KB: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
    {
        let cache = TOTAL_KB
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(kb) = *cache {
            return Some(kb);
        }
    }
    let out = std::process::Command::new("sysctl")
        .arg("-n")
        .arg("hw.memsize")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    let kb = bytes / 1024;
    *TOTAL_KB
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kb);
    Some(kb)
}

/// Default win32 source (C-17): WMI `Win32_OperatingSystem`
/// (`FreePhysicalMemory` / `TotalVisibleMemorySize`, KiB) via PowerShell —
/// the std-only `GlobalMemoryStatusEx` stand-in and the same tool-probe
/// pattern as the C-16 arbitration probe (`vb-arbitrate::probe`) and the C-15
/// registry adapter. Direct FFI would need `unsafe`, which this workspace
/// forbids (RS-07); the CIM properties carry the same numbers. The script is
/// a fixed literal with no interpolated input (no quoting can escape). Any
/// failure (no PowerShell, no instance, unparsable output) → `None` → hold.
#[cfg(any(test, windows))]
pub struct CimMemoryPressure;

#[cfg(any(test, windows))]
impl HostPressure for CimMemoryPressure {
    fn sample(&self) -> Option<HostSample> {
        const SCRIPT: &str = "$os = Get-CimInstance Win32_OperatingSystem; \
             '{0} {1}' -f $os.FreePhysicalMemory, $os.TotalVisibleMemorySize";
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
        // powershell.exe is console-subsystem: without CREATE_NO_WINDOW this
        // poll (every balloon cycle) flashed a console window from the
        // detached, console-less worker.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(crate::CREATE_NO_WINDOW);
        }
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (free_kb, total_kb) = win32_memory_sample(&text)?;
        Some(HostSample {
            mem_total_kb: total_kb,
            mem_available_kb: free_kb,
        })
    }
}

/// Fallback source for platforms without a dedicated reader (everything but
/// Linux/macOS/win32): there is no host-pressure read in this layer, so the
/// controller always logs the warning and holds (fail-closed).
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub struct NoHostPressure;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl HostPressure for NoHostPressure {
    fn sample(&self) -> Option<HostSample> {
        None
    }
}

/// Parse `MemTotal`/`MemAvailable` (kB) from `/proc/meminfo`-shaped text.
/// `None` when either key is missing or not a whole number. Pure —
/// compiled and unit-tested on every platform (C-17); only the Linux
/// `sample()` consumes it. The `any(test, …)` gate matches its siblings
/// (`vm_stat_pages`, `win32_memory_sample`): without `target_os = "linux"`
/// the fn is dead code in a macos/win32 lib-only clippy build, which
/// `-D warnings` turns into a hard error (hosted macos run 52431899564 —
/// reached once Test stopped failing there first).
#[cfg(any(test, target_os = "linux"))]
fn meminfo_sample(text: &str) -> Option<HostSample> {
    let mut total_kb = None;
    let mut available_kb = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(kb) = value.parse::<u64>() else { continue };
        match key {
            "MemTotal:" => total_kb = Some(kb),
            "MemAvailable:" => available_kb = Some(kb),
            _ => {}
        }
        if total_kb.is_some() && available_kb.is_some() {
            break;
        }
    }
    Some(HostSample {
        mem_total_kb: total_kb?,
        mem_available_kb: available_kb?,
    })
}

/// Parse `vm_stat` output (C-17): the page size from the header line and the
/// `Pages free` / `Pages inactive` counters (macOS prints the values with a
/// trailing period). Pure — compiled and unit-tested on every platform
/// (C-17); only the macOS `sample()` consumes it.
#[cfg(any(test, target_os = "macos"))]
fn vm_stat_pages(text: &str) -> Option<(u64, u64, u64)> {
    let mut page_size = None;
    let mut free = None;
    let mut inactive = None;
    for line in text.lines() {
        if let Some(rest) = line.split_once("page size of").map(|(_, rest)| rest) {
            page_size = rest.split_whitespace().next().and_then(|n| n.parse().ok());
        } else if let Some(v) = line.strip_prefix("Pages free:") {
            free = vm_stat_count(v);
        } else if let Some(v) = line.strip_prefix("Pages inactive:") {
            inactive = vm_stat_count(v);
        }
        if page_size.is_some() && free.is_some() && inactive.is_some() {
            break;
        }
    }
    Some((page_size?, free?, inactive?))
}

/// A `vm_stat` counter value: optional whitespace + trailing period + digits.
#[cfg(any(test, target_os = "macos"))]
fn vm_stat_count(value: &str) -> Option<u64> {
    value.trim().trim_end_matches('.').parse().ok()
}

/// (free + inactive) pages × page size → kB — the macOS availability estimate
/// (design: `pressure = mem_available / mem_total`, same shape as the Linux
/// `MemAvailable` reading). Pure — tested on every platform (C-17).
/// R2-H09: saturating add, so a garbage `vm_stat` counter can never overflow
/// the estimate into a nonsense (tiny) pressure.
#[cfg(any(test, target_os = "macos"))]
fn vm_stat_available_kb(page_size: u64, free: u64, inactive: u64) -> u64 {
    free.saturating_add(inactive).saturating_mul(page_size) / 1024
}

/// Parse the two KiB numbers the win32 CIM script prints (`free total`).
/// Pure — compiled and unit-tested on every platform (C-17); only the
/// win32 `sample()` consumes it.
#[cfg(any(test, windows))]
fn win32_memory_sample(text: &str) -> Option<(u64, u64)> {
    let mut fields = text.split_whitespace();
    let free_kb = fields.next()?.parse().ok()?;
    let total_kb = fields.next()?.parse().ok()?;
    Some((free_kb, total_kb))
}

/// The design's `pressure = mem_available / mem_total` as a whole percent.
fn host_pressure_pct(sample: &HostSample) -> u64 {
    sample
        .mem_available_kb
        .checked_mul(100)
        .and_then(|scaled| scaled.checked_div(sample.mem_total_kb))
        .unwrap_or(0)
}

/// Terminal QMP conditions for the controller: the channel can never carry a
/// successful balloon call again, so the controller ends with the worker
/// instead of logging per cycle.
///
/// `NotNegotiated` is terminal by decision (P07 handoff
/// `review/w4-crate-api-handoff.md` §6.1 — fail-closed position): the W4-1
/// session gate resets only on teardown or a fresh transport, and this layer
/// never reconnects nor re-negotiates, so once the gate refuses a command it
/// refuses every command for the channel's whole life. Assembly negotiates at
/// boot, so this cannot occur on a healthy VM; if it ever does (a future
/// pre-negotiation spawn path), ending is the safe and honest behaviour: the
/// balloon stays at its last applied target (the state a Hold would leave it
/// in), the condition is logged once instead of spamming every `poll_ms`, and
/// no false confirmation can be recorded. A recoverable QEMU-level rejection
/// (`IoError::Qmp`) deliberately stays non-terminal — the controller keeps
/// cycling and re-issues (the M-14 consumer contract below).
fn controller_over(error: &IoError) -> bool {
    matches!(
        error,
        IoError::Shutdown | IoError::NotConnected | IoError::NotNegotiated
    )
}

/// Run one Option B controller for a VM's QMP channel. Spawned detached like
/// [`crate`]'s `stats_task`; see the module docs for the per-cycle pipeline
/// and the death contract.
///
/// `mem_mb` is the spec's full guest memory (the balloon's upper bound and
/// the initial `current` — the balloon is unset at boot) and `floor_mb` the
/// spec's `balloonFloorMb` (default 512). `pressure` is the injectable host
/// source behind an `Arc` (R2-H09: each probe moves a clone into the
/// blocking pool — the controller must not hand its only handle away, and
/// the caller's probe can never be dropped mid-run); `log` is the worker's
/// log line sink (never holds it).
pub async fn balloon_controller<P, L>(
    qmp: QmpIo,
    cfg: BalloonConfig,
    mem_mb: u64,
    floor_mb: u64,
    pressure: Arc<P>,
    log: L,
) where
    P: HostPressure + Send + Sync + 'static,
    L: Fn(&str) + Send + Sync + 'static,
{
    // The balloon is unset at boot: the guest keeps its full `memMb` until
    // the controller's first move.
    let mut current_mb = mem_mb;
    // (applied target, consecutive unconformed cycles) — armed on MoveTo.
    let mut confirm: Option<(u64, u32)> = None;

    loop {
        tokio::time::sleep(Duration::from_millis(cfg.poll_ms)).await;

        // 1. Host pressure. None (the source is unreadable on this host —
        // C-17: Linux meminfo, macOS vm_stat+sysctl, win32 WMI) → the policy
        // holds; the warning is the paper trail for the failed read. R2-H09:
        // the probe runs on the blocking pool under a hard timeout (`None`
        // on a hung host) — never inline on the runtime worker thread.
        let host = sample_pressure_async(Arc::clone(&pressure)).await;
        if host.is_none() {
            log("balloon: host pressure unavailable — holding (pressure source unreadable on this host)");
        }

        // 2. Guest stats: never inflate without a fresh sample.
        let now_ms = epoch_ms();
        let stats = match qmp.guest_stats(QMP_TIMEOUT_MS).await {
            Ok(sample) if sample.is_fresh(now_ms, cfg.poll_ms) => Some(sample),
            Ok(sample) => {
                log(&format!(
                    "balloon: guest stats stale (last update {}ms ago) — holding",
                    now_ms.saturating_sub(sample.last_update_ms)
                ));
                None
            }
            Err(e) => {
                if controller_over(&e) {
                    log(&format!("balloon: QMP gone ({e}) — controller ends"));
                    return;
                }
                log(&format!("balloon: guest stats unavailable: {e} — holding"));
                None
            }
        };

        // 3. Current balloon size (query-balloon) — the guest's actual total.
        let actual = match qmp.query_balloon(QMP_TIMEOUT_MS).await {
            Ok(mb) => Some(mb),
            Err(e) => {
                if controller_over(&e) {
                    log(&format!("balloon: QMP gone ({e}) — controller ends"));
                    return;
                }
                log(&format!("balloon: query-balloon failed: {e} — holding"));
                None
            }
        };

        // 4. Confirm the pending move against the fresh `actual` (tolerance
        // ≥ 16 MB — QEMU page rounding), with the bounded retry budget.
        if let Some((target, misses)) = confirm.take() {
            match actual {
                Some(a) if a.abs_diff(target) <= CONFIRM_TOLERANCE_MB => {
                    current_mb = target; // confirmed
                }
                _ => {
                    let misses = misses + 1;
                    if misses >= CONFIRM_RETRIES {
                        log(&format!(
                            "balloon: target {target}MiB failed confirmation after {misses} \
                             cycles (actual {}MiB) — holding",
                            actual.unwrap_or(0)
                        ));
                        // Self-heal `current` to the reported truth; no move
                        // this cycle.
                        current_mb = actual.unwrap_or(current_mb);
                        continue;
                    }
                    // H-12: burn this cycle on confirmation only. Falling
                    // through to the policy would re-issue (possibly the same)
                    // target and re-arm `confirm` with `misses = 0` on the
                    // next successful `set_balloon`, resetting the bounded
                    // retry budget — a stuck guest balloon would never reach
                    // the give-up above (the pre-fix walk stepped down to the
                    // floor with the budget resetting every cycle).
                    confirm = Some((target, misses));
                    continue;
                }
            }
        }

        // 5. Policy: both signals together form the guest sample; either one
        // missing (stale stats, unfresh sample, host read failure) makes the
        // policy hold by construction.
        let guest = match (stats, actual) {
            (Some(s), Some(a)) => Some(GuestSample { actual_mb: a, available_mb: s.available_mb }),
            _ => None,
        };
        let action = next_target(&cfg, floor_mb, mem_mb, current_mb, host.as_ref(), guest.as_ref());

        // 6. Apply: log the adjustment when configured, drive the balloon,
        // arm confirmation for the next cycle.
        if let BalloonAction::MoveTo { target_mb } = action {
            if cfg.log_adjustments {
                let pressure_pct = host.as_ref().map_or(0, host_pressure_pct);
                let reason = if target_mb == mem_mb {
                    "deflate fully: host pressure below low watermark"
                } else if target_mb < current_mb {
                    "inflate: reclaim guest used + reserve"
                } else {
                    "step toward target"
                };
                log(&format!(
                    "balloon move: {reason} (pressure {pressure_pct}%, actual {}MiB, \
                     available {}MiB, target {target_mb}MiB)",
                    guest.as_ref().map_or(0, |g| g.actual_mb),
                    guest.as_ref().map_or(0, |g| g.available_mb),
                ));
            }
            // M-14 consumer (settled `set_balloon`, P07): `Ok(())` only on
            // QEMU's success reply. A QEMU rejection (`IoError::Qmp`) lands in
            // the error arm — the move is NOT applied: `current_mb` keeps the
            // prior target, no confirmation is armed (nothing to confirm), and
            // the policy recomputes and re-issues the same target next cycle.
            // Only terminal QMP failures (`controller_over`) end the task.
            match qmp.set_balloon(target_mb, QMP_TIMEOUT_MS).await {
                Ok(()) => {
                    current_mb = target_mb;
                    confirm = Some((target_mb, 0));
                }
                Err(e) => {
                    if controller_over(&e) {
                        log(&format!("balloon: QMP gone ({e}) — controller ends"));
                        return;
                    }
                    log(&format!(
                        "balloon: set_balloon({target_mb}MiB) failed: {e} — no move applied"
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{host_pressure_pct, meminfo_sample, sample_pressure_async, HostPressure};
    use std::sync::Arc;
    #[cfg(target_os = "linux")]
    use super::ProcMemInfo;
    #[cfg(any(test, target_os = "macos"))]
    use super::VmStatPressure;
    #[cfg(any(test, windows))]
    use super::CimMemoryPressure;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    use super::NoHostPressure;
    #[cfg(any(test, target_os = "macos"))]
    use super::{vm_stat_available_kb, vm_stat_pages};
    #[cfg(any(test, windows))]
    use super::win32_memory_sample;
    use vb_balloon::HostSample;

    #[test]
    fn meminfo_parses_total_and_available_kb() {
        // A real /proc/meminfo excerpt for an 8 GiB host at ~30 % free.
        let text = "\
MemTotal:         8388608 kB
MemFree:           1048576 kB
MemAvailable:      2621440 kB
Buffers:            262144 kB
Cached:            2097152 kB
SwapCached:              0 kB
";
        assert_eq!(
            meminfo_sample(text),
            Some(HostSample { mem_total_kb: 8_388_608, mem_available_kb: 2_621_440 })
        );
    }

    #[test]
    fn meminfo_missing_or_junk_keys_fail_closed() {
        assert_eq!(meminfo_sample("MemFree: 1234 kB\n"), None);
        assert_eq!(meminfo_sample("MemTotal: 4096 kB\n"), None);
        // Non-numeric values and malformed lines are skipped, not fatal —
        // until one of the two required keys is seen.
        assert_eq!(
            meminfo_sample(
                "MemTotal: many kB\nmeminfo garbage line\nMemTotal: 4096 kB\nMemAvailable: 2048 kB\n"
            ),
            Some(HostSample { mem_total_kb: 4096, mem_available_kb: 2048 })
        );
        assert_eq!(meminfo_sample(""), None);
    }

    #[test]
    fn pressure_percent_is_available_over_total() {
        let half_free = HostSample { mem_total_kb: 8_388_608, mem_available_kb: 4_194_304 };
        assert_eq!(host_pressure_pct(&half_free), 50);
        let zero_total = HostSample { mem_total_kb: 0, mem_available_kb: 1 };
        assert_eq!(host_pressure_pct(&zero_total), 0);
    }

    #[test]
    fn default_pressure_sources_are_constructible() {
        // Each supported OS builds its real source (C-17); the exotic-OS
        // fallback always returns None. Linux parses the real /proc/meminfo
        // (total can legitimately be reported, available may be absent on
        // ancient kernels; both are required for a sample).
        #[cfg(target_os = "linux")]
        let _: Option<HostSample> = ProcMemInfo.sample();
        #[cfg(any(test, target_os = "macos"))]
        let _: Option<HostSample> = VmStatPressure.sample();
        #[cfg(any(test, windows))]
        let _: Option<HostSample> = CimMemoryPressure.sample();
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        assert_eq!(NoHostPressure.sample(), None);
    }

    // C-17: macOS `vm_stat` fixtures (Intel 4 KiB pages, Apple Silicon
    // 16 KiB pages). The parser is pure and runs on every OS gate.
    #[cfg(any(test, target_os = "macos"))]
    #[test]
    fn vm_stat_fixture_parses_page_size_and_counters() {
        let intel = "\
Mach Virtual Memory Statistics: (page size of 4096 bytes)
Pages free:                              1048576.
Pages active:                           2097152.
Pages inactive:                           524288.
Pages speculative:                         65536.
Pages wired down:                        786432.
Pages purgeable:                            4096.
";
        assert_eq!(vm_stat_pages(intel), Some((4096, 1_048_576, 524_288)));
        let apple_silicon = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                65536.
Pages inactive:                            32768.
";
        assert_eq!(vm_stat_pages(apple_silicon), Some((16384, 65_536, 32_768)));
        // Fail-closed: missing header, missing counters, junk values.
        assert_eq!(vm_stat_pages("Pages free: 1.\nPages inactive: 2.\n"), None);
        assert_eq!(
            vm_stat_pages(
                "Mach Virtual Memory Statistics: (page size of bytes)\n\
                 Pages free: 1.\nPages inactive: 2.\n"
            ),
            None
        );
        assert_eq!(
            vm_stat_pages(
                "Pages free: junk.\nPages inactive: 2.\n\
                 Mach Virtual Memory Statistics: (page size of 4096 bytes)\n"
            ),
            None
        );
        assert_eq!(vm_stat_pages(""), None);
    }

    // C-17: the macOS availability estimate ((free + inactive) × page size).
    #[cfg(any(test, target_os = "macos"))]
    #[test]
    fn vm_stat_available_kb_is_free_plus_inactive_pages() {
        // 1.5 Mi pages × 4 KiB = 6 GiB in kB.
        assert_eq!(vm_stat_available_kb(4096, 1_048_576, 524_288), 6_291_456);
        // 16 KiB pages: 98304 pages × 16384 = 1.5 GiB in kB.
        assert_eq!(vm_stat_available_kb(16384, 65_536, 32_768), 1_572_864);
        assert_eq!(vm_stat_available_kb(4096, 0, 0), 0);
    }

    // C-17: win32 CIM fixture — the two KiB numbers the PowerShell script
    // prints. The parser is pure and runs on every OS gate.
    #[cfg(any(test, windows))]
    #[test]
    fn win32_memory_sample_parses_free_and_total_kib() {
        assert_eq!(
            win32_memory_sample("2621440 8388608\n"),
            Some((2_621_440, 8_388_608))
        );
        assert_eq!(
            win32_memory_sample(" 2621440 8388608 "),
            Some((2_621_440, 8_388_608))
        );
        assert_eq!(win32_memory_sample(""), None);
        assert_eq!(win32_memory_sample("2621440"), None);
        assert_eq!(win32_memory_sample("junk 8388608"), None);
    }

    // ------------------------------------------- R2-H09 async pressure sampling

    /// A probe that blocks for `delay` then reports a healthy sample — the
    /// regression stand-in for the real subprocess probes (`vm_stat` +
    /// `sysctl`, `powershell.exe` WMI).
    struct BlockingPressure {
        delay: std::time::Duration,
    }

    impl BlockingPressure {
        fn new(delay: std::time::Duration) -> Self {
            Self { delay }
        }
    }

    impl HostPressure for BlockingPressure {
        fn sample(&self) -> Option<HostSample> {
            std::thread::sleep(self.delay);
            Some(HostSample {
                mem_total_kb: 8_388_608,
                mem_available_kb: 4_194_304,
            })
        }
    }

    /// R2-H09 regression: a slow probe must NOT stall the Tokio worker
    /// threads. The runtime has a single worker thread here: a 50 ms
    /// heartbeat timer on it must fire while a 400 ms probe is still
    /// running. Pre-fix the controller called `pressure.sample()` inline on
    /// the runtime thread, so the heartbeat could only run after the probe
    /// returned (this test fails: the probe branch wins the select with the
    /// heartbeat still pending).
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn slow_pressure_probe_does_not_starve_the_worker_thread() {
        let pressure =
            Arc::new(BlockingPressure::new(std::time::Duration::from_millis(400)));
        let probe = sample_pressure_async(Arc::clone(&pressure));
        tokio::pin!(probe);
        let mut heartbeat_ok = false;
        loop {
            tokio::select! {
                sample = &mut probe => {
                    assert!(heartbeat_ok,
                        "probe returned before the 50 ms heartbeat ran — the blocking \
                         sample starved the only worker thread");
                    assert!(sample.is_some(), "healthy probe must report a sample");
                    break;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                    heartbeat_ok = true;
                }
            }
        }
    }

    /// R2-H09: a hung probe (5 s) is cut off by the 2 s sample budget and
    /// reads as unavailable (fail-closed: the policy holds) instead of
    /// wedging the controller cycle on the blocking pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn hung_pressure_probe_times_out_and_reads_as_unavailable() {
        let pressure = Arc::new(BlockingPressure::new(std::time::Duration::from_secs(5)));
        let started = std::time::Instant::now();
        let sample = sample_pressure_async(pressure).await;
        let elapsed = started.elapsed();
        assert!(sample.is_none(), "hung probe must read as unavailable (hold)");
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "probe exceeded the 2 s budget: {elapsed:?}"
        );
    }
}
