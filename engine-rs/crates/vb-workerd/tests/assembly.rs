//! §3/§5 integration: the real `VmAssembly` against the `vb-workerd-testkit`
//! fake QEMU (QMP server + guest-role mux + serial login). No real QEMU,
//! no real registry — disposable temp dirs only.
//!
//! Coverage mirrors the design's test strategy: happy boot (milestones +
//! on-disk artifacts), QEMU death during boot (qemu-exit classification),
//! boot timeout (classification + fast teardown), the stop ladder (mux
//! shutdown primary, grace expiry → kill → grace-timeout), forward socket
//! bridging through the tunnel, and share reachability on loopback.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vb_egress::config::EgressConfigInput;
use vb_forwards::{ForwardConfig, Protocol};
use vb_model::domain::{EgressPolicy, FailureKind, StopReason};
use vb_model::dto::last_exit::LastExit;
use vb_workerd::assembly::{ChildLauncher, VmAssembly, WorkerPlan};
use vb_workerd::child::{ChildExit, QemuProcess};
use vb_workerd_testkit::{ExitReason, FakeExit, FakeQemu, FakeQemuBuilder, FakeQemuHandle, FakeQemuProbe};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Dirs {
    root: PathBuf,
}

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "vbwd-{}-{tag}-{n}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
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
        },
        guest_ca_file: None,
        forwards: vec![],
        boot_timeout: boot,
        stop_grace: grace,
        qmp_path: dirs.runtime().join("qmp.sock"),
        mux_path: dirs.runtime().join("mux.sock"),
        serial_path: dirs.runtime().join("serial.sock"),
        balloon_floor_mb: None,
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
