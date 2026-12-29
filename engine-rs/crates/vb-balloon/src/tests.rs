//! Unit + property-style tests for [`next_target`] (contract rule list #5).
//!
//! No dev-dependencies: the property tests are hand-rolled exhaustive grid
//! sweeps plus a deterministic xorshift PRNG fuzz, and the invariant checks
//! are recomputed independently of the implementation.

use super::{next_target, BalloonAction, BalloonConfig, GuestSample, HostSample};

/// Contract example defaults from the design doc's `balloon` config block.
fn default_cfg() -> BalloonConfig {
    BalloonConfig {
        enabled: true,
        poll_ms: 15_000,
        step_mb: 256,
        host_low_watermark_pct: 25,
        host_high_watermark_pct: 10,
        guest_reserve_mb: 256,
        log_adjustments: true,
    }
}

/// Deterministic xorshift64* PRNG (nonzero state required).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next_u64() % n
        }
    }
}

// ---- independent invariant helpers (mirrors of the contract, not the impl) --

fn eff_floor(floor: u64, mem: u64) -> u64 {
    floor.min(mem)
}

fn eff_current(current: u64, floor: u64, mem: u64) -> u64 {
    current.clamp(eff_floor(floor, mem), mem)
}

fn used_plus_reserve(guest: &GuestSample, reserve: u64) -> u64 {
    guest
        .actual_mb
        .saturating_sub(guest.available_mb)
        .saturating_add(reserve)
}

fn zone(cfg: &BalloonConfig, host: &HostSample) -> Zone {
    if host.mem_total_kb == 0 {
        return Zone::NoData;
    }
    let x100 = host.mem_available_kb as u128 * 100;
    let total = host.mem_total_kb as u128;
    if x100 >= cfg.host_low_watermark_pct as u128 * total {
        Zone::Deflate
    } else if x100 <= cfg.host_high_watermark_pct as u128 * total {
        Zone::Reclaim
    } else {
        Zone::Band
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Zone {
    NoData,
    Deflate,
    Band,
    Reclaim,
}

/// The effective target after one call (Hold keeps the clamped current).
fn effective_target(
    cfg: &BalloonConfig,
    floor: u64,
    mem: u64,
    current: u64,
    host: &HostSample,
    guest: &GuestSample,
) -> u64 {
    match next_target(cfg, floor, mem, current, Some(host), Some(guest)) {
        BalloonAction::Hold => eff_current(current, floor, mem),
        BalloonAction::MoveTo { target_mb } => target_mb,
    }
}

/// The full invariant set from contract rule list #5, checked for one call.
fn check_invariants(
    cfg: &BalloonConfig,
    floor: u64,
    mem: u64,
    current: u64,
    host: &HostSample,
    guest: &GuestSample,
) {
    let action = next_target(cfg, floor, mem, current, Some(host), Some(guest));
    let f = eff_floor(floor, mem);
    let cur = eff_current(current, floor, mem);
    let ur = used_plus_reserve(guest, cfg.guest_reserve_mb);
    match zone(cfg, host) {
        Zone::NoData => assert_eq!(action, BalloonAction::Hold, "zero mem_total must hold"),
        Zone::Band => assert_eq!(action, BalloonAction::Hold, "hysteresis band must hold"),
        Zone::Deflate => {
            // desired = mem: Hold only when already at mem (or step 0).
            if action == BalloonAction::Hold {
                assert!(
                    cfg.step_mb == 0 || cur == mem,
                    "deflate zone may hold only at mem_mb (or with step 0)"
                );
            }
        }
        Zone::Reclaim => {
            if action == BalloonAction::Hold {
                assert!(
                    cfg.step_mb == 0 || cur == ur.clamp(f, mem),
                    "reclaim zone may hold only at desired (or with step 0)"
                );
            }
        }
    }
    if let BalloonAction::MoveTo { target_mb: t } = action {
        // Invariant: floor <= target <= mem_mb (floor clamped down first).
        assert!(t >= f && t <= mem, "target {t} outside [{f}, {mem}]");
        // Invariant: any MoveTo differs from (effective) current by <= step_mb.
        assert!(
            t.abs_diff(cur) <= cfg.step_mb,
            "move {cur}->{t} exceeds step {}",
            cfg.step_mb
        );
        assert_ne!(t, cur, "MoveTo must change the target");
        match zone(cfg, host) {
            Zone::Reclaim => {
                // While reclaiming, target >= used + reserve (modulo the mem_mb
                // cap; a move UP toward used+reserve is a safe deflate).
                assert!(
                    t > cur || t >= ur.min(mem),
                    "reclaim target {t} below used+reserve {ur} (mem {mem})"
                );
            }
            Zone::Deflate => {
                // desired = mem: the step is exactly +step capped at mem.
                assert_eq!(t, cur.saturating_add(cfg.step_mb).min(mem));
            }
            _ => unreachable!("band and no-data never emit MoveTo"),
        }
    }
}

// ---- unit tests: contract behavior ------------------------------------------

#[test]
fn missing_samples_hold() {
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, None, Some(&guest)),
        BalloonAction::Hold
    );
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), None),
        BalloonAction::Hold
    );
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, None, None),
        BalloonAction::Hold
    );
}

#[test]
fn zero_host_total_hold() {
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 0,
        mem_available_kb: 0,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn deflate_at_low_watermark() {
    // pressure 30% >= 25% → desired = mem_mb; one step up from 1024.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 300,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 1024, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 1280 }
    );
}

#[test]
fn deflate_exact_boundary() {
    // pressure exactly 25% → deflate zone; already at mem_mb → Hold.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 250,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn reclaim_at_high_watermark() {
    // pressure exactly 10% → reclaim; used+reserve = 3072+256 = 3328;
    // one step down from 4096.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 3840 }
    );
}

#[test]
fn reclaim_lands_exactly_on_desired() {
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 3584, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 3328 }
    );
    // Once at desired, Hold.
    assert_eq!(
        next_target(&cfg, 512, 4096, 3328, Some(&host), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn reclaim_clamped_to_floor() {
    // used = 0, reserve 256 < floor 512 → desired = floor (floor only raises).
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 512,
        available_mb: 512,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 3840 }
    );
    assert_eq!(
        next_target(&cfg, 512, 4096, 512, Some(&host), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn reclaim_clamped_to_mem() {
    // used + reserve saturates past mem → desired = mem_mb → deflate step up.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: u64::MAX,
        available_mb: 0,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 3072, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 3328 }
    );
}

#[test]
fn hysteresis_band_holds() {
    let cfg = default_cfg();
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    for avail_kb in [101, 200, 249] {
        let host = HostSample {
            mem_total_kb: 1000,
            mem_available_kb: avail_kb,
        };
        assert_eq!(
            next_target(&cfg, 512, 4096, 2048, Some(&host), Some(&guest)),
            BalloonAction::Hold,
            "pressure {avail_kb}% is inside the band"
        );
    }
}

#[test]
fn step_caps_move() {
    let mut cfg = default_cfg();
    cfg.step_mb = 64;
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 4032 }
    );
    // step 0 → never moves.
    cfg.step_mb = 0;
    assert_eq!(
        next_target(&cfg, 512, 4096, 4096, Some(&host), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn floor_above_mem_clamped() {
    // Misconfigured spec (floor > mem): clamp floor down to mem, never panic.
    let cfg = default_cfg();
    let deflate = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 300,
    };
    let reclaim = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    // eff floor = eff current = desired = mem → Hold in both zones.
    assert_eq!(
        next_target(&cfg, 8192, 4096, 2000, Some(&deflate), Some(&guest)),
        BalloonAction::Hold
    );
    assert_eq!(
        next_target(&cfg, 8192, 4096, 2000, Some(&reclaim), Some(&guest)),
        BalloonAction::Hold
    );
}

#[test]
fn current_below_floor_self_heals() {
    // current 100 < floor 512 → clamped to 512, then stepped toward mem.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 300,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 100, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 768 }
    );
}

#[test]
fn current_above_mem_self_heals() {
    // current 9000 > mem 4096 → clamped to 4096, then stepped toward 3328.
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    assert_eq!(
        next_target(&cfg, 512, 4096, 9000, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 3840 }
    );
}

#[test]
fn used_saturates_when_available_exceeds_actual() {
    // available > actual → used saturates to 0 → desired = clamp(reserve).
    let cfg = default_cfg();
    let host = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 100,
    };
    let guest = GuestSample {
        actual_mb: 1000,
        available_mb: 2000,
    };
    // desired = clamp(0 + 256, 512, 4096) = 512; one step down from 1024.
    assert_eq!(
        next_target(&cfg, 512, 4096, 1024, Some(&host), Some(&guest)),
        BalloonAction::MoveTo { target_mb: 768 }
    );
}

#[test]
fn contract_example_defaults() {
    // The design doc's default block end-to-end: reclaim → converge → hold,
    // then host recovers → deflate back to full memory.
    let cfg = default_cfg();
    assert_eq!(
        cfg,
        BalloonConfig {
            enabled: true,
            poll_ms: 15_000,
            step_mb: 256,
            host_low_watermark_pct: 25,
            host_high_watermark_pct: 10,
            guest_reserve_mb: 256,
            log_adjustments: true,
        }
    );
    let starved = HostSample {
        mem_total_kb: 16_384_000,
        mem_available_kb: 1_048_576, // 6.25% ≤ 10% → reclaim
    };
    let healthy = HostSample {
        mem_total_kb: 16_384_000,
        mem_available_kb: 8_388_608, // 50% ≥ 25% → deflate
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    let mut current = 4096u64;
    while current > 512 {
        current = match next_target(&cfg, 512, 4096, current, Some(&starved), Some(&guest)) {
            BalloonAction::Hold => break,
            BalloonAction::MoveTo { target_mb } => target_mb,
        };
    }
    assert_eq!(current, 3328, "converges to used + reserve");
    // Host recovers: deflate back to full memory in steps.
    while current < 4096 {
        current = match next_target(&cfg, 512, 4096, current, Some(&healthy), Some(&guest)) {
            BalloonAction::Hold => break,
            BalloonAction::MoveTo { target_mb } => target_mb,
        };
    }
    assert_eq!(current, 4096);
}

// ---- property-style tests: contract rule list #5 -----------------------------

#[test]
fn prop_grid_sweep_invariants() {
    // Exhaustive grid over the interesting small combinations (including
    // floor > mem, out-of-range current, zero/extreme host values).
    let floors = [0u64, 1, 512, 4096, 8192];
    let mems = [0u64, 1, 512, 4096, 8192];
    let currents = [0u64, 300, 4096, 9000, u64::MAX];
    let steps = [0u64, 1, 256, 1_000_000];
    let watermarks = [(25u32, 10u32), (50, 40), (1, 0), (100, 99)];
    let hosts = [
        (0u64, 0u64),
        (1000, 0),
        (1000, 100),
        (1000, 250),
        (1000, 300),
        (1000, 1000),
        (u64::MAX, u64::MAX),
        (1000, 2000),
    ];
    let guests = [
        (4096u64, 1024u64),
        (4096, 0),
        (0, 4096),
        (512, 512),
        (u64::MAX, 0),
        (1000, 999),
    ];
    let reserves = [0u64, 256, u64::MAX];
    let mut cases = 0usize;
    for &floor in &floors {
        for &mem in &mems {
            for &current in &currents {
                for &step in &steps {
                    for &(low, high) in &watermarks {
                        for &(total, avail_kb) in &hosts {
                            for &(actual, avail_mb) in &guests {
                                for &reserve in &reserves {
                                    let cfg = BalloonConfig {
                                        enabled: true,
                                        poll_ms: 15_000,
                                        step_mb: step,
                                        host_low_watermark_pct: low,
                                        host_high_watermark_pct: high,
                                        guest_reserve_mb: reserve,
                                        log_adjustments: false,
                                    };
                                    let host = HostSample {
                                        mem_total_kb: total,
                                        mem_available_kb: avail_kb,
                                    };
                                    let guest = GuestSample {
                                        actual_mb: actual,
                                        available_mb: avail_mb,
                                    };
                                    check_invariants(&cfg, floor, mem, current, &host, &guest);
                                    cases += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 5 * 5 * 5 * 4 * 4 * 8 * 6 * 3);
}

#[test]
fn prop_random_fuzz_invariants() {
    // Deterministic PRNG fuzz over the full input space, with u64 extremes
    // sprinkled in. Watermarks respect the config validation (low ∈ 1..=100,
    // high ∈ 0..low).
    let mut rng = Rng::new(0xB0A1_10C0_FEE5);
    for _ in 0..50_000usize {
        let mut cfg = BalloonConfig {
            enabled: true,
            poll_ms: 15_000,
            step_mb: rng.below(1000),
            host_low_watermark_pct: 1 + rng.below(100) as u32,
            host_high_watermark_pct: 0,
            guest_reserve_mb: rng.below(2000),
            log_adjustments: false,
        };
        cfg.host_high_watermark_pct = rng.below(cfg.host_low_watermark_pct as u64) as u32;
        let mut floor = rng.below(9000);
        let mut mem = rng.below(8192);
        let mut current = rng.below(10_000);
        let mut total = rng.below(10_000);
        let mut avail_kb = rng.below(12_000);
        let mut actual = rng.below(8192);
        let mut avail_mb = rng.below(8192);
        if rng.below(8) == 0 {
            floor = u64::MAX;
        }
        if rng.below(8) == 0 {
            mem = u64::MAX;
        }
        if rng.below(8) == 0 {
            current = u64::MAX;
        }
        if rng.below(8) == 0 {
            total = u64::MAX;
        }
        if rng.below(8) == 0 {
            avail_kb = u64::MAX;
        }
        if rng.below(8) == 0 {
            actual = u64::MAX;
        }
        if rng.below(8) == 0 {
            avail_mb = u64::MAX;
        }
        let host = HostSample {
            mem_total_kb: total,
            mem_available_kb: avail_kb,
        };
        let guest = GuestSample {
            actual_mb: actual,
            available_mb: avail_mb,
        };
        check_invariants(&cfg, floor, mem, current, &host, &guest);
    }
}

#[test]
fn prop_monotone_pressure_never_raises_reclaim() {
    // Contract: "monotone rise in pressure never raises the target" — read as
    // the RECLAIM amount (mem_mb − target) being non-increasing in pressure
    // (the policy deflates as the host gains headroom). Pointwise this holds
    // whenever current >= desired reclaim; the canonical cases are the boot
    // state current = mem_mb and the steady reclaim state current = used+reserve.
    let guests = [
        (4096u64, 1024u64),
        (4096, 0),
        (0, 4096),
        (8192, 8192),
        (u64::MAX, u64::MAX),
    ];
    let watermarks = [(25u32, 10u32), (50, 40), (1, 0), (100, 99)];
    for &(low, high) in &watermarks {
        for &(floor, mem) in &[(0u64, 4096u64), (512, 4096), (4096, 4096), (512, 8192)] {
            for &step in &[1u64, 256, 4096] {
                let cfg = BalloonConfig {
                    enabled: true,
                    poll_ms: 15_000,
                    step_mb: step,
                    host_low_watermark_pct: low,
                    host_high_watermark_pct: high,
                    guest_reserve_mb: 256,
                    log_adjustments: false,
                };
                for &(actual, avail_mb) in &guests {
                    let guest = GuestSample {
                        actual_mb: actual,
                        available_mb: avail_mb,
                    };
                    let desired_reclaim = used_plus_reserve(&guest, cfg.guest_reserve_mb)
                        .clamp(eff_floor(floor, mem), mem);
                    for &current in &[mem, desired_reclaim] {
                        let mut prev = 0u64;
                        for pct in 0..=100u64 {
                            let host = HostSample {
                                mem_total_kb: 1000,
                                mem_available_kb: pct * 10,
                            };
                            let t = effective_target(&cfg, floor, mem, current, &host, &guest);
                            assert!(
                                t >= prev,
                                "pressure {pct}% lowered the keep-target {prev}->{t} \
                                 (floor {floor}, mem {mem}, step {step}, current {current}, \
                                 guest {actual}/{avail_mb}, watermarks {low}/{high})"
                            );
                            prev = t;
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn prop_noise_high_watermark_bounded_band() {
    // Pressure noise around the HIGH watermark (host near the reclaim line)
    // with a wobbling guest sample: the target must converge to a bounded
    // band around used+reserve — never unbounded drift.
    let cfg = default_cfg(); // step 256, low 25, high 10, reserve 256
    let (floor, mem) = (512u64, 4096u64);
    let cycles = 4000usize;
    let mut rng = Rng::new(0x5EED_BEEF);
    // Alternating pressure around high=10 (9 → reclaim, 13 → band), guest
    // available wobbling in [700, 1099] so used+reserve wobbles too.
    let trace: Vec<(u64, u64)> = (0..cycles)
        .map(|i| {
            let pct = if i % 2 == 0 { 9 } else { 13 };
            (pct, 700 + rng.below(400))
        })
        .collect();
    let r_of = |avail_mb: u64| {
        used_plus_reserve(
            &GuestSample {
                actual_mb: 4096,
                available_mb: avail_mb,
            },
            cfg.guest_reserve_mb,
        )
        .clamp(floor, mem)
    };
    let r_min = trace.iter().map(|&(_, a)| r_of(a)).min().unwrap();
    let r_max = trace.iter().map(|&(_, a)| r_of(a)).max().unwrap();
    // Every other cycle reclaims, so a full descent takes ~2 * distance/step.
    let warmup = (2 * ((mem - r_max) / cfg.step_mb + 2) + 4) as usize;
    let mut current = mem;
    let (mut lo_seen, mut hi_seen) = (u64::MAX, 0u64);
    for (i, (pct, avail_mb)) in trace.into_iter().enumerate() {
        let host = HostSample {
            mem_total_kb: 1000,
            mem_available_kb: pct * 10,
        };
        let guest = GuestSample {
            actual_mb: 4096,
            available_mb: avail_mb,
        };
        let next = effective_target(&cfg, floor, mem, current, &host, &guest);
        assert!(
            next.abs_diff(current) <= cfg.step_mb,
            "step violated at {i}"
        );
        assert!((floor..=mem).contains(&next), "out of band at {i}");
        if i >= warmup {
            assert!(
                next >= r_min && next <= r_max + cfg.step_mb,
                "drift at cycle {i}: {next} not in [{r_min}, {}]",
                r_max + cfg.step_mb
            );
            lo_seen = lo_seen.min(next);
            hi_seen = hi_seen.max(next);
        }
        current = next;
    }
    assert!(
        hi_seen - lo_seen <= (r_max - r_min) + cfg.step_mb,
        "post-warmup trace range {} exceeds the noise band {}",
        hi_seen - lo_seen,
        (r_max - r_min) + cfg.step_mb
    );
}

#[test]
fn prop_noise_low_watermark_bounded_band() {
    // Pressure noise around the LOW watermark starting from the floor: the
    // target must converge to mem_mb and stay (no oscillation drift).
    let cfg = default_cfg();
    let (floor, mem) = (512u64, 4096u64);
    let cycles = 2000usize;
    let host_of = |pct: u64| HostSample {
        mem_total_kb: 1000,
        mem_available_kb: pct * 10,
    };
    let guest = GuestSample {
        actual_mb: 4096,
        available_mb: 1024,
    };
    // Alternating around low=25: 22 → band (Hold), 27 → deflate zone.
    let warmup = (2 * ((mem - floor) / cfg.step_mb + 2) + 4) as usize;
    let mut current = floor;
    for i in 0..cycles {
        let pct = if i % 2 == 0 { 22 } else { 27 };
        let next = effective_target(&cfg, floor, mem, current, &host_of(pct), &guest);
        assert!(
            next.abs_diff(current) <= cfg.step_mb,
            "step violated at {i}"
        );
        assert!((floor..=mem).contains(&next), "out of band at {i}");
        if i >= warmup {
            assert_eq!(next, mem, "must have converged to mem_mb at {i}");
        }
        current = next;
    }
}

#[test]
fn prop_u64_extremes_saturate() {
    // No panics/overflows at u64 extremes; pressure math runs in u128.
    let deflate_all = BalloonConfig {
        enabled: true,
        poll_ms: 1,
        step_mb: u64::MAX,
        host_low_watermark_pct: 100,
        host_high_watermark_pct: 0,
        guest_reserve_mb: u64::MAX,
        log_adjustments: false,
    };
    let host_full = HostSample {
        mem_total_kb: u64::MAX,
        mem_available_kb: u64::MAX,
    };
    let guest_max = GuestSample {
        actual_mb: u64::MAX,
        available_mb: 0,
    };
    // avail == total, low = 100 → deflate zone; step u64::MAX lands exactly on
    // mem (no overflow: the pressure math runs in u128, the step saturates).
    assert_eq!(
        next_target(
            &deflate_all,
            0,
            u64::MAX,
            0,
            Some(&host_full),
            Some(&guest_max)
        ),
        BalloonAction::MoveTo {
            target_mb: u64::MAX
        }
    );
    // floor = mem = u64::MAX clamps current up to mem → already there → Hold.
    assert_eq!(
        next_target(
            &deflate_all,
            u64::MAX,
            u64::MAX,
            0,
            Some(&host_full),
            Some(&guest_max)
        ),
        BalloonAction::Hold
    );
    // Reclaim zone at extremes: used+reserve saturates to u64::MAX, clamps to
    // [floor, mem]; current above mem self-heals to a Hold.
    let reclaim = BalloonConfig {
        host_low_watermark_pct: 1,
        ..deflate_all
    };
    let host_starved = HostSample {
        mem_total_kb: u64::MAX,
        mem_available_kb: 0,
    };
    assert_eq!(
        next_target(
            &reclaim,
            0,
            u64::MAX,
            0,
            Some(&host_starved),
            Some(&guest_max)
        ),
        BalloonAction::MoveTo {
            target_mb: u64::MAX
        }
    );
    assert_eq!(
        next_target(
            &reclaim,
            0,
            100,
            u64::MAX,
            Some(&host_starved),
            Some(&guest_max)
        ),
        BalloonAction::Hold
    );
    // avail > total (bogus sample) → treated as full headroom → deflate;
    // step u64::MAX lands exactly on mem.
    let host_bogus = HostSample {
        mem_total_kb: 1000,
        mem_available_kb: 5000,
    };
    assert_eq!(
        next_target(
            &reclaim,
            512,
            4096,
            1024,
            Some(&host_bogus),
            Some(&guest_max)
        ),
        BalloonAction::MoveTo { target_mb: 4096 }
    );
    // step 0 at extremes never moves.
    let no_step = BalloonConfig {
        step_mb: 0,
        ..deflate_all
    };
    assert_eq!(
        next_target(&no_step, 0, u64::MAX, 0, Some(&host_full), Some(&guest_max)),
        BalloonAction::Hold
    );
}
