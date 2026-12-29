//! Integration tests: registry admission bounds and per-forward state
//! transitions — oracle `port-forwards.ts` `startForwardSockets`/`close`.

use vb_forwards::{
    AttachError, ConnectionState, ForwardConfig, ForwardPolicy, ForwardRegistry, ForwardState,
    RegisterError, Side,
};

fn fwd(guest_port: u16, name: Option<&str>) -> ForwardConfig {
    let mut c = vb_forwards::ForwardCandidate::tcp(u32::from(guest_port));
    c.name = name.map(str::to_string);
    c.validate().unwrap()
}

fn registry() -> ForwardRegistry {
    ForwardRegistry::new(ForwardPolicy::default())
}

#[test]
fn register_moves_forward_to_accepted() {
    let mut r = registry();
    let id = r.register(fwd(22, None)).unwrap();
    assert_eq!(r.forward_state(id), Some(ForwardState::Accepted));
    assert_eq!(r.forward(id).map(|f| f.guest_port), Some(22));
    assert_eq!(r.connections_count(id), Some(0));
    assert_eq!(r.list(), vec![(id, ForwardState::Accepted, 0)]);
}

#[test]
fn duplicate_socket_names_are_rejected_hard() {
    let mut r = registry();
    let id = r.register(fwd(22, None)).unwrap();
    // Same derived name "ssh" (guestPort 22 → ssh).
    let id2 = r.register(fwd(22, None));
    assert!(matches!(id2, Err(RegisterError::DuplicateSocketName { .. })));
    assert_eq!(
        id2.unwrap_err().to_string(),
        "port-forwards: duplicate socket name \"ssh\" (guestPort 22); names must be unique"
    );
    // Explicit name colliding with another forward's derived name.
    let id3 = r.register(fwd(8080, Some("ssh")));
    assert!(matches!(id3, Err(RegisterError::DuplicateSocketName { .. })));
    // Distinct names are fine; the first forward is unaffected.
    assert_ne!(id, usize::MAX as u64);
    assert_eq!(r.forwards_count(), 1);
}

#[test]
fn derived_and_explicit_name_collision_across_ports() {
    let mut r = registry();
    r.register(fwd(8080, Some("fwd-80"))).unwrap();
    let err = r.register(fwd(80, None)).unwrap_err();
    assert!(matches!(err, RegisterError::DuplicateSocketName { .. }));
    assert_eq!(
        err.to_string(),
        "port-forwards: duplicate socket name \"fwd-80\" (guestPort 80); names must be unique"
    );
    // A different explicit name avoids the collision.
    assert!(r.register(fwd(443, Some("pub-https"))).is_ok());
}

#[test]
fn max_forwards_is_bounded_by_policy() {
    let mut r = ForwardRegistry::new(ForwardPolicy {
        max_forwards: 2,
        max_connections_per_forward: 8,
    });
    let a = r.register(fwd(22, None)).unwrap();
    let b = r.register(fwd(80, None)).unwrap();
    let err = r.register(fwd(443, None)).unwrap_err();
    assert_eq!(
        err,
        RegisterError::ForwardLimit {
            limit: 2,
            occupied: 2
        }
    );
    assert_eq!(err.to_string(), "port-forwards: forward limit reached (2/2)");
    assert_eq!(r.forwards_count(), 2);
    // Removing frees capacity.
    r.remove(a).unwrap();
    assert_eq!(r.forwards_count(), 1);
    let c = r.register(fwd(443, None)).unwrap();
    assert_ne!(c, a);
    assert!(r.forward_state(b).is_some());
    assert!(r.forward_state(a).is_none());
}

#[test]
fn attach_admits_connection_and_tracks_state() {
    let mut r = registry();
    let id = r.register(fwd(22, Some("ssh"))).unwrap();
    let conn = r.attach(id).unwrap();
    // In flight mux OPEN.
    assert_eq!(r.connection_state(id, conn), Some(ConnectionState::Opening));
    assert_eq!(r.forward_state(id), Some(ForwardState::Attached));
    assert_eq!(r.connections_count(id), Some(1));
    // OPEN succeeds.
    assert_eq!(r.open_result(id, conn, true).unwrap(), Vec::<vb_forwards::BridgeAction>::new());
    assert_eq!(r.connection_state(id, conn), Some(ConnectionState::Attached));
}

#[test]
fn attach_errors_and_connection_limit() {
    let mut r = registry();
    assert_eq!(r.attach(999), Err(AttachError::NoSuchForward));

    let mut r = ForwardRegistry::new(ForwardPolicy {
        max_forwards: 4,
        max_connections_per_forward: 1,
    });
    let id = r.register(fwd(22, None)).unwrap();
    let conn = r.attach(id).unwrap();
    r.open_result(id, conn, true).unwrap();
    assert_eq!(
        r.attach(id),
        Err(AttachError::ConnectionLimit {
            limit: 1,
            active: 1
        })
    );
    assert_eq!(
        r.attach(id).unwrap_err().to_string(),
        "port-forwards: connection limit reached on forward (1/1)"
    );
}

#[test]
fn mux_open_failure_resets_client_and_returns_forward_to_accepted() {
    let mut r = registry();
    let id = r.register(fwd(22, None)).unwrap();
    let conn = r.attach(id).unwrap();
    let actions = r.open_result(id, conn, false).unwrap();
    assert_eq!(actions, vec![vb_forwards::BridgeAction::Reset(Side::Client)]);
    assert_eq!(r.connection_state(id, conn), None);
    assert_eq!(r.forward_state(id), Some(ForwardState::Accepted));
}

#[test]
fn remove_tears_down_and_frees_the_name() {
    let mut r = registry();
    let id = r.register(fwd(22, Some("ssh"))).unwrap();
    let c1 = r.attach(id).unwrap();
    let c2 = r.attach(id).unwrap();
    r.open_result(id, c1, true).unwrap();
    r.open_result(id, c2, true).unwrap();
    assert_eq!(r.connections_count(id), Some(2));

    let actions = r.remove(id).unwrap();
    assert_eq!(actions.len(), 2);
    let expected: Vec<_> = vec![vb_forwards::BridgeAction::Reset(Side::Client); 2];
    assert_eq!(actions, expected);
    assert_eq!(r.forward_state(id), None);
    assert_eq!(r.attach(id), Err(AttachError::NoSuchForward));
    // Name is freed: the same socket name can be registered again.
    assert!(r.register(fwd(22, Some("ssh"))).is_ok());
}

#[test]
fn states_and_counts_are_stable_under_open_connection() {
    let mut r = registry();
    let id = r.register(fwd(8080, None)).unwrap();
    let c1 = r.attach(id).unwrap();
    let c2 = r.attach(id).unwrap();
    r.open_result(id, c1, true).unwrap();
    // c2 is still Opening; forward stays Attached while any conn is present.
    assert_eq!(r.connection_state(id, c2), Some(ConnectionState::Opening));
    assert_eq!(r.forward_state(id), Some(ForwardState::Attached));
    r.open_result(id, c2, true).unwrap();
    assert_eq!(r.connections_count(id), Some(2));
    assert_eq!(r.list(), vec![(id, ForwardState::Attached, 2)]);
}

#[test]
fn handle_errors_for_unknown_or_stale_targets() {
    use vb_forwards::{Event, HandleError};
    let mut r = registry();
    let id = r.register(fwd(22, None)).unwrap();
    // Unknown ids fail cleanly.
    assert_eq!(r.event(999, 0, Side::Client, Event::Eof), Err(HandleError::NoSuchForward));
    let conn = r.attach(id).unwrap();
    // Events while the mux OPEN is still in flight are rejected.
    assert_eq!(
        r.event(id, conn, Side::Client, Event::Eof),
        Err(HandleError::ConnectionOpening)
    );
    // An unknown connection id on a known forward.
    r.open_result(id, conn, true).unwrap();
    assert_eq!(r.event(id, 42, Side::Client, Event::Eof), Err(HandleError::NoSuchConnection));
}
