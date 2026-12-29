//! Integration tests: the full connection lifecycle — registry events turned
//! into `BridgeAction`s executed on injected `DuplexStream` mock transports,
//! with explicit half-close (FIN) and reset semantics. No sockets anywhere.
//! Oracle: `port-forwards.ts` pipe/destroy wiring, made deterministic.

use vb_forwards::{
    BridgeAction, ConnectionState, DuplexStream, Event, ForwardConfig, ForwardPolicy,
    ForwardRegistry, ForwardState, Side, StreamError,
};

fn ssh_forward() -> ForwardConfig {
    let mut c = vb_forwards::ForwardCandidate::tcp(22);
    c.name = Some("ssh".into());
    c.validate().unwrap()
}

/// Deterministic in-memory transport: scripted reads, recorded writes, FIN and
/// reset tracking — the [DuplexStream] contract used by the pumps below.
#[derive(Debug)]
struct Mock {
    recv: Vec<(Vec<u8>, bool)>,
    written: Vec<Vec<u8>>,
    shutdowns: usize,
    resets: usize,
    reset: bool,
    fin_sent: bool,
}

impl Mock {
    fn new(recv: Vec<(Vec<u8>, bool)>) -> Mock {
        Mock {
            recv,
            written: Vec::new(),
            shutdowns: 0,
            resets: 0,
            reset: false,
            fin_sent: false,
        }
    }
}

impl DuplexStream for Mock {
    fn write(&mut self, data: &[u8]) -> Result<(), StreamError> {
        if self.reset {
            return Err(StreamError::Reset);
        }
        if self.fin_sent {
            return Err(StreamError::Io);
        }
        self.written.push(data.to_vec());
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError> {
        if self.reset {
            return Err(StreamError::Reset);
        }
        loop {
            let Some((data, _eof)) = self.recv.first_mut() else {
                return Ok(0);
            };
            if data.is_empty() {
                let (_, eof) = self.recv.remove(0);
                return if eof { Ok(0) } else { continue };
            }
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            if n == data.len() {
                let eof = self.recv.remove(0).1;
                self.recv.push((Vec::new(), eof));
            } else {
                data.drain(..n);
            }
            return Ok(n);
        }
    }

    fn shutdown(&mut self) -> Result<(), StreamError> {
        if self.reset {
            return Err(StreamError::Reset);
        }
        self.shutdowns += 1;
        self.fin_sent = true;
        Ok(())
    }

    fn reset(&mut self) {
        self.resets += 1;
        self.reset = true;
    }
}

/// Execute an action on the side's mock transport (the adapter's job).
fn apply(action: BridgeAction, client: &mut Mock, mux: &mut Mock) {
    match action {
        BridgeAction::Write(side, data) => match side {
            Side::Client => client.write(&data).unwrap(),
            Side::Mux => mux.write(&data).unwrap(),
        },
        BridgeAction::Shutdown(side) => match side {
            Side::Client => client.shutdown().unwrap(),
            Side::Mux => mux.shutdown().unwrap(),
        },
        BridgeAction::Reset(side) => match side {
            Side::Client => client.reset(),
            Side::Mux => mux.reset(),
        },
    }
}

/// Drive one endpoint: read everything scripted (data, then EOF) from the
/// side's real mock, feed events into the registry, and execute the resulting
/// actions on the two real mocks (identity order is always `(client, mux)`).
fn pump_until_eof(
    r: &mut ForwardRegistry,
    forward: u64,
    conn: u64,
    src_side: Side,
    client: &mut Mock,
    mux: &mut Mock,
) {
    let mut buf = vec![0u8; 256];
    loop {
        let n = match src_side {
            Side::Client => &mut *client,
            Side::Mux => &mut *mux,
        }
        .read(&mut buf)
        .unwrap_or_else(|e| panic!("read on {src_side:?}: {e:?}"));
        if n == 0 {
            let expected = vec![BridgeAction::Shutdown(src_side.other())];
            let actions = r.event(forward, conn, src_side, Event::Eof).unwrap();
            assert_eq!(actions, expected);
            for action in actions {
                apply(action, client, mux);
            }
            return;
        }
        let actions = r
            .event(forward, conn, src_side, Event::Data(buf[..n].to_vec()))
            .unwrap();
        assert_eq!(actions.len(), 1);
        for action in actions {
            apply(action, client, mux);
        }
    }
}

#[test]
fn full_duplex_round_trip_with_half_close_winds_down_cleanly() {
    let mut r = ForwardRegistry::new(ForwardPolicy::default());
    let forward = r.register(ssh_forward()).unwrap();
    let conn = r.attach(forward).unwrap();
    assert_eq!(r.open_result(forward, conn, true).unwrap(), Vec::new());
    assert_eq!(r.connection_state(forward, conn), Some(ConnectionState::Attached));
    assert_eq!(r.forward_state(forward), Some(ForwardState::Attached));

    // Client sends a request then half-closes; the guest answers, then EOFs.
    let mut client = Mock::new(vec![(b"GET / HTTP/1.1\r\nHost: vm\r\n\r\n".to_vec(), false), (Vec::new(), true)]);
    let mut mux = Mock::new(vec![(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody".to_vec(), false), (Vec::new(), true)]);

    // Client → mux: data flows, then client EOF half-closes the mux write side.
    pump_until_eof(&mut r, forward, conn, Side::Client, &mut client, &mut mux);

    // Mux → client: response flows, then mux EOF half-closes the client write
    // side — which fully winds the connection down.
    pump_until_eof(&mut r, forward, conn, Side::Mux, &mut client, &mut mux);

    // Mocks observed exactly the peer's bytes, split per write; concat.
    assert_eq!(concat(&client.written), b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody");
    assert_eq!(concat(&mux.written), b"GET / HTTP/1.1\r\nHost: vm\r\n\r\n");
    assert_eq!(client.shutdowns, 1);
    assert_eq!(mux.shutdowns, 1);
    assert_eq!(client.resets, 0);
    assert_eq!(mux.resets, 0);

    // Both FINs exchanged: connection fully closed and removed, forward idle.
    assert_eq!(r.connection_state(forward, conn), None);
    assert_eq!(r.connections_count(forward), Some(0));
    assert_eq!(r.forward_state(forward), Some(ForwardState::Accepted));
}

#[test]
fn data_after_peer_fin_is_a_reset_both_sides_violation() {
    let mut r = ForwardRegistry::new(ForwardPolicy::default());
    let forward = r.register(ssh_forward()).unwrap();
    let conn = r.attach(forward).unwrap();
    r.open_result(forward, conn, true).unwrap();

    let mut client = Mock::new(Vec::new());
    let mut mux = Mock::new(Vec::new());

    // Client half-closes first.
    let actions = r.event(forward, conn, Side::Client, Event::Eof).unwrap();
    assert_eq!(actions, vec![BridgeAction::Shutdown(Side::Mux)]);
    for action in actions {
        apply(action, &mut client, &mut mux);
    }
    // But then keeps transmitting (protocol violation).
    let actions = r
        .event(forward, conn, Side::Client, Event::Data(b"late".to_vec()))
        .unwrap();
    assert_eq!(
        actions,
        vec![BridgeAction::Reset(Side::Mux), BridgeAction::Reset(Side::Client)]
    );
    for action in actions {
        apply(action, &mut client, &mut mux);
    }
    assert_eq!(client.resets, 1);
    assert_eq!(mux.resets, 1);
    assert_eq!(r.connection_state(forward, conn), None);
    assert_eq!(r.forward_state(forward), Some(ForwardState::Accepted));
}

#[test]
fn peer_reset_destroys_the_other_endpoint_immediately() {
    let mut r = ForwardRegistry::new(ForwardPolicy::default());
    let forward = r.register(ssh_forward()).unwrap();
    let conn = r.attach(forward).unwrap();
    r.open_result(forward, conn, true).unwrap();

    let mut client = Mock::new(Vec::new());
    let mut mux = Mock::new(Vec::new());

    // Mux resets (guest died): the client socket is destroyed, then the
    // connection is gone — no half-close step, matching destroy-on-error.
    let actions = r.event(forward, conn, Side::Mux, Event::Reset).unwrap();
    assert_eq!(actions, vec![BridgeAction::Reset(Side::Client)]);
    for action in actions {
        apply(action, &mut client, &mut mux);
    }
    // The reset-transport rejects any further use.
    assert!(client.write(b"x").is_err());
    assert_eq!(client.resets, 1);
    assert_eq!(mux.resets, 0);
    assert_eq!(r.connection_state(forward, conn), None);
    assert_eq!(r.forward_state(forward), Some(ForwardState::Accepted));
}

#[test]
fn mux_open_failure_reports_and_resets_with_no_attach() {
    let mut r = ForwardRegistry::new(ForwardPolicy::default());
    let forward = r.register(ssh_forward()).unwrap();
    let conn = r.attach(forward).unwrap();

    let mut client = Mock::new(Vec::new());
    let mut mux = Mock::new(Vec::new());

    let actions = r.open_result(forward, conn, false).unwrap();
    assert_eq!(
        actions,
        vec![BridgeAction::Reset(Side::Client)] // adapter reports MUX_OPEN_FAILED first
    );
    for action in actions {
        apply(action, &mut client, &mut mux);
    }
    assert_eq!(client.resets, 1);
    assert_eq!(r.connection_state(forward, conn), None);
    assert_eq!(r.forward_state(forward), Some(ForwardState::Accepted));
}

#[test]
fn remove_destroys_all_live_connections() {
    let mut r = ForwardRegistry::new(ForwardPolicy::default());
    let forward = r.register(ssh_forward()).unwrap();
    let c1 = r.attach(forward).unwrap();
    let c2 = r.attach(forward).unwrap();
    r.open_result(forward, c1, true).unwrap();
    r.open_result(forward, c2, true).unwrap();

    let mut client1 = Mock::new(Vec::new());
    let mut client2 = Mock::new(Vec::new());
    let mut mux1 = Mock::new(Vec::new());
    let mux2 = Mock::new(Vec::new());

    let actions = r.remove(forward).unwrap();
    // One host socket destroyed per live connection (mux streams follow via
    // the peer teardown in a real adapter).
    assert_eq!(actions, vec![BridgeAction::Reset(Side::Client); 2]);
    for (i, action) in actions.into_iter().enumerate() {
        match i {
            0 => apply(action, &mut client1, &mut mux1),
            _ => apply(action, &mut client2, &mut mux1),
        }
    }
    assert_eq!(client1.resets, 1);
    assert_eq!(client2.resets, 1);
    assert_eq!(mux1.resets, 0);
    assert_eq!(mux2.resets, 0);
    assert!(client1.write(b"x").is_err());
    assert!(client2.write(b"x").is_err());
    assert_eq!(r.forward_state(forward), None);
}

fn concat(chunks: &[Vec<u8>]) -> Vec<u8> {
    chunks.iter().flatten().copied().collect()
}
