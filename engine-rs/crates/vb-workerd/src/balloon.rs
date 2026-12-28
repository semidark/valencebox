//! Option B host-pressure balloon controller (design
//! `docs/designs/host-memory-overcommit-ballooning.md` §Option B "Controller
//! task"; the product's first Rust-only feature — no TS counterpart).
//!
//! Every `poll_ms` the worker's per-VM controller reads host memory pressure
//! in-process, reads the guest's balloon stats from QEMU over the worker's
//! single-client QMP chardev, and drives the virtio-balloon device through
//! the pure `vb_balloon::next_target` policy:
//!
//! 1. host pressure (`/proc/meminfo` `MemAvailable/MemTotal` on unix;
//!    `None` on win32 — the controller logs a warning and holds, win32
//!    verification is banked);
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

/// Host memory pressure source (design §Option B "Signals"). The default
/// unix implementation reads `/proc/meminfo`; integration tests inject
/// scripted samples through this trait. `None` means "no host signal" — the
/// policy holds rather than inflating blind.
pub trait HostPressure {
    /// Current host pressure sample, or `None` when unreadable/unavailable.
    fn sample(&self) -> Option<HostSample>;
}

/// Default unix source: `/proc/meminfo` `MemTotal`/`MemAvailable` (kB).
#[cfg(unix)]
pub struct ProcMemInfo;

#[cfg(unix)]
impl HostPressure for ProcMemInfo {
    fn sample(&self) -> Option<HostSample> {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| meminfo_sample(&text))
    }
}

/// Default non-unix source (win32): there is no cross-platform host-pressure
/// read in this layer, so the controller always logs the warning and holds
/// (win32 verification is banked, design §Option B).
#[cfg(not(unix))]
pub struct NoHostPressure;

#[cfg(not(unix))]
impl HostPressure for NoHostPressure {
    fn sample(&self) -> Option<HostSample> {
        None
    }
}

/// Parse `MemTotal`/`MemAvailable` (kB) from `/proc/meminfo`-shaped text.
/// `None` when either key is missing or not a whole number.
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
/// source; `log` is the worker's log line sink (never holds it).
pub async fn balloon_controller<P, L>(
    qmp: QmpIo,
    cfg: BalloonConfig,
    mem_mb: u64,
    floor_mb: u64,
    pressure: P,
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

        // 1. Host pressure. None (win32 or a read failure) → the policy
        // holds; the warning is the paper trail for the banked win32
        // verification.
        let host = pressure.sample();
        if host.is_none() {
            log("balloon: host pressure unavailable — holding (meminfo read failed here; win32 verification banked)");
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
    use super::{host_pressure_pct, meminfo_sample, HostPressure};
    #[cfg(unix)]
    use super::ProcMemInfo;
    #[cfg(not(unix))]
    use super::NoHostPressure;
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
        // The unix source reads the real /proc/meminfo — parseable on any
        // Linux host (total can legitimately be reported, available may be
        // absent on ancient kernels; both are required for a sample).
        #[cfg(unix)]
        let _: Option<HostSample> = ProcMemInfo.sample();
        #[cfg(not(unix))]
        assert_eq!(NoHostPressure.sample(), None);
    }
}
