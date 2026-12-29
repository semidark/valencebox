//! The `vb` exit-code contract (oracle: `vb.ts` `EXIT` + `docs/vb-cli.md`).
//!
//! This is a stable, asserted surface (`sandbox/test/cli.test.ts`): tests
//! hard-code 0/1/2/4 at the contract level; 3/5/6 are reached through live
//! arbitration/worker paths but are part of the same table. Every failure in
//! this crate and every refusal message builder carries one of these codes.

/// Process exit codes for `vb` invocations.
///
/// Mirrors the TS `EXIT` object exactly (0..=6):
///
/// | Code | Meaning | Override / source |
/// |------|---------|--------------------|
/// | 0    | success, or no-op (`stop` of a stopped VM) | — |
/// | 1    | generic error (bad args, unknown verb, gate refusal) | — |
/// | 2    | base-image hash mismatch / base upgrade available | `--allow-base-mismatch` |
/// | 3    | free-disk floor not met (10 GiB) | — |
/// | 4    | workspace conflict: same or nested dir as another VM | — |
/// | 5    | VM already running / starting (start, rebuild, rm refusals) | `--force` (rebuild/rm) |
/// | 6    | worker protocol-version mismatch | `vm.stop` always works |
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExitCode {
    Ok = 0,
    Generic = 1,
    BaseMismatch = 2,
    DiskFloor = 3,
    WorkspaceConflict = 4,
    AlreadyRunning = 5,
    ProtocolMismatch = 6,
}

impl ExitCode {
    /// All codes in contract order (for legends / iteration).
    pub const ALL: [ExitCode; 7] = [
        ExitCode::Ok,
        ExitCode::Generic,
        ExitCode::BaseMismatch,
        ExitCode::DiskFloor,
        ExitCode::WorkspaceConflict,
        ExitCode::AlreadyRunning,
        ExitCode::ProtocolMismatch,
    ];

    /// The numeric process exit status.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parse a raw process exit status back into the contract (for
    /// round-tripping in tests / script wrappers). `None` outside 0..=6.
    pub fn from_raw(code: u8) -> Option<ExitCode> {
        ExitCode::ALL.into_iter().find(|c| c.as_u8() == code)
    }

    /// Short meaning used by the help-text exit-code legend
    /// (`vb.ts` `help()`).
    pub const fn legend(self) -> &'static str {
        match self {
            ExitCode::Ok => "ok/no-op",
            ExitCode::Generic => "error",
            ExitCode::BaseMismatch => "base-hash mismatch",
            ExitCode::DiskFloor => "free-disk floor",
            ExitCode::WorkspaceConflict => "workspace conflict/nested",
            ExitCode::AlreadyRunning => "already running",
            ExitCode::ProtocolMismatch => "protocol-version mismatch",
        }
    }
}

/// A failure that carries the exit code it must terminate with — the
/// `vb.ts` `CliError`/`ArbitrationError`/`ProtocolMismatchError` mapping in
/// one type. Pure: just the message + code; nothing is printed here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    pub message: alloc::string::String,
    pub code: ExitCode,
}

impl CliError {
    /// Generic (exit 1) error — the `CliError` default.
    pub fn generic(msg: impl Into<alloc::string::String>) -> Self {
        CliError {
            message: msg.into(),
            code: ExitCode::Generic,
        }
    }

    pub fn with_code(code: ExitCode, msg: impl Into<alloc::string::String>) -> Self {
        CliError {
            message: msg.into(),
            code,
        }
    }
}

impl core::fmt::Display for CliError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.message.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn contract_codes_match_ts_exit_object() {
        assert_eq!(ExitCode::Ok.as_u8(), 0);
        assert_eq!(ExitCode::Generic.as_u8(), 1);
        assert_eq!(ExitCode::BaseMismatch.as_u8(), 2);
        assert_eq!(ExitCode::DiskFloor.as_u8(), 3);
        assert_eq!(ExitCode::WorkspaceConflict.as_u8(), 4);
        assert_eq!(ExitCode::AlreadyRunning.as_u8(), 5);
        assert_eq!(ExitCode::ProtocolMismatch.as_u8(), 6);
    }

    #[test]
    fn from_raw_roundtrips() {
        for (raw, code) in [(0u8, ExitCode::Ok), (4, ExitCode::WorkspaceConflict), (6, ExitCode::ProtocolMismatch)] {
            assert_eq!(ExitCode::from_raw(raw), Some(code));
        }
        assert_eq!(ExitCode::from_raw(7), None);
    }

    #[test]
    fn legend_matches_help_text_wording() {
        assert_eq!(ExitCode::Ok.legend(), "ok/no-op");
        assert_eq!(ExitCode::Generic.legend(), "error");
        assert_eq!(ExitCode::ProtocolMismatch.legend(), "protocol-version mismatch");
    }

    #[test]
    fn cli_error_default_code_is_generic() {
        let e = CliError::generic("boom");
        assert_eq!(e.code, ExitCode::Generic);
        assert_eq!(CliError::with_code(ExitCode::BaseMismatch, "base").code, ExitCode::BaseMismatch);
    }
}
