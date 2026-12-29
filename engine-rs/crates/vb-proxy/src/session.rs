//! Session model: phases, kinds, actions, and the per-session state held by
//! the service. The lifecycle mirrors `egress-proxy.ts` per-connection state:
//! a counted, tracked connection that progresses from `New` through decision
//! stages to `Closed`, with one-sided teardown and joint close semantics.

use crate::dial::DialTarget;
use crate::mitm::LeafHandle;
use crate::stream::DuplexStream;
use vb_egress::decision::DenyReason;

/// Opaque per-session identifier handed out by [`crate::service::EgressProxyService::accept`].
pub type SessionId = u64;

/// How the session reached the machine (`EgressProxy`'s two accept paths).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Explicit proxy client (`injectConnection`): speaks the proxy dialect
    /// (CONNECT / absolute-form HTTP + `Proxy-Authorization`). Denials get
    /// real HTTP responses (407/403/429/503).
    Explicit,
    /// Transparent mux stream (`injectTransparentConnection`, tproxy: target).
    /// No auth, no CONNECT handshake; denials are bare destroys (the
    /// `denyTransparentStream` http-vs-reset nuance is a driver concern).
    Transparent,
}

/// The lifecycle phases of one session.
///
/// Required spine (new → authenticating → authorized → denied/closed) plus the
/// protocol-shaped phases the oracle actually has: peek/dispatch for tproxy,
/// dialing, raw tunnels, magic-IP forwards and MITM TLS interception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    /// Accepted, admission-checked, no request submitted yet.
    New,
    /// An explicit request arrived and authentication is being validated
    /// (transient: the machine evaluates it synchronously inside `submit`).
    Authenticating,
    /// Request approved (or awaiting dial while approved): the next action is
    /// a dial (raw tunnel), a forward (HTTP), or a MITM leaf.
    Authorized,
    /// Transparent: waiting for the first client chunk or the injected peek
    /// deadline (TS 150 ms `peekTimer`).
    Peeking,
    /// Secret-host CONNECT with MITM enabled: waiting for the leaf.
    MitmPreparing,
    /// Leaf handed to the driver; TLS interception active (`handleMitmConnect`
    /// → `mitmServer`). The machine no longer reads payload bytes.
    TlsEstablished,
    /// Raw byte relay between client and upstream active (CONNECT /
    /// transparent tunnels).
    Tunneling,
    /// HTTP forward in flight; the driver performs the exchange, the machine
    /// accounts bytes and teardown.
    Forwarding,
    /// Policy/limit denial written (or stream destroyed). **Terminal**: the
    /// machine ends/destroys the client itself, so the admission slot is
    /// released and the session dropped immediately — the driver's later
    /// close reports are idempotent no-ops (C-05/H-09).
    Denied,
    /// Dial/leaf failure; 502 written (explicit) or destroy issued
    /// (transparent). **Terminal**: same immediate release/drop as `Denied`.
    Failed,
    /// One side gone; the peer destroy has been issued, waiting for the other
    /// side's close to join.
    Closing,
    /// Both sides joined; the admission slot is released and the session is
    /// removed from the service inventory (the map never retains closed
    /// sessions — H-09).
    Closed,
}

/// What a session is doing once a request is approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// Raw TCP tunnel (`handleConnect` / `pipeTransparentTunnel`).
    Tunnel { host: String, port: u16 },
    /// HTTP forward (explicit absolute-form, transparent peeked HTTP, or MITM
    /// decrypted request sharing an established TLS session).
    Forward { host: String, port: u16 },
    /// TLS interception of a secret host.
    Mitm { host: String, port: u16 },
}

impl SessionKind {
    pub fn host(&self) -> &str {
        match self {
            SessionKind::Tunnel { host, .. }
            | SessionKind::Forward { host, .. }
            | SessionKind::Mitm { host, .. } => host,
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            SessionKind::Tunnel { port, .. }
            | SessionKind::Forward { port, .. }
            | SessionKind::Mitm { port, .. } => *port,
        }
    }
}

/// The next thing the driver must do for an accepted/submitted session.
#[derive(Debug)]
pub enum Action {
    /// Dial `target` for the **named session** and answer with
    /// `Service::dial_outcome`. Emitted per session for transparent peek
    /// expirations (from the injected clock's `tick`), so the driver dials
    /// with explicit session attribution — no shared slot can hand one
    /// session's upstream stream to another (H-01).
    Dial { id: SessionId, target: DialTarget },
    /// Perform an HTTP forward to the given target route over the driver's own
    /// streams (the twice-rewritten headers are returned for MITM requests).
    Forward {
        spec: ForwardSpec,
        target: DialTarget,
    },
    /// The machine already wrote `200 Connection Established` (explicit): wrap
    /// the session's client in TLS with this leaf and replay `head`
    /// (`handleMitmConnect` handoff — the TLS driver unshifts the already-read
    /// bytes onto the wrapped socket).
    MitmConnect {
        host: String,
        port: u16,
        leaf: LeafHandle,
        /// Client bytes already consumed by the machine (CONNECT head or
        /// peeked TLS ClientHello) that the TLS driver must replay.
        head: Vec<u8>,
    },
    /// Nothing further for the driver right now.
    None,
}

/// A forward request the driver must execute (mirrors `forwardRequest` /
/// `forwardRequestWithSecrets` / `handleMitmRequest` inputs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardSpec {
    pub host: String,
    pub port: u16,
    /// Driver-assigned label (e.g. the absolute URL or origin-form path).
    pub label: String,
}

/// Why a stream was closed (delivered by the driver's close/error handling).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseCause {
    /// Clean end (FIN / `end`).
    End,
    /// Error (`destroy(err)`).
    Error,
    /// Hard destroy initiated by us (`destroy()`).
    Destroy,
}

/// Read-only view of a session for diagnostics and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionView {
    pub id: SessionId,
    pub transport: Transport,
    pub phase: SessionPhase,
    pub kind: Option<SessionKind>,
    pub deny_reason: Option<DenyReason>,
    /// The dial route chosen for the approved request (direct vs. chained).
    pub dial_target: Option<DialTarget>,
    pub client_peer: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub pending_head_len: usize,
}

pub(crate) struct Session {
    pub id: SessionId,
    pub transport: Transport,
    pub peer: String,
    pub client: Box<dyn DuplexStream>,
    pub phase: SessionPhase,
    pub kind: Option<SessionKind>,
    /// Requested target `(host, port)`: set once a request is submitted
    /// (transparent targets are known at submission; explicit ones at
    /// `submit_request`). Used for accounting before `kind` is resolved.
    pub target: Option<(String, u16)>,
    pub deny_reason: Option<DenyReason>,
    pub dial_target: Option<DialTarget>,
    /// Upstream stream once a dial completed (raw tunnels).
    pub upstream: Option<Box<dyn DuplexStream>>,
    /// Client bytes that arrived while a dial was pending (TS `head`).
    pub pending_head: Vec<u8>,
    /// Absolute ms deadline for the transparent peek window.
    pub peek_deadline: Option<u64>,
    pub client_gone: bool,
    pub upstream_gone: bool,
    pub released: bool,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

impl Session {
    pub fn new(id: SessionId, transport: Transport, peer: String, client: Box<dyn DuplexStream>) -> Self {
        Session {
            id,
            transport,
            peer,
            client,
            phase: SessionPhase::New,
            kind: None,
            target: None,
            deny_reason: None,
            dial_target: None,
            upstream: None,
            pending_head: Vec::new(),
            peek_deadline: None,
            client_gone: false,
            upstream_gone: true, // nothing attached yet
            released: false,
            bytes_in: 0,
            bytes_out: 0,
        }
    }

    pub fn view(&self) -> SessionView {
        SessionView {
            id: self.id,
            transport: self.transport,
            phase: self.phase,
            kind: self.kind.clone(),
            deny_reason: self.deny_reason.clone(),
            dial_target: self.dial_target.clone(),
            client_peer: self.peer.clone(),
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            pending_head_len: self.pending_head.len(),
        }
    }
}
