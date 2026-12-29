//! `ArbitrationError` — a refusal that carries the `vb` exit code it must
//! terminate with (port of the TS `class ArbitrationError extends Error`,
//! `sandbox/src/core/arbitration.ts:33-38`).
//!
//! The TS class stores `message` + a numeric `exitCode` (default `1`) and sets
//! `name = "ArbitrationError"`. Here the code is the shared [`ExitCode`] enum
//! from `vb-cli` (the `vb.ts` `EXIT` contract) so a refusal maps straight onto
//! the process exit status: workspace conflicts use
//! [`ExitCode::WorkspaceConflict`] (4), the free-disk floor uses
//! [`ExitCode::DiskFloor`] (3), and the confirmation gate uses the default
//! [`ExitCode::Generic`] (1).

use std::fmt;

use vb_cli::exit::ExitCode;

/// A fatal arbitration refusal with its `vb` exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArbitrationError {
    /// The human-readable refusal (byte-identical to the TS message).
    pub message: String,
    /// The `vb` exit code the caller must terminate with.
    pub exit_code: ExitCode,
}

impl ArbitrationError {
    /// Construct with an explicit exit code (TS `new ArbitrationError(msg, code)`).
    pub fn with_code(exit_code: ExitCode, message: impl Into<String>) -> Self {
        ArbitrationError {
            message: message.into(),
            exit_code,
        }
    }

    /// Generic refusal (exit 1) — the TS default `exitCode = 1`.
    pub fn generic(message: impl Into<String>) -> Self {
        Self::with_code(ExitCode::Generic, message)
    }
}

impl fmt::Display for ArbitrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for ArbitrationError {}
