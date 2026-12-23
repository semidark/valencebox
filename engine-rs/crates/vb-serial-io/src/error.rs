//! Typed errors for the serial chardev transport (host role).
//!
//! Recoverable, classified errors per RS-06: transport faults and config
//! problems are typed and never panic/expect. Establishment failure is
//! returned from [`Console::connect`](crate::transport::Console::connect);
//! later lifecycle changes surface as [`ConsoleEvent`](crate::transport::ConsoleEvent)
//! values instead.

use std::error::Error as StdError;
use std::fmt;
use std::io;

/// Errors surfaced to the caller of the public adapter API.
#[derive(Debug)]
pub enum Error {
    /// The supplied configuration was rejected fail-closed (RS-06): invalid
    /// `vb-serial` channel bounds or a zero queue capacity.
    Config(String),
    /// Establishment failed after the configured attempts.
    Connect {
        /// The chardev address that failed.
        address: String,
        /// Attempts made before giving up (>= 1).
        attempts: usize,
        /// The last connection error.
        source: io::Error,
    },
    /// No session is currently established (e.g. between reconnects).
    NotConnected,
    /// The bounded host-input queue is full (RS-05 backpressure: retry later,
    /// never drop console input silently).
    InputFull,
    /// The transport was stopped or its handle dropped.
    Stopped,
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::Connect { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(reason) => {
                write!(f, "serial transport: invalid configuration: {reason}")
            }
            Error::Connect {
                address,
                attempts,
                source,
            } => write!(
                f,
                "serial transport: could not connect to {address} after {attempts} attempt(s): {source}"
            ),
            Error::NotConnected => {
                write!(f, "serial transport: no session is currently established")
            }
            Error::InputFull => {
                write!(f, "serial transport: host input queue is full (backpressure)")
            }
            Error::Stopped => write!(f, "serial transport: stopped"),
        }
    }
}