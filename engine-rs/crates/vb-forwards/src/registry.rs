//! The forward registry: per-forward state, bounded admission, and the
//! connection lifecycle with explicit half-close/reset semantics.
//!
//! TS oracle: `sandbox/src/core/port-forwards.ts` (`startForwardSockets`/
//! `close`), reproduced here as a pure, deterministic model:
//!
//! - **Registration** mirrors binding one Unix socket per forward: duplicate
//!   socket names are a hard config error (two forwards resolving to the same
//!   socket name would silently shadow each other — the oracle throws), and
//!   [`ForwardPolicy`] bounds how many forwards may coexist.
//! - **Per-forward state**: `Accepted` (bound, listening) → `Attached` (at
//!   least one admitted connection) → back to `Accepted` when the last
//!   connection winds down → `Closed` (torn down, terminal).
//! - **Per-connection state**: `Opening` (client accepted, mux `OPEN
//!   "fwd:<port>"` in flight) → `Attached` (bridged) → `Closed`. An OPEN
//!   failure reports the oracle's `MUX_OPEN_FAILED` condition and resets the
//!   client socket.
//! - **Lifecycle** turns transport events ([`Event`]) into [`BridgeAction`]s an
//!   adapter executes on injected [`crate::DuplexStream`]s: client EOF
//!   half-closes the mux stream (FIN toward the guest), mux EOF half-closes
//!   the client socket, either side resetting destroys the other, and the
//!   connection fully closes once both directions have wound down (or on any
//!   reset). Data after a peer's FIN is a protocol violation and resets both
//!   sides (fail-closed, mirroring the destroy-on-error pairing).
//!
//! No I/O here: the registry only decides *what* the bridge does; the adapter
//! executes it. All mutations are synchronous, so the whole lifecycle is
//! unit-testable without sockets.

use std::collections::HashMap;
use std::fmt;

use crate::config::ForwardConfig;
use crate::name::forward_socket_name;

/// VM condition code reported when a mux stream OPEN fails for a forward
/// (the oracle's `report("MUX_OPEN_FAILED", …)`).
pub const MUX_OPEN_FAILED: &str = "MUX_OPEN_FAILED";

/// The endpoint of a forwarded connection the bridge attaches to. `Client` is
/// the host-side forward socket; `Mux` is the guest-side mux stream
/// (`OPEN "fwd:<guestPort>"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Client,
    Mux,
}

impl Side {
    #[must_use]
    pub const fn other(self) -> Side {
        match self {
            Side::Client => Side::Mux,
            Side::Mux => Side::Client,
        }
    }
}

/// Stable identifier of a registered forward (index into the registry).
pub type ForwardId = u64;

/// Stable identifier of a connection admitted onto a forward.
pub type ConnectionId = u64;

/// An event observed on one endpoint of a forwarded connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// `n > 0` bytes read from this endpoint, to be written to the peer.
    Data(Vec<u8>),
    /// Read returned EOF: this endpoint half-closed **its** write side.
    Eof,
    /// This endpoint aborted (read/write error, peer reset) — destroy the peer.
    Reset,
}

/// What the bridge must do to the *other* endpoint for an event. The adapter
/// executes these on the corresponding injected [`crate::DuplexStream`]s, in
/// order, then feeds the peer's reactions back as new events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeAction {
    /// Write these bytes toward the peer endpoint.
    Write(Side, Vec<u8>),
    /// Half-close: send FIN toward the peer endpoint (its reads reach EOF).
    Shutdown(Side),
    /// Abort the peer endpoint immediately (destroy both directions).
    Reset(Side),
}

/// Lifecycle of a registered forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardState {
    /// Registered (socket bound conceptually) with no attached connections.
    Accepted,
    /// At least one connection is currently attached to this forward.
    Attached,
    /// Torn down (removed); terminal — no further operations are allowed.
    Closed,
}

/// Lifecycle of a single forwarded connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// Client socket accepted; the mux stream `OPEN "fwd:<port>"` is in flight.
    Opening,
    /// Mux stream attached; data flows in both directions.
    Attached,
    /// Fully wound down or reset; terminal — removed from the registry.
    Closed,
}

/// Admission bounds for one registry. Both limits are structural (a worker
/// starts thousands of forwards/connections only by explicit policy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForwardPolicy {
    /// Maximum concurrently registered forwards (bound sockets).
    pub max_forwards: usize,
    /// Maximum concurrently attached connections per forward.
    pub max_connections_per_forward: usize,
}

impl Default for ForwardPolicy {
    fn default() -> Self {
        ForwardPolicy {
            max_forwards: 64,
            max_connections_per_forward: 128,
        }
    }
}

/// Registration failure: not a runtime condition — the oracle throws at
/// `startForwardSockets` time for duplicates and refuses to start for a
/// mangled config; admission bounds are policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// Two forwards resolve to the same socket name.
    DuplicateSocketName { name: String, guest_port: u16 },
    /// `max_forwards` would be exceeded.
    ForwardLimit { limit: usize, occupied: usize },
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegisterError::DuplicateSocketName { name, guest_port } => write!(
                f,
                "port-forwards: duplicate socket name \"{name}\" (guestPort {guest_port}); \
                 names must be unique"
            ),
            RegisterError::ForwardLimit { limit, occupied } => write!(
                f,
                "port-forwards: forward limit reached ({occupied}/{limit})"
            ),
        }
    }
}

impl std::error::Error for RegisterError {}

/// Why a connection could not be admitted onto a forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachError {
    /// The forward id is unknown.
    NoSuchForward,
    /// The forward was removed; forwarding is disabled for it.
    ForwardClosed,
    /// `max_connections_per_forward` is already reached.
    ConnectionLimit { limit: usize, active: usize },
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AttachError::NoSuchForward => f.write_str("port-forwards: no such forward"),
            AttachError::ForwardClosed => f.write_str("port-forwards: forward is closed"),
            AttachError::ConnectionLimit { limit, active } => write!(
                f,
                "port-forwards: connection limit reached on forward ({active}/{limit})"
            ),
        }
    }
}

impl std::error::Error for AttachError {}

/// Why a lifecycle event on a connection was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleError {
    /// The forward id is unknown.
    NoSuchForward,
    /// The forward was torn down.
    ForwardClosed,
    /// The connection id is unknown (already closed and removed).
    NoSuchConnection,
    /// The connection is already closed (fed a duplicate teardown event).
    ConnectionClosed,
    /// The connection is still `Opening` — feed events only after the mux
    /// stream OPEN has been settled via [`ForwardRegistry::open_result`].
    ConnectionOpening,
}

impl fmt::Display for HandleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandleError::NoSuchForward => f.write_str("port-forwards: no such forward"),
            HandleError::ForwardClosed => f.write_str("port-forwards: forward is closed"),
            HandleError::NoSuchConnection => f.write_str("port-forwards: no such connection"),
            HandleError::ConnectionClosed => f.write_str("port-forwards: connection is closed"),
            HandleError::ConnectionOpening => {
                f.write_str("port-forwards: connection is still opening")
            }
        }
    }
}

impl std::error::Error for HandleError {}

/// One registered forward plus its admitted connections.
#[derive(Debug)]
struct Entry {
    fwd: ForwardConfig,
    state: ForwardState,
    conns: HashMap<ConnectionId, Conn>,
    next_conn: ConnectionId,
}

/// Per-connection bridge state machine.
///
/// Direction flags (FIN semantics, mirroring the mux protocol):
/// - `client_eof_seen` / `mux_eof_seen`: we read EOF from that endpoint — its
///   write side is finished;
/// - `client_fin_sent` / `mux_fin_sent`: we have half-closed **our** write
///   side toward that endpoint (a `Shutdown` action was emitted);
/// - `reset`: the connection is destroyed; every result is teardown.
///
/// A connection is fully closed when reset, or when both endpoints have sent
/// EOF **and** both of our FINs have been emitted (each leg wound down).
#[derive(Debug)]
struct Conn {
    state: ConnectionState,
    client_eof_seen: bool,
    mux_eof_seen: bool,
    client_fin_sent: bool,
    mux_fin_sent: bool,
    reset: bool,
}

impl Conn {
    fn opening() -> Conn {
        Conn {
            state: ConnectionState::Opening,
            client_eof_seen: false,
            mux_eof_seen: false,
            client_fin_sent: false,
            mux_fin_sent: false,
            reset: false,
        }
    }

    fn eof_seen(&self, side: Side) -> bool {
        match side {
            Side::Client => self.client_eof_seen,
            Side::Mux => self.mux_eof_seen,
        }
    }

    fn fin_sent(&self, side: Side) -> bool {
        match side {
            Side::Client => self.client_fin_sent,
            Side::Mux => self.mux_fin_sent,
        }
    }

    fn set_eof(&mut self, side: Side) {
        match side {
            Side::Client => self.client_eof_seen = true,
            Side::Mux => self.mux_eof_seen = true,
        }
    }

    fn mark_fin_sent(&mut self, toward: Side) {
        match toward {
            Side::Client => self.client_fin_sent = true,
            Side::Mux => self.mux_fin_sent = true,
        }
    }

    /// Fully closed: reset, or both directions wound down (EOF observed from
    /// both peers — which implies both FINs were already emitted).
    fn closed(&self) -> bool {
        self.reset || (self.client_eof_seen && self.mux_eof_seen)
    }

    /// Apply one event; returns the `BridgeAction`s to execute and whether the
    /// connection is now fully closed (and must be dropped from the registry).
    fn apply(&mut self, side: Side, evt: Event) -> (Vec<BridgeAction>, bool) {
        let mut actions = Vec::new();
        match evt {
            Event::Data(bytes) => {
                if self.eof_seen(side) {
                    // Protocol violation: data after the peer's FIN. Fail-closed:
                    // reset both endpoints (mirrors the oracle's destroy-on-error).
                    self.reset = true;
                    actions.push(BridgeAction::Reset(side.other()));
                    actions.push(BridgeAction::Reset(side));
                } else {
                    actions.push(BridgeAction::Write(side.other(), bytes));
                }
            }
            Event::Eof => {
                if !self.eof_seen(side) {
                    self.set_eof(side);
                    // Peer is done sending; half-close our write side toward it.
                    if !self.reset && !self.fin_sent(side.other()) {
                        self.mark_fin_sent(side.other());
                        actions.push(BridgeAction::Shutdown(side.other()));
                    }
                }
                // A duplicate Eof is idempotent (peer already half-closed).
            }
            Event::Reset => {
                if !self.reset {
                    self.reset = true;
                    actions.push(BridgeAction::Reset(side.other()));
                }
            }
        }
        let closed = self.closed();
        if closed {
            self.state = ConnectionState::Closed;
        }
        (actions, closed)
    }
}

/// The registry of forwards and their connections.
#[derive(Debug)]
pub struct ForwardRegistry {
    policy: ForwardPolicy,
    forwards: HashMap<ForwardId, Entry>,
    next_forward: ForwardId,
}

impl ForwardRegistry {
    /// A registry with the given admission policy.
    #[must_use]
    pub fn new(policy: ForwardPolicy) -> ForwardRegistry {
        ForwardRegistry {
            policy,
            forwards: HashMap::new(),
            next_forward: 0,
        }
    }

    /// The admission policy in effect.
    #[must_use]
    pub const fn policy(&self) -> &ForwardPolicy {
        &self.policy
    }

    /// Register a validated forward; its socket-name is reserved until
    /// removed. Mirrors the oracle's duplicate-name throw and the policy
    /// bound on concurrent forwards.
    pub fn register(&mut self, fwd: ForwardConfig) -> Result<ForwardId, RegisterError> {
        if self.forwards.len() >= self.policy.max_forwards {
            return Err(RegisterError::ForwardLimit {
                limit: self.policy.max_forwards,
                occupied: self.forwards.len(),
            });
        }
        let name = forward_socket_name(&fwd);
        for entry in self.forwards.values() {
            if forward_socket_name(&entry.fwd) == name {
                return Err(RegisterError::DuplicateSocketName {
                    name,
                    guest_port: fwd.guest_port,
                });
            }
        }
        let id = self.next_forward;
        self.next_forward += 1;
        self.forwards.insert(
            id,
            Entry {
                fwd,
                state: ForwardState::Accepted,
                conns: HashMap::new(),
                next_conn: 0,
            },
        );
        Ok(id)
    }

    /// Current lifecycle state of a forward.
    #[must_use]
    pub fn forward_state(&self, id: ForwardId) -> Option<ForwardState> {
        self.forwards.get(&id).map(|entry| entry.state)
    }

    /// User-facing descriptor of a registered forward (socket name + target).
    #[must_use]
    pub fn forward(&self, id: ForwardId) -> Option<&ForwardConfig> {
        self.forwards.get(&id).map(|entry| &entry.fwd)
    }

    /// Number of currently registered forwards.
    #[must_use]
    pub fn forwards_count(&self) -> usize {
        self.forwards.len()
    }

    /// Snapshot of registered forwards: `(id, state, attached connections)`.
    #[must_use]
    pub fn list(&self) -> Vec<(ForwardId, ForwardState, usize)> {
        let mut out: Vec<_> = self
            .forwards
            .iter()
            .map(|(&id, entry)| (id, entry.state, entry.conns.len()))
            .collect();
        out.sort_by_key(|&(id, _, _)| id);
        out
    }

    /// Admit a new connection onto a forward: the client socket was accepted,
    /// and the mux stream `OPEN "fwd:<guestPort>"` is now in flight
    /// ([`ConnectionState::Opening`]). Bounded by the policy's per-forward
    /// connection limit.
    pub fn attach(&mut self, id: ForwardId) -> Result<ConnectionId, AttachError> {
        let entry = self
            .forwards
            .get_mut(&id)
            .ok_or(AttachError::NoSuchForward)?;
        if entry.state == ForwardState::Closed {
            return Err(AttachError::ForwardClosed);
        }
        if entry.conns.len() >= self.policy.max_connections_per_forward {
            return Err(AttachError::ConnectionLimit {
                limit: self.policy.max_connections_per_forward,
                active: entry.conns.len(),
            });
        }
        let conn_id = entry.next_conn;
        entry.next_conn += 1;
        entry.conns.insert(conn_id, Conn::opening());
        entry.state = ForwardState::Attached;
        Ok(conn_id)
    }

    /// Settle the in-flight mux `OPEN` for a connection. On failure the
    /// forward reports `MUX_OPEN_FAILED` and the client socket is reset
    /// (mirrors `catch` → `report` + `sock.destroy()`); on success the
    /// connection becomes [`ConnectionState::Attached`].
    pub fn open_result(
        &mut self,
        id: ForwardId,
        conn_id: ConnectionId,
        ok: bool,
    ) -> Result<Vec<BridgeAction>, HandleError> {
        let entry = self
            .forwards
            .get_mut(&id)
            .ok_or(HandleError::NoSuchForward)?;
        let conn = entry
            .conns
            .get_mut(&conn_id)
            .ok_or(HandleError::NoSuchConnection)?;
        if conn.state == ConnectionState::Closed {
            return Err(HandleError::ConnectionClosed);
        }
        if !ok {
            conn.reset = true;
            conn.state = ConnectionState::Closed;
            entry.conns.remove(&conn_id);
            entry.state = if entry.conns.is_empty() {
                ForwardState::Accepted
            } else {
                ForwardState::Attached
            };
            return Ok(vec![BridgeAction::Reset(Side::Client)]);
        }
        conn.state = ConnectionState::Attached;
        Ok(Vec::new())
    }

    /// Feed one transport event on an attached connection. Returns the
    /// actions to execute on the peer endpoint; when the connection winds
    /// down it is removed and the forward returns to `Accepted` (or stays
    /// `Attached` while other connections remain).
    pub fn event(
        &mut self,
        id: ForwardId,
        conn_id: ConnectionId,
        side: Side,
        evt: Event,
    ) -> Result<Vec<BridgeAction>, HandleError> {
        let entry = self
            .forwards
            .get_mut(&id)
            .ok_or(HandleError::NoSuchForward)?;
        if entry.state == ForwardState::Closed {
            return Err(HandleError::ForwardClosed);
        }
        let conn = entry
            .conns
            .get_mut(&conn_id)
            .ok_or(HandleError::NoSuchConnection)?;
        if conn.state == ConnectionState::Closed {
            return Err(HandleError::ConnectionClosed);
        }
        if conn.state == ConnectionState::Opening {
            return Err(HandleError::ConnectionOpening);
        }
        let (actions, closed) = conn.apply(side, evt);
        if closed {
            entry.conns.remove(&conn_id);
            entry.state = if entry.conns.is_empty() {
                ForwardState::Accepted
            } else {
                ForwardState::Attached
            };
        }
        Ok(actions)
    }

    /// Tear down a forward: all attached connections are reset, the forward
    /// becomes `Closed` and is deregistered (socket name freed). Mirrors the
    /// oracle's `close()`: servers close, live sockets are destroyed (and the
    /// socket files unlinked by the adapter). Returns the reset actions to
    /// execute for each torn-down connection.
    pub fn remove(&mut self, id: ForwardId) -> Result<Vec<BridgeAction>, HandleError> {
        let entry = self.forwards.remove(&id).ok_or(HandleError::NoSuchForward)?;
        // Every live connection is reset; the connection records themselves
        // are dropped with the entry (a real adapter destroys the streams).
        let actions = vec![BridgeAction::Reset(Side::Client); entry.conns.len()];
        Ok(actions)
    }

    /// Number of connections currently attached to a forward.
    #[must_use]
    pub fn connections_count(&self, id: ForwardId) -> Option<usize> {
        self.forwards.get(&id).map(|entry| entry.conns.len())
    }

    /// Lifecycle state of a connection on a forward.
    #[must_use]
    pub fn connection_state(&self, id: ForwardId, conn_id: ConnectionId) -> Option<ConnectionState> {
        self.forwards
            .get(&id)?
            .conns
            .get(&conn_id)
            .map(|conn| conn.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_other() {
        assert_eq!(Side::Client.other(), Side::Mux);
        assert_eq!(Side::Mux.other(), Side::Client);
    }

    #[test]
    fn mux_open_failed_code_is_stable() {
        assert_eq!(MUX_OPEN_FAILED, "MUX_OPEN_FAILED");
    }
}
