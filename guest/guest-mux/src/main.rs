// valencebox-mux: guest-side daemon for the strict-network mux tunnel.
//
// Speaks the framing protocol in docs/mux-protocol.md over the virtio-serial
// port named "mux" (/dev/virtio-ports/mux):
//   frame = [u32BE len][u8 type][u32BE streamId][payload]
//
// Role: bridges guest loopback TCP services to the host.
//  - Listens on 127.0.0.1:<proxy_port> (egress proxy relay) and
//    127.0.0.1:<share_port> (WebDAV share relay). Each accepted connection
//    opens a mux stream with target "proxy" / "share".
//  - Accepts host-initiated OPEN "fwd:<port>" streams and dials
//    127.0.0.1:<port> (e.g. SSH debug access).
//
// Flow control mirrors the host: each stream starts with MUX_WINDOW bytes of
// send credit; credit is granted back in MUX_CREDIT_BATCH chunks, only for
// bytes actually written into the destination socket.
//
// IMPORTANT: the virtio port and every socket are opened NON-BLOCKING and
// driven with poll(). Blocking reads on virtio-serial stall for seconds under
// load (see docs/NET-CONTAINMENT.md benchmarks).
//
// Zero external crates: poll/getsockopt/shutdown come from extern "C"
// declarations (libc is linked by std anyway); sockets use std with
// set_nonblocking, so the image build needs no network.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

// ---- libc externs (no crates) ----

mod sys {
    use std::os::raw::{c_int, c_uint, c_void};

    pub const POLLIN: i16 = 0x001;
    pub const POLLOUT: i16 = 0x004;
    pub const POLLERR: i16 = 0x008;
    pub const POLLHUP: i16 = 0x010;
    pub const POLLRDHUP: i16 = 0x2000;

    pub const SHUT_WR: c_int = 1;

    // Non-blocking connect + pending-connect completion (H-34).
    pub const SOCK_STREAM: c_int = 1;
    pub const SOCK_NONBLOCK: c_int = 0o4000; // Linux socket() flag bits
    pub const SOCK_CLOEXEC: c_int = 0o2000000;
    pub const EINPROGRESS: c_int = 115;
    pub const SOL_SOCKET: c_int = 1;
    pub const SO_ERROR: c_int = 4;

    // Linux netfilter original destination (include/uapi/linux/netfilter_ipv4.h)
    pub const SOL_IP: c_int = 0;
    pub const SO_ORIGINAL_DST: c_int = 80;
    pub const AF_INET: u16 = 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PollFd {
        pub fd: c_int,
        pub events: i16,
        pub revents: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct SockAddrIn {
        pub sin_family: u16,
        pub sin_port: u16,
        pub sin_addr: u32,
        pub sin_zero: [u8; 8],
    }

    pub type NfdsT = u64;

    unsafe extern "C" {
        pub fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: c_int) -> c_int;
        pub fn shutdown(fd: c_int, how: c_int) -> c_int;
        pub fn close(fd: c_int) -> c_int;
        pub fn socket(domain: c_int, typ: c_int, protocol: c_int) -> c_int;
        pub fn connect(
            sockfd: c_int,
            addr: *const SockAddrIn,
            addrlen: c_uint,
        ) -> c_int;
        pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        pub fn getsockopt(
            sockfd: c_int,
            level: c_int,
            optname: c_int,
            optval: *mut c_void,
            optlen: *mut c_uint,
        ) -> c_int;
    }
}

// ---- protocol constants (mirror src/main/mux-channel.ts) ----

const FRAME_HEADER_SIZE: usize = 9;
const MAX_FRAME_PAYLOAD: usize = 256 * 1024;

const MT_HELLO: u8 = 1;
const MT_OPEN: u8 = 2;
const MT_OPEN_OK: u8 = 3;
const MT_OPEN_FAIL: u8 = 4;
const MT_DATA: u8 = 5;
const MT_FIN: u8 = 6;
const MT_RESET: u8 = 7;
const MT_CREDIT: u8 = 8;
const MT_PING: u8 = 9;
const MT_PONG: u8 = 10;

// ---- tunnel-loss detector (design item 30) ----
// The daemon PINGs the host every PING_INTERVAL and tracks the last PONG.
// Sustained loss (3× the interval, mirroring the host-side contract) means
// the worker is gone while QEMU lives — POLLHUP on the virtio port is NOT
// relied upon (server=on,wait=off behavior is unverified; loss detection via
// PONG absence works regardless). On loss the configured action runs
// (v1: "poweroff"). The detector lives INSIDE the daemon and survives the
// Restart=always loop: an instance that never receives a PONG (host died
// before/at handshake, or the daemon restarted into a dead tunnel) fires
// after the wider startup grace instead.
const PING_INTERVAL_MS: u64 = 10_000;
const PONG_DEADLINE_FACTOR: u64 = 3;
/// Never-connected backstop: a healthy host PONGs within one interval of
/// daemon start (the worker is connected long before the guest reaches
/// multi-user.target), so 6× interval without any PONG is a dead tunnel.
const STARTUP_PONG_GRACE_MS: u64 = 60_000;

const MUX_WINDOW: u32 = 256 * 1024;
const MUX_CREDIT_BATCH: u32 = 64 * 1024;
const DATA_FRAME_CHUNK: usize = 64 * 1024;
// H-34/M14: bound the pending-connect table (a host flooding OPEN frames for
// black-holed targets must not grow it without limit) and give up on a
// connect that never completes so its fd is not pinned forever.
const MAX_PENDING_CONNECTS: usize = 64;
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
// M14: hard cap on the mux frame reassembly buffer (complete frames are
// ≤ MAX_FRAME_PAYLOAD; a peer streaming incomplete frames must not grow
// memory without bound) and a shrink threshold so a one-off burst does not
// pin the capacity once the buffer drains.
const MAX_IN_BUF_BYTES: usize = 8 * 1024 * 1024;
const IN_BUF_SHRINK_BYTES: usize = 4 * 1024 * 1024;

const DEFAULT_PROXY_PORT: u32 = 3128;
const DEFAULT_SHARE_PORT: u32 = 8081;
const DEFAULT_TPROXY_PORT: u32 = 3129;
const DEFAULT_DNS_PORT: u32 = 53;

const MUX_DEVICE: &str = "/dev/virtio-ports/mux";

// ---- Fake-DNS (RFC 2544 198.18.0.0/15) + SO_ORIGINAL_DST ----
//
// 198.18.0.0 is network, 198.18.0.1 is assigned to guest `lo` as the route
// source address, and 198.18.0.2..=198.19.255.254 (131,069 addresses) are
// handed out for A queries and mapped back to the queried hostname when a
// transparent TCP connection arrives on 127.0.0.1:<tproxy_port>.
const FAKE_DNS_BASE: u32 = 0xC612_0000; // 198.18.0.0
const FAKE_DNS_FIRST_OFFSET: u32 = 2;   // 198.18.0.2
const FAKE_DNS_LAST_OFFSET: u32 = 0x0001_FFFE; // 198.19.255.254
const FAKE_DNS_TTL_SECS: u32 = 60;

struct FakeDns {
    name_to_ip: HashMap<String, Ipv4Addr>,
    ip_to_name: HashMap<Ipv4Addr, String>,
    next_offset: u32,
}

impl FakeDns {
    fn new() -> Self {
        FakeDns {
            name_to_ip: HashMap::new(),
            ip_to_name: HashMap::new(),
            next_offset: FAKE_DNS_FIRST_OFFSET,
        }
    }

    fn resolve_or_alloc(&mut self, raw_name: &str) -> Ipv4Addr {
        let name = raw_name.trim_end_matches('.').to_ascii_lowercase();
        if name == "localhost" || name.ends_with(".localhost") {
            return Ipv4Addr::new(127, 0, 0, 1);
        }
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return ip;
        }
        if let Some(&ip) = self.name_to_ip.get(&name) {
            return ip;
        }
        let ip = Ipv4Addr::from(FAKE_DNS_BASE + self.next_offset);
        self.next_offset += 1;
        if self.next_offset > FAKE_DNS_LAST_OFFSET {
            self.next_offset = FAKE_DNS_FIRST_OFFSET;
        }
        if let Some(old_name) = self.ip_to_name.insert(ip, name.clone()) {
            self.name_to_ip.remove(&old_name);
        }
        self.name_to_ip.insert(name, ip);
        ip
    }

    fn lookup_ip(&self, ip: Ipv4Addr) -> Option<&str> {
        self.ip_to_name.get(&ip).map(|s| s.as_str())
    }

    /// Parse a raw UDP DNS query and build a DNS response packet.
    /// - `A` (qtype 1): returns a synthetic 198.18.x.y address.
    /// - `AAAA` (qtype 28) or other types: returns NOERROR with 0 answers
    ///   (NODATA) so dual-stack resolvers immediately use the IPv4 `A` record.
    fn handle_packet(&mut self, req: &[u8]) -> Option<Vec<u8>> {
        if req.len() < 12 {
            return None;
        }
        let flags = u16::from_be_bytes([req[2], req[3]]);
        if flags & 0x8000 != 0 {
            return None; // ignore responses
        }
        let qdcount = u16::from_be_bytes([req[4], req[5]]);
        if qdcount == 0 {
            return None;
        }
        let (qname, after_name) = parse_dns_qname(req, 12)?;
        if after_name + 4 > req.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([req[after_name], req[after_name + 1]]);
        let qclass = u16::from_be_bytes([req[after_name + 2], req[after_name + 3]]);
        let q_end = after_name + 4;

        let rd = flags & 0x0100;
        let resp_flags: u16 = 0x8000 | rd | 0x0080; // QR=1, RA=1, RCODE=0 (NOERROR)
        let include_a = qtype == 1 && (qclass == 1 || qclass == 255) && !qname.is_empty();
        let ancount: u16 = if include_a { 1 } else { 0 };

        let mut resp = Vec::with_capacity(q_end + 16);
        resp.extend_from_slice(&req[0..2]); // Transaction ID
        resp.extend_from_slice(&resp_flags.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
        resp.extend_from_slice(&ancount.to_be_bytes()); // ANCOUNT
        resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
        resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0
        resp.extend_from_slice(&req[12..q_end]); // Question section verbatim

        if include_a {
            let ip = self.resolve_or_alloc(&qname);
            resp.extend_from_slice(&0xC00Cu16.to_be_bytes()); // Name pointer to offset 12
            resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
            resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
            resp.extend_from_slice(&FAKE_DNS_TTL_SECS.to_be_bytes());
            resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH = 4
            resp.extend_from_slice(&ip.octets());
        }
        Some(resp)
    }
}

/// Parse a DNS question name starting at `start` (no compression pointers in
/// the single first question, RFC 1035 §4.1.2). Returns `(name, next_offset)`.
fn parse_dns_qname(pkt: &[u8], start: usize) -> Option<(String, usize)> {
    let mut pos = start;
    let mut labels: Vec<String> = Vec::new();
    loop {
        if pos >= pkt.len() {
            return None;
        }
        let len = pkt[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        if len & 0xC0 != 0 || pos + len > pkt.len() {
            return None;
        }
        let label = std::str::from_utf8(&pkt[pos..pos + len]).ok()?;
        labels.push(label.to_string());
        pos += len;
        if pos - start > 255 {
            return None;
        }
    }
    Some((labels.join("."), pos))
}

/// Query netfilter `SO_ORIGINAL_DST` on a redirected IPv4 TCP socket.
fn orig_dst_of(sock: &TcpStream) -> Option<SocketAddrV4> {
    let mut addr = sys::SockAddrIn::default();
    let mut len = std::mem::size_of::<sys::SockAddrIn>() as std::os::raw::c_uint;
    let rc = unsafe {
        sys::getsockopt(
            sock.as_raw_fd(),
            sys::SOL_IP,
            sys::SO_ORIGINAL_DST,
            (&mut addr as *mut sys::SockAddrIn).cast(),
            &mut len,
        )
    };
    if rc != 0 || addr.sin_family != sys::AF_INET {
        return None;
    }
    let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr));
    let port = u16::from_be(addr.sin_port);
    Some(SocketAddrV4::new(ip, port))
}

// ---- frame queue to the mux port ----

struct OutQueue {
    buf: Vec<u8>,
    pos: usize,
}

impl OutQueue {
    fn new() -> Self {
        OutQueue { buf: Vec::new(), pos: 0 }
    }
    fn push_frame(&mut self, typ: u8, id: u32, payload: &[u8]) {
        let start = self.buf.len();
        self.buf.resize(start + FRAME_HEADER_SIZE + payload.len(), 0);
        self.buf[start..start + 4].copy_from_slice(&((payload.len() as u32).to_be_bytes()));
        self.buf[start + 4] = typ;
        self.buf[start + 5..start + 9].copy_from_slice(&id.to_be_bytes());
        self.buf[start + 9..].copy_from_slice(payload);
    }
    fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }
    /// Write out as much as the fd accepts; compact when fully drained.
    fn flush(&mut self, fd: RawFd) -> io::Result<()> {
        while self.pos < self.buf.len() {
            // SAFETY: fd is a valid open file descriptor for the loop lifetime.
            match unsafe { unsafe_write(fd, &self.buf[self.pos..]) } {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "mux write zero")),
                Ok(n) => self.pos += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.buf.clear();
        self.pos = 0;
        if self.buf.capacity() > 4 * 1024 * 1024 {
            self.buf.shrink_to_fit();
        }
        Ok(())
    }
}

/// write(2) on a raw fd (needed for the mux File fd mid-loop). Direct syscall
/// so no `File` wrapper is constructed and dropped around the borrowed fd —
/// the previous `ManuallyDrop<File>` + `mem::forget` dance tripped
/// `clippy::forget_non_drop` (H-40) and was never actually needed.
unsafe fn unsafe_write(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: fd is a valid open descriptor for the call; buf is a valid slice.
    let n = unsafe { sys::write(fd, buf.as_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// read(2) on a raw fd.
unsafe fn unsafe_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: fd is a valid open descriptor for the call; buf is a valid slice.
    let n = unsafe { sys::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Holds the mux transport alive for the process lifetime (fd stays valid).
enum MuxHolder {
    Port(File),
    Tcp(TcpStream),
}

// ---- stream state ----

struct Stream {
    sock: TcpStream,
    /// Bytes received from the host, pending write into `sock`.
    out_buf: Vec<u8>,
    /// Host-granted send credit (bytes we may send in DATA frames).
    credit: u32,
    /// Bytes from `sock` already credited back to the host. u64: a single
    /// long-lived stream can pass more than 4 GiB (u32 would wrap).
    unacked: u64,
    /// Total bytes received from the host for this stream.
    received: u64,
    /// Waiting for OPEN_OK (no reads until the peer accepts).
    awaiting_ok: bool,
    /// Host half-closed (FIN received); stop writing to sock once drained.
    fin_from_host: bool,
    /// We sent FIN (sock EOF).
    fin_sent: bool,
}

impl Stream {
    fn shutdown_write(&self) {
        unsafe {
            sys::shutdown(self.sock.as_raw_fd(), sys::SHUT_WR);
        }
    }
}

/// Begin a non-blocking connect to 127.0.0.1:`port` (H-34).
///
/// Returns `Ok((fd, pending))`: `pending == true` means `connect(2)` returned
/// `EINPROGRESS` and the caller must watch the fd for `POLLOUT` then read
/// `SO_ERROR` to learn the outcome; `pending == false` means the socket is
/// already connected. On an immediate error the fd is closed and `Err` is
/// returned. This never blocks, so a stalled or unreachable port-forward target
/// cannot freeze the single-threaded poll loop (proxy/share/DNS/SSH and the
/// PING/PONG liveness traffic keep flowing).
fn start_connect_loopback(port: u16) -> io::Result<(RawFd, bool)> {
    // SAFETY: plain socket(2); the returned fd is validated immediately below.
    let fd = unsafe {
        sys::socket(
            sys::AF_INET as std::os::raw::c_int,
            sys::SOCK_STREAM | sys::SOCK_NONBLOCK | sys::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let addr = sys::SockAddrIn {
        sin_family: sys::AF_INET,
        sin_port: port.to_be(),
        sin_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        ..Default::default()
    };
    // SAFETY: fd is a valid socket; addr is a correctly-sized SockAddrIn.
    let rc = unsafe {
        sys::connect(fd, &addr, std::mem::size_of::<sys::SockAddrIn>() as std::os::raw::c_uint)
    };
    if rc == 0 {
        return Ok((fd, false));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(sys::EINPROGRESS) {
        return Ok((fd, true));
    }
    // Immediate failure (e.g. ECONNREFUSED on loopback): close and report.
    // SAFETY: fd is the socket we just opened and are now discarding.
    unsafe { sys::close(fd) };
    Err(e)
}

/// Read `SO_ERROR` on a socket (0 == success). Used to finalize a pending
/// non-blocking connect once poll() reports POLLOUT (H-34).
fn so_error(fd: RawFd) -> i32 {
    let mut err: std::os::raw::c_int = 0;
    let mut len = std::mem::size_of::<std::os::raw::c_int>() as std::os::raw::c_uint;
    // SAFETY: fd is a valid socket; err/len are valid out-params of the right size.
    let rc = unsafe {
        sys::getsockopt(
            fd,
            sys::SOL_SOCKET,
            sys::SO_ERROR,
            (&mut err as *mut std::os::raw::c_int).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        // getsockopt itself failed — report its errno as a connect error.
        return io::Error::last_os_error().raw_os_error().unwrap_or(-1);
    }
    err
}

fn main() {
    let code = run();
    std::process::exit(code);
}

fn run() -> i32 {
    // Port precedence: kernel cmdline > env (dev/test) > default.
    let proxy_port = cmdline_u32("valencebox.proxy_port")
        .or_else(|| std::env::var("VALENCEBOX_PROXY_PORT").ok()?.parse().ok())
        .unwrap_or(DEFAULT_PROXY_PORT);
    let share_port = cmdline_u32("valencebox.share_port")
        .or_else(|| std::env::var("VALENCEBOX_SHARE_PORT").ok()?.parse().ok())
        .unwrap_or(DEFAULT_SHARE_PORT);
    let tproxy_port = cmdline_u32("valencebox.tproxy_port")
        .or_else(|| std::env::var("VALENCEBOX_TPROXY_PORT").ok()?.parse().ok())
        .unwrap_or(DEFAULT_TPROXY_PORT);
    let dns_port_explicit = cmdline_u32("valencebox.dns_port")
        .or_else(|| std::env::var("VALENCEBOX_DNS_PORT").ok()?.parse().ok());
    let dns_port = dns_port_explicit.unwrap_or(DEFAULT_DNS_PORT);
    // Tunnel-loss contract (item 30): action + cadence are runtime
    // parameters, not constants — the host bakes valencebox.tunnel_loss on
    // the cmdline (item 27). Absent (dev hosts, older images) means log-only.
    let tunnel_loss = std::env::var("VALENCEBOX_TUNNEL_LOSS")
        .ok()
        .or_else(|| cmdline_str("valencebox.tunnel_loss"))
        .unwrap_or_default();
    let ping_interval_ms = std::env::var("VALENCEBOX_PING_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| cmdline_u32("valencebox.ping_interval_ms").map(|v| v as u64))
        .unwrap_or(PING_INTERVAL_MS);
    let loss_grace_ms = std::env::var("VALENCEBOX_TUNNEL_LOSS_GRACE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| cmdline_u32("valencebox.tunnel_loss_grace_ms").map(|v| v as u64))
        .unwrap_or(0);
    // Dev/test affordance: override target when connecting directly to
    // tproxy_listener without netfilter REDIRECT (e.g. "198.18.0.2:80" or "example.com:80").
    let tproxy_test_dst = std::env::var("VALENCEBOX_TPROXY_DEFAULT_DST").ok();

    // Dev/test affordance: VALENCEBOX_MUX_TCP=host:port connects to a TCP peer
    // instead of the virtio port, so the daemon can be integration-tested on a
    // build host against src/main/mux-channel.ts. Never set inside the VM.
    let mux_stream: Option<TcpStream> = match std::env::var("VALENCEBOX_MUX_TCP") {
        Ok(addr) => {
            let (host, port) = addr.rsplit_once(':').expect("VALENCEBOX_MUX_TCP must be host:port");
            let s = TcpStream::connect((host, port.parse::<u16>().expect("bad port"))).expect("mux TCP connect");
            s.set_nonblocking(true).expect("set_nonblocking");
            Some(s)
        }
        Err(_) => None,
    };

    let mux_holder: MuxHolder = match mux_stream {
        Some(s) => MuxHolder::Tcp(s),
        None => match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0o4000 | 0o2000000) // O_NONBLOCK | O_CLOEXEC
            .open(MUX_DEVICE)
        {
            Ok(f) => MuxHolder::Port(f),
            Err(e) => {
                eprintln!("valencebox-mux: cannot open {MUX_DEVICE}: {e}");
                return 1;
            }
        },
    };
    let mux_fd = match &mux_holder {
        MuxHolder::Tcp(s) => s.as_raw_fd(),
        MuxHolder::Port(f) => f.as_raw_fd(),
    };

    let proxy_listener = match TcpListener::bind(("127.0.0.1", proxy_port as u16)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("valencebox-mux: cannot bind 127.0.0.1:{proxy_port}: {e}");
            return 1;
        }
    };
    let share_listener = match TcpListener::bind(("127.0.0.1", share_port as u16)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("valencebox-mux: cannot bind 127.0.0.1:{share_port}: {e}");
            return 1;
        }
    };
    let tproxy_listener = match TcpListener::bind(("127.0.0.1", tproxy_port as u16)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("valencebox-mux: cannot bind tproxy 127.0.0.1:{tproxy_port}: {e}");
            return 1;
        }
    };
    let tproxy_bound_port = tproxy_listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(tproxy_port as u16);
    for l in [&proxy_listener, &share_listener, &tproxy_listener] {
        if let Err(e) = l.set_nonblocking(true) {
            eprintln!("valencebox-mux: set_nonblocking: {e}");
            return 1;
        }
    }

    let dns_sock: Option<UdpSocket> = if dns_port == 0 {
        None
    } else {
        match UdpSocket::bind(("127.0.0.1", dns_port as u16)) {
            Ok(s) => {
                if let Err(e) = s.set_nonblocking(true) {
                    eprintln!("valencebox-mux: dns set_nonblocking: {e}");
                    return 1;
                }
                Some(s)
            }
            Err(e) if dns_port_explicit.is_none() && e.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("valencebox-mux: skipping privileged DNS bind 127.0.0.1:{dns_port} ({e})");
                None
            }
            Err(e) => {
                eprintln!("valencebox-mux: cannot bind DNS 127.0.0.1:{dns_port}: {e}");
                return 1;
            }
        }
    };
    let mut fake_dns = FakeDns::new();

    let mut out = OutQueue::new();
    let mut in_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    // Guest streams use even ids.
    let mut next_id: u32 = 2;
    let mut streams: HashMap<u32, Stream> = HashMap::new();
    // H-34: stream id → (fd, started-at) of an in-flight non-blocking
    // connect. Finalized on POLLOUT via SO_ERROR; never blocks the poll loop.
    // M14: the timestamp feeds the CONNECT_TIMEOUT sweep.
    let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
    // Listener fd → mux target opened on accept.
    let mut relay_targets: HashMap<RawFd, &'static str> = HashMap::new();
    relay_targets.insert(proxy_listener.as_raw_fd(), "proxy");
    relay_targets.insert(share_listener.as_raw_fd(), "share");

    out.push_frame(MT_HELLO, 0, b"1");
    eprintln!(
        "valencebox-mux: started (proxy relay 127.0.0.1:{proxy_port}, share relay 127.0.0.1:{share_port}, tproxy 127.0.0.1:{tproxy_bound_port}, dns {})",
        dns_sock
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.to_string())
            .unwrap_or_else(|| "disabled".to_string()),
    );

    let mut mux_read_buf = vec![0u8; 256 * 1024];
    let mut sock_read_buf = vec![0u8; 64 * 1024];
    let mut dns_buf = [0u8; 2048];
    // Tunnel-loss detector state (item 30).
    let ping_every = std::time::Duration::from_millis(ping_interval_ms);
    let pong_deadline = std::time::Duration::from_millis(ping_interval_ms.saturating_mul(PONG_DEADLINE_FACTOR));
    let startup_grace = std::time::Duration::from_millis(STARTUP_PONG_GRACE_MS);
    let loss_grace = std::time::Duration::from_millis(loss_grace_ms);
    let mut next_ping = Instant::now();
    let mut last_pong = Instant::now();
    let mut ever_pong = false;
    let mut loss_since: Option<Instant> = None;
    loop {
        // ---- build poll set ----
        let mut pollfds: Vec<sys::PollFd> = Vec::with_capacity(6 + streams.len());
        let mut mux_events = sys::POLLIN;
        if !out.is_empty() {
            mux_events |= sys::POLLOUT;
        }
        pollfds.push(sys::PollFd { fd: mux_fd, events: mux_events, revents: 0 });
        pollfds.push(sys::PollFd { fd: proxy_listener.as_raw_fd(), events: sys::POLLIN, revents: 0 });
        pollfds.push(sys::PollFd { fd: share_listener.as_raw_fd(), events: sys::POLLIN, revents: 0 });
        pollfds.push(sys::PollFd { fd: tproxy_listener.as_raw_fd(), events: sys::POLLIN, revents: 0 });
        let dns_poll_idx = if let Some(ref ds) = dns_sock {
            let idx = pollfds.len();
            pollfds.push(sys::PollFd { fd: ds.as_raw_fd(), events: sys::POLLIN, revents: 0 });
            Some(idx)
        } else {
            None
        };
        let stream_poll_base = pollfds.len();

        // (fd, stream_id) parallel table for stream pollfds.
        let mut poll_stream_ids: Vec<u32> = Vec::with_capacity(streams.len());
        for (id, s) in streams.iter() {
            let mut ev: i16 = 0;
            if !s.awaiting_ok && s.credit > 0 && !s.fin_sent {
                ev |= sys::POLLIN | sys::POLLRDHUP;
            }
            if !s.out_buf.is_empty() {
                ev |= sys::POLLOUT;
            }
            pollfds.push(sys::PollFd { fd: s.sock.as_raw_fd(), events: ev, revents: 0 });
            poll_stream_ids.push(*id);
        }

        // H-34: watch in-flight connects for POLLOUT (connect completion).
        let pending_poll_base = pollfds.len();
        let mut poll_pending: Vec<(u32, RawFd)> = Vec::with_capacity(pending.len());
        for (id, (fd, _)) in pending.iter() {
            pollfds.push(sys::PollFd { fd: *fd, events: sys::POLLOUT, revents: 0 });
            poll_pending.push((*id, *fd));
        }

        // Bounded timeout: virtio_console's poll can miss wakeups after idle
        // 0-byte reads (the benchmark reader uses the same 100ms-capped wait),
        // so never sleep indefinitely on the mux fd.
        let n = unsafe { sys::poll(pollfds.as_mut_ptr(), pollfds.len() as sys::NfdsT, 100) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("valencebox-mux: poll failed: {e}");
            return 1;
        }

        // ---- mux events ----
        let mux_re = pollfds[0].revents;
        if mux_re & (sys::POLLERR | sys::POLLHUP) != 0 {
            eprintln!("valencebox-mux: mux port closed (QEMU gone?) — exiting");
            return 0;
        }
        // Flush pending outbound frames (POLLOUT, or opportunistically).
        if !out.is_empty() {
            if let Err(e) = out.flush(mux_fd) {
                eprintln!("valencebox-mux: mux write failed: {e} — exiting");
                return 1;
            }
        }
        // Drain the mux fd unconditionally: virtio_console poll may not report
        // readability after idle 0-byte reads, so read-first is the only
        // reliable pattern (same as the benchmark reader).
        loop {
            // SAFETY: mux_fd is a valid open descriptor for the loop lifetime.
            match unsafe { unsafe_read(mux_fd, &mut mux_read_buf) } {
                Ok(0) => {
                    // virtio_console returns 0-byte reads when the port is
                    // idle (non-blocking semantics) — NOT EOF. True link loss
                    // surfaces as POLLHUP/POLLERR on the port.
                    break;
                }
                Ok(n) => {
                    // M14: hard bound on the reassembly buffer — a peer that
                    // streams never-completing frames must not grow memory
                    // without limit. Overflow is a protocol violation: fail
                    // closed (the worker restarts the daemon with the VM).
                    if in_buf.len() + n > MAX_IN_BUF_BYTES {
                        eprintln!(
                            "valencebox-mux: inbound buffer exceeded {MAX_IN_BUF_BYTES} bytes — exiting"
                        );
                        return 1;
                    }
                    in_buf.extend_from_slice(&mux_read_buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    eprintln!("valencebox-mux: mux read failed: {e} — exiting");
                    return 1;
                }
            }
        }
        if !in_buf.is_empty() {
            let mut saw_pong = false;
            if let Err(e) = process_inbound(&mut in_buf, &mut streams, &mut pending, &mut out, &mut saw_pong) {
                eprintln!("valencebox-mux: {e} — exiting");
                return 1;
            }
            if saw_pong {
                last_pong = Instant::now();
                loss_since = None;
                ever_pong = true;
            }
            // Flush replies (PONG, CREDIT, DATA) immediately.
            if !out.is_empty() {
                if let Err(e) = out.flush(mux_fd) {
                    eprintln!("valencebox-mux: mux write failed: {e} — exiting");
                    return 1;
                }
            }
        }

        // ---- tunnel-loss detector (item 30) ----
        let now = Instant::now();
        if now >= next_ping {
            out.push_frame(MT_PING, 0, &[]);
            next_ping = now + ping_every;
        }
        let deadline = if ever_pong { pong_deadline } else { startup_grace };
        if now.duration_since(last_pong) >= deadline {
            let fire = match loss_since {
                None => {
                    loss_since = Some(now);
                    loss_grace.is_zero()
                }
                Some(since) => now.duration_since(since) >= loss_grace,
            };
            if fire {
                execute_tunnel_loss(&tunnel_loss);
                // A non-terminating action (log-only, or v2 wait-for-reconnect)
                // must not re-fire on every poll cycle: reset the window.
                last_pong = Instant::now();
                loss_since = None;
            }
        }
        if !out.is_empty() {
            if let Err(e) = out.flush(mux_fd) {
                eprintln!("valencebox-mux: mux write failed: {e} — exiting");
                return 1;
            }
        }

        // ---- Fake-DNS UDP events ----
        if let (Some(idx), Some(ds)) = (dns_poll_idx, dns_sock.as_ref()) {
            if pollfds[idx].revents & sys::POLLIN != 0 {
                loop {
                    match ds.recv_from(&mut dns_buf) {
                        Ok((n, peer)) => {
                            if let Some(resp) = fake_dns.handle_packet(&dns_buf[..n]) {
                                let _ = ds.send_to(&resp, peer);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            eprintln!("valencebox-mux: dns recv_from failed: {e}");
                            break;
                        }
                    }
                }
            }
        }

        // ---- listener events (explicit proxy + share relays) ----
        for (idx, listener) in [&proxy_listener, &share_listener].into_iter().enumerate() {
            let re = pollfds[1 + idx].revents;
            if re & sys::POLLIN == 0 {
                continue;
            }
            loop {
                match listener.accept() {
                    Ok((sock, _peer)) => {
                        let _ = sock.set_nonblocking(true);
                        let target = relay_targets[&listener.as_raw_fd()];
                        let id = next_id;
                        next_id = next_id.wrapping_add(2);
                        if next_id == 0 {
                            next_id = 2;
                        }
                        out.push_frame(MT_OPEN, id, target.as_bytes());
                        streams.insert(
                            id,
                            Stream {
                                sock,
                                out_buf: Vec::new(),
                                credit: MUX_WINDOW,
                                unacked: 0,
                                received: 0,
                                awaiting_ok: true,
                                fin_from_host: false,
                                fin_sent: false,
                            },
                        );
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("valencebox-mux: accept failed: {e}");
                        break;
                    }
                }
            }
        }

        // ---- transparent proxy listener events (SO_ORIGINAL_DST + Fake-DNS) ----
        if pollfds[3].revents & sys::POLLIN != 0 {
            loop {
                match tproxy_listener.accept() {
                    Ok((sock, _peer)) => {
                        let _ = sock.set_nonblocking(true);
                        let Some(target) = resolve_tproxy_target(
                            &sock,
                            tproxy_bound_port,
                            &fake_dns,
                            tproxy_test_dst.as_deref(),
                        ) else {
                            continue;
                        };
                        let id = next_id;
                        next_id = next_id.wrapping_add(2);
                        if next_id == 0 {
                            next_id = 2;
                        }
                        out.push_frame(MT_OPEN, id, target.as_bytes());
                        streams.insert(
                            id,
                            Stream {
                                sock,
                                out_buf: Vec::new(),
                                credit: MUX_WINDOW,
                                unacked: 0,
                                received: 0,
                                awaiting_ok: true,
                                fin_from_host: false,
                                fin_sent: false,
                            },
                        );
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("valencebox-mux: tproxy accept failed: {e}");
                        break;
                    }
                }
            }
        }

        // ---- stream socket events ----
        let mut dead: Vec<u32> = Vec::new();
        for (i, id) in poll_stream_ids.iter().enumerate() {
            let re = pollfds[stream_poll_base + i].revents;
            if re == 0 {
                continue;
            }
            let Some(s) = streams.get_mut(id) else { continue };

            // Errors / hangups
            if re & sys::POLLERR != 0 || (re & sys::POLLHUP != 0 && re & (sys::POLLIN | sys::POLLRDHUP) == 0) {
                // A hangup after we already FINed is a completed exchange, not
                // an abort. Sending RESET here races the host's own teardown
                // and can land after the host consumer detached — a legal but
                // fatal frame for a worker that no longer watches the stream.
                if !s.fin_sent {
                    out.push_frame(MT_RESET, *id, &[]);
                }
                dead.push(*id);
                continue;
            }

            // Writable: flush pending out_buf (or finish non-blocking connect is
            // handled in the dial table, not here).
            if re & sys::POLLOUT != 0 && !s.out_buf.is_empty() {
                match s.sock.write(&s.out_buf) {
                    Ok(n) => {
                        s.out_buf.drain(..n);
                        if s.out_buf.is_empty() && s.fin_from_host {
                            s.shutdown_write();
                        }
                        maybe_grant(s, *id, &mut out);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        out.push_frame(MT_RESET, *id, &[]);
                        dead.push(*id);
                        continue;
                    }
                }
            }

            // Readable / peer closed
            if re & (sys::POLLIN | sys::POLLRDHUP) != 0 {
                loop {
                    if s.credit == 0 || s.awaiting_ok {
                        break;
                    }
                    let want = std::cmp::min(sock_read_buf.len(), s.credit as usize);
                    match s.sock.read(&mut sock_read_buf[..want]) {
                        Ok(0) => {
                            // Peer closed its write side.
                            if !s.fin_sent {
                                s.fin_sent = true;
                                out.push_frame(MT_FIN, *id, &[]);
                            }
                            if s.fin_from_host && s.out_buf.is_empty() {
                                dead.push(*id);
                            }
                            break;
                        }
                        Ok(n) => {
                            s.credit -= n as u32;
                            let data = sock_read_buf[..n].to_vec();
                            let mut off = 0;
                            while off < data.len() {
                                let end = std::cmp::min(off + DATA_FRAME_CHUNK, data.len());
                                out.push_frame(MT_DATA, *id, &data[off..end]);
                                off = end;
                            }
                            if n < want {
                                break; // drained for now
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            out.push_frame(MT_RESET, *id, &[]);
                            dead.push(*id);
                            break;
                        }
                    }
                }
            }

            // Fully closed stream: FIN from host drained + we sent FIN.
            if s.fin_from_host && s.out_buf.is_empty() && s.fin_sent {
                dead.push(*id);
            }
        }

        for id in dead {
            streams.remove(&id);
        }

        // ---- H-34/M14: sweep connect timeouts ----
        // A connect that never completes (black-holed loopback target, host
        // that abandoned the OPEN) must not pin its fd forever: entries
        // older than CONNECT_TIMEOUT are closed and failed toward the host.
        {
            let now = Instant::now();
            let timed_out: Vec<u32> = pending
                .iter()
                .filter(|(_, (_, since))| now.duration_since(*since) >= CONNECT_TIMEOUT)
                .map(|(id, _)| *id)
                .collect();
            for id in timed_out {
                if let Some((fd, _)) = pending.remove(&id) {
                    // SAFETY: fd is the pending socket we just decided to discard.
                    unsafe { sys::close(fd) };
                    out.push_frame(MT_OPEN_FAIL, id, b"connect timeout");
                }
            }
        }

        // ---- H-34: finalize in-flight non-blocking connects ----
        // A pending fd becomes writable when the connect completes (success or
        // failure); SO_ERROR distinguishes them. Runs after the mux/stream
        // handling so a stalled target never delays PING/PONG or other traffic.
        for (i, (id, fd)) in poll_pending.iter().enumerate() {
            let re = pollfds[pending_poll_base + i].revents;
            if re == 0 {
                continue;
            }
            // Take ownership so exactly one path closes/adopts the fd.
            if pending.remove(id).is_none() {
                continue; // RESET arrived this cycle and already closed it.
            }
            let err = so_error(*fd);
            if err == 0 && re & sys::POLLOUT != 0 {
                // Connected: adopt the fd into a Stream and ack the host.
                let sock = unsafe { TcpStream::from_raw_fd(*fd) };
                let _ = sock.set_nodelay(true);
                out.push_frame(MT_OPEN_OK, *id, &[]);
                streams.insert(
                    *id,
                    Stream {
                        sock,
                        out_buf: Vec::new(),
                        credit: MUX_WINDOW,
                        unacked: 0,
                        received: 0,
                        awaiting_ok: false,
                        fin_from_host: false,
                        fin_sent: false,
                    },
                );
            } else {
                let reason = if err != 0 {
                    io::Error::from_raw_os_error(err).to_string()
                } else {
                    format!("connect poll event {re:#x}")
                };
                out.push_frame(MT_OPEN_FAIL, *id, format!("connect failed: {reason}").as_bytes());
                // SAFETY: fd is the pending socket we just decided to discard.
                unsafe { sys::close(*fd) };
            }
        }
        if !out.is_empty() {
            if let Err(e) = out.flush(mux_fd) {
                eprintln!("valencebox-mux: mux write failed: {e} — exiting");
                return 1;
            }
        }
    }
}

/// Parse and dispatch every complete frame in `in_buf`.
fn process_inbound(
    in_buf: &mut Vec<u8>,
    streams: &mut HashMap<u32, Stream>,
    pending: &mut HashMap<u32, (RawFd, Instant)>,
    out: &mut OutQueue,
    saw_pong: &mut bool,
) -> Result<(), String> {
    // M-30: advance a cursor over in_buf and compact ONCE at the end instead of
    // draining the front on every frame. Per-frame `drain(..n)` is O(remaining),
    // making a burst of N frames O(N^2); a single trailing drain is amortized.
    let mut pos: usize = 0;
    loop {
        if in_buf.len() - pos < FRAME_HEADER_SIZE {
            break;
        }
        let hdr = &in_buf[pos..pos + FRAME_HEADER_SIZE];
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let typ = hdr[4];
        let id = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]);
        if len > MAX_FRAME_PAYLOAD {
            in_buf.drain(..pos);
            return Err(format!("mux frame too large: {len}"));
        }
        if in_buf.len() - pos < FRAME_HEADER_SIZE + len {
            break; // incomplete tail frame — wait for more bytes
        }
        let payload = in_buf[pos + FRAME_HEADER_SIZE..pos + FRAME_HEADER_SIZE + len].to_vec();
        pos += FRAME_HEADER_SIZE + len;

        match typ {
            MT_OPEN => {
                let target = String::from_utf8_lossy(&payload).to_string();
                handle_host_open(&target, id, streams, pending, out);
            }
            MT_OPEN_OK => {
                if let Some(s) = streams.get_mut(&id) {
                    s.awaiting_ok = false;
                }
            }
            MT_OPEN_FAIL => {
                eprintln!(
                    "valencebox-mux: open refused for stream {id}: {}",
                    String::from_utf8_lossy(&payload)
                );
                streams.remove(&id);
            }
            MT_DATA => {
                if let Some(s) = streams.get_mut(&id) {
                    if !s.fin_from_host {
                        s.received += payload.len() as u64;
                        s.out_buf.extend_from_slice(&payload);
                        // Opportunistic flush.
                        match s.sock.write(&s.out_buf) {
                            Ok(n) => {
                                s.out_buf.drain(..n);
                                if s.out_buf.is_empty() && s.fin_from_host {
                                    s.shutdown_write();
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                            Err(_) => {
                                out.push_frame(MT_RESET, id, &[]);
                                streams.remove(&id);
                                continue;
                            }
                        }
                        maybe_grant(s, id, out);
                    }
                }
            }
            MT_FIN => {
                if let Some(s) = streams.get_mut(&id) {
                    s.fin_from_host = true;
                    if s.out_buf.is_empty() {
                        s.shutdown_write();
                    }
                }
                // M-30: if we already sent FIN and the host's data is drained,
                // the exchange is complete. Drop the stream now so its socket fd
                // is released even when no socket poll event ever wakes the loop
                // (a fully half-closed stream is no longer polled).
                if streams
                    .get(&id)
                    .is_some_and(|s| s.fin_from_host && s.fin_sent && s.out_buf.is_empty())
                {
                    streams.remove(&id);
                }
            }
            MT_RESET => {
                streams.remove(&id);
                // H-34: a RESET for a stream still mid-connect closes its
                // in-flight socket so the fd is not orphaned in the table.
                if let Some((fd, _)) = pending.remove(&id) {
                    // SAFETY: fd is the pending socket the host just abandoned.
                    unsafe { sys::close(fd) };
                }
            }
            MT_CREDIT => {
                if payload.len() >= 4 {
                    let n = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    if let Some(s) = streams.get_mut(&id) {
                        s.credit = s.credit.saturating_add(n);
                    }
                }
            }
            MT_PING => {
                out.push_frame(MT_PONG, id, &[]);
            }
            MT_PONG => {
                *saw_pong = true;
            }
            _ => {}
        }
    }
    // Single amortized compaction (M-30): drop the frames consumed this pass.
    if pos > 0 {
        in_buf.drain(..pos);
    }
    // M14: a burst that grew the reassembly buffer must not pin the capacity
    // once the buffer sits empty again.
    if in_buf.is_empty() && in_buf.capacity() > IN_BUF_SHRINK_BYTES {
        in_buf.shrink_to(256 * 1024);
    }
    Ok(())
}

fn handle_host_open(
    target: &str,
    id: u32,
    streams: &mut HashMap<u32, Stream>,
    pending: &mut HashMap<u32, (RawFd, Instant)>,
    out: &mut OutQueue,
) {
    // Control target: the host asks the guest to shut down gracefully. This is
    // the stop path that works on microvm (no ACPI), and it runs the guest's
    // systemd shutdown so shutdown-flush.service does the final workspace sync.
    // Ack first so the host sees the request land, then trigger the same
    // poweroff path the tunnel-loss detector uses. No stream is inserted: there
    // is nothing to bridge, and the tunnel dies with the guest.
    if target == "shutdown" {
        out.push_frame(MT_OPEN_OK, id, &[]);
        eprintln!("valencebox-mux: host requested shutdown — powering off");
        poweroff_now();
        return;
    }
    // M14/H-34: a duplicate id would silently overwrite the existing entry —
    // leaking the pending connect's raw fd (not owned by a TcpStream) or
    // orphaning a live stream whose socket the host still believes open.
    // Refuse the second OPEN instead.
    if streams.contains_key(&id) || pending.contains_key(&id) {
        out.push_frame(MT_OPEN_FAIL, id, b"duplicate stream id");
        return;
    }
    if pending.len() >= MAX_PENDING_CONNECTS {
        out.push_frame(MT_OPEN_FAIL, id, b"too many pending connects");
        return;
    }
    let Some(port_str) = target.strip_prefix("fwd:") else {
        out.push_frame(MT_OPEN_FAIL, id, format!("unknown target '{target}'").as_bytes());
        return;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        out.push_frame(MT_OPEN_FAIL, id, format!("bad port in '{target}'").as_bytes());
        return;
    };
    // H-34: never block the poll loop on connect(2). Start the connect
    // non-blocking; if it is still in flight, register the fd in the pending
    // table and finalize it on POLLOUT/SO_ERROR in the main loop.
    match start_connect_loopback(port) {
        Ok((fd, false)) => {
            let sock = unsafe { TcpStream::from_raw_fd(fd) };
            let _ = sock.set_nodelay(true);
            out.push_frame(MT_OPEN_OK, id, &[]);
            streams.insert(
                id,
                Stream {
                    sock,
                    out_buf: Vec::new(),
                    credit: MUX_WINDOW,
                    unacked: 0,
                    received: 0,
                    awaiting_ok: false,
                    fin_from_host: false,
                    fin_sent: false,
                },
            );
        }
        Ok((fd, true)) => {
            pending.insert(id, (fd, Instant::now()));
        }
        Err(e) => {
            out.push_frame(MT_OPEN_FAIL, id, format!("connect failed: {e}").as_bytes());
        }
    }
}

/// Grant credit back for bytes actually written into the destination socket,
/// in batches of at least MUX_CREDIT_BATCH (mirrors the host side).
fn maybe_grant(s: &mut Stream, id: u32, out: &mut OutQueue) {
    // M14: after the host sent FIN no further data can arrive on this
    // stream, so a CREDIT grant is pointless — and granting after FIN kept
    // emitting MT_CREDIT frames for a half-closed stream (the host side
    // ignores them, but they are protocol noise on a dying stream).
    if s.fin_from_host {
        return;
    }
    let consumed = s.received.saturating_sub(s.out_buf.len() as u64);
    // Clamp to u32 (frame field width); the remainder is granted next batch.
    let grantable = ((consumed - s.unacked).min(u32::MAX as u64)) as u32;
    if grantable >= MUX_CREDIT_BATCH {
        s.unacked += grantable as u64;
        out.push_frame(MT_CREDIT, id, &grantable.to_be_bytes());
    }
}

fn resolve_tproxy_target(
    sock: &TcpStream,
    tproxy_bound_port: u16,
    fake_dns: &FakeDns,
    test_default_dst: Option<&str>,
) -> Option<String> {
    let orig = orig_dst_of(sock);
    let is_self_connect = match orig {
        Some(dst) => *dst.ip() == Ipv4Addr::new(127, 0, 0, 1) && dst.port() == tproxy_bound_port,
        None => true,
    };
    if is_self_connect {
        // Without netfilter REDIRECT, SO_ORIGINAL_DST returns the listener's
        // own 127.0.0.1:<tproxy_bound_port> address (or fails). Allow a dev/test
        // override (`VALENCEBOX_TPROXY_DEFAULT_DST=host_or_ip:port`); otherwise
        // drop to prevent a self-connect loop.
        let raw = test_default_dst?;
        let (h, p_str) = raw.rsplit_once(':')?;
        let port: u16 = p_str.parse().ok()?;
        let host = if let Ok(ip) = h.parse::<Ipv4Addr>() {
            fake_dns
                .lookup_ip(ip)
                .map(|s| s.to_string())
                .unwrap_or_else(|| ip.to_string())
        } else {
            h.to_string()
        };
        return Some(format!("tproxy:{host}:{port}"));
    }
    let dst = orig?;
    let ip = *dst.ip();
    let port = dst.port();
    let host = fake_dns
        .lookup_ip(ip)
        .map(|s| s.to_string())
        .unwrap_or_else(|| ip.to_string());
    Some(format!("tproxy:{host}:{port}"))
}

fn cmdline_u32(key: &str) -> Option<u32> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    for part in cmdline.split_whitespace() {
        if let Some(val) = part.strip_prefix(&format!("{key}=")) {
            return val.parse().ok();
        }
    }
    None
}

fn cmdline_str(key: &str) -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    for part in cmdline.split_whitespace() {
        if let Some(val) = part.strip_prefix(&format!("{key}=")) {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Set once the first poweroff has been launched. The host-initiated `shutdown`
/// target and the tunnel-loss detector can BOTH fire during a single stop: the
/// host opens `shutdown` (poweroff #1), then the tunnel drops as the guest
/// tears down and the loss detector fires (poweroff #2). A second
/// `systemd-run --unit=valencebox-poweroff` racing the first makes systemd log
/// "Transaction ... is destructive" and can corrupt the shutdown transaction
/// (observed as an intermittent `grace-timeout` on idle VMs). First caller
/// wins; every later caller is a no-op.
static POWEROFF_ARMED: AtomicBool = AtomicBool::new(false);

/// Trigger the guest's graceful poweroff (systemd shutdown, which fires
/// shutdown-flush.service for the final workspace sync). Shared by the
/// tunnel-loss detector and the host-initiated `shutdown` mux target. Fires at
/// most once per boot (see POWEROFF_ARMED).
///
/// The poweroff is launched with `systemd-run` into its own transient unit, NOT
/// as a child of this daemon. The shutdown stops valencebox-mux.service (and
/// kills its cgroup); a poweroff process living in that cgroup would be killed
/// mid-transaction and stall the guest until the host force-kills. A detached
/// transient unit runs the poweroff independently of this service's lifecycle.
/// `--no-block` returns immediately so nothing lingers to be reaped.
fn poweroff_now() {
    let launched = fire_once(&POWEROFF_ARMED, |prog, args| {
        std::process::Command::new(prog).args(args).spawn().map(|_| ())
    });
    if !launched {
        eprintln!("valencebox-mux: poweroff FAILED — no poweroff mechanism found");
    }
}

/// Fire the poweroff exactly once (M-31). Returns `true` if a mechanism was
/// launched (the guard stays armed), `false` if every candidate failed (the
/// guard is released so a later trigger may retry).
///
/// The guard is armed up front and is NOT released between candidates: falling
/// back from `systemd-run` to `systemctl` must not re-open the duplicate-
/// poweroff race, because the first caller is still actively trying to shut the
/// guest down. Only when every candidate fails is the guard released.
///
/// `spawn` is injected so the fallback/exactly-once logic is unit-testable
/// without invoking a real `systemctl`.
fn fire_once(
    armed: &AtomicBool,
    mut spawn: impl FnMut(&str, &[&str]) -> io::Result<()>,
) -> bool {
    // Fire exactly once: a second concurrent trigger would race the first on
    // the shared transient unit and break the shutdown transaction.
    if armed.swap(true, Ordering::SeqCst) {
        eprintln!("valencebox-mux: poweroff already initiated — ignoring duplicate trigger");
        return true;
    }
    let candidates: [(&str, &[&str]); 2] = [
        (
            "/usr/bin/systemd-run",
            &["--collect", "--unit=valencebox-poweroff", "/usr/bin/systemctl", "--no-block", "poweroff"],
        ),
        ("/usr/bin/systemctl", &["--no-block", "poweroff"]),
    ];
    for (prog, args) in candidates {
        if spawn(prog, args).is_ok() {
            return true;
        }
        // This mechanism is unavailable; stay armed and try the next one.
    }
    // Nothing launched — release the guard so a later trigger can retry.
    armed.store(false, Ordering::SeqCst);
    false
}

/// Tunnel-loss action (item 30). v1: "poweroff" runs the host's shutdown
/// path from inside the guest; anything else (including the empty default
/// when the host provides no parameter) logs only — v2 can add
/// "wait-for-reconnect" here without touching the detector.
fn execute_tunnel_loss(action: &str) {
    match action {
        "poweroff" => {
            eprintln!("valencebox-mux: tunnel loss confirmed — powering off");
            poweroff_now();
        }
        other => {
            eprintln!("valencebox-mux: tunnel loss (action '{other}') — no action taken");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_dns_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id.to_be_bytes());
        pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
        pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
        for label in name.trim_end_matches('.').split('.') {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS=IN
        pkt
    }

    #[test]
    fn fake_dns_allocates_and_reuses_198_18_addresses() {
        let mut dns = FakeDns::new();
        let ip1 = dns.resolve_or_alloc("PyPI.org.");
        assert_eq!(ip1, Ipv4Addr::new(198, 18, 0, 2));
        let ip1_again = dns.resolve_or_alloc("pypi.org");
        assert_eq!(ip1, ip1_again);
        assert_eq!(dns.lookup_ip(ip1), Some("pypi.org"));

        let ip2 = dns.resolve_or_alloc("registry.npmjs.org");
        assert_eq!(ip2, Ipv4Addr::new(198, 18, 0, 3));
        assert_eq!(dns.lookup_ip(ip2), Some("registry.npmjs.org"));

        assert_eq!(dns.resolve_or_alloc("localhost"), Ipv4Addr::new(127, 0, 0, 1));
    }

    #[test]
    fn fake_dns_packet_a_and_aaaa() {
        let mut dns = FakeDns::new();
        let q_a = build_dns_query(0x1234, "api.example.com", 1);
        let resp_a = dns.handle_packet(&q_a).expect("A response");
        assert_eq!(&resp_a[0..2], &[0x12, 0x34]);
        assert_eq!(u16::from_be_bytes([resp_a[6], resp_a[7]]), 1); // ANCOUNT=1
        let rdata = &resp_a[resp_a.len() - 4..];
        assert_eq!(rdata, &[198, 18, 0, 2]);
        assert_eq!(dns.lookup_ip(Ipv4Addr::new(198, 18, 0, 2)), Some("api.example.com"));

        // AAAA query returns NOERROR with ANCOUNT=0 (NODATA)
        let q_aaaa = build_dns_query(0x5678, "api.example.com", 28);
        let resp_aaaa = dns.handle_packet(&q_aaaa).expect("AAAA response");
        assert_eq!(&resp_aaaa[0..2], &[0x56, 0x78]);
        assert_eq!(resp_aaaa[3] & 0x0f, 0); // RCODE=0 (NOERROR)
        assert_eq!(u16::from_be_bytes([resp_aaaa[6], resp_aaaa[7]]), 0); // ANCOUNT=0
    }

    // ---- H-34: non-blocking connect regression tests ----

    /// A connect to a live listener must complete without blocking the caller:
    /// `start_connect_loopback` returns immediately (pending or done), and the
    /// outcome is finalized via `so_error` after poll reports POLLOUT.
    #[test]
    fn start_connect_to_listener_completes_without_blocking() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().unwrap().port();

        let t0 = Instant::now();
        let (fd, pending) = start_connect_loopback(port).expect("connect start");
        // The call itself must never block (no SYN round-trip wait).
        assert!(t0.elapsed() < std::time::Duration::from_millis(500));

        if pending {
            // Wait for POLLOUT, then read SO_ERROR — exactly the main loop path.
            let mut pfd = sys::PollFd { fd, events: sys::POLLOUT, revents: 0 };
            let n = unsafe { sys::poll(&mut pfd, 1, 1000) };
            assert!(n > 0 && pfd.revents & sys::POLLOUT != 0, "connect never became writable");
        }
        assert_eq!(so_error(fd), 0, "SO_ERROR must be 0 for a successful connect");
        // Drain the accepted side so the listener backlog is released.
        let _ = listener.accept();
        // SAFETY: fd is the socket we opened in this test and are discarding.
        unsafe { sys::close(fd) };
    }

    /// A connect to a non-listening port must fail fast (ECONNREFUSED on
    /// loopback) rather than stall the single-threaded poll loop. This is the
    /// regression guard for the H-34 freeze: the old blocking `TcpStream::connect`
    /// held the loop (and PING/PONG) hostage to the target's behavior.
    #[test]
    fn start_connect_to_closed_port_fails_fast_not_blocking() {
        // Grab an ephemeral port then release it so nothing is listening.
        let port = {
            let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
            l.local_addr().unwrap().port()
        }; // dropped: port now closed

        let t0 = Instant::now();
        let res = start_connect_loopback(port);
        let elapsed = t0.elapsed();
        // Immediate ECONNREFUSED is the expected loopback path; an EINPROGRESS
        // result must still surface a refusal via SO_ERROR, never a hang.
        if let Ok((fd, pending)) = res {
            if pending {
                let mut pfd = sys::PollFd { fd, events: sys::POLLOUT, revents: 0 };
                unsafe { sys::poll(&mut pfd, 1, 1000) };
            }
            assert_ne!(so_error(fd), 0, "closed port must report a connect error");
            unsafe { sys::close(fd) };
        }
        assert!(elapsed < std::time::Duration::from_millis(500));
    }

    // ---- M-31: poweroff exactly-once across the fallback ----

    /// When `systemd-run` is unavailable and the code falls back to `systemctl`,
    /// the guard must stay armed (so a concurrent duplicate trigger is still
    /// suppressed) and the poweroff must fire exactly once. The old code released
    /// the guard on the first failed candidate, re-opening the duplicate-poweroff
    /// race.
    #[test]
    fn poweroff_fallback_keeps_armed_and_fires_once() {
        let armed = AtomicBool::new(false);
        let mut attempts: Vec<String> = Vec::new();
        // First candidate fails, second succeeds — the fallback path.
        let launched = fire_once(&armed, |prog, _args| {
            attempts.push(prog.to_string());
            if prog.contains("systemd-run") {
                Err(io::Error::from_raw_os_error(2)) // ENOENT-style
            } else {
                Ok(())
            }
        });
        assert!(launched, "fallback to systemctl must launch the poweroff");
        assert_eq!(
            attempts,
            vec!["/usr/bin/systemd-run".to_string(), "/usr/bin/systemctl".to_string()],
            "must try systemd-run then fall back to systemctl"
        );
        assert!(armed.load(Ordering::SeqCst), "guard stays armed across the fallback");

        // A second trigger is a no-op: it must not spawn anything again.
        let mut second: Vec<String> = Vec::new();
        let launched2 = fire_once(&armed, |prog, _args| {
            second.push(prog.to_string());
            Ok(())
        });
        assert!(launched2, "duplicate trigger reports already-initiated");
        assert!(second.is_empty(), "duplicate trigger must not spawn a second poweroff");
    }

    /// If every candidate fails, the guard is released so a later trigger can
    /// retry (rather than being permanently stuck armed with no poweroff).
    #[test]
    fn poweroff_releases_guard_when_all_candidates_fail() {
        let armed = AtomicBool::new(false);
        let launched = fire_once(&armed, |_prog, _args| {
            Err(io::Error::from_raw_os_error(2))
        });
        assert!(!launched, "no mechanism launched");
        assert!(!armed.load(Ordering::SeqCst), "guard released so a later trigger may retry");
    }

    // ---- M-30: half-closed fd lifetime + in_buf cursor ----

    fn frame(typ: u8, id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(FRAME_HEADER_SIZE + payload.len());
        v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        v.push(typ);
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[cfg(target_os = "linux")]
    fn count_open_fds() -> usize {
        std::fs::read_dir("/proc/self/fd").map(|rd| rd.count()).unwrap_or(0)
    }

    #[cfg(target_os = "linux")]
    fn connected_pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = l.local_addr().unwrap().port();
        let a = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (b, _) = l.accept().expect("accept");
        (a, b)
    }

    /// A stream that already sent FIN (we EOF'd first) and then receives the
    /// host's FIN — followed by a stray CREDIT — must be dropped so its socket
    /// fd is released. Repeated many times, a leak would grow the fd count.
    #[test]
    #[cfg(target_os = "linux")]
    fn fin_then_credit_leaves_no_fd_leak() {
        let mut streams: HashMap<u32, Stream> = HashMap::new();
        let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
        let mut saw_pong = false;

        let base = count_open_fds();
        for i in 0..200u32 {
            let id = 1000 + i;
            let (sock, peer) = connected_pair();
            let _ = sock.set_nonblocking(true);
            streams.insert(
                id,
                Stream {
                    sock,
                    out_buf: Vec::new(),
                    credit: MUX_WINDOW,
                    unacked: 0,
                    received: 0,
                    awaiting_ok: false,
                    fin_from_host: false,
                    fin_sent: true, // we already EOF'd this stream
                },
            );
            let _ = peer; // keep the peer end alive only for this iteration
            let mut buf = frame(MT_FIN, id, &[]);
            buf.extend_from_slice(&frame(MT_CREDIT, id, &64u32.to_be_bytes()));
            let mut out = OutQueue::new();
            process_inbound(&mut buf, &mut streams, &mut pending, &mut out, &mut saw_pong)
                .expect("process");
            assert!(!streams.contains_key(&id), "stream must close on FIN when fin_sent already set");
        }
        // Every stream was removed, so its socket fd was returned.
        assert!(
            count_open_fds() <= base,
            "fd leak: base {base}, after {} open",
            count_open_fds()
        );
    }

    /// The cursor refactor must consume every complete frame in one buffer and
    /// leave only the incomplete trailing frame for the next read.
    #[test]
    fn process_inbound_consumes_all_complete_frames_in_one_buffer() {
        let mut streams: HashMap<u32, Stream> = HashMap::new();
        let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
        let mut out = OutQueue::new();
        let mut saw_pong = false;

        let mut buf = Vec::new();
        for i in 0..1000u32 {
            buf.extend_from_slice(&frame(MT_PING, i, &[]));
        }
        // Incomplete trailing frame: header claims 10 payload bytes, only 1 present.
        let mut tail = Vec::new();
        tail.extend_from_slice(&10u32.to_be_bytes()); // len = 10
        tail.push(MT_DATA);
        tail.extend_from_slice(&7u32.to_be_bytes()); // id
        tail.push(0xFF); // only 1 of the 10 claimed payload bytes
        buf.extend_from_slice(&tail);

        process_inbound(&mut buf, &mut streams, &mut pending, &mut out, &mut saw_pong)
            .expect("process");

        // 1000 PINGs -> 1000 PONG frames (9-byte header, empty payload each).
        assert_eq!(out.buf.len(), 1000 * FRAME_HEADER_SIZE);
        // Only the incomplete tail frame remains buffered.
        assert_eq!(buf.len(), FRAME_HEADER_SIZE + 1);
    }

    /// (type, id) of every frame still queued in `out`.
    fn queued_frames(out: &OutQueue) -> Vec<(u8, u32)> {
        let mut frames = Vec::new();
        let mut i = out.pos;
        while i + FRAME_HEADER_SIZE <= out.buf.len() {
            let len = u32::from_be_bytes([
                out.buf[i],
                out.buf[i + 1],
                out.buf[i + 2],
                out.buf[i + 3],
            ]) as usize;
            let id = u32::from_be_bytes([
                out.buf[i + 5],
                out.buf[i + 6],
                out.buf[i + 7],
                out.buf[i + 8],
            ]);
            frames.push((out.buf[i + 4], id));
            i += FRAME_HEADER_SIZE + len;
        }
        frames
    }

    /// M14/H-34: a second MT_OPEN reusing an id that is already live (or
    /// mid-connect) must be refused with MT_OPEN_FAIL — the old blind insert
    /// overwrote the entry, orphaning a live stream or leaking the pending
    /// connect's raw fd.
    #[test]
    #[cfg(target_os = "linux")]
    fn duplicate_open_id_is_refused() {
        let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = l.local_addr().unwrap().port();
        let mut streams: HashMap<u32, Stream> = HashMap::new();
        let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
        let mut out = OutQueue::new();

        handle_host_open(&format!("fwd:{port}"), 4242, &mut streams, &mut pending, &mut out);
        // The first OPEN is accepted: either adopted into `streams` (fast
        // loopback connect, answered with OPEN_OK) or parked in `pending`.
        assert!(streams.contains_key(&4242) || pending.contains_key(&4242));

        // The duplicate is refused, and neither table was touched.
        handle_host_open(&format!("fwd:{port}"), 4242, &mut streams, &mut pending, &mut out);
        assert_eq!(
            queued_frames(&out).last().map(|(t, i)| (*t, *i)),
            Some((MT_OPEN_FAIL, 4242)),
            "duplicate id must answer MT_OPEN_FAIL"
        );
        assert_eq!(streams.len() + pending.len(), 1, "no entry was overwritten");
    }

    /// M14: the pending-connect table is capped — an extra OPEN while the
    /// table is full is refused instead of growing it (fd exhaustion guard).
    #[test]
    fn pending_connect_table_is_capped() {
        let mut streams: HashMap<u32, Stream> = HashMap::new();
        let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
        // Placeholder entries: the cap check never touches the fds.
        for i in 0..MAX_PENDING_CONNECTS as u32 {
            pending.insert(5000 + i, (-1, Instant::now()));
        }
        let mut out = OutQueue::new();
        handle_host_open("fwd:9", 6000, &mut streams, &mut pending, &mut out);
        assert_eq!(
            queued_frames(&out).last().map(|(t, i)| (*t, *i)),
            Some((MT_OPEN_FAIL, 6000)),
            "full pending table must refuse new opens"
        );
        assert_eq!(pending.len(), MAX_PENDING_CONNECTS, "table must not grow");
    }

    /// M14: no CREDIT may be granted once the host sent FIN — the stream
    /// cannot receive more data, and post-FIN grants were protocol noise on
    /// a dying stream.
    #[test]
    #[cfg(target_os = "linux")]
    fn maybe_grant_stops_after_fin_from_host() {
        let (sock, _peer) = connected_pair();
        let mut s = Stream {
            sock,
            out_buf: Vec::new(),
            credit: MUX_WINDOW,
            unacked: 0,
            received: 4 * MUX_CREDIT_BATCH as u64,
            awaiting_ok: false,
            fin_from_host: true,
            fin_sent: false,
        };
        let mut out = OutQueue::new();
        maybe_grant(&mut s, 7, &mut out);
        assert!(out.is_empty(), "no CREDIT after FIN from the host");

        // Control: without the FIN the same accounting grants credit.
        s.fin_from_host = false;
        maybe_grant(&mut s, 7, &mut out);
        assert_eq!(queued_frames(&out), vec![(MT_CREDIT, 7)]);
    }

    /// M14: after compaction leaves the reassembly buffer empty, a capacity
    /// grown past the threshold by a burst is given back.
    #[test]
    fn in_buf_capacity_shrinks_when_drained() {
        let mut streams: HashMap<u32, Stream> = HashMap::new();
        let mut pending: HashMap<u32, (RawFd, Instant)> = HashMap::new();
        let mut out = OutQueue::new();
        let mut saw_pong = false;
        let mut buf: Vec<u8> = Vec::with_capacity(MAX_IN_BUF_BYTES);
        buf.extend_from_slice(&frame(MT_PING, 1, &[]));
        assert!(buf.capacity() > IN_BUF_SHRINK_BYTES);
        process_inbound(&mut buf, &mut streams, &mut pending, &mut out, &mut saw_pong)
            .expect("process");
        assert!(buf.is_empty());
        assert!(
            buf.capacity() <= IN_BUF_SHRINK_BYTES,
            "burst capacity must be released (cap {})",
            buf.capacity()
        );
    }
}
