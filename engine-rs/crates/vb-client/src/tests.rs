//! In-process tests over fake connector/spawn/clock effects.
//!
//! Every oracle behavior this crate mirrors is pinned here: exact request
//! bytes (key order, id sequence, op stamping), the handshake/refusal
//! paths (auth-required, protocol-mismatch escape hatch, unknown method,
//! id mismatch, malformed/oversized/EOF responses), transport message
//! fidelity, env sanitization (including the characterization passes),
//! Node resolution, argv construction, and the spawn-and-retry window.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_rpc::codec::{RpcClientError, RpcErrorCode};
use vb_rpc::json::parse;
use vb_rpc::line::MAX_REQUEST_LINE;
use vb_transform::state::VmStatus;

use crate::client::{
    parse_mismatch_pid, read_worker_nonce, ClientError, ClientState, ConnectOptions, VmClient,
};
use crate::env::{
    resolve_node_binary, sanitize_worker_env, NO_SYSTEM_NODE_ERROR, WORKER_ENV_DENY,
};
use crate::methods::{Condition, EgressStats, HostTraffic, SelfStats, StartAck, StopAck, VmGetResult};
use crate::spawn::{
    build_worker_argv, spawn_and_connect, Spawn, SpawnAndConnectOptions, SpawnedWorker,
    SpawnRequest, WorkerArgs, ATTEMPT_CONNECT_TIMEOUT_MS, LOG_TAIL_LINES,
};
use crate::transport::{
    ByteStream, Clock, ConnectRequest, Connector, ControlConn, TransportError,
};

// ---- fixtures -------------------------------------------------------------

const HELLO_OK: &str = r#"{"protocolVersion":1,"buildVersion":"worker-9.9","pid":4321}"#;
const NONCE: &str = "000102030405060708090a0b0c0d0e0f";
const MISMATCH_MSG: &str = "protocol mismatch: worker protocol 1 (build worker-9.9, pid 4242), \
client protocol 2; only 'stop' is accepted — kill pid 4242 manually if stop cannot be reached";
const AUTH_MSG: &str = "authentication required: present the worker pidfile nonce in vm.hello";
const LOG_FILE: &str = "/vms/vm-1/logs/worker.log";

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn ok_line(id: i64, result: &str) -> String {
    format!(r#"{{"id":{id},"ok":true,"result":{result}}}"#)
}

fn err_line(id: i64, code: &str, message: &str) -> String {
    format!(r#"{{"id":{id},"ok":false,"code":"{code}","error":"{message}"}}"#)
}

fn written(st: &Rc<RefCell<FakeState>>, index: usize) -> String {
    String::from_utf8(st.borrow().writes[index].clone()).expect("utf8 request line")
}

// ---- fakes ----------------------------------------------------------------

#[derive(Clone, Debug)]
enum ConnectPlan {
    Ok,
    Fail(TransportError),
}

#[derive(Clone, Debug)]
enum StreamPlan {
    /// One response line, then EOF (the oracle's single-line contract).
    Response(String),
    /// Immediate EOF: the stream ends before any line.
    Eof,
    /// The first read fails with this transport error.
    Fail(TransportError),
    /// Raw bytes, fed out per read (for the oversized-line case).
    Raw(Vec<u8>),
}

/// One recorded spawn: (worker_binary, argv, env).
type SpawnRecord = (String, Vec<String>, Vec<(String, String)>);

#[derive(Default)]
struct FakeState {
    connect_plan: VecDeque<ConnectPlan>,
    connect_reqs: Vec<(String, u64)>,
    stream_plan: VecDeque<StreamPlan>,
    writes: Vec<Vec<u8>>,
    opened: Vec<String>,
    half_closes: usize,
    conn_closes: usize,
    stream_closes: usize,
    now_ms: u64,
    sleeps: Vec<u64>,
    /// (worker_binary, argv, env) per recorded spawn.
    spawned: Vec<SpawnRecord>,
    pidfile_reads: Vec<String>,
    tail_calls: Vec<(String, usize)>,
}

struct FakeConn {
    st: Rc<RefCell<FakeState>>,
}

impl ControlConn for FakeConn {
    fn open_stream(&self, target: &str) -> Result<Box<dyn ByteStream>, TransportError> {
        let mut st = self.st.borrow_mut();
        st.opened.push(target.to_string());
        let stream = match st.stream_plan.pop_front() {
            Some(StreamPlan::Response(line)) => FakeStream {
                st: self.st.clone(),
                pending: VecDeque::from([line + "\n"]),
                read_err: None,
                raw: Vec::new(),
                raw_pos: 0,
            },
            Some(StreamPlan::Eof) => FakeStream {
                st: self.st.clone(),
                pending: VecDeque::new(),
                read_err: None,
                raw: Vec::new(),
                raw_pos: 0,
            },
            Some(StreamPlan::Fail(e)) => FakeStream {
                st: self.st.clone(),
                pending: VecDeque::new(),
                read_err: Some(e),
                raw: Vec::new(),
                raw_pos: 0,
            },
            Some(StreamPlan::Raw(bytes)) => FakeStream {
                st: self.st.clone(),
                pending: VecDeque::new(),
                read_err: None,
                raw: bytes,
                raw_pos: 0,
            },
            None => return Err(TransportError::Other("no stream planned".to_string())),
        };
        Ok(Box::new(stream))
    }

    fn close(&self) {
        self.st.borrow_mut().conn_closes += 1;
    }
}

struct FakeStream {
    st: Rc<RefCell<FakeState>>,
    /// Complete lines including their trailing `\n`.
    pending: VecDeque<String>,
    read_err: Option<TransportError>,
    raw: Vec<u8>,
    raw_pos: usize,
}

impl ByteStream for FakeStream {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.st.borrow_mut().writes.push(data.to_vec());
        Ok(())
    }

    fn half_close(&mut self) -> Result<(), TransportError> {
        self.st.borrow_mut().half_closes += 1;
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        if let Some(err) = &self.read_err {
            return Err(err.clone());
        }
        if self.raw_pos < self.raw.len() {
            let n = buf.len().min(self.raw.len() - self.raw_pos);
            buf[..n].copy_from_slice(&self.raw[self.raw_pos..self.raw_pos + n]);
            self.raw_pos += n;
            return Ok(n);
        }
        match self.pending.pop_front() {
            Some(line) => {
                let n = buf.len().min(line.len());
                buf[..n].copy_from_slice(&line.as_bytes()[..n]);
                if n < line.len() {
                    self.pending.push_front(line[n..].to_string());
                }
                Ok(n)
            }
            None => Ok(0),
        }
    }

    fn close(&mut self) {
        self.st.borrow_mut().stream_closes += 1;
    }
}

struct FakeConnector {
    st: Rc<RefCell<FakeState>>,
}

impl Connector for FakeConnector {
    fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
        {
            let mut st = self.st.borrow_mut();
            st.connect_reqs
                .push((req.runtime_dir.clone(), req.connect_timeout_ms));
        }
        match self.st.borrow_mut().connect_plan.pop_front() {
            Some(ConnectPlan::Ok) => Ok(Box::new(FakeConn { st: self.st.clone() })),
            Some(ConnectPlan::Fail(e)) => Err(e),
            None => Err(TransportError::Other("no connect planned".to_string())),
        }
    }
}

struct FakeSpawn {
    st: Rc<RefCell<FakeState>>,
    /// Raw pidfile text (`None` = missing/unreadable).
    pidfile: Option<String>,
    /// What `log_tail` returns.
    tail: String,
    /// `Some(msg)` = spawn fails with this message.
    spawn_err: Option<String>,
}

impl Spawn for FakeSpawn {
    fn spawn(&self, req: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        if let Some(msg) = &self.spawn_err {
            return Err(msg.clone());
        }
        self.st.borrow_mut().spawned.push((
            req.worker_binary.to_string(),
            req.argv.to_vec(),
            req.env.to_vec(),
        ));
        Ok(SpawnedWorker {
            pid: 4321,
            log_file: LOG_FILE.to_string(),
        })
    }

    fn read_pidfile(&self, runtime_dir: &str) -> Option<String> {
        self.st.borrow_mut().pidfile_reads.push(runtime_dir.to_string());
        self.pidfile.clone()
    }

    fn log_tail(&self, log_file: &str, lines: usize) -> String {
        self.st.borrow_mut().tail_calls.push((log_file.to_string(), lines));
        self.tail.clone()
    }
}

struct FakeClock {
    st: Rc<RefCell<FakeState>>,
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.st.borrow().now_ms
    }

    fn sleep_ms(&self, ms: u64) {
        let mut st = self.st.borrow_mut();
        st.now_ms += ms;
        st.sleeps.push(ms);
    }
}

/// A client past a successful handshake (hello already answered with id 1).
fn connected_client(st: &Rc<RefCell<FakeState>>) -> VmClient {
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
    VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions::default(),
    )
    .expect("handshake succeeds")
}

fn mismatched_client(st: &Rc<RefCell<FakeState>>) -> VmClient {
    st.borrow_mut().stream_plan.push_back(StreamPlan::Response(
        err_line(1, "protocol-mismatch", MISMATCH_MSG),
    ));
    VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions::default(),
    )
    .expect("mismatch is not a connect failure")
}

// ---- env sanitization -----------------------------------------------------

#[test]
fn sanitize_strips_exact_denies_and_keeps_the_rest() {
    let input = env(&[
        ("WORKSPACE_DIR", "/w"),
        ("NODE_TLS_REJECT_UNAUTHORIZED", "0"),
        ("ELECTRON_RUN_AS_NODE", "1"),
        ("HOME", "/h"),
        ("PATH", "/usr/bin"),
    ]);
    assert_eq!(sanitize_worker_env(&input, false), env(&[("HOME", "/h"), ("PATH", "/usr/bin")]));
    // The deny list is the frozen exact-name set.
    assert_eq!(
        WORKER_ENV_DENY,
        ["WORKSPACE_DIR", "NODE_TLS_REJECT_UNAUTHORIZED", "ELECTRON_RUN_AS_NODE"]
    );
}

#[test]
fn sanitize_denies_credential_words_at_boundaries() {
    let input = env(&[
        ("MY_TOKEN", "t"),
        ("DB_PASSWD", "p"),
        ("SSH_PRIVATE_KEY", "k"),
        ("MY_CREDENTIAL", "c"),
        ("TOKEN", "t"),
        ("_SECRET_X", "s"),
        ("X_API_KEY", "k"),
        ("KEEP", "v"),
    ]);
    assert_eq!(sanitize_worker_env(&input, false), env(&[("KEEP", "v")]));
}

#[test]
fn sanitize_denies_provider_key_prefixes() {
    let input = env(&[
        ("AWS_SECRET_ACCESS_KEY", "k"),
        ("GITHUB_TOKEN", "t"),
        ("STRIPE_API_KEY", "k"),
        ("OPENAI_KEY", "k"),
        ("GOOGLE_TOKEN", "t"),
        ("DIGITALOCEAN_TOKEN", "t"),
        ("KEEP", "v"),
    ]);
    assert_eq!(sanitize_worker_env(&input, false), env(&[("KEEP", "v")]));
}

#[test]
fn sanitize_characterization_over_matching_passes() {
    // These all *survive* the oracle regex — pinned so a future "fix" to
    // the patterns cannot silently change behavior (client.ts:38 says the
    // patterns intentionally over-match; these are the near-miss edges).
    let input = env(&[
        ("MY_TOKENS", "v"),
        ("SECRETSAUCE", "v"),
        ("X_API_KEYRING", "v"),
        ("MY_PRIVATE_KEYS", "v"),
        ("GITHUB_WORKFLOW", "v"),
        ("aws_key", "v"),
        ("AWS-key", "v"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "v"),
        ("AWSKEY", "v"),
        ("lower_token", "v"),
    ]);
    assert_eq!(sanitize_worker_env(&input, false), input);
}

#[test]
fn sanitize_preserves_order_and_values() {
    let input = env(&[("B", "2"), ("MY_TOKEN", "x"), ("A", "1")]);
    assert_eq!(
        sanitize_worker_env(&input, false),
        env(&[("B", "2"), ("A", "1")])
    );
}

#[test]
fn sanitize_windows_matches_case_insensitively() {
    // M-22: Windows env names are case-insensitive at the OS level — a
    // mixed-case credential var IS its uppercase form and must not leak
    // into the worker. The POSIX (false) pass keeps the frozen
    // case-sensitive semantics (characterization pinned above).
    let input = env(&[
        ("Aws_Secret_Access_Key", "k"),
        ("Openai_Api_Key", "k"),
        ("lower_token", "v"),
        ("Workspace_Dir", "w"),
        ("Node_Tls_Reject_Unauthorized", "0"),
        ("Electron_Run_As_Node", "1"),
        ("KEEP", "v"),
        ("MY_TOKENS", "v"),
    ]);
    assert_eq!(
        sanitize_worker_env(&input, true),
        env(&[("KEEP", "v"), ("MY_TOKENS", "v")])
    );
    // POSIX: case-sensitive — none of the mixed-case forms is denied.
    assert_eq!(sanitize_worker_env(&input, false), input);
}

// ---- Node binary resolution ------------------------------------------------

fn executable_for<'a>(paths: &[&'a str]) -> impl Fn(&str) -> bool + 'a {
    let owned: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
    move |p: &str| owned.iter().any(|q| q == p)
}

#[test]
fn resolve_node_valencebox_node_override_wins() {
    let e = env(&[("VALENCEBOX_NODE", "/custom/node"), ("PATH", "/usr/bin")]);
    assert_eq!(
        resolve_node_binary(&e, "/electron", true, false, &|_| true).expect("override"),
        "/custom/node"
    );
    // An empty override is falsy and falls through (oracle truthiness).
    let e = env(&[("VALENCEBOX_NODE", "")]);
    assert_eq!(
        resolve_node_binary(&e, "/usr/bin/node", false, false, &|_| false).expect("exec path"),
        "/usr/bin/node"
    );
}

#[test]
fn resolve_node_non_electron_uses_exec_path() {
    let e = env(&[("PATH", "/usr/bin")]);
    assert_eq!(
        resolve_node_binary(&e, "/usr/local/bin/node", false, false, &|_| false)
            .expect("exec path"),
        "/usr/local/bin/node"
    );
}

#[test]
fn resolve_node_electron_searches_path() {
    // First present candidate wins; empty directories are skipped.
    let e = env(&[("PATH", "/x::/y:/z")]);
    assert_eq!(
        resolve_node_binary(&e, "/electron", true, false, &executable_for(&["/y/node"]))
            .expect("found"),
        "/y/node"
    );
    // The win32 casing spread: `Path` is honored when `PATH` is absent.
    let e = env(&[("Path", "/p")]);
    assert_eq!(
        resolve_node_binary(&e, "/electron", true, false, &executable_for(&["/p/node"]))
            .expect("found"),
        "/p/node"
    );
    // win32: `;` delimiter, `node.exe`, backslash join.
    let e = env(&[("PATH", r"C:\a;C:\b")]);
    assert_eq!(
        resolve_node_binary(&e, r"C:\electron.exe", true, true, &executable_for(&[r"C:\b\node.exe"]))
            .expect("found"),
        r"C:\b\node.exe"
    );
    // A trailing separator is not doubled by the join.
    let e = env(&[("PATH", "/x/")]);
    assert_eq!(
        resolve_node_binary(&e, "/electron", true, false, &executable_for(&["/x/node"]))
            .expect("found"),
        "/x/node"
    );
}

#[test]
fn resolve_node_failure_message_is_frozen() {
    let e = env(&[("PATH", "/a:/b")]);
    let err = resolve_node_binary(&e, "/electron", true, false, &|_| false)
        .expect_err("nothing executable");
    assert_eq!(err, NO_SYSTEM_NODE_ERROR);
    assert!(err.contains("—"), "em-dash preserved: {err}");
}

// ---- handshake sequencing --------------------------------------------------

#[test]
fn handshake_happy_path_request_bytes() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(
            2,
            r#"{"state":{"state":"running"},"status":{"pid":4321,"accel":"kvm"}}"#,
        )));
    }
    let mut client = VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions {
            build_version: Some("client-1.2.3".to_string()),
            nonce: Some(NONCE.to_string()),
            op: Some("op-1".to_string()),
        },
    )
    .expect("handshake succeeds");
    assert_eq!(client.state(), ClientState::Connected);
    assert!(client.protocol_mismatch().is_none());

    let got = client.get().expect("vm.get");
    assert_eq!(
        got.state,
        VmStatus {
            state: VmState::Running,
            reason: None,
            failure: None,
            exit_code: None,
        }
    );
    assert_eq!(got.status.to_json(), r#"{"pid":4321,"accel":"kvm"}"#);

    let b = st.borrow();
    assert_eq!(b.opened, vec!["rpc".to_string(), "rpc".to_string()]);
    assert_eq!(b.half_closes, 2);
    assert_eq!(b.stream_closes, 2);
    assert_eq!(b.conn_closes, 0);
    assert_eq!(
        written(&st, 0),
        concat!(
            r#"{"id":1,"method":"vm.hello","params":{"protocolVersion":1,"clientVersion":"client-1.2.3","nonce":"000102030405060708090a0b0c0d0e0f"},"op":"op-1"}"#,
            "\n"
        )
    );
    assert_eq!(
        written(&st, 1),
        concat!(r#"{"id":2,"method":"vm.get","op":"op-1"}"#, "\n")
    );
}

#[test]
fn request_ids_count_up_from_one_per_connection() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(
            2,
            r#"{"state":{"state":"stopped"},"status":{}}"#,
        )));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(3, "\"starting\"")));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(4, "\"stopping\"")));
    }
    let mut client = VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions::default(),
    )
    .expect("handshake");
    client.get().expect("get");
    client.start().expect("start");
    client.stop().expect("stop");
    for (index, id) in [(0usize, 1), (1, 2), (2, 3), (3, 4)] {
        assert!(
            written(&st, index).starts_with(&format!(r#"{{"id":{id},"#)),
            "write {index}: {}",
            written(&st, index)
        );
    }
}

#[test]
fn hello_params_carry_nonce_and_client_version_only_when_given() {
    // Both given.
    let st = Rc::new(RefCell::new(FakeState::default()));
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
    VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions {
            build_version: Some("v9".to_string()),
            nonce: Some("n0nce".to_string()),
            op: None,
        },
    )
    .expect("handshake");
    assert_eq!(
        written(&st, 0),
        concat!(
            r#"{"id":1,"method":"vm.hello","params":{"protocolVersion":1,"clientVersion":"v9","nonce":"n0nce"}}"#,
            "\n"
        )
    );

    // Neither given: the keys are omitted entirely (JSON.stringify drops
    // undefined), and no op key either.
    let st2 = Rc::new(RefCell::new(FakeState::default()));
    connected_client(&st2);
    assert_eq!(
        written(&st2, 0),
        concat!(
            r#"{"id":1,"method":"vm.hello","params":{"protocolVersion":1}}"#,
            "\n"
        )
    );
}

// ---- refusal paths ---------------------------------------------------------

#[test]
fn auth_required_refusal_closes_the_connection() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Response(err_line(1, "auth-required", AUTH_MSG)));
    let err = VmClient::connect(
        Box::new(FakeConn { st: st.clone() }),
        ConnectOptions::default(),
    )
    .expect_err("auth refusal is fatal");
    assert_eq!(
        err,
        ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::AuthRequired,
            message: AUTH_MSG.to_string(),
        })
    );
    let b = st.borrow();
    assert_eq!(b.conn_closes, 1);
    assert_eq!(b.stream_closes, 1);
}

#[test]
fn mismatch_keeps_connection_alive_and_stop_escapes() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(err_line(
            1,
            "protocol-mismatch",
            MISMATCH_MSG,
        )));
        b.stream_plan
            .push_back(StreamPlan::Response(ok_line(2, "\"stopping\"")));
    }
    let mut client = mismatched_client(&st);
    assert_eq!(client.state(), ClientState::Mismatched);
    let mismatch = client.protocol_mismatch().cloned().expect("recorded");
    assert_eq!(mismatch.message, MISMATCH_MSG);
    assert_eq!(mismatch.pid, Some(4242));

    // Guarded methods refuse without opening a stream.
    let refusal = ClientError::ProtocolMismatch(mismatch.clone());
    assert_eq!(client.get(), Err(refusal.clone()));
    assert_eq!(client.start(), Err(refusal.clone()));
    assert!(matches!(client.attach(), Err(ClientError::ProtocolMismatch(_))));
    assert!(matches!(
        client.forward(2222),
        Err(ClientError::ProtocolMismatch(_))
    ));
    assert_eq!(st.borrow().opened, vec!["rpc".to_string()]);

    // The escape hatch: stop is always permitted.
    assert_eq!(client.stop(), Ok(StopAck::Stopping));
    assert_eq!(client.state(), ClientState::Mismatched);
    let b = st.borrow();
    assert_eq!(b.opened.len(), 2);
    assert_eq!(b.conn_closes, 0, "the mismatched worker stays reachable");
    assert_eq!(
        String::from_utf8(b.writes[1].clone()).unwrap(),
        concat!(r#"{"id":2,"method":"vm.stop"}"#, "\n")
    );
}

#[test]
fn parse_mismatch_pid_matrix() {
    assert_eq!(parse_mismatch_pid(MISMATCH_MSG), Some(4242));
    assert_eq!(parse_mismatch_pid("pid 7 then pid 9"), Some(7));
    assert_eq!(parse_mismatch_pid("spid 12"), Some(12));
    assert_eq!(parse_mismatch_pid("no pid here"), None);
    assert_eq!(parse_mismatch_pid("pid abc"), None);
    assert_eq!(parse_mismatch_pid("pid 99999999999999999999"), None);
}

#[test]
fn unknown_method_error_passes_through() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Response(err_line(
            2,
            "unknown-method",
            "unknown method 'vm.get'",
        )));
    assert_eq!(
        client.get(),
        Err(ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::UnknownMethod,
            message: "unknown method 'vm.get'".to_string(),
        }))
    );
}

#[test]
fn id_mismatch_response_is_rejected() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    st.borrow_mut().stream_plan.push_back(StreamPlan::Response(
        r#"{"id":9,"ok":true,"result":{"state":{"state":"running"}}}"#.to_string(),
    ));
    assert_eq!(
        client.get(),
        Err(ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::BadRequest,
            message: "rpc id mismatch for 'vm.get': sent 2, got 9".to_string(),
        }))
    );
}

#[test]
fn malformed_response_is_rejected() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Response("not json".to_string()));
    assert_eq!(
        client.get(),
        Err(ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::BadRequest,
            message: "malformed rpc response for 'vm.get'".to_string(),
        }))
    );
}

#[test]
fn eof_without_response_is_method_error() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    st.borrow_mut().stream_plan.push_back(StreamPlan::Eof);
    assert_eq!(
        client.get(),
        Err(ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::MethodError,
            message: "rpc stream closed without response".to_string(),
        }))
    );
}

#[test]
fn oversized_response_is_rejected() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    st.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Raw(vec![b'a'; MAX_REQUEST_LINE + 1]));
    assert_eq!(
        client.get(),
        Err(ClientError::Rpc(RpcClientError {
            code: RpcErrorCode::BadRequest,
            message: "rpc response too large".to_string(),
        }))
    );
}

#[test]
fn transport_error_messages_are_frozen() {
    assert_eq!(
        TransportError::NotRunning {
            address: "/run/worker.sock".to_string()
        }
        .to_string(),
        "no worker on /run/worker.sock (not running)"
    );
    assert_eq!(
        TransportError::NoResponse {
            address: "/run/worker.sock".to_string()
        }
        .to_string(),
        "no response from worker on /run/worker.sock (is the vm running?)"
    );
    assert_eq!(TransportError::Other("boom".to_string()).to_string(), "boom");
}

#[test]
fn stream_failure_maps_to_transport_error() {
    // Open failure: the next stream open has no plan left.
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    assert_eq!(
        client.get(),
        Err(ClientError::Transport(TransportError::Other(
            "no stream planned".to_string()
        )))
    );

    // Read failure: the response stream errors mid-read.
    let st2 = Rc::new(RefCell::new(FakeState::default()));
    let mut client2 = connected_client(&st2);
    st2.borrow_mut()
        .stream_plan
        .push_back(StreamPlan::Fail(TransportError::Other("boom".to_string())));
    assert_eq!(
        client2.get(),
        Err(ClientError::Transport(TransportError::Other(
            "boom".to_string()
        )))
    );
}

// ---- typed results ---------------------------------------------------------

#[test]
fn typed_acks_decode_and_wrong_shapes_refuse() {
    // vm.start -> "starting"
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan
            .push_back(StreamPlan::Response(ok_line(2, "\"starting\"")));
    }
    let mut client = connected_client(&st);
    assert_eq!(client.start(), Ok(StartAck::Starting));
    assert_eq!(StartAck::Starting.as_str(), "starting");

    // vm.start with the wrong ack.
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan
            .push_back(StreamPlan::Response(ok_line(2, "\"nope\"")));
    }
    let mut client = connected_client(&st);
    assert_eq!(
        client.start(),
        Err(ClientError::UnexpectedResult {
            method: "vm.start".to_string(),
            got: "\"nope\"".to_string(),
        })
    );

    // vm.stop -> "stopping"
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan
            .push_back(StreamPlan::Response(ok_line(2, "\"stopping\"")));
    }
    let mut client = connected_client(&st);
    assert_eq!(client.stop(), Ok(StopAck::Stopping));
    assert_eq!(StopAck::Stopping.as_str(), "stopping");

    // vm.stop with a wrong ack.
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan
            .push_back(StreamPlan::Response(ok_line(2, r#"{"x":1}"#)));
    }
    let mut client = connected_client(&st);
    assert_eq!(
        client.stop(),
        Err(ClientError::UnexpectedResult {
            method: "vm.stop".to_string(),
            got: r#"{"x":1}"#.to_string(),
        })
    );

    // vm.get with an unknown state string.
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(
            2,
            r#"{"state":{"state":"weird"},"status":{}}"#,
        )));
    }
    let mut client = connected_client(&st);
    assert_eq!(
        client.get(),
        Err(ClientError::UnexpectedResult {
            method: "vm.get".to_string(),
            got: r#"{"state":{"state":"weird"},"status":{}}"#.to_string(),
        })
    );

    // vm.get with a non-object result.
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(2, "42")));
    }
    let mut client = connected_client(&st);
    assert_eq!(
        client.get(),
        Err(ClientError::UnexpectedResult {
            method: "vm.get".to_string(),
            got: "42".to_string(),
        })
    );
}

#[test]
fn vm_get_decodes_the_nested_vm_status_shape() {
    // Oracle shape (`worker-main.ts` `vmGet`): `state` is the `deriveState`
    // VmStatus object, not a bare string.
    let decode = |text: &str| VmGetResult::decode(&parse(text).expect("json"));

    // Plain state (running): no reason/failure/exitCode.
    let got = decode(r#"{"state":{"state":"running"},"status":{"pid":7}}"#).expect("running");
    assert_eq!(
        got.state,
        VmStatus {
            state: VmState::Running,
            reason: None,
            failure: None,
            exit_code: None,
        }
    );
    assert_eq!(got.status.to_json(), r#"{"pid":7}"#);

    // stopped with a recorded reason.
    let got = decode(
        r#"{"state":{"state":"stopped","reason":"user-stop"},"status":{}}"#,
    )
    .expect("stopped+reason");
    assert_eq!(
        got.state,
        VmStatus {
            state: VmState::Stopped,
            reason: Some(StopReason::UserStop),
            failure: None,
            exit_code: None,
        }
    );

    // failed with failure kind + exit code.
    let got = decode(
        r#"{"state":{"state":"failed","failure":"qemu-exit","exitCode":1},"status":{}}"#,
    )
    .expect("failed+failure");
    assert_eq!(
        got.state,
        VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: Some(FailureKind::QemuExit),
            exit_code: Some(1.0),
        }
    );

    // Unknown reason/failure strings and a non-numeric exitCode decode as
    // None (documented deviation: the TS client passes them through, our
    // enums are closed). The state itself still decodes.
    let got = decode(
        r#"{"state":{"state":"failed","failure":"wobble","reason":"ziggy","exitCode":"x"},"status":{}}"#,
    )
    .expect("unknown detail tolerated");
    assert_eq!(
        got.state,
        VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: None,
            exit_code: None,
        }
    );

    // A missing `status` decodes as Null (oracle `undefined`).
    let got = decode(r#"{"state":{"state":"stopping"}}"#).expect("no status");
    assert_eq!(got.status, vb_rpc::json::Value::Null);
}

#[test]
fn vm_get_tolerates_the_m7_optional_status_fields() {
    // M7: `egressStats`, `conditions` and `selfStats` ride inside `status`
    // (the oracle `verbLs` reads `g.status.conditions`). Decode must be
    // defensive: absent, foreign-typed or malformed values never error.
    let decode = |text: &str| VmGetResult::decode(&parse(text).expect("json"));

    // Full shape from the worker: conditions with a missing code (renders
    // `?`), selfStats with null-able rss/fd, egressStats with per-host
    // counters.
    let got = decode(
        r#"{"state":{"state":"running"},"status":{
            "pid":7,
            "conditions":[
              {"name":"port-forward-bind","code":"BIND","message":"could not bind 127.0.0.1:8080"},
              {"name":"mount-late","message":"share mounted after boot"}
            ],
            "selfStats":{"rssMb":123,"fdCount":null,"muxStreams":3,"proxyConnections":2},
            "egressStats":{"activeConnections":1,"hosts":{"pypi.org":{"in":100,"out":200}}}
        }}"#,
    )
    .expect("full m7 shape");
    assert_eq!(
        got.conditions,
        vec![
            Condition {
                name: "port-forward-bind".to_string(),
                code: Some("BIND".to_string()),
                message: "could not bind 127.0.0.1:8080".to_string(),
            },
            Condition {
                name: "mount-late".to_string(),
                code: None,
                message: "share mounted after boot".to_string(),
            },
        ]
    );
    assert_eq!(
        got.self_stats,
        SelfStats {
            rss_mb: Some(123),
            fd_count: None,
            mux_streams: 3,
            proxy_connections: 2,
        }
    );
    assert_eq!(
        got.egress_stats,
        Some(EgressStats {
            active_connections: 1,
            hosts: vec![HostTraffic {
                host: "pypi.org".to_string(),
                in_bytes: 100,
                out_bytes: 200,
            }],
        })
    );

    // Pre-M7 worker: the fields are simply absent — the decode stays exact
    // on state and refuses nothing.
    let got = decode(
        r#"{"state":{"state":"stopped","reason":"user-stop"},"status":{"pid":7}}"#,
    )
    .expect("pre-m7 shape");
    assert_eq!(got.state.state, VmState::Stopped);
    assert_eq!(got.conditions, Vec::<Condition>::new());
    assert_eq!(got.self_stats, SelfStats::default());
    assert_eq!(got.egress_stats, None);
    assert_eq!(got.status.to_json(), r#"{"pid":7}"#);

    // Malformed new fields: wrong types, partial conditions, NaN counters —
    // all tolerated (state stays strict).
    let got = decode(
        r#"{"state":{"state":"running"},"status":{
            "conditions":[{"name":"only-name"}, 42, "junk"],
            "selfStats":{"muxStreams":"x","proxyConnections":true},
            "egressStats":{"activeConnections":"nope","hosts":[1,2,3]}
        }}"#,
    )
    .expect("malformed m7 fields tolerated");
    assert_eq!(
        got.conditions,
        vec![Condition {
            name: "only-name".to_string(),
            code: None,
            message: String::new(),
        }],
        "valid elements survive, malformed ones are skipped"
    );
    assert_eq!(got.self_stats, SelfStats::default(), "malformed selfStats -> defaults");
    assert_eq!(got.egress_stats, None, "malformed egressStats -> None");
}

#[test]
fn vm_get_refuses_non_object_or_unknown_state() {
    let decode_err = |text: &str| {
        let value = parse(text).expect("json");
        VmGetResult::decode(&value).expect_err("must refuse")
    };
    // The legacy flat string shape is no longer the wire contract.
    assert_eq!(decode_err(r#"{"state":"running","status":{}}"#), r#"{"state":"running","status":{}}"#);
    // Missing `state` entirely.
    assert_eq!(decode_err(r#"{"status":{}}"#), r#"{"status":{}}"#);
    // Unknown state string inside the VmStatus object.
    assert_eq!(
        decode_err(r#"{"state":{"state":"weird"},"status":{}}"#),
        r#"{"state":{"state":"weird"},"status":{}}"#
    );
    // Non-object result.
    assert_eq!(decode_err("42"), "42");
}

// ---- streams, close, reconnect ---------------------------------------------

#[test]
fn attach_and_forward_open_namespaced_targets() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Eof);
        b.stream_plan.push_back(StreamPlan::Eof);
    }
    let mut client = connected_client(&st);
    assert!(client.attach().is_ok());
    assert!(client.forward(2222).is_ok());
    assert_eq!(
        st.borrow().opened,
        vec![
            "rpc".to_string(),
            "attach".to_string(),
            "fwd:2222".to_string()
        ]
    );

    // Mismatched sessions refuse both before opening anything.
    let st2 = Rc::new(RefCell::new(FakeState::default()));
    let mut client2 = mismatched_client(&st2);
    assert!(matches!(client2.attach(), Err(ClientError::ProtocolMismatch(_))));
    assert!(matches!(
        client2.forward(2222),
        Err(ClientError::ProtocolMismatch(_))
    ));
    assert_eq!(st2.borrow().opened, vec!["rpc".to_string()]);
}

#[test]
fn close_gates_every_method() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let mut client = connected_client(&st);
    client.close();
    assert!(client.is_closed());
    assert_eq!(st.borrow().conn_closes, 1);

    assert_eq!(client.get(), Err(ClientError::Closed));
    assert_eq!(client.start(), Err(ClientError::Closed));
    assert_eq!(client.stop(), Err(ClientError::Closed));
    assert!(matches!(client.attach(), Err(ClientError::Closed)));
    assert!(matches!(client.forward(1), Err(ClientError::Closed)));
    // Idempotent teardown.
    client.close();
    assert_eq!(st.borrow().conn_closes, 1);
}

#[test]
fn reconnect_restarts_ids_at_one() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(
            2,
            r#"{"state":{"state":"running"},"status":{}}"#,
        )));
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
    }
    let mut first = connected_client(&st);
    first.get().expect("get");
    first.close();
    let _second = connected_client(&st);
    assert!(
        written(&st, 2).starts_with(r#"{"id":1,"method":"vm.hello""#),
        "fresh connection restarts ids: {}",
        written(&st, 2)
    );
}

// ---- spawn and connect ------------------------------------------------------

fn spawn_opts<'a>(
    worker: WorkerArgs<'a>,
    env_pairs: Vec<(String, String)>,
) -> SpawnAndConnectOptions<'a> {
    SpawnAndConnectOptions {
        worker,
        env: env_pairs,
        worker_binary: "/usr/bin/vb-workerd".to_string(),
        build_version: Some("client-1.2.3"),
        op: Some("op-9"),
        connect_timeout_ms: Some(1_000),
    }
}

fn worker_args<'a>(runtime_dir: &'a str, op: Option<&'a str>) -> WorkerArgs<'a> {
    WorkerArgs {
        vm_id: "vm-1",
        state_dir: "/state",
        runtime_dir,
        resource_root: "/res",
        images_root: "/img",
        host_config_path: "/host.json",
        op,
        extra_args: vec![],
    }
}

#[test]
fn spawn_and_connect_sanitizes_spawns_and_retries() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        b.connect_plan.push_back(ConnectPlan::Fail(TransportError::NoResponse {
            address: "/rt/worker.sock".to_string(),
        }));
        b.connect_plan.push_back(ConnectPlan::Ok);
        b.stream_plan.push_back(StreamPlan::Response(ok_line(1, HELLO_OK)));
    }
    let spawn = FakeSpawn {
        st: st.clone(),
        pidfile: Some(r#"{"pid":4321,"nonce":"abc123"}"#.to_string()),
        tail: "unused".to_string(),
        spawn_err: None,
    };
    let connector = FakeConnector { st: st.clone() };
    let clock = FakeClock { st: st.clone() };
    let opts = spawn_opts(
        worker_args("/rt", Some("op-9")),
        env(&[("MY_TOKEN", "leak"), ("PATH", "/usr/bin"), ("HOME", "/h")]),
    );

    let client = spawn_and_connect(&spawn, &connector, &clock, &opts)
        .expect("worker comes up on the second attempt");
    assert_eq!(client.state(), ClientState::Connected);

    let b = st.borrow();
    // One 100 ms pause between the failed and the successful attempt.
    assert_eq!(b.sleeps, vec![100]);
    // The pidfile nonce is re-read per attempt and rides the handshake.
    assert_eq!(b.pidfile_reads, vec!["/rt".to_string()]);
    assert_eq!(
        b.connect_reqs,
        vec![
            ("/rt".to_string(), ATTEMPT_CONNECT_TIMEOUT_MS),
            ("/rt".to_string(), ATTEMPT_CONNECT_TIMEOUT_MS),
        ]
    );
    // The spawn got the resolved workerd binary, the exact argv and the
    // *sanitized* env (MY_TOKEN stripped).
    let (worker, argv, spawn_env) = &b.spawned[0];
    assert_eq!(worker, "/usr/bin/vb-workerd");
    assert_eq!(spawn_env, &env(&[("PATH", "/usr/bin"), ("HOME", "/h")]));
    assert_eq!(argv[0], "--vm-id");
    let pv = argv
        .iter()
        .position(|a| a == "--protocol-version")
        .expect("protocol version flag");
    assert_eq!(argv[pv + 1], "1");
    // The handshake carries nonce, clientVersion and the op stamp.
    let hello = String::from_utf8(b.writes[0].clone()).unwrap();
    assert!(hello.contains(r#""nonce":"abc123""#), "{hello}");
    assert!(hello.contains(r#""clientVersion":"client-1.2.3""#), "{hello}");
    assert!(hello.contains(r#""op":"op-9""#), "{hello}");
}

#[test]
fn spawn_and_connect_deadline_carries_log_tail() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    {
        let mut b = st.borrow_mut();
        for _ in 0..4 {
            b.connect_plan.push_back(ConnectPlan::Fail(TransportError::NoResponse {
                address: "/rt/worker.sock".to_string(),
            }));
        }
    }
    let spawn = FakeSpawn {
        st: st.clone(),
        pidfile: None,
        tail: "boot failure\nsecond line".to_string(),
        spawn_err: None,
    };
    let connector = FakeConnector { st: st.clone() };
    let clock = FakeClock { st: st.clone() };
    let mut opts = spawn_opts(worker_args("/rt", None), env(&[]));
    opts.connect_timeout_ms = Some(250);

    let err = spawn_and_connect(&spawn, &connector, &clock, &opts)
        .expect_err("the budget expires");
    match err {
        ClientError::WorkerDidNotComeUp {
            last_error,
            log_tail,
        } => {
            assert_eq!(
                last_error,
                "no response from worker on /rt/worker.sock (is the vm running?)"
            );
            assert_eq!(log_tail, "boot failure\nsecond line");
        }
        other => panic!("expected WorkerDidNotComeUp, got {other:?}"),
    }
    let b = st.borrow();
    // 250 ms budget: attempts at t=0/100/200/300, the fourth blows the
    // deadline; three 100 ms pauses in between.
    assert_eq!(b.sleeps, vec![100, 100, 100]);
    assert_eq!(b.connect_reqs.len(), 4);
    assert_eq!(
        b.tail_calls,
        vec![(LOG_FILE.to_string(), LOG_TAIL_LINES)]
    );
    // No connection ever succeeded, so no pidfile was read.
    assert!(b.pidfile_reads.is_empty());
}

#[test]
fn spawn_failure_propagates_as_spawn_error() {
    let st = Rc::new(RefCell::new(FakeState::default()));
    let spawn = FakeSpawn {
        st: st.clone(),
        pidfile: None,
        tail: String::new(),
        spawn_err: Some("failed to spawn worker".to_string()),
    };
    let connector = FakeConnector { st: st.clone() };
    let clock = FakeClock { st: st.clone() };
    let opts = spawn_opts(worker_args("/rt", None), env(&[]));
    let err = spawn_and_connect(&spawn, &connector, &clock, &opts)
        .expect_err("spawn fails");
    assert_eq!(err, ClientError::Spawn("failed to spawn worker".to_string()));
    let b = st.borrow();
    assert!(b.connect_reqs.is_empty(), "never reached the connect loop");
    assert!(b.sleeps.is_empty());
}

#[test]
fn worker_argv_is_exact() {
    let args = WorkerArgs {
        vm_id: "vm-1",
        state_dir: "/s",
        runtime_dir: "/r",
        resource_root: "/res",
        images_root: "/img",
        host_config_path: "/h.json",
        op: Some("op-7"),
        extra_args: vec!["--allow-base-mismatch".to_string()],
    };
    let argv = build_worker_argv(&args);
    let expected: Vec<String> = [
        "--vm-id",
        "vm-1",
        "--state-dir",
        "/s",
        "--runtime-dir",
        "/r",
        "--resource-root",
        "/res",
        "--images-root",
        "/img",
        "--host-config",
        "/h.json",
        "--protocol-version",
        "1",
        "--op",
        "op-7",
        "--allow-base-mismatch",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(argv, expected);

    // Without an op, the flag is absent entirely.
    let args = worker_args("/r", None);
    let argv = build_worker_argv(&args);
    assert!(!argv.contains(&"--op".to_string()));
    assert_eq!(argv.len(), 14);
}

// ---- pidfile nonce parsing ---------------------------------------------------

#[test]
fn read_worker_nonce_matrix() {
    assert_eq!(
        read_worker_nonce(r#"{"pid":1,"nonce":"abc123","startedAt":"x","protocolVersion":1}"#),
        Some("abc123".to_string())
    );
    assert_eq!(read_worker_nonce(r#"{"pid":1,"nonce":""}"#), None);
    assert_eq!(read_worker_nonce(r#"{"pid":1}"#), None);
    assert_eq!(read_worker_nonce("garbage"), None);
    assert_eq!(read_worker_nonce(r#"{"nonce":42}"#), None);
    assert_eq!(read_worker_nonce("42"), None);
}