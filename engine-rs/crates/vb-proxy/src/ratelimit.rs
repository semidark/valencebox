//! Per-client rate limiting as an injected hook — the service-layer sibling
//! of `egress-proxy.ts` `checkRateLimit` (sliding-minute bucket per client IP,
//! `rateLimitPerMin`, `0` disables). The *policy* of when to consult it is the
//! machine's job (after auth, before host/port); the *store* is this trait.
//!
//! A default deterministic in-memory store ([`FixedWindowRateLimiter`]) is
//! included; production workers can inject a backing store instead. Wall-clock
//! windows are driven entirely by the injected `now_ms` the machine passes in,
//! so tests are deterministic.

use std::collections::HashMap;

/// Rate-limit gate consulted by the machine after authentication
/// (`checkRateLimit`: returns false when the per-key count in the current
/// window exceeds the limit).
pub trait RateLimiter {
    /// `now_ms` is the machine's injected clock (updated by `Service::tick`).
    fn allow(&mut self, client_key: &str, now_ms: u64) -> bool;
}

/// Deterministic fixed-window limiter mirroring `checkRateLimit`: one bucket
/// per key; a bucket whose window ended before `now_ms` restarts at 1. A
/// `limit == 0` disables limiting entirely (always allow — the TS
/// `!limit || limit <= 0` guard).
pub struct FixedWindowRateLimiter {
    limit: u32,
    window_ms: u64,
    buckets: HashMap<String, (u64, u32)>,
}

impl FixedWindowRateLimiter {
    pub fn new(limit: u32, window_ms: u64) -> Self {
        FixedWindowRateLimiter {
            limit,
            window_ms,
            buckets: HashMap::new(),
        }
    }
}

impl RateLimiter for FixedWindowRateLimiter {
    fn allow(&mut self, client_key: &str, now_ms: u64) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now_ms = now_ms.max(1); // never assume a window opened at time 0
        if let Some((window_start, count)) = self.buckets.get_mut(client_key) {
            if now_ms - *window_start >= self.window_ms {
                *window_start = now_ms;
                *count = 1;
                true
            } else {
                *count += 1;
                *count <= self.limit
            }
        } else {
            self.buckets.insert(client_key.to_string(), (now_ms, 1));
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_limit() {
        let mut l = FixedWindowRateLimiter::new(2, 60_000);
        assert!(l.allow("10.0.0.1", 1_000));
        assert!(l.allow("10.0.0.1", 1_010));
        assert!(!l.allow("10.0.0.1", 1_020));
        // Different key is independent.
        assert!(l.allow("10.0.0.2", 1_030));
    }

    #[test]
    fn window_rolls_over() {
        let mut l = FixedWindowRateLimiter::new(1, 60_000);
        assert!(l.allow("k", 1_000));
        assert!(!l.allow("k", 2_000));
        assert!(l.allow("k", 61_000)); // window ended
    }

    #[test]
    fn zero_disables() {
        let mut l = FixedWindowRateLimiter::new(0, 60_000);
        for _ in 0..100 {
            assert!(l.allow("k", 1));
        }
    }
}
