//! Integration tests: socket-name / socket-path derivation and the mux
//! `fwd:<port>` target helpers — oracle `port-forwards.ts`,
//! `sock.ts` (`controlSocket`) and `mux-rpc.ts`.

use std::path::Path;

use vb_forwards::{forward_socket_name, forward_socket_path, fwd_port, fwd_target, is_fwd_target, ForwardConfig, Protocol};

/// Validated forward preloaded from a candidate, using the default-name path
/// or an explicit name.
fn fwd(guest_port: u16, name: Option<&str>) -> ForwardConfig {
    let mut c = vb_forwards::ForwardCandidate::tcp(u32::from(guest_port));
    c.name = name.map(str::to_string);
    c.validate().unwrap()
}

#[test]
fn default_names_are_ssh_for_22_else_fwd_dash_port() {
    assert_eq!(forward_socket_name(&fwd(22, None)), "ssh");
    assert_eq!(forward_socket_name(&fwd(2200, None)), "fwd-2200");
    assert_eq!(forward_socket_name(&fwd(65535, None)), "fwd-65535");
    assert_eq!(forward_socket_name(&fwd(1, None)), "fwd-1");
}

#[test]
fn explicit_name_wins_over_derivation() {
    assert_eq!(forward_socket_name(&fwd(22, Some("sshd"))), "sshd");
    // Even the reserved-looking "ssh"/"fwd-<port>" names are honoured when
    // explicit — duplication is handled at registry level.
    assert_eq!(forward_socket_name(&fwd(8080, Some("ssh"))), "ssh");
    assert_eq!(forward_socket_name(&fwd(22, Some("fwd-22"))), "fwd-22");
}

#[test]
fn socket_path_is_runtime_dir_plus_name_plus_sock() {
    let path = forward_socket_path(Path::new("/var/tmp/vm-1"), &fwd(22, None));
    assert_eq!(path, Path::new("/var/tmp/vm-1/ssh.sock"));
    let path = forward_socket_path(Path::new("/var/tmp/vm-1"), &fwd(8080, None));
    assert_eq!(path, Path::new("/var/tmp/vm-1/fwd-8080.sock"));
    let path = forward_socket_path(Path::new("/var/tmp/vm-1"), &fwd(22, Some("web")));
    assert_eq!(path, Path::new("/var/tmp/vm-1/web.sock"));
}

#[test]
fn fwd_target_encoding_and_decoding() {
    assert_eq!(fwd_target(22), "fwd:22");
    assert_eq!(fwd_target(65535), "fwd:65535");
    assert!(is_fwd_target("fwd:22"));
    assert_eq!(fwd_port("fwd:22"), Some(22));
    assert_eq!(fwd_port("fwd:65535"), Some(65535));
}

#[test]
fn fwd_target_rejects_malformed_and_out_of_range() {
    for bad in ["fwd:", "fwd:0", "fwd:65536", "fwd:+22", "fwd:22x", "fwd: 22", "rpc", "attach", "fwd:123456", "FWD:22"] {
        assert!(!is_fwd_target(bad), "{bad}");
        assert_eq!(fwd_port(bad), None, "{bad}");
    }
}

#[test]
fn label_default_uses_socket_name_and_guest_port() {
    assert_eq!(fwd(22, None).label_or_default(), "ssh→guest:22");
    assert_eq!(fwd(8080, None).label_or_default(), "fwd-8080→guest:8080");
    let mut custom = fwd(80, Some("web"));
    custom.label = Some("HTTP dev server".into());
    assert_eq!(custom.label_or_default(), "HTTP dev server");
}

#[test]
fn protocol_is_always_tcp_after_validation() {
    assert_eq!(fwd(22, None).protocol, Protocol::Tcp);
}
