//! Malformed-request codecs: CONNECT targets and `tproxy:` mux targets
//! (oracle: `egress-proxy.ts` `handleConnect` target split and
//! `parseTransparentTarget`, hardened to fail closed).

use vb_egress::decision::{
    parse_connect_target, parse_transparent_target, ConnectTargetError, TransparentTargetError,
};

#[test]
fn connect_target_basic() {
    assert_eq!(parse_connect_target("example.com:443").unwrap(), ("example.com".to_string(), 443));
    assert_eq!(parse_connect_target("example.com:8443").unwrap(), ("example.com".to_string(), 8443));
    // Port absent ⇒ 443 default (TS `parseInt(portStr) || 443`).
    assert_eq!(parse_connect_target("example.com").unwrap(), ("example.com".to_string(), 443));
    // Normalization applies (lowercase, trailing dot).
    assert_eq!(parse_connect_target("EXAMPLE.com.:443").unwrap(), ("example.com".to_string(), 443));
    // Bracketed IPv6 handled correctly (the TS naive split mangles this).
    assert_eq!(parse_connect_target("[::1]:8443").unwrap(), ("[::1]".to_string(), 8443));
}

#[test]
fn connect_target_malformed() {
    assert_eq!(parse_connect_target(""), Err(ConnectTargetError::Empty));
    assert_eq!(parse_connect_target("example.com:abc"), Err(ConnectTargetError::InvalidPort("abc".into())));
    assert_eq!(parse_connect_target("example.com:0"), Err(ConnectTargetError::PortOutOfRange(0)));
    assert_eq!(parse_connect_target("example.com:99999"), Err(ConnectTargetError::PortOutOfRange(99999)));
    assert_eq!(parse_connect_target("[not-ipv6]:443"), Err(ConnectTargetError::Empty));
}

#[test]
fn transparent_target_basic() {
    assert_eq!(
        parse_transparent_target("tproxy:example.com:80").unwrap(),
        ("example.com".to_string(), 80)
    );
    assert_eq!(
        parse_transparent_target("tproxy:[::1]:443").unwrap(),
        ("[::1]".to_string(), 443)
    );
    assert_eq!(
        parse_transparent_target("tproxy:127.0.0.1:8080").unwrap(),
        ("127.0.0.1".to_string(), 8080)
    );
    // Normalization: lowercase + trailing dot stripped.
    assert_eq!(
        parse_transparent_target("tproxy:EXAMPLE.COM.:80").unwrap(),
        ("example.com".to_string(), 80)
    );
}

#[test]
fn transparent_target_malformed() {
    assert_eq!(parse_transparent_target("example.com:80"), Err(TransparentTargetError::MissingPrefix));
    assert_eq!(parse_transparent_target("tproxy:example.com"), Err(TransparentTargetError::MissingPort));
    assert_eq!(parse_transparent_target("tproxy::80"), Err(TransparentTargetError::MissingPort));
    assert_eq!(parse_transparent_target("tproxy:example.com:"), Err(TransparentTargetError::InvalidPort("".into())));
    assert_eq!(parse_transparent_target("tproxy:example.com:x"), Err(TransparentTargetError::InvalidPort("x".into())));
    assert_eq!(parse_transparent_target("tproxy:example.com:0"), Err(TransparentTargetError::PortOutOfRange(0)));
    assert_eq!(parse_transparent_target("tproxy:example.com:65536"), Err(TransparentTargetError::PortOutOfRange(65536)));
    // Port split at the LAST colon (TS lastIndexOf semantics).
    assert_eq!(
        parse_transparent_target("tproxy:2001:db8::1:443").unwrap(),
        ("2001:db8::1".to_string(), 443)
    );
}
