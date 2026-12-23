//! Integration tests: the validation rejection matrix (ports, names, UDP) —
//! oracle `sandbox/src/config.ts` `validateNetworkConfig`, verbatim messages.

use vb_forwards::config::FORWARD_NAME_MAX_LEN;
use vb_forwards::{ForwardCandidate, ForwardValidationError, Protocol};

fn err(guest_port: u32) -> String {
    ForwardCandidate::tcp(guest_port)
        .validate()
        .unwrap_err()
        .to_string()
}

#[test]
fn udp_is_rejected_fail_closed() {
    let mut c = ForwardCandidate::tcp(53);
    c.host_port = Some(5353);
    c.protocol = Some(Protocol::Udp);
    assert!(matches!(
        c.validate().unwrap_err(),
        ForwardValidationError::UdpProtocol { .. }
    ));
    assert_eq!(
        c.validate().unwrap_err().to_string(),
        "protocol: \"udp\" port forwards are not supported: strict network \
         containment has no UDP path (guestPort 53, hostPort 5353). Remove the rule."
    );
}

#[test]
fn udp_without_host_port_omits_the_suffix() {
    let mut c = ForwardCandidate::tcp(53);
    c.protocol = Some(Protocol::Udp);
    assert_eq!(
        err_of(&c),
        "protocol: \"udp\" port forwards are not supported: strict network \
         containment has no UDP path (guestPort 53). Remove the rule."
    );
}

#[test]
fn guest_port_range_matrix() {
    for bad in [0u32, 65536, 123456, u32::MAX] {
        let msg = err(bad);
        assert_eq!(msg, format!("portForwards: guestPort must be an integer 1-65535 (got {bad})."));
    }
    for ok in [1u32, 22, 8080, 65535] {
        assert!(ForwardCandidate::tcp(ok).validate().is_ok());
    }
}

#[test]
fn host_port_range_matrix() {
    for bad in [0u32, 65536, u32::MAX] {
        let mut c = ForwardCandidate::tcp(22);
        c.host_port = Some(bad);
        let msg = c.validate().unwrap_err().to_string();
        assert_eq!(
            msg,
            format!("portForwards: hostPort must be an integer 1-65535 when present (got {bad}).")
        );
    }
    let mut c = ForwardCandidate::tcp(22);
    c.host_port = Some(1);
    assert!(c.validate().is_ok());
    let mut c = ForwardCandidate::tcp(22);
    c.host_port = Some(65535);
    assert!(c.validate().is_ok());
}

#[test]
fn name_charset_matrix() {
    let long_a = "a".repeat(FORWARD_NAME_MAX_LEN + 1);
    let long_x = "x".repeat(FORWARD_NAME_MAX_LEN + 1);
    let bads = [
        "", "Ssh", "ssh_", "ssh.name", "ssh/", "fwd:22", "fwd:22!", "föö",
        "a b", "-", long_a.as_str(), long_x.as_str(),
    ];
    for bad in bads {
        let mut c = ForwardCandidate::tcp(22);
        c.name = Some(bad.to_string());
        assert!(matches!(c.validate().unwrap_err(), ForwardValidationError::Name { .. }), "{bad:?}");
    }
    for ok in ["a", "ssh", "fwd-22", "0", "fwd-8080", "z9-"] {
        assert!(ok.len() <= 64, "{ok}");
        let mut c = ForwardCandidate::tcp(22);
        c.name = Some(ok.to_string());
        assert!(c.validate().is_ok(), "{ok}");
    }
}

#[test]
fn protocol_is_checked_before_ports_and_name() {
    // The oracle checks protocol first; a UDP rule with a bad name still
    // reports the protocol error.
    let mut c = ForwardCandidate::tcp(22);
    c.protocol = Some(Protocol::Udp);
    c.name = Some("BAD".into());
    assert!(matches!(
        c.validate().unwrap_err(),
        ForwardValidationError::UdpProtocol { .. }
    ));
}

#[test]
fn guest_port_is_checked_before_name() {
    let mut c = ForwardCandidate::tcp(0);
    c.name = Some("BAD".into());
    assert!(matches!(
        c.validate().unwrap_err(),
        ForwardValidationError::GuestPort { .. }
    ));
}

fn err_of(c: &ForwardCandidate) -> String {
    c.validate().unwrap_err().to_string()
}
