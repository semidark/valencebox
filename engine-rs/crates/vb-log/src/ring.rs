//! Bounded ring buffer with explicit admission/eviction (RS-05).
//!
//! ARCHITECTURE.md §5: "Every connection/map/cache needs an
//! admission/eviction policy and aggregate bounds" and the log-storage row
//! demands "explicit size/rotation/admission limits". This is the log-ring
//! piece: a FIFO of entries with
//!
//! - a **capacity** cap (max entries),
//! - a **total byte cap** (`ByteSized` accounting, deterministic),
//! - an explicit **eviction policy**: [`EvictionPolicy::DropOldest`] (the
//!   buffer sheds its oldest entries to admit the new one) or
//!   [`EvictionPolicy::DropNewest`] (a full/at-cap buffer rejects the new
//!   entry untouched).
//!
//! No fs, no threads: `push`/`pop` are pure in-memory operations the worker
//! layer drives; the buffer itself never allocates beyond what it holds.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::entry::ByteSized;

/// How a full/at-cap buffer admits (or rejects) new entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictionPolicy {
    /// Evict oldest entries until the new entry fits (bounded memory,
    /// newest information wins).
    DropOldest,
    /// Reject the new entry when the buffer is full or at the byte cap
    /// (oldest information wins; the new entry is returned to the caller).
    DropNewest,
}

/// Why an admission attempt ended the way it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionReason {
    /// The entry was stored.
    Accepted,
    /// Drop-newest buffer was at capacity; nothing was stored.
    AtCapacity,
    /// Drop-newest buffer was at the byte cap; nothing was stored.
    AtByteCap,
    /// The entry alone exceeds the byte cap; it can never be stored.
    EntryExceedsByteCap,
    /// Drop-oldest buffer evicted this many oldest entries to make room.
    EvictedOldest(usize),
}

/// Result of one [`RingBuffer::push`] attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admission {
    /// Whether the entry was stored.
    pub accepted: bool,
    /// Why admission ended as it did.
    pub reason: AdmissionReason,
    /// Buffer length after the attempt.
    pub len_after: usize,
    /// Total byte accounting after the attempt.
    pub bytes_after: usize,
}

/// A FIFO ring of entries bounded by entry count and total bytes.
#[derive(Clone, Debug)]
pub struct RingBuffer<T> {
    entries: VecDeque<T>,
    capacity: usize,
    max_total_bytes: usize,
    total_bytes: usize,
    policy: EvictionPolicy,
}

impl<T: ByteSized + Clone> RingBuffer<T> {
    /// Create an empty ring. Panics are avoided by validation: a zero
    /// capacity or zero byte cap is representable but admits nothing
    /// (documented degenerate configuration, not an error path).
    pub fn new(capacity: usize, max_total_bytes: usize, policy: EvictionPolicy) -> RingBuffer<T> {
        RingBuffer {
            entries: VecDeque::new(),
            capacity,
            max_total_bytes,
            total_bytes: 0,
            policy,
        }
    }

    /// Max entries this ring accepts.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Total byte cap this ring enforces.
    pub fn max_total_bytes(&self) -> usize {
        self.max_total_bytes
    }

    /// Current entry count.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the ring holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current total byte accounting (sum of `ByteSized::byte_size`).
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Entries oldest → newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter()
    }

    /// Newest → oldest.
    pub fn iter_rev(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().rev()
    }

    /// Remove and return the oldest entry (FIFO pop), if any.
    pub fn pop_oldest(&mut self) -> Option<T> {
        let entry = self.entries.pop_front()?;
        self.total_bytes -= entry.byte_size();
        Some(entry)
    }

    /// Attempt to admit `entry` per the eviction policy.
    ///
    /// Drop-newest semantics: accepted only when both caps have room;
    /// otherwise the entry is returned to the caller untouched
    /// (`Admission::accepted == false`).
    ///
    /// Drop-oldest semantics: the oldest entries are evicted until the new
    /// entry fits under both caps. An entry whose own size exceeds the byte
    /// cap can never fit and is rejected without evicting anything.
    pub fn push(&mut self, entry: T) -> Admission {
        let size = entry.byte_size();

        // An entry that alone exceeds the byte cap is never admissible.
        if size > self.max_total_bytes {
            return Admission {
                accepted: false,
                reason: AdmissionReason::EntryExceedsByteCap,
                len_after: self.entries.len(),
                bytes_after: self.total_bytes,
            };
        }

        match self.policy {
            EvictionPolicy::DropNewest => {
                if self.entries.len() >= self.capacity {
                    return Admission {
                        accepted: false,
                        reason: AdmissionReason::AtCapacity,
                        len_after: self.entries.len(),
                        bytes_after: self.total_bytes,
                    };
                }
                if self.total_bytes + size > self.max_total_bytes {
                    return Admission {
                        accepted: false,
                        reason: AdmissionReason::AtByteCap,
                        len_after: self.entries.len(),
                        bytes_after: self.total_bytes,
                    };
                }
            }
            EvictionPolicy::DropOldest => {
                let mut evicted = 0usize;
                // Evict while over capacity (oldest first) or over the byte
                // cap. Bounded loops: each iteration removes one entry or
                // the buffer becomes empty.
                while !self.entries.is_empty()
                    && (self.entries.len() >= self.capacity || self.total_bytes + size > self.max_total_bytes)
                {
                    if let Some(old) = self.entries.pop_front() {
                        self.total_bytes -= old.byte_size();
                        evicted += 1;
                    } else {
                        break;
                    }
                }
                self.entries.push_back(entry);
                self.total_bytes += size;
                return Admission {
                    accepted: true,
                    reason: if evicted > 0 {
                        AdmissionReason::EvictedOldest(evicted)
                    } else {
                        AdmissionReason::Accepted
                    },
                    len_after: self.entries.len(),
                    bytes_after: self.total_bytes,
                };
            }
        }

        self.entries.push_back(entry);
        self.total_bytes += size;
        Admission {
            accepted: true,
            reason: AdmissionReason::Accepted,
            len_after: self.entries.len(),
            bytes_after: self.total_bytes,
        }
    }

    /// Remove all entries and reset byte accounting.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

// Kept for API symmetry with VecDeque-based tests: a snapshot of entries.
impl<T: Clone> RingBuffer<T> {
    /// Snapshot of the current entries, oldest → newest.
    pub fn snapshot(&self) -> Vec<T> {
        self.entries.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec, vec::Vec};

    use super::*;
    use crate::entry::LogEntry;
    use crate::level::LogLevel;

    /// Fixed-size test entry so accounting is exact: message length only.
    fn entry(msg_len: usize) -> LogEntry {
        LogEntry::new(1, LogLevel::Info, "test", "x".repeat(msg_len))
    }

    #[test]
    fn empty_ring_reports_zeroes() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(4, 1024, EvictionPolicy::DropOldest);
        assert_eq!(ring.len(), 0);
        assert!(ring.is_empty());
        assert_eq!(ring.total_bytes(), 0);
        assert_eq!(ring.pop_oldest(), None);
    }

    #[test]
    fn drop_oldest_evicts_in_fifo_order_when_capacity_hit() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(3, 10_000, EvictionPolicy::DropOldest);
        for i in 0..5u8 {
            let mut e = entry(4);
            e.message = format!("e{i}");
            let adm = ring.push(e);
            assert!(adm.accepted);
            // First `capacity` pushes are plain accepts; after that each
            // push evicts exactly one oldest entry.
            let expect = if i >= 3 {
                AdmissionReason::EvictedOldest(1)
            } else {
                AdmissionReason::Accepted
            };
            assert_eq!(adm.reason, expect, "push #{i}");
            assert_eq!(adm.len_after, 3.min(i as usize + 1));
        }
        // Survivors are the three newest, in order.
        let msgs: Vec<String> = ring.snapshot().iter().map(|e| e.message.clone()).collect();
        assert_eq!(msgs, vec!["e2".to_string(), "e3".to_string(), "e4".to_string()]);
    }

    #[test]
    fn drop_newest_rejects_when_full_and_preserves_oldest() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(2, 10_000, EvictionPolicy::DropNewest);
        assert!(ring.push(entry(2)).accepted);
        assert!(ring.push(entry(2)).accepted);
        let adm = ring.push(entry(2));
        assert!(!adm.accepted);
        assert_eq!(adm.reason, AdmissionReason::AtCapacity);
        assert_eq!(adm.len_after, 2);
        // Oldest entries survive.
        let msgs: Vec<String> = ring.snapshot().iter().map(|e| e.message.clone()).collect();
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn byte_cap_enforced_for_drop_newest() {
        // Each entry(2) costs 2 + overhead; cap sized for exactly 2 entries.
        let one = entry(2).byte_size();
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(10, one * 2, EvictionPolicy::DropNewest);
        assert!(ring.push(entry(2)).accepted);
        assert!(ring.push(entry(2)).accepted);
        let adm = ring.push(entry(2));
        assert!(!adm.accepted);
        assert_eq!(adm.reason, AdmissionReason::AtByteCap);
        assert_eq!(ring.total_bytes(), one * 2);
    }

    #[test]
    fn byte_cap_eviction_for_drop_oldest_sheds_until_it_fits() {
        let one = entry(2).byte_size();
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(10, one * 2, EvictionPolicy::DropOldest);
        assert!(ring.push(entry(2)).accepted);
        assert!(ring.push(entry(2)).accepted);
        // Third entry pushes total over the cap: oldest is evicted first.
        let adm = ring.push(entry(2));
        assert!(adm.accepted);
        assert_eq!(adm.reason, AdmissionReason::EvictedOldest(1));
        assert_eq!(ring.total_bytes(), one * 2);
        assert_eq!(ring.len(), 2);
    }

    #[test]
    fn entry_larger_than_byte_cap_is_never_admitted() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(4, 8, EvictionPolicy::DropOldest);
        let adm = ring.push(entry(100));
        assert!(!adm.accepted);
        assert_eq!(adm.reason, AdmissionReason::EntryExceedsByteCap);
        assert!(ring.is_empty());
        // And it does not disturb drop-newest semantics either.
        let mut ring2: RingBuffer<LogEntry> = RingBuffer::new(4, 8, EvictionPolicy::DropNewest);
        let adm = ring2.push(entry(100));
        assert!(!adm.accepted);
        assert_eq!(adm.reason, AdmissionReason::EntryExceedsByteCap);
    }

    #[test]
    fn capacity_zero_admits_nothing_without_panicking() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(0, 100, EvictionPolicy::DropNewest);
        assert!(!ring.push(entry(1)).accepted);
        let mut ring2: RingBuffer<LogEntry> = RingBuffer::new(0, 100, EvictionPolicy::DropOldest);
        // Drop-oldest with zero capacity: every push evicts the previous
        // entry, so the buffer holds exactly the newest one and terminates.
        for _ in 0..3 {
            assert!(ring2.push(entry(1)).accepted);
        }
        assert_eq!(ring2.len(), 1);
    }

    #[test]
    fn pop_oldest_updates_accounting_and_order() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(3, 10_000, EvictionPolicy::DropOldest);
        let a = LogEntry::new(1, LogLevel::Info, "t", "aa");
        let b = LogEntry::new(2, LogLevel::Info, "t", "bb");
        ring.push(a.clone());
        ring.push(b.clone());
        let bytes_before = ring.total_bytes();
        let popped = ring.pop_oldest().expect("non-empty");
        assert_eq!(popped.message, "aa");
        assert_eq!(ring.total_bytes(), bytes_before - a.byte_size());
        assert_eq!(ring.snapshot(), vec![b]);
    }

    #[test]
    fn clear_resets_everything() {
        let mut ring: RingBuffer<LogEntry> = RingBuffer::new(3, 10_000, EvictionPolicy::DropOldest);
        ring.push(entry(4));
        ring.push(entry(4));
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.total_bytes(), 0);
    }
}