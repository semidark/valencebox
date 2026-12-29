//! The MITM leaf provider boundary — the *architecture* of TLS interception
//! without any TLS. `egress-proxy.ts` `ensureMitmCa` / `ensureLeafCertificate`
//! are I/O + crypto; the machine only needs an opaque leaf handle per
//! host:port, delivered by the injected actor before the `200 Connection
//! Established` is written to a secret-host CONNECT.

/// Opaque handle to a ready leaf cert/key pair. The driver resolves this to
/// the actual certificate material (`ensureLeafCertificate`'s files or bytes);
/// the machine only passes it through to the [`crate::session::Action::MitmConnect`]
/// handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafHandle {
    /// Normalized target host the leaf covers.
    pub host: String,
    pub port: u16,
}

/// Result of the leaf provider's issuance attempt.
pub enum LeafStatus {
    /// Issued synchronously; hand the [`LeafHandle`] to the TLS driver.
    Ready(LeafHandle),
    /// Acquisition in flight: the driver will deliver the outcome via
    /// `Service::leaf_outcome`.
    Pending,
    /// Failure with a message for the 502 body (`cert generation failed`).
    Failed(String),
}

/// The injected MITM CA / leaf actor (`ensureLeafCertificate`, trait-shaped).
/// Issuing leaves is async + I/O in the oracle; a real driver returns
/// [`LeafStatus::Pending`] and later reports via `Service::leaf_outcome`.
pub trait MitmLeafProvider {
    fn leaf(&mut self, host: &str, port: u16) -> LeafStatus;
}
