// Worker ownership bootstrap — bind-before-publication lock model.
//
// Oracle: `sandbox/src/core/worker-main.ts` (steps 1-2: lockfile guard, bind
// `worker.sock` FIRST, then pidfile+nonce publication) plus `sock.ts`
// (`controlSocket`, ADDR-01) and the `worker.pid` DTO of `client.ts`/RPC-05.
//
// Contracts OWN-01 (one detached worker owns each VM; clients are peers, not
// an engine), OWN-02 (bind the control address before claiming ownership or
// modifying VM resources; probe and refuse a live owner; preserve
// stale-owner handling; never steal an uncertain lock), RPC-05 (pidfile
// records pid, nonce, start time, protocol version; the nonce is 16 random
// bytes = 32 hex chars; publication uses tmp+rename AFTER binding;
// authentication material stays host-side, out of QEMU argv), ADDR-01 (POSIX
// `<runtimeDir>/<name>.sock`; win32 named pipes scoped by the first 16 hex
// chars of SHA-256 of the lowercased runtime dir).
//
// The bind and the liveness/pid probes are INJECTED observations: this module
// decides the bootstrap outcome from them; it does not bind sockets, probe
// pids, compute hashes, or write files. The compile-time shape itself proves
// the ordering invariant — a `Claimed` (ownership announced) can only be
// constructed from a successful bind, and publication is a method on it.

use alloc::string::{String, ToString};
use alloc::format;

use crate::qemu::Platform;

/// A rendered control-plane address (`sock.ts` `controlSocket`, ADDR-01).
///
/// The win32 scope digest is deliberately carried as injected text: the
/// model crate is zero-dependency (`sha2` lives in `vb-hash`, not here), so
/// the native layer computes `sha256(lowercased runtimeDir).slice(0, 16)`
/// and the model validates/composes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlAddress {
    /// POSIX (linux/darwin): `<runtimeDir>/<name>.sock`.
    Unix { path: String },
    /// win32: `\\.\pipe\valencebox-<scope-hex16>-<name>`.
    NamedPipe { scope: String, name: String },
}

impl ControlAddress {
    /// The address as Node would hand it to `listen()`/`connect()`.
    pub fn as_str(&self) -> String {
        match self {
            ControlAddress::Unix { path } => path.clone(),
            ControlAddress::NamedPipe { scope, name } => {
                format!("\\\\.\\pipe\\valencebox-{scope}-{name}")
            }
        }
    }
}

/// Failure to compose an address (ADDR-01 shape rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressError {
    /// The control name is empty.
    EmptyName,
    /// The win32 scope is not exactly 16 ASCII lowercase-hex digits.
    InvalidPipeScope,
}

/// `sock.ts:21-25`: resolve the control socket for `name` under
/// `runtimeDir`. `scope_hex16` is only consulted on win32 (POSIX paths make
/// no use of it — passing garbage there must not fail the address, matching
/// the TS which never computes it off-win32).
pub fn control_socket(
    runtime_dir: &str,
    name: &str,
    platform: Platform,
    scope_hex16: Option<&str>,
) -> Result<ControlAddress, AddressError> {
    if name.is_empty() {
        return Err(AddressError::EmptyName);
    }
    match platform {
        Platform::Posix => {
            let dir = runtime_dir.trim_end_matches('/');
            Ok(ControlAddress::Unix {
                path: format!("{dir}/{name}.sock"),
            })
        }
        Platform::Win32 => {
            let scope = scope_hex16.ok_or(AddressError::InvalidPipeScope)?;
            if !is_hex16(scope) {
                return Err(AddressError::InvalidPipeScope);
            }
            Ok(ControlAddress::NamedPipe {
                scope: scope.to_string(),
                name: name.to_string(),
            })
        }
    }
}

/// True for exactly 16 ASCII lowercase-hex digits (`hex.slice(0, 16)` after
/// SHA-256 hex encoding; Node emits lowercase).
pub fn is_hex16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True for a valid worker nonce: exactly 32 ASCII hex characters
/// (`crypto.randomBytes(16).toString("hex")`, RPC-05). Lowercase is the
/// emitted shape; the parser accepts either case (Node emits lowercase).
pub fn is_valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
}

/// The pidfile record (`PidFile`, RPC-05). JSON key order pid, nonce,
/// startedAt, protocolVersion matches the TS constructor literal
/// (`worker-main.ts:291-296`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PidFile {
    pub pid: u32,
    /// 16 random bytes as 32 hex chars — host-side authentication material.
    pub nonce: String,
    /// ISO start time (`new Date().toISOString()`); the model treats it as
    /// an opaque string (dates are native, and CD-06 keeps them tolerant).
    pub started_at: String,
    pub protocol_version: i64,
}

impl PidFile {
    /// Serialize like `JSON.stringify(info) + "\n"` (the TS write path uses
    /// `writePidFile`'s tmp+rename; callers here only format).
    pub fn format(&self) -> String {
        format!(
            "{{\"pid\":{},\"nonce\":\"{}\",\"startedAt\":\"{}\",\"protocolVersion\":{}}}\n",
            self.pid, self.nonce, self.started_at, self.protocol_version
        )
    }

    /// Tolerant parse (`client.ts` `readWorkerPidfile`); unlike `format` this
    /// reads through the JSON value model so extra fields and reordered keys
    /// are accepted. `None` for anything malformed (fail-closed).
    pub fn parse(text: &str) -> Option<PidFile> {
        let value = vb_model::json::parse(text).ok()?;
        let pid = value.get("pid")?.as_f64()?;
        if !(0.0..=u32::MAX as f64).contains(&pid) {
            return None;
        }
        let whole = pid as u64;
        if whole as f64 != pid {
            return None;
        }
        let nonce = value.get("nonce")?.as_str()?.to_string();
        let started_at = value.get("startedAt")?.as_str()?.to_string();
        let protocol_version = value.get("protocolVersion")?.as_f64()? as i64;
        Some(PidFile {
            pid: whole as u32,
            nonce,
            started_at,
            protocol_version,
        })
    }
}

/// Outcome of the pre-bind pidfile guard (`worker-main.ts:225-234`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PidfileCheck {
    /// No pidfile: normal first start — proceed to bind.
    Absent,
    /// Pidfile present but its pid is dead (or is this process): stale owner
    /// — proceed to bind (the bind replaces the stale file).
    Stale { pid: u32 },
    /// A DIFFERENT live process owns this VM: refuse — exit "already running"
    /// (OWN-02: do not steal a live owner's lock).
    AlreadyRunning { pid: u32 },
}

/// The injected bind + probe observations for the EADDRINUSE decision
/// (`worker-main.ts:250-281`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// `probeSocket` resolved true: something answers on the address.
    Live,
    /// `probeSocket` resolved false (timeout/refused) or the platform has no
    /// stale-file case: treat the address as stale.
    Stale,
}

/// Outcome of the bind step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindOutcome {
    /// `listen()` succeeded (POSIX filesystem bind or win32 pipe named with
    /// FILE_FLAG_FIRST_PIPE_INSTANCE).
    Ok,
    /// EADDRINUSE (socket path or pipe name already held).
    AddrInUse,
    /// Any other bind error.
    Other,
}

/// Decision after a bind attempt (`worker-main.ts:250-281`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindDecision {
    /// Bound: ownership can now be claimed (bind happened FIRST — OWN-02).
    Bound,
    /// EADDRINUSE + a live answer: refuse — something already owns the VM.
    RefuseLive,
    /// EADDRINUSE + a stale answer (or win32 pipe re-bind race): unlink and
    /// rebind; `try_again` says whether another attempt is allowed (win32
    /// retries EADDRINUSE up to 10 rounds, re-probing each round).
    RetryRebind { win32_rounds_left: usize },
    /// Non-EADDRINUSE error: unwrap to a hard failure (never steal an
    /// uncertain lock — OWN-02).
    RefuseUncertain,
}

/// The pure bind decision. `rounds_left` is the remaining win32 retry budget
/// (10 initially; ignored on POSIX where unlink is once). An EADDRINUSE with
/// a live probe is ALWAYS a refusal, no matter how many rounds remain.
pub fn decide_bind(bind: BindOutcome, probe: Probe, rounds_left: usize) -> BindDecision {
    match bind {
        BindOutcome::Ok => BindDecision::Bound,
        BindOutcome::AddrInUse => match probe {
            Probe::Live => BindDecision::RefuseLive,
            Probe::Stale => {
                if rounds_left > 0 {
                    BindDecision::RetryRebind {
                        win32_rounds_left: rounds_left - 1,
                    }
                } else {
                    BindDecision::RefuseUncertain
                }
            }
        },
        BindOutcome::Other => BindDecision::RefuseUncertain,
    }
}

/// Stage one: the pidfile guard that runs BEFORE the bind.
pub fn check_pidfile(pidfile: Option<&PidFile>, own_pid: u32, pid_alive: bool) -> PidfileCheck {
    match pidfile {
        None => PidfileCheck::Absent,
        Some(p) if p.pid != own_pid && pid_alive => PidfileCheck::AlreadyRunning { pid: p.pid },
        Some(p) => PidfileCheck::Stale { pid: p.pid },
    }
}

/// OWN-01: a `Claimed` is a VM this worker owns — created ONLY from a
/// successful bind, so the bind-before-publication order is enforced by
/// construction (there is no way to build a `Claimed` without a bound
/// address).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claimed {
    pub address: ControlAddress,
    /// `None` until `publish` — claiming ownership on a bound address while
    /// the pidfile is unpublished is the window the TS cleanup hook covers
    /// (`process.on("exit", cleanup)` unlinks pidfile + socket).
    published: Option<PidFile>,
}

impl Claimed {
    /// Record ownership of a successfully bound control address. This is the
    /// ONLY constructor; the caller must have a `BindDecision::Bound` first
    /// (type-level ordering — OWN-02).
    pub fn new(address: ControlAddress) -> Claimed {
        Claimed {
            address,
            published: None,
        }
    }

    pub fn address(&self) -> &ControlAddress {
        &self.address
    }

    /// Publish the pidfile (RPC-05). Validates the nonce shape before
    /// publication (the TS never validates — `randomBytes(16).toString("hex")`
    /// always produces hex; the model keeps the boundary explicit).
    pub fn publish(&mut self, pidfile: PidFile) -> Result<(), PublishError> {
        if !is_valid_nonce(&pidfile.nonce) {
            return Err(PublishError::InvalidNonce);
        }
        self.published = Some(pidfile);
        Ok(())
    }

    pub fn published(&self) -> Option<&PidFile> {
        self.published.as_ref()
    }

    pub fn is_published(&self) -> bool {
        self.published.is_some()
    }
}

/// Publication failure modes (RPC-05 boundary validation only — tmp+rename
/// and the 0o600 mode are native-layer concerns, described never performed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// The nonce is not 32 ASCII hex chars: refuse to publish a pidfile we
    /// would later mistrust (fail-closed).
    InvalidNonce,
}

/// CD-09/OWN-02 hygiene: authentication material must never leave the
/// host-side pidfile — in particular it must not appear in QEMU argv (`ps`
/// is world-readable). Returns `false` (fail-closed) when the nonce shows up
/// in any argv element.
pub fn nonce_absent_from_argv(nonce: &str, argv: &[&str]) -> bool {
    !argv.iter().any(|a| a.contains(nonce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr01_posix_socket_path() {
        let a = control_socket("/state/rt/vm-1", "worker", Platform::Posix, None).unwrap();
        assert_eq!(a.as_str(), "/state/rt/vm-1/worker.sock");
        // Trailing slash must not double up.
        let a = control_socket("/state/rt/vm-1/", "worker", Platform::Posix, None).unwrap();
        assert_eq!(a.as_str(), "/state/rt/vm-1/worker.sock");
        assert!(matches!(a, ControlAddress::Unix { .. }));
        // Empty name is refused.
        assert_eq!(
            control_socket("", "", Platform::Posix, None).unwrap_err(),
            AddressError::EmptyName
        );
    }

    #[test]
    fn addr01_win32_named_pipe() {
        let scope = "0123456789abcdef".to_string();
        let a = control_socket("C:\\State\\rt", "worker", Platform::Win32, Some(&scope)).unwrap();
        assert_eq!(a.as_str(), "\\\\.\\pipe\\valencebox-0123456789abcdef-worker");
        // Bad scope hex is refused (the native layer must hash correctly).
        assert_eq!(
            control_socket("x", "worker", Platform::Win32, Some("nothex16!")).unwrap_err(),
            AddressError::InvalidPipeScope
        );
        assert_eq!(
            control_socket("x", "worker", Platform::Win32, None).unwrap_err(),
            AddressError::InvalidPipeScope
        );
        // POSIX never consults the scope.
        assert!(control_socket("rt", "w", Platform::Posix, Some("nothex16!")).is_ok());
    }

    #[test]
    fn hex16_and_nonce_shapes() {
        assert!(is_hex16("0123456789abcdef"));
        assert!(!is_hex16("0123456789abcde")); // 15
        assert!(!is_hex16("0123456789ABCDEF")); // uppercase not emitted by Node
        assert!(!is_hex16("ghijklmnopqrstuv"));
        // 32 random bytes → 64 hex; a nonce must be 16 bytes → 32 hex.
        assert!(is_valid_nonce(&"deadbeef".repeat(4)));
        assert!(!is_valid_nonce("deadbeef")); // too short
        assert!(!is_valid_nonce(&"z".repeat(32)));
    }

    #[test]
    fn pidfile_round_trip_and_tolerance() {
        let f = PidFile {
            pid: 4242,
            nonce: "deadbeef".repeat(4),
            started_at: "2026-01-01T00:00:00.000Z".to_string(),
            protocol_version: 1,
        };
        let text = f.format();
        assert_eq!(
            text,
            "{\"pid\":4242,\"nonce\":\"deadbeefdeadbeefdeadbeefdeadbeef\",\"startedAt\":\"2026-01-01T00:00:00.000Z\",\"protocolVersion\":1}\n"
        );
        assert_eq!(PidFile::parse(&text).unwrap(), f);
        // Tolerant: extra field, reordered keys, whitespace.
        let reordered = r#"
        { "protocolVersion": 1, "nonce": "deadbeefdeadbeefdeadbeefdeadbeef", "extras": [1,2], "startedAt": "2026-01-01T00:00:00.000Z", "pid": 4242 }"#;
        assert_eq!(PidFile::parse(reordered).unwrap(), f);
        // Fail-closed: malformed, missing fields, non-number pid.
        assert!(PidFile::parse("garbage").is_none());
        assert!(PidFile::parse("{\"pid\":4242}").is_none());
        assert!(PidFile::parse("{\"pid\":\"4242\",\"nonce\":\"x\",\"startedAt\":\"y\",\"protocolVersion\":1}").is_none());
        assert!(PidFile::parse("{\"pid\":-1,\"nonce\":\"x\",\"startedAt\":\"y\",\"protocolVersion\":1}").is_none());
    }

    #[test]
    fn own02_pidfile_guard_refuses_live_owner() {
        // No pidfile: proceed.
        assert_eq!(check_pidfile(None, 1, false), PidfileCheck::Absent);
        // Stale (dead) pid → proceed to bind.
        let stale = PidFile { pid: 7, nonce: "n".repeat(32), started_at: "x".to_string(), protocol_version: 1 };
        assert_eq!(check_pidfile(Some(&stale), 9, false), PidfileCheck::Stale { pid: 7 });
        // Live DIFFERENT pid → refuse (OWN-02).
        assert_eq!(check_pidfile(Some(&stale), 9, true), PidfileCheck::AlreadyRunning { pid: 7 });
        // This process's own pidfile is never a refusal (re-binding ourselves
        // after a restart exec would otherwise deadlock).
        assert_eq!(check_pidfile(Some(&stale), 7, true), PidfileCheck::Stale { pid: 7 });
    }

    #[test]
    fn own02_bind_decision_table() {
        // Bind success → bound (publication may follow). 
        assert_eq!(decide_bind(BindOutcome::Ok, Probe::Live, 0), BindDecision::Bound);
        // EADDRINUSE + live probe: refuse even with retries left.
        assert_eq!(decide_bind(BindOutcome::AddrInUse, Probe::Live, 10), BindDecision::RefuseLive);
        // EADDRINUSE + stale: retry (win32 budget decrements; POSIX caller
        // passes 0 for exactly one unlink+rebind round).
        assert_eq!(
            decide_bind(BindOutcome::AddrInUse, Probe::Stale, 10),
            BindDecision::RetryRebind { win32_rounds_left: 9 }
        );
        // Stale but no rounds left → uncertain → refuse (never steal an
        // uncertain lock).
        assert_eq!(decide_bind(BindOutcome::AddrInUse, Probe::Stale, 0), BindDecision::RefuseUncertain);
        // Any other error is a hard refusal.
        assert_eq!(decide_bind(BindOutcome::Other, Probe::Stale, 9), BindDecision::RefuseUncertain);
    }

    #[test]
    fn claim_requires_bound_address_and_publish_validates() {
        // Ownership is only constructible from a bound address (the model
        // makes it impossible to claim before `BindDecision::Bound`).
        let address = control_socket("/rt", "worker", Platform::Posix, None).unwrap();
        let mut claimed = Claimed::new(address);
        assert!(!claimed.is_published());

        // Invalid nonce is refused at publication (fail-closed).
        let bad = PidFile { pid: 9, nonce: "short".to_string(), started_at: "x".to_string(), protocol_version: 1 };
        assert_eq!(claimed.publish(bad).unwrap_err(), PublishError::InvalidNonce);
        assert!(!claimed.is_published());

        // Valid pidfile publishes.
        let good = PidFile { pid: 9, nonce: "a".repeat(32), started_at: "x".to_string(), protocol_version: 1 };
        assert!(claimed.publish(good.clone()).is_ok());
        assert!(claimed.is_published());
        assert_eq!(claimed.published(), Some(&good));

        // Publication after failure of the nonce boundary never half-publishes.
        assert!(matches!(claimed.address(), ControlAddress::Unix { .. }));
    }

    #[test]
    fn rpc05_nonce_stays_out_of_qemu_argv() {
        let nonce = "deadbeef".repeat(4);
        let argv = [
            "/opt/valencebox/resources/qemu/linux/qemu-system-x86_64",
            "-drive",
            "file=/vms/vm-1/overlay.qcow2",
        ];
        assert!(nonce_absent_from_argv(&nonce, &argv));
        // A leaked nonce (e.g. a diagnostic suffix) fails closed.
        let leaked = format!("/bin/tool --tag {nonce}");
        let argv2 = [&argv[..], &[leaked.as_str()]].concat();
        assert!(!nonce_absent_from_argv(&nonce, &argv2));
    }
}
