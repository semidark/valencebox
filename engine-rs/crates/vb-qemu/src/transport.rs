//! Transport allocation shapes — mirror of `sandbox/src/core/transports.ts`
//! `VmTransport`. The allocator itself (Unix socket under tmpDir on
//! Linux/macOS; random TCP port on 127.0.0.1 on Windows) needs the filesystem
//! and lives in the caller; this crate receives the *allocated* transport and
//! only renders its chardev/socket argument strings with the exact shapes the
//! TS oracle emits.

use crate::alloc::format;
use crate::alloc::string::String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Unix domain socket: `path` is both `local` and `connectPath`.
    Unix { path: String },
    /// Loopback TCP: `port` is both `local` and `connectPath` (Windows).
    Tcp { port: String },
}

impl Transport {
    /// The TS `local` == `connectPath` value.
    pub fn connect_path(&self) -> &str {
        match self {
            Transport::Unix { path } => path,
            Transport::Tcp { port } => port,
        }
    }

    /// `-qmp` / `-serial` socket spec: `unix:...,server,nowait` or
    /// `tcp:127.0.0.1:...,server,nowait` (TS `buildArgs` instance layer).
    pub fn server_nowait(&self) -> String {
        match self {
            Transport::Unix { path } => format!("unix:{path},server,nowait"),
            Transport::Tcp { port } => format!("tcp:127.0.0.1:{port},server,nowait"),
        }
    }

    /// virtio-serial chardev spec (PTY/mux): `socket,id=...,path=...,server=on,
    /// wait=off` or `socket,id=...,host=127.0.0.1,port=...,server=on,wait=off`.
    pub fn virtio_serial_chardev(&self, id: &str) -> String {
        match self {
            Transport::Unix { path } => {
                format!("socket,id={id},path={path},server=on,wait=off")
            }
            Transport::Tcp { port } => {
                format!("socket,id={id},host=127.0.0.1,port={port},server=on,wait=off")
            }
        }
    }
}
