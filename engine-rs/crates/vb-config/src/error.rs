//! Error types mirroring the TS oracle's thrown errors.
//!
//! The oracle throws two distinct error shapes:
//!   - [`ConfigLoadError`] (`sandbox/src/config.ts:447-452`): the fail-closed
//!     loader error. It carries the full user-facing message (which embeds the
//!     file path and, for JSON syntax errors, the parse position) plus the
//!     `filePath` property. Surfaced to the user verbatim (dialog + log line).
//!   - a plain `Error` from `validateNetworkConfig` / `parseUpstreamProxy` /
//!     `parseUpstreamNoProxy`: modeled here as [`ConfigError`] (message only).

use core::fmt;

/// Fail-closed config load error (oracle: `ConfigLoadError extends Error`).
///
/// `message` is the complete verbatim text the oracle would throw (it already
/// embeds the file path); `file_path` mirrors the oracle's `filePath` property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigLoadError {
    /// Full error message, e.g. `/x/sandbox.config.json: invalid JSON at position 3: …`.
    pub message: String,
    /// The config file path named in the message (oracle: `filePath`).
    pub file_path: String,
}

impl ConfigLoadError {
    pub fn new(message: impl Into<String>, file_path: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file_path: file_path.into(),
        }
    }

    /// The error message (oracle: `err.message`).
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The file path (oracle: `err.filePath`).
    pub fn file_path(&self) -> &str {
        &self.file_path
    }
}

impl fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigLoadError {}

/// Validation / parse failure (oracle: plain `throw new Error(...)` from
/// `validateNetworkConfig`, `parseUpstreamProxy`, `parseUpstreamNoProxy`, and
/// the uncaught `URIError("URI malformed")` from `decodeURIComponent`).
///
/// The message is the exact text the oracle would throw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl ConfigError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// The error message (oracle: `err.message`).
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}