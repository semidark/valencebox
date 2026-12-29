//! The byte-stream actor boundary: the only way the state machine touches
//! bytes. A real driver implements this for `TcpStream`/mux streams; tests use
//! a scripted fake. Mirrors the `Duplex`-shape sockets of `egress-proxy.ts`
//! (`net.Socket`/`tls.TLSSocket`), reduced to what the machine needs.

/// A bidirectional byte stream owned by the machine (client socket, or the
/// upstream stream gained from a successful dial).
///
/// Implementations are responsible for actually moving bytes; the machine
/// treats every call as synchronous bookkeeping and never blocks. Writes are
/// fire-and-forget at this layer: a real driver queues them onto its socket,
/// the state machine never inspects their result.
pub trait DuplexStream {
    /// Emit bytes into the stream (relay payload or an HTTP response the
    /// machine writes — 407/403/429/503/200/502).
    fn write(&mut self, bytes: &[u8]);

    /// Graceful close: flush pending writes, then end the stream (TS
    /// `socket.end()` — used for HTTP denials so the client can read the
    /// body).
    fn end(&mut self);

    /// Hard close: discard buffered state and abort (TS `socket.destroy()`).
    fn destroy(&mut self);
}
