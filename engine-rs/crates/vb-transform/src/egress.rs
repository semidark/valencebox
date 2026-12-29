//! Pure egress-policy summary — `spec.ts` `egressSummary`.

use vb_model::domain::EgressPolicy;

/// One-line effective egress-policy rendering (`vb ls` / Electron VM list),
/// mirroring `spec.ts` `egressSummary`:
///
/// ```text
/// allowlist(N) / denylist(M) / OPEN (policy none) / OPEN (allowAll)
/// ```
///
/// `policy` is `None` when no egress config was provided (⇒ `OPEN (policy
/// none)`). Lengths are passed in because the allow/deny host lists are owned
/// elsewhere (for M1 the counts are all this transform needs; the config model
/// crate is a later milestone).
pub fn egress_summary(
    policy: Option<EgressPolicy>,
    allow_all: bool,
    allow_hosts_len: usize,
    deny_hosts_len: usize,
) -> String {
    let policy = match policy {
        Some(p) => p,
        None => return String::from("OPEN (policy none)"),
    };
    if allow_all {
        return String::from("OPEN (allowAll)");
    }
    match policy {
        EgressPolicy::Allowlist => format!("allowlist({allow_hosts_len})"),
        EgressPolicy::Denylist => format!("denylist({deny_hosts_len})"),
        EgressPolicy::None => String::from("OPEN (policy none)"),
    }
}
