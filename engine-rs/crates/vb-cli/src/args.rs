//! The hand-rolled argv parser — a faithful port of the `Args` class in
//! `sandbox/src/cli/vb.ts` (lines 61-132).
//!
//! Semantics mirrored exactly:
//!   - the first NON-FLAG token is the verb wherever it appears, so global
//!     flags work before or after it (`vb --state-dir X ls` ≡
//!     `vb ls --state-dir X`);
//!   - `-- ` starts the passthrough: every later token is copied verbatim
//!     (e.g. `vb ssh id -- -p 2222`) and never interpreted;
//!   - `--flag=value` sets the flag to the value;
//!   - `--flag value` sets the flag to the next token when the flag is NOT a
//!     bool flag and the next token does not start with `-` (else `--flag`
//!     alone is the boolean true);
//!   - `-f` → `follow`, `-y` → `yes`; any other single-dash token becomes the
//!     verb (if none yet) or a positional;
//!   - bool flags never consume a value (else `vb start --flag id` would eat
//!     the id).
//!
//! Parsing itself is infallible (the TS constructor never throws); semantic
//! validation (verb mapping, typed numbers, vm-id / forward-name checks) is
//! the [`crate::command`] layer's job.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::exit::CliError;

/// Flags that never take a value (`vb.ts` `Args.BOOL_FLAGS`). A bool flag is
/// always registered as [`FlagValue::Bool(true)`], even when a bare token
/// follows it.
pub const BOOL_FLAGS: [&str; 6] = [
    "yes",
    "follow",
    "repair",
    "allow-base-mismatch",
    "allow-unclean",
    "force",
];

/// The value registered for one `--flag` occurrence. Mirrors the polymorphic
/// `Map<string, string | boolean>` in `vb.ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagValue {
    /// A bare `--flag` (or `-f`/`-y`) — the JS `true`.
    Bool(bool),
    /// `--flag=value` or `--flag value`.
    Str(String),
}

impl FlagValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            FlagValue::Str(s) => Some(s),
            FlagValue::Bool(_) => None,
        }
    }
}

/// Raw parsed argv (oracle: `Args`). The verb is a plain string here; the
/// [`crate::verb::Verb`] mapping happens in [`crate::command`] so unknown
/// verbs can carry their exact `unknown verb '…' (vb help)` message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The first positional token; defaults to `"help"` when none appears
    /// (TS constructor default).
    pub verb: String,
    /// Positional tokens after the verb.
    pub positional: Vec<String>,
    flags: BTreeMap<String, FlagValue>,
    /// Trailing args after `--` (passed through verbatim).
    pub passthrough: Vec<String>,
}

impl Args {
    pub fn parse(argv: &[String]) -> Args {
        let mut verb = "help".to_string();
        let mut verb_set = false;
        let mut positional: Vec<String> = Vec::new();
        let mut flags: BTreeMap<String, FlagValue> = BTreeMap::new();
        let mut passthrough: Vec<String> = Vec::new();
        let mut after_dash_dash = false;

        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if after_dash_dash {
                passthrough.push(a.clone());
            } else if a == "--" {
                after_dash_dash = true;
            } else if let Some(rest) = a.strip_prefix("--") {
                if let Some(eq) = rest.find('=') {
                    flags.insert(rest[..eq].to_string(), FlagValue::Str(rest[eq + 1..].to_string()));
                } else if !BOOL_FLAGS.contains(&rest)
                    && i + 1 < argv.len()
                    && !argv[i + 1].starts_with('-')
                {
                    i += 1;
                    flags.insert(rest.to_string(), FlagValue::Str(argv[i].clone()));
                } else {
                    flags.insert(rest.to_string(), FlagValue::Bool(true));
                }
            } else if a == "-f" {
                flags.insert("follow".to_string(), FlagValue::Bool(true));
            } else if a == "-y" {
                flags.insert("yes".to_string(), FlagValue::Bool(true));
            } else if !verb_set {
                verb = a.clone();
                verb_set = true;
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }

        Args {
            verb,
            positional,
            flags,
            passthrough,
        }
    }

    /// True when the flag was given at all, regardless of value type
    /// (`Args.has`).
    pub fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    /// The string value of a string-valued flag; `None` for absent flags and
    /// for bare bool flags (`Args.str`).
    pub fn str(&self, name: &str) -> Option<&str> {
        self.flags.get(name).and_then(FlagValue::as_str)
    }

    /// `--yes` shorthand check (`Args.yes`).
    pub fn yes(&self) -> bool {
        self.has("yes")
    }

    /// The flag's raw value, if present.
    pub fn flag(&self, name: &str) -> Option<&FlagValue> {
        self.flags.get(name)
    }

    /// A flag value parsed as a finite number — the exact `Args.num` port:
    /// absent → `None`, non-finite → the pinned `--<name> must be a number,
    /// got '<v>'` error (exit 1).
    pub fn num(&self, name: &str) -> Result<Option<f64>, CliError> {
        let Some(v) = self.str(name) else {
            return Ok(None);
        };
        let n: f64 = v.parse().map_err(|_| {
            CliError::generic(format!("--{name} must be a number, got '{v}'"))
        })?;
        if !n.is_finite() {
            return Err(CliError::generic(format!("--{name} must be a number, got '{v}'")));
        }
        Ok(Some(n))
    }

    /// Like [`Args::num`] but requires a whole number in range (the typed
    /// command model's hardening: `--mem`/`--cpus`/`--workspace-mb` are
    /// counts, not floats). The TS `must be a number` message is preserved
    /// for non-numeric input; non-integral values get the same exit code.
    pub fn uint(&self, name: &str) -> Result<Option<u64>, CliError> {
        match self.num(name)? {
            None => Ok(None),
            Some(n) => {
                if n % 1.0 != 0.0 || n < 0.0 {
                    return Err(CliError::generic(format!(
                        "--{name} must be a number, got '{v}'",
                        v = self.str(name).unwrap_or("")
                    )));
                }
                Ok(Some(n as u64))
            }
        }
    }

    /// `Args.needPos`: the positional at `i`, or the pinned `missing
    /// argument: <what>` error.
    pub fn need_pos(&self, i: usize, what: &str) -> Result<&str, CliError> {
        self.positional
            .get(i)
            .map(String::as_str)
            .ok_or_else(|| CliError::generic(format!("missing argument: {what}")))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::exit::ExitCode;
    use std::vec;

    fn s(argv: &[&str]) -> Args {
        Args::parse(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn no_argv_defaults_to_help_verb() {
        let a = Args::parse(&[]);
        assert_eq!(a.verb, "help");
        assert!(a.positional.is_empty());
        assert!(a.passthrough.is_empty());
    }

    #[test]
    fn first_positional_is_the_verb() {
        let a = s(&["ls"]);
        assert_eq!(a.verb, "ls");
        assert_eq!(a.positional, vec![]);
    }

    #[test]
    fn verb_after_global_flags() {
        let a = s(&["--state-dir", "X", "ls"]);
        assert_eq!(a.verb, "ls");
        assert_eq!(a.str("state-dir"), Some("X"));
    }

    #[test]
    fn flags_before_and_after_verb_are_equivalent() {
        let a = s(&["ls", "--state-dir", "X"]);
        let b = s(&["--state-dir", "X", "ls"]);
        assert_eq!(a.verb, b.verb);
        assert_eq!(a.str("state-dir"), b.str("state-dir"));
    }

    #[test]
    fn equals_form_and_space_form() {
        let a = s(&["--resources-root=/a", "ls"]);
        assert_eq!(a.str("resources-root"), Some("/a"));
        assert_eq!(a.has("resources-root"), true);
    }

    #[test]
    fn flag_value_consumed_only_when_next_is_not_a_flag() {
        let a = s(&["ls", "--config"]);
        assert_eq!(a.flag("config"), Some(&FlagValue::Bool(true)));
        // A following flag token is NOT eaten as a value (bool flags never
        // consume, and non-bool flags skip a `-`-prefixed next token).
        let a2 = s(&["start", "t1", "--allow-base-mismatch"]);
        assert_eq!(a2.flag("allow-base-mismatch"), Some(&FlagValue::Bool(true)));
        assert_eq!(a2.positional, vec!["t1".to_string()]);
    }

    #[test]
    fn bool_flag_never_eats_the_next_token() {
        // Regression from vb.ts: `vb start --flag id` must not eat the id.
        let a = s(&["start", "--yes", "t1"]);
        assert_eq!(a.yes(), true);
        assert_eq!(a.positional, vec!["t1".to_string()]);
    }

    #[test]
    fn short_flags_f_and_y() {
        let a = s(&["logs", "t1", "-f"]);
        assert_eq!(a.has("follow"), true);
        let b = s(&["rm", "t1", "-y"]);
        assert_eq!(b.yes(), true);
    }

    #[test]
    fn single_dash_unknown_token_is_verb_then_positional() {
        let x = s(&["-x"]);
        assert_eq!(x.verb, "-x");
        let y = s(&["ls", "-x"]);
        assert_eq!(y.verb, "ls");
        assert_eq!(y.positional, vec!["-x".to_string()]);
    }

    #[test]
    fn dash_dash_passthrough_is_uninterpreted() {
        let a = s(&["ssh", "web", "--", "-p", "2222", "--host"]);
        assert_eq!(a.verb, "ssh");
        assert_eq!(a.positional, vec!["web".to_string()]);
        assert_eq!(a.passthrough, vec!["-p".to_string(), "2222".to_string(), "--host".to_string()]);
        // Flags before `--` still parse; everything after is raw.
        let b = s(&["ssh", "web", "--yes", "--", "-p", "2222"]);
        assert_eq!(b.yes(), true);
        assert_eq!(b.passthrough, vec!["-p".to_string(), "2222".to_string()]);
    }

    #[test]
    fn double_dash_equals_rounds() {
        let a = s(&["create", "t1", "--egress=allowlist:a.com"]);
        assert_eq!(a.str("egress"), Some("allowlist:a.com"));
    }

    #[test]
    fn need_pos_matches_oracle_message() {
        let a = s(&["create"]);
        let err = a.need_pos(0, "<id>").unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(err.message, "missing argument: <id>");
        let b = s(&["__sshbridge", "web"]);
        assert_eq!(b.need_pos(1, "<forward-name>").unwrap_err().message, "missing argument: <forward-name>");
    }

    #[test]
    fn num_matches_oracle_messages() {
        let a = s(&["create", "t1", "--mem", "notanumber"]);
        let err = a.num("mem").unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(err.message, "--mem must be a number, got 'notanumber'");
        let ok = s(&["create", "t1", "--mem", "1024"]);
        assert_eq!(ok.num("mem").unwrap(), Some(1024.0));
        assert_eq!(s(&["ls"]).num("mem").unwrap(), None);
    }

    #[test]
    fn uint_rejects_non_integers_keeps_number_message_for_garbage() {
        let a = s(&["create", "t1", "--cpus", "1.5"]);
        assert!(a.uint("cpus").is_err());
        let b = s(&["create", "t1", "--cpus", "abc"]);
        assert_eq!(b.uint("cpus").unwrap_err().message, "--cpus must be a number, got 'abc'");
        let c = s(&["create", "t1", "--cpus", "4"]);
        assert_eq!(c.uint("cpus").unwrap(), Some(4));
    }
}
