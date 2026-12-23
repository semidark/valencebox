//! Socket-name / address derivation (design item 28: socket inversion).
//!
//! TS oracle: `sandbox/src/core/port-forwards.ts`
//! (`forwardSocketName`/`forwardSocketPath`), `sandbox/src/core/sock.ts`
//! (`controlSocket` — `<runtimeDir>/<name>.sock` on POSIX, a scoped named
//! pipe on win32) and `sandbox/src/core/mux-rpc.ts`
//! (`fwdTarget`/`isFwdTarget`/`fwdPort`).
//!
//! All functions are pure; nothing here binds or connects.

use std::path::{Path, PathBuf};

use crate::config::ForwardConfig;

/// Socket-file suffix appended to a forward name on POSIX
/// (`<runtimeDir>/<name>.sock`).
pub const SOCKET_SUFFIX: &str = ".sock";
/// Mux OPEN target prefix for guest port bridges (`fwd:<guestPort>`).
pub const FWD_TARGET_PREFIX: &str = "fwd:";
/// win32 named-pipe prefix for a forwarded socket (`\\.\pipe\valencebox-…`).
pub const NAMED_PIPE_PREFIX: &str = r"\\.\pipe\valencebox-";
/// Guest port that maps to the default socket name `ssh`.
pub const SSH_GUEST_PORT: u16 = 22;

/// Socket file name for a forward: the explicit `name`, else `ssh` for guest
/// port 22, else `fwd-<guestPort>` — the oracle's `forwardSocketName`.
#[must_use]
pub fn forward_socket_name(fwd: &ForwardConfig) -> String {
    match &fwd.name {
        Some(name) => name.clone(),
        None => {
            if fwd.guest_port == SSH_GUEST_PORT {
                "ssh".to_string()
            } else {
                format!("fwd-{}", fwd.guest_port)
            }
        }
    }
}

/// Socket address for a forward under `runtime_dir` (POSIX): the oracle's
/// `forwardSocketPath` → `controlSocket(runtimeDir, name)` →
/// `<runtimeDir>/<name>.sock`.
#[must_use]
pub fn forward_socket_path(runtime_dir: &Path, fwd: &ForwardConfig) -> PathBuf {
    runtime_dir.join(format!("{}{}", forward_socket_name(fwd), SOCKET_SUFFIX))
}

/// win32 mapping from the oracle's `controlSocket`: a machine-global named
/// pipe scoped to the state root. `scope` is the caller-provided hash of the
/// runtime dir (the oracle uses the first 16 hex chars of a sha256 of the
/// lowercased runtime dir); the pure layer keeps the hash an input.
#[must_use]
pub fn forward_named_pipe_name(scope: &str, fwd: &ForwardConfig) -> String {
    format!("{NAMED_PIPE_PREFIX}{scope}-{}", forward_socket_name(fwd))
}

/// Mux OPEN target for a guest port bridge: `fwd:<guestPort>` — the oracle's
/// `fwdTarget`.
#[must_use]
pub fn fwd_target(guest_port: u16) -> String {
    format!("{FWD_TARGET_PREFIX}{guest_port}")
}

/// True for `fwd:<1..65535>` — the oracle's `isFwdTarget`
/// (`/^fwd:(\d{1,5})$/` plus a 1-65535 range check).
#[must_use]
pub fn is_fwd_target(target: &str) -> bool {
    fwd_port(target).is_some()
}

/// Guest port encoded in a `fwd:<port>` target. `None` for `fwd:0`,
/// `fwd:65536`, malformed targets, and everything without the prefix — the
/// typed analogue of the oracle's `fwdPort` (which returns `NaN` on garbage).
#[must_use]
pub fn fwd_port(target: &str) -> Option<u16> {
    let port = target.strip_prefix(FWD_TARGET_PREFIX)?;
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u32 = port.parse().ok()?;
    if !(1..=u32::from(u16::MAX)).contains(&value) {
        return None;
    }
    u16::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fwd(guest_port: u16) -> ForwardConfig {
        ForwardConfig {
            name: None,
            guest_port,
            host_port: None,
            protocol: crate::config::Protocol::Tcp,
            host_ip: None,
            label: None,
        }
    }

    #[test]
    fn socket_name_explicit_trumps_derivation() {
        assert_eq!(forward_socket_name(&fwd(22)), "ssh");
        assert_eq!(forward_socket_name(&fwd(2200)), "fwd-2200");
        assert_eq!(forward_socket_name(&fwd(65535)), "fwd-65535");

        let mut ssh = fwd(22);
        ssh.name = Some("custom".into());
        assert_eq!(forward_socket_name(&ssh), "custom");
    }

    #[test]
    fn socket_path_is_runtime_dir_name_dot_sock() {
        let path = forward_socket_path(Path::new("/vm/abc"), &fwd(22));
        assert_eq!(path, PathBuf::from("/vm/abc/ssh.sock"));
        assert_eq!(forward_socket_path(Path::new("/vm/abc"), &fwd(8080)), PathBuf::from("/vm/abc/fwd-8080.sock"));
    }

    #[test]
    fn named_pipe_mapping() {
        let mut srv = fwd(22);
        srv.name = Some("ssh".into());
        assert_eq!(
            forward_named_pipe_name("0123456789abcdef", &srv),
            r"\\.\pipe\valencebox-0123456789abcdef-ssh"
        );
    }

    #[test]
    fn fwd_target_roundtrip() {
        for port in [1u16, 22, 1024, 65535] {
            let target = fwd_target(port);
            assert_eq!(target, format!("fwd:{port}"));
            assert!(is_fwd_target(&target));
            assert_eq!(fwd_port(&target), Some(port));
        }
    }

    #[test]
    fn fwd_target_rejects_bad_shapes() {
        for bad in ["fwd:", "fwd:0", "fwd:65536", "fwd:1x", "fwd:-1", "FWD:22", "rpc", "fwd:123456", "fwd:", "fwd:22.0"] {
            assert!(!is_fwd_target(bad), "{bad}");
            assert_eq!(fwd_port(bad), None, "{bad}");
        }
    }
}
