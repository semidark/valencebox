//! The `--egress` flag grammar and the one-line egress policy summary.
//!
//! Oracles: `vb.ts` `parseEgressFlag` + re-exported `egressSummary` (from
//! `core/spec.ts`) — both are pure and both are directly asserted by
//! `sandbox/test/cli.test.ts`:
//!
//! ```text
//! egressSummary({ policy: "allowlist", allowHosts: ["a"] }) === "allowlist(1)"
//! egressSummary({ policy: "denylist", denyHosts: ["a","b"] }) === "denylist(2)"
//! egressSummary({ policy: "none" }) === "OPEN (policy none)"
//! egressSummary({ allowAll: true })  === "OPEN (allowAll)"
//! parseEgressFlag("none") → policy none
//! parseEgressFlag rejects bad grammar
//! ```

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::exit::CliError;
use vb_model::domain::EgressPolicy;

/// The egress-policy slice of the host config (`config.ts` `EgressConfig`),
/// reduced to the fields the CLI renders / validates. The grammar handled
/// here is the `--egress` flag's: `none` or `allowlist:h1,h2[,...]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressConfig {
    pub policy: EgressPolicy,
    /// `allowHosts` (allowlist mode).
    pub allow_hosts: Vec<String>,
    /// `denyHosts` (denylist mode — not expressible via `--egress`).
    pub deny_hosts: Vec<String>,
    /// `allowAll` bypass (opens the summary to `OPEN (allowAll)`).
    pub allow_all: bool,
}

impl EgressConfig {
    /// `egressSummary` (`spec.ts`): the one-line policy rendering printed by
    /// `vb ls` / the Electron view.
    pub fn summary(&self) -> String {
        if self.allow_all {
            return "OPEN (allowAll)".to_string();
        }
        match self.policy {
            EgressPolicy::Allowlist => format!("allowlist({})", self.allow_hosts.len()),
            EgressPolicy::Denylist => format!("denylist({})", self.deny_hosts.len()),
            EgressPolicy::None => "OPEN (policy none)".to_string(),
        }
    }
}

/// The `--egress` flag grammar (`vb.ts` `parseEgressFlag`):
/// `none` | `allowlist:h1,h2[,...]`. Errors use the exact pinned messages.
pub fn parse_egress_flag(v: &str) -> Result<EgressConfig, CliError> {
    if v == "none" {
        return Ok(EgressConfig {
            policy: EgressPolicy::None,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
            allow_all: false,
        });
    }
    if let Some(hosts_csv) = v.strip_prefix("allowlist:") {
        let hosts: Vec<String> = hosts_csv
            .split(',')
            .map(|h| h.trim())
            .filter(|h| !h.is_empty())
            .map(ToString::to_string)
            .collect();
        if hosts.is_empty() {
            return Err(CliError::generic("--egress 'allowlist:' needs at least one host"));
        }
        return Ok(EgressConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: hosts,
            deny_hosts: Vec::new(),
            allow_all: false,
        });
    }
    Err(CliError::generic(format!(
        "--egress must be 'none' or 'allowlist:h1,h2[,...]', got '{v}'"
    )))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec;
    use crate::exit::ExitCode;

    #[test]
    fn summary_matches_oracle() {
        let allowlist = EgressConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: vec!["a".to_string()],
            deny_hosts: Vec::new(),
            allow_all: false,
        };
        assert_eq!(allowlist.summary(), "allowlist(1)");
        let denylist = EgressConfig {
            policy: EgressPolicy::Denylist,
            allow_hosts: Vec::new(),
            deny_hosts: vec!["a".to_string(), "b".to_string()],
            allow_all: false,
        };
        assert_eq!(denylist.summary(), "denylist(2)");
        let none = EgressConfig {
            policy: EgressPolicy::None,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
            allow_all: false,
        };
        assert_eq!(none.summary(), "OPEN (policy none)");
        let all = EgressConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: vec!["a".to_string()],
            deny_hosts: Vec::new(),
            allow_all: true,
        };
        assert_eq!(all.summary(), "OPEN (allowAll)");
    }

    #[test]
    fn parse_none() {
        let e = parse_egress_flag("none").unwrap();
        assert_eq!(e.policy, EgressPolicy::None);
    }

    #[test]
    fn parse_allowlist_with_hosts() {
        let e = parse_egress_flag("allowlist:a.com,b.com").unwrap();
        assert_eq!(e.policy, EgressPolicy::Allowlist);
        assert_eq!(e.allow_hosts, vec!["a.com".to_string(), "b.com".to_string()]);
        assert_eq!(e.summary(), "allowlist(2)");
    }

    #[test]
    fn allowlist_trims_and_drops_empty() {
        let e = parse_egress_flag("allowlist: a.com , ").unwrap();
        assert_eq!(e.allow_hosts, vec!["a.com".to_string()]);
    }

    #[test]
    fn bad_grammar_matches_oracle_messages() {
        let err = parse_egress_flag("bogus").unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(err.message, "--egress must be 'none' or 'allowlist:h1,h2[,...]', got 'bogus'");
        let err2 = parse_egress_flag("allowlist:").unwrap_err();
        assert_eq!(err2.message, "--egress 'allowlist:' needs at least one host");
        let err3 = parse_egress_flag("denylist:x").unwrap_err();
        assert_eq!(err3.code, ExitCode::Generic);
        assert!(err3.message.contains("--egress must be 'none'"));
    }
}
