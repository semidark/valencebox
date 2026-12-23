//! Server configuration: the knobs the TS `EgressRuntimeConfig` gives the
//! `EgressProxy` constructor, reduced to what this transport layer needs. The
//! policy itself (`EgressPolicyConfig`) and the parsed upstream proxy stay in
//! their pure `vb-egress` shapes; the worker/config layer resolves them
//! (fail-closed) and hands them over ready-made.

use std::time::Duration;

use vb_egress::policy::EgressPolicyConfig;
use vb_egress::upstream::UpstreamProxy;

/// One knob bag per running proxy (`EgressProxy` constructor inputs).
#[derive(Clone, Debug)]
pub struct ProxyConfig {
    /// TCP port on `127.0.0.1` (0 = OS-assigned; the mux relay in production
    /// uses the fixed guest-side loopback port 3128, decided by the worker).
    pub listen_port: u16,
    /// Host/port/auth policy handed to the service machine.
    pub policy: EgressPolicyConfig,
    /// Host-side upstream proxy chaining (`egress.upstreamProxy`), if any.
    pub upstream: Option<UpstreamProxy>,
    /// `egress.upstreamNoProxy` entries; the always-loopback set is appended
    /// by the machine itself (`parse_upstream_no_proxy_with_loopback`).
    pub no_proxy_entries: Vec<String>,
    /// `maxConnections`; over-limit explicit clients get 503, transparent
    /// ones a bare destroy (machine-owned behavior).
    pub max_connections: usize,
    /// `rateLimitPerMin` per client IP; 0 disables.
    pub rate_limit_per_min: u32,
    /// Upstream dial timeout (TS `socket.setTimeout(10000)`).
    pub dial_timeout: Duration,
    /// Relay chunk size (TS `COPY_CHUNK_SIZE`).
    pub copy_chunk: usize,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        ProxyConfig {
            listen_port: 0,
            policy: EgressPolicyConfig::new(vb_model::domain::EgressPolicy::None),
            upstream: None,
            no_proxy_entries: Vec::new(),
            max_connections: 128,
            rate_limit_per_min: 0,
            dial_timeout: Duration::from_secs(10),
            copy_chunk: 64 * 1024,
        }
    }
}
