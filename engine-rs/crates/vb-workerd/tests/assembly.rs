//! §3/§5 integration: the real `VmAssembly` against the `vb-workerd-testkit`
//! fake QEMU (QMP server + guest-role mux + serial login). No real QEMU,
//! no real registry — disposable temp dirs only.
//!
//! Coverage mirrors the design's test strategy: happy boot (milestones +
//! on-disk artifacts), QEMU death during boot (qemu-exit classification),
//! boot timeout (classification + fast teardown), the stop ladder (mux
//! shutdown primary, grace expiry → kill → grace-timeout), forward socket
//! bridging through the tunnel, and share reachability on loopback.
//!
//! Unix-socket fixture (the testkit binds QMP/mux/serial chardev sockets and
//! the worker's `worker.sock` for forward bridging); skipped on Windows.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};
use vb_egress::config::EgressConfigInput;
use vb_egress::no_proxy::UpstreamNoProxySet;
use vb_egress::upstream::parse_upstream_proxy;
use vb_forwards::registry::MUX_OPEN_FAILED;
use vb_forwards::{ForwardConfig, Protocol};
use vb_model::domain::{EgressPolicy, FailureKind, StopReason};
use vb_model::dto::last_exit::LastExit;
use vb_balloon::BalloonConfig;
use vb_workerd::assembly::{BalloonPlan, ChildLauncher, VmAssembly, WorkerPlan};
use vb_workerd::child::{ChildExit, QemuProcess};
use vb_workerd::lifecycle::{race_start_with_stop, StartRace, StopSignal};
use vb_workerd::rpc::{EgressSummary, WorkerCmd, WorkerCore, WorkerPhase};
// `vm.get` values are the RPC wire JSON (`vb_rpc::json::Value`), not the
// vb-model DTO parser's type.
use vb_rpc::json::Value;
use vb_workerd_testkit::{ExitReason, FakeExit, FakeQemu, FakeQemuBuilder, FakeQemuHandle, FakeQemuProbe};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Dirs {
    root: PathBuf,
}

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // macOS hosted runners report a ~49-char temp root
        // (`/var/folders/<x>/<h>/T/`) and the chardev/forward sockets live at
        // `<root>/runtime/<name>.sock`; a unix socket path past SUN_LEN (104
        // on mac) fails to bind ("path must be shorter than SUN_LEN"). The
        // pre-fix root `vbwd-<pid>-<tag>-<n>-<nanos>` (microsecond nanos
        // term) pushed the mac `serial.sock` path past 104 on this hosted
        // runner (windows run 52412055714 mac leg). Short root, same pattern
        // as `tests/attach.rs`: `wba-<pid>-<n>-<tag>` keeps the longest
        // socket path ≤ ~92 bytes there.
        let root = std::env::temp_dir().join(format!(
            "wba-{}-{n}-{tag}",
            std::process::id(),
        ));
        std::fs::create_dir_all(&root).expect("root");
        Dirs { root }
    }
    fn vm(&self) -> PathBuf {
        self.root.join("vm")
    }
    fn runtime(&self) -> PathBuf {
        self.root.join("runtime")
    }
    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Wrapper making the fake a `QemuProcess`: polls the recorded exit; a
/// force-stop kills the supervisor and synthesizes a SIGKILL exit.
struct FakeChild {
    handle: Option<FakeQemuHandle>,
    killed: Arc<AtomicBool>,
}

impl FakeChild {
    fn synth() -> ChildExit {
        ChildExit { code: None, signal: Some(9) }
    }
}

impl QemuProcess for FakeChild {
    fn running(&mut self) -> bool {
        if self.killed.load(Ordering::SeqCst) {
            return false;
        }
        self.handle.as_ref().is_some_and(|h| h.exit().is_none())
    }

    fn wait_exit(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ChildExit> + Send + '_>> {
        let killed = Arc::clone(&self.killed);
        let exit = self.handle.as_ref().and_then(|h| h.exit());
        let mut handle = self.handle.take();
        Box::pin(async move {
            if let Some(e) = exit {
                return ChildExit { code: e.code, signal: e.signal };
            }
            loop {
                if let Some(e) = handle.as_ref().and_then(|h| h.exit()) {
                    return ChildExit { code: e.code, signal: e.signal };
                }
                if killed.load(Ordering::SeqCst) {
                    // Supervisor gone with no recorded exit: the kill.
                    if let Some(h) = handle.take() {
                        tokio::spawn(async move {
                            let _ = h.shutdown().await;
                        });
                    }
                    return FakeChild::synth();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }

    fn force_stop(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ChildExit> + Send + '_>> {
        let recorded = self.handle.as_ref().and_then(|h| h.exit());
        self.killed.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            tokio::spawn(async move {
                let _ = h.shutdown().await;
            });
        }
        Box::pin(async move {
            recorded.map_or(FakeChild::synth(), |e| ChildExit { code: e.code, signal: e.signal })
        })
    }
}

fn plan(dirs: &Dirs, boot: Duration, grace: Duration) -> WorkerPlan {
    std::fs::create_dir_all(dirs.workspace()).expect("workspace");
    WorkerPlan {
        vm_dir: dirs.vm(),
        runtime_dir: dirs.runtime(),
        workspace_dir: dirs.workspace(),
        egress: EgressConfigInput {
            policy: EgressPolicy::None,
            allow_hosts: vec![],
            deny_hosts: vec![],
            allow_ports: vec![80, 443],
            allow_all: false,
            enable_mitm: false,
            secrets: vec![],
            upstream_proxy: None,
            upstream_no_proxy: None,
            // H-08 test-literal fix (P15 handoff): None = key absent; the
            // spec.ts defaults (256/0) are applied downstream. Production
            // ProxyConfig wiring stays P10/P11's.
            max_connections: None,
            rate_limit_per_min: None,
        },
        guest_ca_file: None,
        mitm_ca_dir: None,
        upstream_ca_file: None,
        forwards: vec![],
        boot_timeout: boot,
        stop_grace: grace,
        qmp_path: dirs.runtime().join("qmp.sock"),
        mux_path: dirs.runtime().join("mux.sock"),
        serial_path: dirs.runtime().join("serial.sock"),
        balloon: BalloonPlan {
            config: BalloonConfig {
                enabled: false,
                poll_ms: 15_000,
                step_mb: 256,
                host_low_watermark_pct: 25,
                host_high_watermark_pct: 10,
                guest_reserve_mb: 256,
                log_adjustments: false,
            },
            mem_mb: 4096,
            floor_mb: 512,
        },
    }
}

/// Spawn the fake on the plan's chardev paths and hand it to the assembly
/// through a launcher (the assembly spawns the "child" inside `start()`,
/// like the oracle spawns QEMU after pre-spawn setup).
fn harness(
    dirs: &Dirs,
    plan: WorkerPlan,
    configure: impl FnOnce(FakeQemuBuilder) -> FakeQemuBuilder,
) -> (VmAssembly, FakeQemuProbe) {
    let fake = FakeQemu::builder()
        .qmp_unix(dirs.runtime().join("qmp.sock"))
        .mux_unix(dirs.runtime().join("mux.sock"))
        .serial_unix(dirs.runtime().join("serial.sock"));
    let fake = configure(fake);
    let mut handle = Some(fake.spawn().expect("fake qemu spawn"));
    let probe = handle.as_ref().expect("fake present").probe();
    let launcher: ChildLauncher = Box::new(move |_facts| {
        let taken = handle.take().expect("launcher invoked once");
        Ok(Box::new(FakeChild {
            handle: Some(taken),
            killed: Arc::new(AtomicBool::new(false)),
        }) as Box<dyn QemuProcess>)
    });
    (VmAssembly::new(plan, launcher), probe)
}

fn read_last_exit(vm_dir: &Path) -> vb_model::json::Value {
    let text = std::fs::read_to_string(vm_dir.join("state").join("last-exit"))
        .expect("last-exit written");
    vb_model::json::parse(text.trim()).expect("last-exit json")
}

#[tokio::test]
async fn happy_boot_writes_artifacts_and_stops_via_mux_shutdown() {
    let dirs = Dirs::new("boot");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let (mut asm, probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let m = asm.milestones();
    assert!(m.spawn.is_some() && m.qmp.is_some());
    assert!(m.mux_hello.is_some(), "mux HELLO milestone");
    assert!(m.login.is_some(), "login milestone");
    assert!(asm.mux_ready());

    // proxy.token: 0600, all four fields, live ports.
    let token_raw = std::fs::read(dirs.vm().join("proxy.token")).expect("proxy.token");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dirs.vm().join("proxy.token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let token: vb_model::json::Value =
        vb_model::json::parse(&String::from_utf8_lossy(&token_raw)).expect("token json");
    assert!(!token.get("proxyToken").unwrap().as_str().unwrap().is_empty());
    assert!(!token.get("shareToken").unwrap().as_str().unwrap().is_empty());
    assert!(token.get("proxyPort").unwrap().as_f64().unwrap() > 0.0);
    assert!(token.get("sharePort").unwrap().as_f64().unwrap() > 0.0);
    assert_eq!(
        token.get("sharePort").unwrap().as_f64().unwrap() as u16,
        asm.share_addr().expect("share bound").port(),
        "proxy.token sharePort is the live listener"
    );

    // fw_cfg share-config.json: guest relay port + the share token.
    let share_cfg =
        std::fs::read_to_string(dirs.runtime().join("share-config.json")).expect("share-config");
    let sc: vb_model::json::Value = vb_model::json::parse(&share_cfg).expect("share cfg json");
    assert_eq!(sc.get("port").unwrap().as_f64().unwrap(), 8081.0);
    assert_eq!(
        sc.get("token").unwrap().as_str().unwrap(),
        token.get("shareToken").unwrap().as_str().unwrap()
    );

    // Unison mount-loss marker in the workspace.
    assert!(dirs.workspace().join(".valence-sync-marker").exists());

    // Share answers on loopback (401 without credentials).
    let mut sock = TcpStream::connect(asm.share_addr().unwrap())
        .await
        .expect("share reachable");
    sock.write_all(b"PROPFIND / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0u8; 64];
    let n = sock.read(&mut head).await.unwrap();
    assert!(String::from_utf8_lossy(&head[..n]).contains("401"), "got: {n}");

    // Stop: mux `shutdown` stream is the primary path (microvm rule).
    let reason = tokio::time::timeout(TEST_TIMEOUT, asm.stop())
        .await
        .expect("stop resolves");
    assert_eq!(reason, StopReason::UserStop);
    assert!(probe.mux_targets().iter().any(|t| t == "shutdown"));
    assert!(
        !probe.qmp_commands().iter().any(|c| c == "system_powerdown"),
        "QMP powerdown must not co-signal when mux delivered: {:?}",
        probe.qmp_commands()
    );
    let exit = probe.wait_for_exit(Duration::from_secs(5)).await;
    assert_eq!(exit.map(|e| e.reason), Some(ExitReason::MuxShutdown));

    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("kind").unwrap().as_str().unwrap(), "stopped");
    assert_eq!(rec.get("reason").unwrap().as_str().unwrap(), "user-stop");
}

#[tokio::test]
async fn qemu_death_during_boot_classifies_qemu_exit() {
    let dirs = Dirs::new("die");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(2));
    let (mut asm, _probe) = harness(&dirs, p, |f| {
        // Login never arrives; the "process" dies with code 1 mid-boot.
        f.login_after(Duration::from_secs(60))
            .die_after(Duration::from_millis(400), FakeExit::exit_code(1, ExitReason::DieAfter))
    });

    let err = tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect_err("boot must fail");
    assert!(err.message.contains("qemu exited unexpectedly"), "{}", err.message);
    match err.record {
        LastExit::Failed { failure, exit_code, .. } => {
            assert_eq!(failure, FailureKind::QemuExit);
            assert_eq!(exit_code, Some(1.0));
        }
        _ => panic!("expected failed record"),
    }
    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("failure").unwrap().as_str().unwrap(), "qemu-exit");
    assert_eq!(rec.get("exitCode").unwrap().as_f64().unwrap(), 1.0);
}

#[tokio::test]
async fn boot_timeout_classifies_and_tears_down_fast() {
    let dirs = Dirs::new("timeout");
    let p = plan(&dirs, Duration::from_millis(700), Duration::from_secs(2));
    let (mut asm, _probe) = harness(&dirs, p, |f| f.login_after(Duration::from_secs(60)));

    let err = tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect_err("boot must fail");
    match err.record {
        LastExit::Failed { failure, .. } => assert_eq!(failure, FailureKind::BootTimeout),
        _ => panic!("expected failed record"),
    }
    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("failure").unwrap().as_str().unwrap(), "boot-timeout");
    // Fast teardown force-stopped the child: the fake supervisor tears down
    // and removes its chardev sockets on kill (no exit is recorded for a
    // kill — the wrapper synthesizes it).
    for _ in 0..100 {
        if !dirs.runtime().join("mux.sock").exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("fast teardown did not kill the child (sockets still bound)");
}

#[tokio::test]
async fn stop_grace_expiry_kills_and_records_grace_timeout() {
    let dirs = Dirs::new("grace");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_millis(400));
    // poweroff disabled: the mux shutdown is delivered but the guest
    // ignores it → grace expiry → kill.
    let (mut asm, probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(false));

    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");
    let reason = tokio::time::timeout(TEST_TIMEOUT, asm.stop())
        .await
        .expect("stop resolves");
    assert_eq!(reason, StopReason::GraceTimeout);
    assert!(probe.mux_targets().iter().any(|t| t == "shutdown"));
    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("kind").unwrap().as_str().unwrap(), "stopped");
    assert_eq!(rec.get("reason").unwrap().as_str().unwrap(), "grace-timeout");
}

#[tokio::test]
async fn forward_socket_bridges_bytes_over_the_tunnel() {
    let dirs = Dirs::new("fwd");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.forwards = vec![ForwardConfig {
        name: Some("ssh".to_string()),
        guest_port: 22,
        host_port: None,
        protocol: Protocol::Tcp,
        host_ip: None,
        label: None,
    }];
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    // The fake guest mux echoes OPEN-accepted stream bytes back.
    let mut client = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::UnixStream::connect(dirs.runtime().join("ssh.sock")),
    )
    .await
    .expect("connect resolves")
    .expect("forward socket exists");
    client.write_all(b"hello-guest").await.unwrap();
    let mut buf = [0u8; 11];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut buf))
        .await
        .expect("echo resolves")
        .expect("echo bytes");
    assert_eq!(&buf, b"hello-guest");

    asm.stop().await;
}

#[tokio::test]
async fn stop_is_idempotent() {
    let dirs = Dirs::new("idem");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");
    let first = asm.stop().await;
    let second = asm.stop().await;
    assert_eq!(first, second);
}

// ---- H4 / M2 / M7 / W4-4 acceptance tests ----------------------------------

#[tokio::test]
async fn qmp_negotiation_precedes_commands_and_no_boot_balloon() {
    // H4: `qmp_capabilities` is submitted and settled before any command
    // (real QEMU rejects everything pre-negotiation). Balloon parity: the
    // oracle never inflates at boot — the QMP `balloon` value is the memory
    // the guest KEEPS, so a boot-time `set_balloon(floor)` shrank every
    // guest to the floor (live bug: 4 GiB spec → 331 MiB usable). With a
    // floor configured, no `balloon` command may be sent at all during
    // start (the Option B controller is a post-boot task in main.rs; the
    // assembly itself never touches the balloon).
    let dirs = Dirs::new("h4neg");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.balloon.floor_mb = 256;
    let (mut asm, probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let cmds = probe.qmp_commands();
    assert_eq!(
        cmds.first().map(String::as_str),
        Some("qmp_capabilities"),
        "negotiation must be the first QMP command ever sent: {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| c == "balloon"),
        "no balloon command may be sent at boot (oracle keeps the guest at full memMb): {cmds:?}"
    );
    asm.stop().await;
}

#[tokio::test]
async fn duplicate_forward_socket_names_fail_boot_like_oracle() {
    // M2: two forwards resolving to the same `<name>.sock` are a hard
    // config error (the oracle throws inside `startForwardSockets`); the
    // registry's duplicate check fires before anything binds.
    let dirs = Dirs::new("m2dup");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.forwards = vec![
        ForwardConfig {
            name: Some("ssh".to_string()),
            guest_port: 22,
            host_port: None,
            protocol: Protocol::Tcp,
            host_ip: None,
            label: None,
        },
        ForwardConfig {
            name: Some("ssh".to_string()),
            guest_port: 23,
            host_port: None,
            protocol: Protocol::Tcp,
            host_ip: None,
            label: None,
        },
    ];
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    let err = tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect_err("duplicate socket names must fail boot");
    assert!(
        err.message
            .contains("port-forwards: duplicate socket name \"ssh\""),
        "message must carry the registry duplicate error: {}",
        err.message
    );
    // Classification follows the oracle here: the QEMU process is alive
    // and the boot could not complete, so `fail_boot` records a failed
    // last-exit (BootTimeout when no child exit was observed).
    assert!(matches!(err.record, LastExit::Failed { .. }), "{:?}", err.record);
}

#[tokio::test]
async fn boot_with_upstream_no_proxy_wires_the_entries() {
    // M1: `upstreamNoProxy` is re-serialized and handed to the proxy
    // service (`ProxyConfig.no_proxy_entries`); a boot with a configured
    // set exercises the wiring end-to-end (behavioral no_proxy matching is
    // pinned by vb-egress-io's `no_proxy_entry_bypasses_upstream_chain`).
    let dirs = Dirs::new("m1wire");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.egress.upstream_proxy = Some(parse_upstream_proxy("http://127.0.0.1:9").expect("upstream"));
    p.egress.upstream_no_proxy = Some(UpstreamNoProxySet {
        wildcard: false,
        domains: vec!["corp.example".to_string()],
        ips: vec!["10.0.0.1".to_string()],
        cidrs: Vec::new(),
    });
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");
    // The proxy pre-spawn published its handle → the wiring ran cleanly.
    assert!(
        asm.proxy_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some(),
        "proxy must be published after pre-spawn"
    );
    asm.stop().await;
}

#[tokio::test]
async fn max_connections_from_plan_enforces_the_admission_limit() {
    // H-08: the validated `maxConnections` knob must reach the proxy
    // service (`ProxyConfig.max_connections`; absent key = the spec.ts
    // default 256, NOT vb-egress-io's internal 128). With
    // `max_connections: Some(1)` the first connection holds the only
    // admission slot and the second is refused with 503 at admission —
    // before auth and before the request head (H-03 ordering:
    // `run_explicit` accepts first), so a silent client holds the slot.
    let dirs = Dirs::new("h08max");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.egress.max_connections = Some(1);
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let proxy = asm
        .proxy_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("proxy published after pre-spawn");
    let addr = proxy.local_addr();

    // conn1: connect and hold the only admission slot with a partial
    // head (the bounded head read — 15 s — keeps the slot held).
    let mut hold = TcpStream::connect(addr).await.expect("conn1 connects");
    hold.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n")
        .await
        .unwrap();
    // Let conn1's admission land before conn2 arrives.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // conn2: over the limit → the 503 is written at admission and the
    // socket is torn down once the write pump drains.
    let mut c2 = TcpStream::connect(addr).await.expect("conn2 connects");
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), c2.read_to_end(&mut buf))
        .await
        .expect("the 503 arrives without waiting for the head timeout")
        .expect("socket readable");
    assert!(
        buf.starts_with(b"HTTP/1.1 503"),
        "expected the admission 503, got: {:?}",
        String::from_utf8_lossy(&buf)
    );

    drop(hold);
    asm.stop().await;
}

#[tokio::test]
async fn runtime_qemu_exit_is_watched_and_records_qemu_exit() {
    // C-07: after a successful boot the worker must watch the child's
    // death. An unrequested QEMU exit (crash, OOM kill — or the guest's
    // `poweroff`, which the oracle's StopReason has no variant for: every
    // unrequested exit takes the `fail()` path) must produce the honest
    // `failed/qemu-exit` last-exit, the teardown tail and a worker exit —
    // instead of a zombie holding worker.sock, forward sockets, proxy,
    // share and pidfile.
    //
    // Deterministic trigger: QMP `quit` (the fake records the exit and the
    // supervisor watch fires — no `die_after` timing race against boot).
    let dirs = Dirs::new("c07rt");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");
    assert_eq!(asm.phase_name(), "running");

    // The runtime watch resolves on the child's death…
    let watch = Box::pin(asm.wait_child_exit());
    // …triggered by a guest-side QMP quit: an UNREQUESTED exit (the worker
    // never asked to stop; the guest powers off on its own).
    let qmp = asm.qmp_io().expect("qmp connected");
    let _ = qmp.submit("quit", None, 2_000).await;
    let exit = tokio::time::timeout(Duration::from_secs(10), watch)
        .await
        .expect("wait_child_exit resolves on the unrequested exit");
    assert_eq!(exit, ChildExit { code: Some(0), signal: None });

    // Runtime classification mirrors the oracle's fail(): qemu-exit + the
    // exit code, oracle-worded message, failed phase, honest last-exit.
    let failure = asm.fail_runtime(exit).await;
    assert_eq!(
        failure.message,
        "qemu exited unexpectedly (code 0, signal none)"
    );
    match &failure.record {
        LastExit::Failed {
            failure: kind,
            exit_code,
            ..
        } => {
            assert_eq!(*kind, FailureKind::QemuExit);
            assert_eq!(*exit_code, Some(0.0));
        }
        other => panic!("expected a failed record, got {other:?}"),
    }
    assert_eq!(asm.phase_name(), "failed");
    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("kind").unwrap().as_str().unwrap(), "failed");
    assert_eq!(rec.get("failure").unwrap().as_str().unwrap(), "qemu-exit");
    assert_eq!(rec.get("exitCode").unwrap().as_f64().unwrap(), 0.0);
    // The teardown tail ran: the share listener is retired.
    assert!(asm.share_addr().is_none(), "teardown must retire the share");
}

#[tokio::test]
async fn serial_fanout_broadcasts_each_boot_byte_exactly_once() {
    // H-17: `SerialChannel::feed` emits the `Data` chunk AND the
    // `Line`/`LineOverflow` outcomes of that same chunk (the model
    // contract — line-framing consumers need `Line`); the hub forwarded
    // BOTH to `serial_tx`, duplicating every completed line on the
    // fan-out (each `vb attach` line twice). The fan-out is the oracle's
    // `serial:data` byte stream: `Data` only — every boot byte arrives
    // exactly once, in order.
    let dirs = Dirs::new("h17serial");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));

    // Subscribe BEFORE start: the hub begins broadcasting inside start(),
    // so this subscriber sees the whole boot output.
    let mut serial = asm.serial_events();
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    // The fake writes exactly the trail + the prompt (in that order) and
    // nothing after the prompt: wait (bounded) for the prompt to land,
    // then assert the concatenation byte-exact. The pre-fix hub
    // broadcast the completed line twice (Data + Line), so the
    // concatenation carried duplicates and failed this equality.
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !got.ends_with(b"sandbox login: ") {
            match serial.recv().await {
                Ok(bytes) => got.extend_from_slice(&bytes),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .await
    .expect("the full boot output arrives on the fan-out");
    assert_eq!(
        got,
        b"\r\nUbuntu 24.04.1 LTS\r\n\r\nsandbox login: ".to_vec(),
        "every boot byte must arrive exactly once, in order (H-17)"
    );

    // Quiet window: nothing else may be broadcast after the prompt (a
    // late duplicate frame would fail here even if the concatenation
    // above happened to line up).
    let quiet = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            match serial.recv().await {
                Ok(bytes) => panic!("unexpected extra serial bytes: {bytes:?}"),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "the fan-out must stay quiet after the boot output"
    );
    asm.stop().await;
}

#[tokio::test]
async fn mark_stopping_flips_vm_get_to_stopping_immediately() {
    // M-07: the SIGTERM/SIGINT arms must mark stopping before handing the
    // stop to the main task — otherwise `vm.get`/`vb ls` reports `running`
    // for the entire graceful-stop window (the phase only flips once
    // `graceful_stop` runs). A binary-level signal test is infeasible here
    // (the worker's `prepare()` gates need staged QEMU), so this pins the
    // contract the signal path relies on: with a live VM (phase Running,
    // QEMU alive, HELLO observed), `mark_stopping()` flips the derived
    // state to `stopping` and `status.stopInProgress` to true — exactly
    // what the `vm.stop` RPC handler already did before this fix.
    let dirs = Dirs::new("m07mark");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let egress_summary = EgressSummary::from_input(&p.egress);
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    let stop = Arc::new(StopSignal::default());
    let core = WorkerCore::new(
        dirs.vm(),
        asm.child_slot(),
        asm.bridge_slot(),
        asm.mux_ready_rx(),
        asm.serial_fanout(),
        asm.serial_input(),
        cmd_tx,
        Arc::clone(&stop),
        egress_summary,
        asm.condition_sink(),
        asm.mux_streams(),
        asm.proxy_slot(),
    );
    core.set_phase(WorkerPhase::Running);

    // Before the mark: a live VM reports `running`.
    let get = core.vm_get();
    assert_eq!(
        get.get("state").unwrap().get("state").unwrap().as_str().unwrap(),
        "running"
    );
    assert!(
        !get.get("status").unwrap().get("stopInProgress").unwrap().as_bool().unwrap()
    );

    // The mark (what the signal arms now call before `stop.request()`):
    // an immediate `stopping` + `stopInProgress: true`.
    core.mark_stopping();
    let get = core.vm_get();
    assert_eq!(
        get.get("state").unwrap().get("state").unwrap().as_str().unwrap(),
        "stopping",
        "a signal-triggered stop must not report `running` for the grace window"
    );
    assert!(get.get("status").unwrap().get("stopInProgress").unwrap().as_bool().unwrap());

    asm.stop().await;
}

#[tokio::test]
async fn stop_during_boot_breaks_the_wait_and_stops_cleanly() {
    // W4-4: a stop request races the boot future; it must win immediately
    // (login is deferred 60 s — the old code deferred the stop that long),
    // and the §5 stop ladder then closes the partially-started assembly
    // with a clean UserStop, exactly like the oracle's stop-during-boot.
    let dirs = Dirs::new("w44");
    let p = plan(&dirs, Duration::from_secs(30), Duration::from_secs(5));
    let (mut asm, _probe) = harness(&dirs, p, |f| {
        f.login_after(Duration::from_secs(60)).poweroff_on_shutdown(true)
    });

    let stop = Arc::new(StopSignal::default());
    {
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.request();
        });
    }
    let raced = tokio::time::timeout(
        Duration::from_secs(5),
        race_start_with_stop(asm.start(), &stop),
    )
    .await
    .expect("race resolves far below the boot timeout");
    assert!(
        matches!(raced, StartRace::StopRequested),
        "stop must break the boot wait promptly: {raced:?}"
    );

    // Same ladder the worker's main task runs after the race:
    let reason = tokio::time::timeout(TEST_TIMEOUT, asm.stop())
        .await
        .expect("stop resolves within grace");
    assert_eq!(reason, StopReason::UserStop, "mid-boot stop is a user stop");
    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("kind").unwrap().as_str().unwrap(), "stopped");
    assert_eq!(rec.get("reason").unwrap().as_str().unwrap(), "user-stop");
}

#[tokio::test]
async fn stop_during_boot_force_stops_promptly_without_grace_wait() {
    // M-12: a stop while the guest is still booting must terminate QEMU
    // promptly. The pre-fix code still ran the graceful ladder — the
    // (pointless) mux shutdown / QMP powerdown plus a wait of the full
    // grace (here 60 s) — before killing. During boot there is no final
    // unison flush to protect (the host dir is canonical; the initial
    // pull only reads from the host) and microvm QMP powerdown is a
    // no-op, so this port force-stops directly: a deliberate deviation
    // from the oracle's doStop `!wasRunning` branch, documented at the
    // stop ladder in assembly.rs.
    let dirs = Dirs::new("m12boot");
    let p = plan(&dirs, Duration::from_secs(30), Duration::from_secs(60));
    let (mut asm, probe) = harness(&dirs, p, |f| {
        f.login_after(Duration::from_secs(60)).poweroff_on_shutdown(false)
    });

    let stop = Arc::new(StopSignal::default());
    {
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.request();
        });
    }
    let raced = tokio::time::timeout(
        Duration::from_secs(5),
        race_start_with_stop(asm.start(), &stop),
    )
    .await
    .expect("race resolves far below the boot timeout");
    assert!(
        matches!(raced, StartRace::StopRequested),
        "stop must break the boot wait promptly: {raced:?}"
    );

    // The M-12 contract: the stop resolves promptly instead of waiting
    // out the 60 s grace (pre-fix: this times out).
    let reason = tokio::time::timeout(Duration::from_secs(5), asm.stop())
        .await
        .expect("stop-during-boot must not wait out the grace period (M-12)");
    assert_eq!(reason, StopReason::UserStop, "mid-boot stop is a user stop");

    // No pointless shutdown dance during boot: the graceful ladder
    // (mux shutdown stream / QMP powerdown) is skipped entirely.
    assert!(
        !probe.qmp_commands().iter().any(|c| c == "system_powerdown"),
        "boot-mode stop must not send QMP powerdown: {:?}",
        probe.qmp_commands()
    );
    assert!(
        !probe.mux_targets().iter().any(|t| t == "shutdown"),
        "boot-mode stop must not open the shutdown stream: {:?}",
        probe.mux_targets()
    );

    // The child was force-killed: the SIGKILL exit is recorded (the fake
    // synthesizes it on force_stop; the supervisor watch is set before
    // `force_stop()` replies — deterministic, no socket polling).
    let child = asm
        .child_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("child was spawned");
    assert_eq!(
        child.exit(),
        Some(ChildExit { code: None, signal: Some(9) }),
        "boot-mode stop must force-kill the child"
    );

    let rec = read_last_exit(&dirs.vm());
    assert_eq!(rec.get("kind").unwrap().as_str().unwrap(), "stopped");
    assert_eq!(rec.get("reason").unwrap().as_str().unwrap(), "user-stop");
}

#[tokio::test]
async fn timed_out_forward_open_records_mux_open_failed_condition() {
    // M7 + W2-F6: an open accepted while no tunnel is up is bounded by the
    // forward-open deadline (~30 s, oracle `openStream(target, 30_000)`)
    // instead of hanging forever, and the timeout records the oracle's
    // `MUX_OPEN_FAILED` condition (name "port-forward"); the client is
    // dropped after.
    let dirs = Dirs::new("m7fail");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.forwards = vec![ForwardConfig {
        name: Some("ssh".to_string()),
        guest_port: 22,
        host_port: None,
        protocol: Protocol::Tcp,
        host_ip: None,
        label: None,
    }];
    let (mut asm, probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let sink = asm.condition_sink();
    assert!(sink.is_empty(), "no conditions before the open failure");

    // Kill the tunnel: the fake's mux listener is gone, so the host mux
    // thread stops re-dialing and `ready` never flips again. A client
    // accepted now blocks on the tunnel gate — bounded by the deadline.
    probe.kill();
    // Wait for the fake's teardown (socket removal happens after the fake's
    // session closes, i.e. after the host pump already saw EOF) so the
    // connect below cannot beat the ready-watch flip.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !dirs.runtime().join("mux.sock").exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake removes the mux socket on kill");
    let _client = tokio::net::UnixStream::connect(dirs.runtime().join("ssh.sock"))
        .await
        .expect("forward socket accepts after tunnel death");

    let recorded = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let conds = sink.snapshot();
            if conds.iter().any(|c| c.code == MUX_OPEN_FAILED) {
                return conds;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("MUX_OPEN_FAILED within the bounded open deadline");
    let condition = recorded
        .iter()
        .find(|c| c.code == MUX_OPEN_FAILED)
        .expect("condition present");
    assert_eq!(condition.name, "port-forward");
    // The tunnel was killed just before the open, so either failure path is
    // legitimate: the bounded-open deadline wins (assembly.rs) or the killed
    // channel's teardown beats it (the host-side mux service's `Closed` — an
    // open waiting on a dead channel reports "mux channel closed before the
    // open was confirmed"). What must never vary is the forward label.
    let message_ok = ["open deadline exceeded", "mux channel closed before the open was confirmed"]
        .iter()
        .any(|tail| {
            condition
                .message
                .contains(&format!("ssh→guest:22: stream open failed: {tail}"))
        });
    assert!(
        message_ok,
        "message must name the forward and one of the two open-failure causes: {}",
        condition.message
    );
}

#[tokio::test]
async fn mux_stream_counter_tracks_live_worker_streams() {
    // M7 `selfStats.muxStreams`: a successfully opened worker-side stream
    // counts for its whole lifetime (the guard drops with the stream).
    let dirs = Dirs::new("m7cnt");
    let mut p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    p.forwards = vec![ForwardConfig {
        name: Some("ssh".to_string()),
        guest_port: 22,
        host_port: None,
        protocol: Protocol::Tcp,
        host_ip: None,
        label: None,
    }];
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let streams = asm.mux_streams();
    assert_eq!(streams.load(Ordering::SeqCst), 0, "no streams yet");

    let client = tokio::net::UnixStream::connect(dirs.runtime().join("ssh.sock"))
        .await
        .expect("forward socket exists");
    // The open completes and the counter increments while the stream lives.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if streams.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("counter reaches 1 while the stream is open");

    drop(client);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if streams.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("counter returns to 0 when the stream is gone");
    asm.stop().await;
}

#[tokio::test]
async fn vm_get_reports_conditions_egress_stats_and_self_stats() {
    // M7 `vm.get`: conditions (bounded sink), `egressStats` (present once
    // the proxy pre-spawned), and `selfStats.muxStreams`/`proxyConnections`
    // — all oracle-shaped and JSON-additive.
    let dirs = Dirs::new("m7get");
    let p = plan(&dirs, Duration::from_secs(10), Duration::from_secs(5));
    let egress_summary = EgressSummary::from_input(&p.egress);
    let (mut asm, _probe) = harness(&dirs, p, |f| f.poweroff_on_shutdown(true));
    tokio::time::timeout(TEST_TIMEOUT, asm.start())
        .await
        .expect("boot resolves")
        .expect("boot ok");

    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    let stop = Arc::new(StopSignal::default());
    let core = WorkerCore::new(
        dirs.vm(),
        asm.child_slot(),
        asm.bridge_slot(),
        asm.mux_ready_rx(),
        asm.serial_fanout(),
        asm.serial_input(),
        cmd_tx,
        Arc::clone(&stop),
        egress_summary,
        asm.condition_sink(),
        asm.mux_streams(),
        asm.proxy_slot(),
    );
    core.record_condition("boot", "TEST_CONDITION", "unit-test condition");

    let get = core.vm_get();
    let status = get.get("status").expect("status object");
    let Value::Arr(conditions) = status.get("conditions").expect("conditions field") else {
        panic!("conditions must be an array");
    };
    assert_eq!(conditions.len(), 1);
    let c = &conditions[0];
    assert_eq!(c.get("name").unwrap().as_str().unwrap(), "boot");
    assert_eq!(c.get("code").unwrap().as_str().unwrap(), "TEST_CONDITION");
    assert_eq!(
        c.get("message").unwrap().as_str().unwrap(),
        "unit-test condition"
    );
    assert!(c.get("at").unwrap().as_f64().unwrap() > 0.0);

    let egress = status.get("egressStats").expect("egressStats after pre-spawn");
    assert_eq!(
        egress.get("activeConnections").unwrap().as_f64().unwrap(),
        0.0
    );
    assert!(
        matches!(egress.get("hosts"), Some(Value::Obj(_))),
        "hosts counters stay an empty object (additive shape)"
    );

    let self_stats = status.get("selfStats").expect("selfStats");
    assert_eq!(self_stats.get("muxStreams").unwrap().as_f64().unwrap(), 0.0);
    assert_eq!(
        self_stats.get("proxyConnections").unwrap().as_f64().unwrap(),
        0.0
    );
    asm.stop().await;
}
