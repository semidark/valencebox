// Bounded attach-session registry for one VM's serial console.
//
// Oracle: `worker-main.ts` ATTACH_TARGET handling — v1 is single-attach
// (`attachActive`; a second concurrent attach is refused with "already
// attached (single-attach v1; detach the other client first)") and detach
// happens on stream close. `mux-rpc.ts` gates the `attach` OPEN target behind
// the handshake; that gating is RPC-transport behavior and stays outside this
// model.
//
// This registry models the admission side: a bounded number of concurrent
// named sessions per serial console (RS-05 — every map needs an admission
// policy), duplicate-name refusal, and stable, never-reused session ids.
// Names are operator/adapter-supplied labels (e.g. a client op id); they are
// validated once here (RS-01) and never interpreted.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use core::fmt;

/// Opaque attach-session identifier. Monotonic per registry and never
/// recycled: after a detach, a stale id can never alias a new session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AttachId(u64);

impl AttachId {
    /// The raw counter value (stable within a registry; for logs/tests).
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for AttachId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "attach-{}", self.0)
    }
}

/// A live attach session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachSessionInfo {
    pub id: AttachId,
    pub name: String,
}

/// Admission configuration for one serial console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachConfig {
    /// Maximum concurrent sessions (admission bound; v1 oracle: 1).
    pub max_sessions: usize,
    /// Maximum session name length, in bytes.
    pub max_name_len: usize,
}

impl Default for AttachConfig {
    fn default() -> Self {
        Self {
            max_sessions: crate::config::DEFAULT_MAX_ATTACH_SESSIONS,
            max_name_len: crate::config::DEFAULT_MAX_ATTACH_NAME_LEN,
        }
    }
}

/// Why an attach attempt was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachError {
    /// No free session slot: `limit` = configured cap, `active` = current
    /// sessions. The v1 single-attach oracle maps to `limit == 1`.
    CapacityExceeded { limit: usize, active: usize },
    /// A live session already holds this name (names are unique among
    /// active sessions even when capacity allows more).
    DuplicateName(String),
    /// The name failed validation (empty, over the length cap, or contains
    /// control characters — names end up in logs/labels).
    InvalidName(String),
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityExceeded { limit, active } => {
                write!(f, "attach capacity exceeded: {active}/{limit} sessions active")
            }
            Self::DuplicateName(name) => write!(f, "attach name '{name}' already in use"),
            Self::InvalidName(reason) => write!(f, "invalid attach name: {reason}"),
        }
    }
}

/// Bounded registry of named attach sessions for one serial console.
#[derive(Clone, Debug)]
pub struct AttachRegistry {
    config: AttachConfig,
    sessions: Vec<AttachSessionInfo>,
    next_id: u64,
}

impl AttachRegistry {
    /// Create an empty registry with the given admission config.
    pub fn new(config: AttachConfig) -> Self {
        Self {
            config,
            sessions: Vec::new(),
            next_id: 1,
        }
    }

    /// The admission config in effect.
    pub fn config(&self) -> &AttachConfig {
        &self.config
    }

    /// Try to admit a new named session.
    ///
    /// Check order (pinned by tests): name validity → capacity → duplicate
    /// name. Capacity is the hard RS-05 boundary and is reported even when
    /// the name would also be a duplicate.
    pub fn try_attach(&mut self, name: &str) -> Result<AttachId, AttachError> {
        if name.is_empty() {
            return Err(AttachError::InvalidName("must not be empty".to_string()));
        }
        if name.len() > self.config.max_name_len {
            return Err(AttachError::InvalidName(format!(
                "exceeds {max} bytes (got {got})",
                max = self.config.max_name_len,
                got = name.len()
            )));
        }
        if name.chars().any(|c| c.is_control()) {
            return Err(AttachError::InvalidName(
                "must not contain control characters".to_string(),
            ));
        }
        if self.sessions.len() >= self.config.max_sessions {
            return Err(AttachError::CapacityExceeded {
                limit: self.config.max_sessions,
                active: self.sessions.len(),
            });
        }
        if self.sessions.iter().any(|s| s.name == name) {
            return Err(AttachError::DuplicateName(name.to_string()));
        }
        let id = AttachId(self.next_id);
        self.next_id += 1;
        self.sessions.push(AttachSessionInfo {
            id,
            name: name.to_string(),
        });
        Ok(id)
    }

    /// Detach a session; `None` when the id is unknown (already detached or
    /// never admitted). Detaching is idempotent from the caller's view: a
    /// missing session is not an error.
    pub fn detach(&mut self, id: AttachId) -> Option<AttachSessionInfo> {
        if let Some(pos) = self.sessions.iter().position(|s| s.id == id) {
            Some(self.sessions.remove(pos))
        } else {
            None
        }
    }

    /// Live sessions in admission order.
    pub fn sessions(&self) -> &[AttachSessionInfo] {
        &self.sessions
    }

    /// Number of live sessions.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// True when no session is attached.
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// True when `id` is a live session.
    pub fn contains(&self, id: AttachId) -> bool {
        self.sessions.iter().any(|s| s.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(max: usize) -> AttachRegistry {
        AttachRegistry::new(AttachConfig {
            max_sessions: max,
            max_name_len: 64,
        })
    }

    #[test]
    fn first_attach_is_admitted() {
        let mut r = reg(1);
        let id = r.try_attach("ui").expect("first attach admitted");
        assert!(r.contains(id));
        assert_eq!(r.len(), 1);
        assert_eq!(r.sessions()[0].name, "ui");
    }

    #[test]
    fn single_attach_v1_refuses_a_second() {
        // The worker-main.ts v1 oracle: capacity 1, second attach refused.
        let mut r = reg(1);
        let first = r.try_attach("a").expect("first admitted");
        let err = r.try_attach("b").expect_err("second refused");
        assert_eq!(
            err,
            AttachError::CapacityExceeded { limit: 1, active: 1 }
        );
        assert!(r.contains(first));
    }

    #[test]
    fn capacity_two_admits_distinct_names() {
        let mut r = reg(2);
        let a = r.try_attach("a").expect("a");
        let b = r.try_attach("b").expect("b");
        assert_ne!(a, b);
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn duplicate_name_is_refused_even_with_capacity() {
        let mut r = reg(3);
        r.try_attach("console").expect("first");
        let err = r.try_attach("console").expect_err("duplicate refused");
        assert_eq!(err, AttachError::DuplicateName("console".to_string()));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn capacity_is_reported_before_duplicate() {
        // Pinned check order: a duplicate name at full capacity reports
        // capacity (the hard RS-05 boundary), not the name conflict.
        let mut r = reg(1);
        r.try_attach("x").expect("first");
        let err = r.try_attach("x").expect_err("refused");
        assert!(matches!(err, AttachError::CapacityExceeded { .. }));
    }

    #[test]
    fn detach_frees_the_slot_and_is_idempotent() {
        let mut r = reg(1);
        let id = r.try_attach("a").expect("first");
        let info = r.detach(id).expect("detaches");
        assert_eq!(info.id, id);
        assert!(r.is_empty());
        assert!(r.detach(id).is_none()); // already detached
        // The freed slot admits a new session with a fresh, unreused id.
        let id2 = r.try_attach("a").expect("slot freed");
        assert_ne!(id, id2);
    }

    #[test]
    fn invalid_names_are_refused() {
        let mut r = reg(2);
        assert!(matches!(
            r.try_attach(""),
            Err(AttachError::InvalidName(_))
        ));
        let long = "n".repeat(65);
        assert!(matches!(
            r.try_attach(&long),
            Err(AttachError::InvalidName(_))
        ));
        assert!(matches!(
            r.try_attach("ui\nconsole"),
            Err(AttachError::InvalidName(_))
        ));
        assert!(matches!(
            r.try_attach("ui\u{7f}"),
            Err(AttachError::InvalidName(_))
        ));
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn names_at_the_length_cap_are_accepted() {
        let mut r = AttachRegistry::new(AttachConfig {
            max_sessions: 1,
            max_name_len: 4,
        });
        assert!(r.try_attach("abcd").is_ok());
        assert!(r.try_attach("abcde").is_err());
    }
}