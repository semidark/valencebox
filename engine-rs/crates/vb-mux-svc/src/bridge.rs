//! The bridge surface: routing configuration, target classification and the
//! `serve` entry point.
//!
//! Routing mirrors the TS oracle `wireMux()` in
//! `sandbox/src/core/vm-instance.ts`: every guest-initiated OPEN is
//! classified by its target string (exact names from
//! `sandbox/guest/guest-mux/src/main.rs` and `sandbox/docs/mux-protocol.md`):
//!
//! | Target | Route |
//! | --- | --- |
//! | `proxy` | explicit-proxy byte pump into the `vb-egress-io` listener |
//! | `tproxy:<host>:<port>` | `ProxyServer::inject_transparent` (loopback-pair seam) |
//! | `share` | byte pump into the `vb-share-http` loopback listener |
//! | `shutdown` | typed shutdown notification, accept + graceful drop |
//! | `fwd:<guestPort>` | registered per-forward handler (vb-workerd wires vb-forwards later) |
//! | anything else | refused with `unknown target '<target>'` |

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Notify};
use vb_egress_io::ProxyServer;
use vb_mux::MuxChannel;

use crate::error::Error;
use crate::muxstream::MuxStream;
use crate::pump::{self, Cmd};

/// Notification that the guest was asked to power off (the `shutdown` mux
/// control stream; on `microvm` this is the only graceful stop path).
pub type ShutdownNotifier = Arc<dyn Fn() + Send + Sync + 'static>;

/// Notification that the channel observed the guest HELLO (the tunnel is
/// ready to open streams). Fires once per HELLO, including reconnects.
pub type ReadyNotifier = Arc<dyn Fn() + Send + Sync + 'static>;

/// A per-forward handler: owns the accepted [`MuxStream`] until it returns
/// (returning without `shutdown()` resets the stream). Boxed future so the
/// registry stays object-safe without a `futures` dependency.
pub type FwdHandler =
    Arc<dyn Fn(MuxStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync + 'static>;

/// Immutable routing table shared by the open handler and the pump.
pub(crate) struct Core {
    pub(crate) proxy: Option<Arc<ProxyServer>>,
    pub(crate) share_addr: Option<SocketAddr>,
    pub(crate) on_shutdown: Option<ShutdownNotifier>,
    pub(crate) on_ready: Option<ReadyNotifier>,
    pub(crate) fwds: HashMap<u16, FwdHandler>,
    /// Command queue of the currently serving pump (`serve` registers it on
    /// entry and clears it on exit); host-initiated opens flow through it.
    /// `Some` while a session is live, `None` between sessions.
    pub(crate) pump_tx: Mutex<Option<mpsc::UnboundedSender<Cmd>>>,
}

/// Classification of one accepted target (the open handler and the pump
/// share this so accept and route can never disagree).
pub(crate) enum Route {
    Proxy,
    Transparent,
    Share,
    Shutdown,
    Fwd(FwdHandler),
}

/// Fail-closed target classification: `Err(reason)` becomes the OPEN_FAIL
/// payload. `tproxy:` parsing mirrors the guest's `tproxy:<host>:<port>`
/// format (`resolve_tproxy_target` in `guest-mux/src/main.rs`);
/// `ProxyServer::inject_transparent` re-parses authoritatively.
pub(crate) fn classify(core: &Core, target: &str) -> Result<Route, String> {
    if target == "proxy" {
        return match &core.proxy {
            Some(_) => Ok(Route::Proxy),
            None => Err("no egress proxy configured".to_string()),
        };
    }
    if target == "share" {
        return match &core.share_addr {
            Some(_) => Ok(Route::Share),
            None => Err("no share configured".to_string()),
        };
    }
    if target == "shutdown" {
        return Ok(Route::Shutdown);
    }
    if let Some(rest) = target.strip_prefix("tproxy:") {
        if core.proxy.is_none() {
            return Err("no egress proxy configured".to_string());
        }
        let ok = rest
            .rsplit_once(':')
            .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
        return match ok {
            true => Ok(Route::Transparent),
            false => Err(format!("malformed tproxy target '{target}'")),
        };
    }
    if let Some(rest) = target.strip_prefix("fwd:") {
        let Ok(port) = rest.parse::<u16>() else {
            return Err(format!("bad port in '{target}'"));
        };
        return match core.fwds.get(&port) {
            Some(handler) => Ok(Route::Fwd(Arc::clone(handler))),
            None => Err(format!("unknown target '{target}'")),
        };
    }
    Err(format!("unknown target '{target}'"))
}

/// Fluent builder for [`MuxBridge`].
#[derive(Default)]
pub struct MuxBridgeBuilder {
    proxy: Option<Arc<ProxyServer>>,
    share_addr: Option<SocketAddr>,
    on_shutdown: Option<ShutdownNotifier>,
    on_ready: Option<ReadyNotifier>,
    fwds: HashMap<u16, FwdHandler>,
}

impl MuxBridgeBuilder {
    /// Route `proxy` and `tproxy:*` streams into this running proxy.
    #[must_use]
    pub fn proxy(mut self, proxy: Arc<ProxyServer>) -> Self {
        self.proxy = Some(proxy);
        self
    }

    /// Route `share` streams to the share server's loopback address
    /// (`ShareHttpServer::local_addr()`).
    #[must_use]
    pub fn share_addr(mut self, addr: SocketAddr) -> Self {
        self.share_addr = Some(addr);
        self
    }

    /// Called when the guest opens the `shutdown` control stream (the guest
    /// powers off; the stream itself carries no data).
    #[must_use]
    pub fn on_shutdown(mut self, notify: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_shutdown = Some(Arc::new(notify));
        self
    }

    /// Called when the channel observes the guest HELLO (tunnel ready).
    /// Fires once per HELLO, including after a guest restart (repeated
    /// HELLO), so consumers must treat it as an idempotent "ready" signal.
    #[must_use]
    pub fn on_ready(mut self, notify: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_ready = Some(Arc::new(notify));
        self
    }

    /// Register the handler for `fwd:<port>` streams (vb-workerd wires
    /// vb-forwards through this seam; this crate stays independent of it).
    #[must_use]
    pub fn fwd(
        mut self,
        port: u16,
        handler: impl Fn(MuxStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync + 'static,
    ) -> Self {
        self.fwds.insert(port, Arc::new(handler));
        self
    }

    #[must_use]
    pub fn build(self) -> MuxBridge {
        MuxBridge {
            core: Arc::new(Core {
                proxy: self.proxy,
                share_addr: self.share_addr,
                on_shutdown: self.on_shutdown,
                on_ready: self.on_ready,
                fwds: self.fwds,
                pump_tx: Mutex::new(None),
            }),
        }
    }
}

/// Routes guest-initiated mux streams to the host services.
///
/// Cheap to clone-share: all routing state lives behind one `Arc`.
#[derive(Clone)]
pub struct MuxBridge {
    core: Arc<Core>,
}

impl MuxBridge {
    #[must_use]
    pub fn builder() -> MuxBridgeBuilder {
        MuxBridgeBuilder::default()
    }

    /// Drive a connected host-role channel until the transport closes, the
    /// peer dies (liveness) or the framing breaks.
    ///
    /// The pump future is `!Send` (the `vb-mux` open handler is a plain
    /// `FnMut` box), so callers `await` this directly — on a current-thread
    /// runtime or inside a `LocalSet` (vb-workerd's worker runtime).
    /// Per-stream handler tasks it spawns are `Send`.
    ///
    /// While this future runs, [`MuxBridge::open`] can open host→guest
    /// streams (`shutdown`, `fwd:<port>`); between sessions it reports
    /// [`Error::NotConnected`]. One live pump per bridge at a time: a second
    /// concurrent `serve` replaces the first one's command registration.
    pub async fn serve(
        &self,
        mut channel: MuxChannel,
        io: impl AsyncRead + AsyncWrite + Unpin,
    ) -> Result<(), Error> {
        if !channel.registry().is_host() {
            return Err(Error::NotHostRole);
        }
        let core = Arc::clone(&self.core);
        channel.set_open_handler(move |target| classify(&core, target).err());
        let wake = Arc::new(Notify::new());
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        *self.core.pump_tx.lock().expect("pump cmd lock") = Some(cmd_tx);
        let result = pump::run(&mut channel, io, &self.core, &wake, &mut cmd_rx).await;
        let mut guard = self.core.pump_tx.lock().expect("pump cmd lock");
        if guard.is_some() {
            *guard = None;
        }
        drop(guard);
        result
    }

    /// Open a host→guest stream (the oracle's `mux.openStream`: `shutdown`
    /// for graceful poweroff, `fwd:<port>` for port forwards). The returned
    /// stream is confirmed (OPEN_OK seen); callers apply their own deadline
    /// (the oracle uses 3 s for `shutdown`, 30 s for forwards).
    ///
    /// # Errors
    ///
    /// [`Error::NotConnected`] with no live pump, [`Error::NotReady`] before
    /// the guest HELLO, [`Error::Refused`] on OPEN_FAIL, [`Error::Closed`] if
    /// the channel dies mid-confirmation.
    pub async fn open(&self, target: &str) -> Result<MuxStream, Error> {
        let tx = self
            .core
            .pump_tx
            .lock()
            .expect("pump cmd lock")
            .clone()
            .ok_or(Error::NotConnected)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Cmd::Open {
            target: target.to_owned(),
            reply: reply_tx,
        })
        .map_err(|_| Error::NotConnected)?;
        reply_rx.await.map_err(|_| Error::Closed)?
    }
}
