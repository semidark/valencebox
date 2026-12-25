//! # vb-balloon — ValenceBox host auto-balloon policy (Option B, pure core)
//!
//! The authoritative contract is `docs/designs/host-memory-overcommit-ballooning.md`
//! §Option B → "Shared contract". This crate is the **policy only**: zero IO,
//! zero dependencies, fully deterministic. The worker (`vb-workerd`) owns all
//! sampling — host pressure (`/proc/meminfo`), guest balloon stats and
//! `query-balloon` `actual` over QMP — and calls [`next_target`] once per poll
//! cycle with fresh samples, feeding back its last applied target as
//! `current_mb` (initial value `mem_mb`: the balloon is unset at boot).
//!
//! Semantics (contract rule list, all enforced here and property-tested):
//!
//! 1. A missing host or guest sample means **Hold** — the controller never
//!    inflates blind. Host read failure and stale/missing guest stats both
//!    enter through `None`.
//! 2. `pressure = mem_available / mem_total` (compared in integer arithmetic
//!    against the watermarks; `mem_total == 0` → Hold).
//! 3. Desired target: `pressure >= host_low_watermark_pct / 100` → `mem_mb`
//!    (deflate fully, host has headroom); `pressure <= host_high_watermark_pct
//!    / 100` → `clamp(used + reserve, floor, mem_mb)` where `used = actual −
//!    available` (reclaim, but never below the guest's usage plus reserve);
//!    otherwise → `current` (the hysteresis band — no cooldown timer, the band
//!    plus the step limit is the anti-flap mechanism).
//! 4. The move is stepped: at most `step_mb` per cycle; `MoveTo(stepped)` is
//!    returned only when the stepped target actually differs from current.
//! 5. Invariants (property tests in [`tests`]): `floor <= target <= mem_mb`
//!    for every outcome; any `MoveTo` is within `step_mb` of current; while
//!    reclaiming, the target stays at or above `used + reserve` (modulo the
//!    floor clamp, which only raises it, and the `mem_mb` cap); monotone
//!    rising pressure never raises the reclaim amount; noise around a
//!    watermark stays in a bounded band; all inputs, including `u64`
//!    extremes, are saturating-safe (no panic, no overflow).
//!
//! Note on `enabled`: per the contract, `enabled: false` means the worker
//! does not start the controller task at all; [`next_target`] itself ignores
//! the flag (the caller gates the loop), so the policy stays testable and
//! side-effect free either way.

#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

/// Controller configuration (the `balloon` config block, mapped 1:1 by
/// `vb-config`; defaults and fail-closed validation live there, not here).
///
/// Field semantics per the contract:
/// * `poll_ms` — worker poll interval (unused by the pure policy).
/// * `step_mb` — maximum target change per cycle.
/// * `host_low_watermark_pct` — pressure ≥ this → give everything back.
/// * `host_high_watermark_pct` — pressure ≤ this → reclaim.
/// * `guest_reserve_mb` — headroom kept above the guest's used memory.
/// * `log_adjustments` — worker logging knob (unused by the pure policy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BalloonConfig {
    pub enabled: bool,
    pub poll_ms: u64,
    pub step_mb: u64,
    pub host_low_watermark_pct: u32,
    pub host_high_watermark_pct: u32,
    pub guest_reserve_mb: u64,
    pub log_adjustments: bool,
}

/// One host memory-pressure sample (`MemAvailable`/`MemTotal` in kB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostSample {
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
}

/// One guest sample: `actual_mb` is `query-balloon` `actual` (the memory the
/// guest currently keeps, i.e. the live balloon target), `available_mb` is the
/// balloon stats `stats.stat-available-memory` (bytes) converted to MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestSample {
    pub actual_mb: u64,
    pub available_mb: u64,
}

/// What the controller should do this cycle. `Hold` means "do not touch the
/// balloon"; `MoveTo` carries the new QMP `balloon` value (memory the guest
/// keeps — see the design doc: `num_pages = ram_size − value`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalloonAction {
    Hold,
    MoveTo { target_mb: u64 },
}

/// Decide the next balloon target. Deterministic and total (never panics).
///
/// `floor_mb` is the per-VM bound (`balloonFloorMb`), `mem_mb` the VM size,
/// `current_mb` the last applied target (initially `mem_mb`). A misconfigured
/// spec with `floor_mb > mem_mb` is clamped down (never a panic), and
/// `current_mb` is clamped into `[floor_effective, mem_mb]` before use.
pub fn next_target(
    cfg: &BalloonConfig,
    floor_mb: u64,
    mem_mb: u64,
    current_mb: u64,
    host: Option<&HostSample>,
    guest: Option<&GuestSample>,
) -> BalloonAction {
    // Rule 1: never inflate blind.
    let (Some(host), Some(guest)) = (host, guest) else {
        return BalloonAction::Hold;
    };
    // Rule 2: pressure needs a nonzero denominator; a zero/failed read holds.
    if host.mem_total_kb == 0 {
        return BalloonAction::Hold;
    }
    // Rule 5 sanity: floor ≤ mem (misconfiguration clamps down), and the
    // working current is always inside the legal band.
    let floor = floor_mb.min(mem_mb);
    let current = current_mb.clamp(floor, mem_mb);
    // Integer pressure comparison: avail/total >= pct/100 ⇔ avail*100 >=
    // pct*total, in u128 so u64 extremes cannot overflow.
    let avail_x100 = host.mem_available_kb as u128 * 100;
    let total = host.mem_total_kb as u128;
    // Rule 3: desired target per zone (deflate zone wins if both bounds are
    // degenerate; vb-config validates low > high).
    let desired = if avail_x100 >= (cfg.host_low_watermark_pct as u128) * total {
        mem_mb
    } else if avail_x100 <= (cfg.host_high_watermark_pct as u128) * total {
        let used = guest.actual_mb.saturating_sub(guest.available_mb);
        used.saturating_add(cfg.guest_reserve_mb)
            .clamp(floor, mem_mb)
    } else {
        current
    };
    // Rule 4: one bounded step toward desired; only a real change is an action.
    let stepped = move_towards(current, desired, cfg.step_mb);
    if stepped == current {
        BalloonAction::Hold
    } else {
        BalloonAction::MoveTo { target_mb: stepped }
    }
}

/// `current` moved toward `desired` by at most `step` (saturating, total).
fn move_towards(current: u64, desired: u64, step: u64) -> u64 {
    if desired > current {
        current.saturating_add(step).min(desired)
    } else {
        current.saturating_sub(step).max(desired)
    }
}
