//! The caller-injected methods registry (trait object).
//!
//! `worker-main.ts` builds a `Record<string, RpcMethod>` (`vm.get`,
//! `vm.start`, `vm.stop`, …) and hands it to `RpcServer`; here the registry
//! arrives as a `Send + Sync` trait object so the server can be built once
//! and shared across every accepted connection. `vm.hello` is handled by
//! `vb-rpc::RpcServer` itself and must not be registered.

use vb_rpc::json::Value;
use vb_rpc::session::MethodHandler;
use vb_rpc::RpcSession;

/// The method table behind the wire. `names()` declares which methods exist
/// (they become the dispatcher's map keys; anything else gets the frozen
/// `unknown-method` refusal); `call` runs one invocation. An `Err(message)`
/// becomes a `method-error` response with that message, mirroring the TS
/// `catch` in `handleRequest`.
pub trait MethodRegistry: Send + Sync + 'static {
    /// Method names this registry serves.
    fn names(&self) -> Vec<String>;

    /// Invoke `method`. `params` is the raw `params` value (`None` when the
    /// request omitted it); `session` exposes the connection's handshake /
    /// auth state (read-only policy input).
    fn call(
        &self,
        method: &str,
        params: Option<&Value>,
        session: &RpcSession,
    ) -> Result<Value, String>;
}

/// A registry made of `(name, handler)` pairs — the direct mirror of the
/// TS `Record<string, RpcMethod>` literal.
pub struct FnRegistry {
    entries: Vec<(String, MethodHandler)>,
}

impl FnRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self { entries: Vec::new() }
    }

    /// Register one method.
    #[must_use]
    pub fn with(
        mut self,
        name: impl Into<String>,
        handler: MethodHandler,
    ) -> Self {
        self.entries.push((name.into(), handler));
        self
    }
}

impl Default for FnRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MethodRegistry for FnRegistry {
    fn names(&self) -> Vec<String> {
        self.entries.iter().map(|(name, _)| name.clone()).collect()
    }

    fn call(
        &self,
        method: &str,
        params: Option<&Value>,
        session: &RpcSession,
    ) -> Result<Value, String> {
        for (name, handler) in &self.entries {
            if name == method {
                return handler(params, session);
            }
        }
        Err(format!("unknown method '{method}'"))
    }
}
