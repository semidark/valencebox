//! [`HeartbeatState`]: the opendir cadence and staleness model for the
//! davfs2/unison cache-coherence heartbeat.
//!
//! Oracle: `workspace-sync.sh` runs, beside unison, this loop:
//!
//! ```sh
//! ( while :; do
//!     sleep 2
//!     ls /host-workspace >/dev/null 2>&1 || true
//!   done ) &
//! ```
//!
//! and documents why it exists: from its 2nd pass, unison skips `opendir()`
//! on a directory whose `stat()` mtime+inode match its archive (`dirFastCheck`,
//! `update.ml:dirContentsClearlyUnchanged`). davfs2 never refreshes a
//! directory's cached mtime on `stat` (only opendir/lookup issue a PROPFIND),
//! so without a periodic readdir, a host-side file created after unison's
//! last full scan is invisible to the guest forever. The heartbeat's plain
//! `ls` (opendir only, no child stats) forces one cheap PROPFIND every 2 s,
//! keeping the davfs2 root mtime honest so unison's `dirFastCheck` can never
//! freeze.
//!
//! This module models both halves as pure data:
//! - the cadence/staleness of the heartbeat itself ([`HeartbeatState`]);
//! - the coherence invariant between a unison archive stat, the live
//!   (possibly stale-cached) stat davfs2 serves, and the last opendir
//!   ([`dir_contents_clearly_unchanged`], [`host_change_visibility`]).
//!
//! All times are injected `u64` milliseconds (monotonic by convention); no
//! clock is read here.

use crate::store::DirStat;

/// The oracle's heartbeat interval: `sleep 2` (seconds → ms).
pub const ORACLE_HEARTBEAT_INTERVAL_MS: u64 = 2_000;

/// The opendir cadence of the heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HeartbeatCadence {
    interval_ms: u64,
}

impl HeartbeatCadence {
    /// A cadence; `None` when `interval_ms` is 0 (a zero interval would make
    /// every age stale at once — fail-closed instead of silently accepting).
    pub fn new(interval_ms: u64) -> Option<Self> {
        (interval_ms > 0).then_some(Self { interval_ms })
    }

    /// The oracle cadence (2 s).
    pub fn oracle_default() -> Self {
        Self { interval_ms: ORACLE_HEARTBEAT_INTERVAL_MS }
    }

    pub fn interval_ms(self) -> u64 {
        self.interval_ms
    }
}

/// How stale the last opendir heartbeat is, relative to `now_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Staleness {
    /// The heartbeat never ran (e.g. the sync loop failed before starting
    /// it, or this is a fresh state): nothing keeps the davfs2 cache honest.
    NeverRan,
    /// Last opendir within one cadence of `now_ms`.
    Fresh { age_ms: u64 },
    /// Last opendir older than one cadence: a host-side change since then
    /// may be invisible to the guest until the next opendir.
    Stale { age_ms: u64, overdue_ms: u64 },
}

/// The heartbeat's observable state: when the last opendir happened.
///
/// The heartbeat is *opendir-only*: it refreshes the directory's cached
/// mtime (via davfs2's PROPFIND) but never the stats of children. That
/// asymmetry is exactly what [`host_change_visibility`] models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeartbeatState {
    cadence: HeartbeatCadence,
    last_opendir_ms: Option<u64>,
}

impl HeartbeatState {
    /// A heartbeat with the oracle cadence that has not run yet.
    pub fn new() -> Self {
        Self { cadence: HeartbeatCadence::oracle_default(), last_opendir_ms: None }
    }

    /// A heartbeat with an explicit cadence.
    pub fn with_cadence(cadence: HeartbeatCadence) -> Self {
        Self { cadence, last_opendir_ms: None }
    }

    /// Record an opendir at `now_ms` (the heartbeat `ls`, or any real
    /// directory read — both force davfs2 to refresh the cached mtime).
    pub fn record_opendir(&mut self, now_ms: u64) {
        self.last_opendir_ms = Some(now_ms);
    }

    pub fn last_opendir_ms(&self) -> Option<u64> {
        self.last_opendir_ms
    }

    pub fn cadence(&self) -> HeartbeatCadence {
        self.cadence
    }

    /// Staleness relative to `now_ms`. Boundary: an age exactly equal to one
    /// cadence is still [`Staleness::Fresh`] (the next tick is due now, not
    /// overdue); only a strictly greater age is stale.
    pub fn staleness(&self, now_ms: u64) -> Staleness {
        let last = match self.last_opendir_ms {
            Some(last) => last,
            None => return Staleness::NeverRan,
        };
        let age_ms = now_ms.saturating_sub(last);
        let interval = self.cadence.interval_ms();
        if age_ms > interval {
            Staleness::Stale { age_ms, overdue_ms: age_ms - interval }
        } else {
            Staleness::Fresh { age_ms }
        }
    }

    /// True when the last opendir is older than one cadence (or never ran).
    pub fn is_stale(&self, now_ms: u64) -> bool {
        matches!(
            self.staleness(now_ms),
            Staleness::NeverRan | Staleness::Stale { .. }
        )
    }

    /// True when an opendir happened strictly after `when_ms`.
    pub fn opendir_after(&self, when_ms: u64) -> bool {
        self.last_opendir_ms.is_some_and(|last| last > when_ms)
    }
}

impl Default for HeartbeatState {
    fn default() -> Self {
        Self::new()
    }
}

/// unison's `dirFastCheck` (update.ml `dirContentsClearlyUnchanged`): when
/// the archived stat's mtime+inode equal the live stat's, unison skips the
/// `opendir()` entirely. Size is not part of the fast check.
pub fn dir_contents_clearly_unchanged(archive: &DirStat, live: &DirStat) -> bool {
    archive.inode == live.inode && archive.mtime_ms == live.mtime_ms
}

/// Whether a host-side change at `host_change_ms` is visible to the guest.
///
/// The model, straight from the oracle comment:
/// - if unison's archive stat matches the live stat davfs2 serves,
///   `dirFastCheck` skips the opendir — no rescan happens;
/// - davfs2 only refreshes a directory's cached mtime on opendir/lookup, so
///   the only thing that can un-freeze the check is an opendir after the
///   host change (the heartbeat `ls`, or any real read);
/// - therefore the change is invisible until the next opendir exactly when
///   the fast check skips AND no opendir happened after the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostChangeVisibility {
    Visible,
    InvisibleUntilNextOpendir,
}

pub fn host_change_visibility(
    archive: &DirStat,
    live_stat: &DirStat,
    host_change_ms: u64,
    last_opendir_ms: Option<u64>,
) -> HostChangeVisibility {
    let fast_check_skips_scan = dir_contents_clearly_unchanged(archive, live_stat);
    let opendir_refreshed_cache = last_opendir_ms.is_some_and(|last| last > host_change_ms);
    if fast_check_skips_scan && !opendir_refreshed_cache {
        HostChangeVisibility::InvisibleUntilNextOpendir
    } else {
        HostChangeVisibility::Visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(inode: u64, mtime_ms: u64) -> DirStat {
        DirStat { inode, mtime_ms, size: 0 }
    }

    #[test]
    fn oracle_cadence_is_two_seconds() {
        assert_eq!(HeartbeatCadence::oracle_default().interval_ms(), 2_000);
        assert_eq!(ORACLE_HEARTBEAT_INTERVAL_MS, 2_000);
    }

    #[test]
    fn zero_cadence_is_rejected() {
        assert!(HeartbeatCadence::new(0).is_none());
        assert!(HeartbeatCadence::new(1).is_some());
    }

    #[test]
    fn never_ran_is_stale() {
        let hb = HeartbeatState::new();
        assert_eq!(hb.staleness(0), Staleness::NeverRan);
        assert!(hb.is_stale(10_000));
        assert!(!hb.opendir_after(0));
    }

    #[test]
    fn fresh_within_one_cadence() {
        let mut hb = HeartbeatState::new();
        hb.record_opendir(1_000);
        assert_eq!(hb.staleness(1_000), Staleness::Fresh { age_ms: 0 });
        assert_eq!(hb.staleness(2_999), Staleness::Fresh { age_ms: 1_999 });
        // Boundary: age == interval is still fresh (next tick due now).
        assert_eq!(hb.staleness(3_000), Staleness::Fresh { age_ms: 2_000 });
        assert!(!hb.is_stale(3_000));
    }

    #[test]
    fn stale_beyond_one_cadence_reports_overdue() {
        let mut hb = HeartbeatState::new();
        hb.record_opendir(1_000);
        assert_eq!(
            hb.staleness(5_500),
            Staleness::Stale { age_ms: 4_500, overdue_ms: 2_500 }
        );
        assert!(hb.is_stale(5_500));
        assert!(!hb.is_stale(2_000));
    }

    #[test]
    fn custom_cadence_respected() {
        let cadence = HeartbeatCadence::new(100).unwrap();
        let mut hb = HeartbeatState::with_cadence(cadence);
        hb.record_opendir(0);
        assert!(!hb.is_stale(100));
        assert!(hb.is_stale(101));
    }

    #[test]
    fn record_opendir_moves_last_seen() {
        let mut hb = HeartbeatState::new();
        hb.record_opendir(100);
        hb.record_opendir(9_000);
        assert_eq!(hb.last_opendir_ms(), Some(9_000));
        assert!(hb.opendir_after(8_999));
        assert!(!hb.opendir_after(9_000)); // strictly after
    }

    #[test]
    fn dir_fast_check_uses_inode_and_mtime_only() {
        let archive = stat(7, 100);
        assert!(dir_contents_clearly_unchanged(&archive, &stat(7, 100)));
        // mtime changed (the davfs2 PROPFIND refresh case).
        assert!(!dir_contents_clearly_unchanged(&archive, &stat(7, 101)));
        // inode changed (remount/recreate case).
        assert!(!dir_contents_clearly_unchanged(&archive, &stat(8, 100)));
        // size alone is irrelevant to the fast check.
        let size_changed = DirStat { inode: 7, mtime_ms: 100, size: 99 };
        assert!(dir_contents_clearly_unchanged(&archive, &size_changed));
    }

    #[test]
    fn host_change_is_invisible_without_post_change_opendir() {
        // The oracle bug: archive matches the stale cached stat and no
        // opendir happened after the host change → invisible forever.
        let archive = stat(7, 100);
        let live = stat(7, 100); // davfs2 still serving the cached mtime
        assert_eq!(
            host_change_visibility(&archive, &live, 500, Some(400)),
            HostChangeVisibility::InvisibleUntilNextOpendir
        );
        assert_eq!(
            host_change_visibility(&archive, &live, 500, None),
            HostChangeVisibility::InvisibleUntilNextOpendir
        );
        // An opendir strictly after the change un-freezes it.
        assert_eq!(
            host_change_visibility(&archive, &live, 500, Some(501)),
            HostChangeVisibility::Visible
        );
        // An opendir exactly at the change time does not (strictly after).
        assert_eq!(
            host_change_visibility(&archive, &live, 500, Some(500)),
            HostChangeVisibility::InvisibleUntilNextOpendir
        );
    }

    #[test]
    fn host_change_is_visible_when_fast_check_does_not_skip() {
        // Live stat differs from the archive (a lookup or refreshed PROPFIND
        // moved the cached mtime): unison scans regardless of heartbeats.
        let archive = stat(7, 100);
        let live = stat(7, 500);
        assert_eq!(
            host_change_visibility(&archive, &live, 400, None),
            HostChangeVisibility::Visible
        );
    }
}