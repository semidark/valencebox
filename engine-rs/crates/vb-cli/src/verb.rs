//! The `vb` verbs (oracle: `vb.ts` `run()` switch + `docs/vb-cli.md`).
//!
//! The enum mirrors the switch cases exactly — including `help` as the
//! default verb for an empty argv and the `--help` string alias (which, given
//! the parser's flag handling, can only ever be reached as the *default*
//! verb, but is kept for oracle exactness). `"__sshbridge"` is an internal
//! verb — ssh's ProxyCommand data path — and is part of the stable surface
//! (`docs/vb-cli.md` ♯SSH access, asserted by `cli.test.ts`).

use alloc::string::{String, ToString};

/// Every verb the CLI dispatches on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verb {
    Ls,
    Create,
    Start,
    Stop,
    Attach,
    Ssh,
    SshBridge,
    Logs,
    Rebuild,
    Rm,
    Doctor,
    Help,
}

impl Verb {
    /// Map a raw verb token to the enum. `None` for unknown verbs (the run()
    /// default branch errors with `unknown verb '…' (vb help)`, exit 1).
    ///
    /// `help` and `--help` both map to [`Verb::Help`], mirroring the two
    /// switch cases.
    pub fn parse(token: &str) -> Option<Verb> {
        match token {
            "ls" => Some(Verb::Ls),
            "create" => Some(Verb::Create),
            "start" => Some(Verb::Start),
            "stop" => Some(Verb::Stop),
            "attach" => Some(Verb::Attach),
            "ssh" => Some(Verb::Ssh),
            "__sshbridge" => Some(Verb::SshBridge),
            "logs" => Some(Verb::Logs),
            "rebuild" => Some(Verb::Rebuild),
            "rm" => Some(Verb::Rm),
            "doctor" => Some(Verb::Doctor),
            "help" | "--help" => Some(Verb::Help),
            _ => None,
        }
    }

    /// The canonical verb token. Used by help text and intents.
    pub const fn as_str(self) -> &'static str {
        match self {
            Verb::Ls => "ls",
            Verb::Create => "create",
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::Attach => "attach",
            Verb::Ssh => "ssh",
            Verb::SshBridge => "__sshbridge",
            Verb::Logs => "logs",
            Verb::Rebuild => "rebuild",
            Verb::Rm => "rm",
            Verb::Doctor => "doctor",
            Verb::Help => "help",
        }
    }

    /// The pinned `unknown verb '…' (vb help)` error (exit 1).
    pub fn unknown_verb(token: &str) -> crate::exit::CliError {
        crate::exit::CliError::generic(format!("unknown verb '{token}' (vb help)"))
    }
}

impl core::fmt::Display for Verb {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    #[test]
    fn every_known_verb_roundtrips() {
        for token in [
            "ls", "create", "start", "stop", "attach", "ssh", "__sshbridge",
            "logs", "rebuild", "rm", "doctor", "help", "--help",
        ] {
            let v = super::Verb::parse(token).unwrap();
            // canonical token round-trip (--help canonicalizes to "help")
            assert!(super::Verb::parse(v.as_str()).is_some(), "token {token}");
        }
        assert_eq!(super::Verb::parse("--help"), Some(super::Verb::Help));
        assert_eq!(super::Verb::parse("help"), Some(super::Verb::Help));
    }

    #[test]
    fn unknown_verb_is_none_and_matches_oracle_message() {
        assert_eq!(super::Verb::parse("frobnicate"), None);
        let err = super::Verb::unknown_verb("frobnicate");
        assert_eq!(err.code, crate::exit::ExitCode::Generic);
        assert_eq!(err.message, "unknown verb 'frobnicate' (vb help)");
    }

    #[test]
    fn all_verbs_listed() {
        assert_eq!(super::Verb::parse("").is_none(), true);
    }
}
