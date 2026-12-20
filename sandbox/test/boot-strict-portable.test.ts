// Portable strict-mode boot gate: same assertions as boot-strict.test.ts,
// parameterized by GUEST_ARCH and ACCEL so it can run on any host OS.
//
//   GUEST_ARCH=x86_64|aarch64   (default x86_64)
//   ACCEL=auto|kvm|hvf|whpx|tcg (default auto — same resolution as the app)
//   LOGIN_TIMEOUT=<ms>          (default 300000; TCG hosts may need more)
//   SYNC_TIMEOUT=<ms>           (default 180000; unison first-cycle budget)
//   SCRATCH=<dir>               (DELETED on cleanup — use a disposable dir.
//                                Default: short /tmp path on POSIX, OS temp
//                                dir on Windows; spike F-M1: macOS $TMPDIR is
//                                already ~44 bytes and busts the 104-byte
//                                sun_path limit for QEMU unix sockets)
//   VERBOSE=1                   (echo serial console)
//
// Examples:
//   macOS (Apple Silicon):  GUEST_ARCH=aarch64 ACCEL=hvf npm run test:boot:strict:portable
//   Windows:                GUEST_ARCH=x86_64 ACCEL=whpx npm run test:boot:strict:portable
//   any (slow):             ACCEL=tcg npm run test:boot:strict:portable
//
// Requires images for the selected arch (npm run images / images:all) and an
// ssh client on PATH. This test sets strictNet directly — it does NOT go
// through the app's platform gate, so no VALENCEBOX_FORCE_STRICT is needed.
import { execFile, spawnSync } from "child_process";
import * as crypto from "crypto";
import * as fs from "fs";
import * as net from "net";
import * as os from "os";
import * as path from "path";
import { VmManager } from "../src/core/vm-manager";
import { HttpShare } from "../src/core/http-share";
import { EgressProxy, parseTransparentTarget } from "../src/core/egress-proxy";
import { startForwardSockets, forwardSocketPath } from "../src/core/port-forwards";
import { Paths } from "../src/core/paths";

// Explicit asset roots (design P1 item 9): tests construct Paths directly,
// exactly like the future `vb` CLI will — no Electron discovery involved.
const paths = new Paths({
  resourceRoot: path.resolve(__dirname, "..", "resources"),
  imagesRoot: path.resolve(__dirname, "..", "images"),
});
import { x86_64Profile, aarch64Profile, GuestArch } from "../src/core/guest-profile";
import { EgressRuntimeConfig } from "../src/config";

const VERBOSE = !!process.env.VERBOSE;
// Spike F-M1: macOS sun_path is 104 bytes and $TMPDIR alone eats ~44 of them,
// so the default scratch must be a short POSIX path. Windows has no sun_path
// constraint here (loopback-TCP transports), keep os.tmpdir() there.
function defaultScratch(): string {
  if (process.platform === "win32") return fs.mkdtempSync(path.join(os.tmpdir(), "vbsp-"));
  try {
    fs.accessSync("/tmp", fs.constants.W_OK);
    return fs.mkdtempSync("/tmp/vbsp-");
  } catch {
    return fs.mkdtempSync(path.join(os.tmpdir(), "vbsp-"));
  }
}
const SCRATCH = process.env.SCRATCH ?? defaultScratch();
const ACCEL = process.env.ACCEL ?? "auto";
const GUEST_ARCH: GuestArch = process.env.GUEST_ARCH === "aarch64" ? "aarch64" : "x86_64";
const LOGIN_TIMEOUT = Number(process.env.LOGIN_TIMEOUT ?? 300000);
// Unison polls every 2s, but the first cycle scans both replicas over davfs
// (slow on TCG hosts). Give sync generous room.
const SYNC_TIMEOUT = Number(process.env.SYNC_TIMEOUT ?? 180000);
// Unique per run so a stale file could never satisfy a sync check even if
// sync were broken.
const SYNC_NONCE = `sync-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
const ARCH_SUFFIX = GUEST_ARCH === "aarch64" ? "-arm64" : "";
// ssh on Windows wants NUL, POSIX wants /dev/null.
const DEV_NULL = process.platform === "win32" ? "NUL" : "/dev/null";
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Staged qemu-img only (paths.qemuImgPath() throws if the build is missing). */
function qemuImg(args: string[]): void {
  const res = spawnSync(paths.qemuImgPath(), args, { encoding: "utf8" });
  if (res.status !== 0) {
    throw new Error(`qemu-img ${args.join(" ")} failed (exit ${res.status}): ${(res.stderr ?? res.error?.message ?? "").toString().trim()}`);
  }
}

/** Stream-hashed sha256 (root.qcow2 is hundreds of MB; never buffer it whole). */
function sha256File(file: string): string {
  const hash = crypto.createHash("sha256");
  const fd = fs.openSync(file, "r");
  try {
    const buf = Buffer.alloc(1 << 20);
    let n: number;
    while ((n = fs.readSync(fd, buf, 0, buf.length, null)) > 0) hash.update(buf.subarray(0, n));
  } finally {
    fs.closeSync(fd);
  }
  return hash.digest("hex");
}

async function main() {
  console.log(`[spike] host=${process.platform}/${process.arch} guest=${GUEST_ARCH} accel=${ACCEL}`);
  const tmpDir = fs.mkdtempSync(path.join(SCRATCH, "boot-strict-"));
  const workspaceDir = fs.mkdtempSync(path.join(SCRATCH, "ws-"));
  let vm: VmManager | undefined;
  let share: HttpShare | undefined;
  let proxy: EgressProxy | undefined;
  let forwards: { close(): void } | undefined;
  let baseDigestsBefore: Array<[string, string]> | undefined;

  try {
    const kernel = path.join(paths.imagesDir(), `vmlinuz${ARCH_SUFFIX}.bin`);
    const initrd = path.join(paths.imagesDir(), `initramfs${ARCH_SUFFIX}.bin`);
    // Throwaway disks (test hygiene, same as boot-strict.test.ts): booting
    // sets the qcow2 dirty bit and the guest writes the workspace disk, so
    // neither may be the shared asset under images/ — a mutated base desyncs
    // it from base-manifest.json and breaks Registry.importBase() consumers.
    const baseRootImage = paths.rootQcow2Path(GUEST_ARCH);
    const baseWorkspaceImage = paths.workspaceQcow2Path(GUEST_ARCH);
    for (const f of [kernel, initrd, baseRootImage, baseWorkspaceImage]) {
      if (!fs.existsSync(f)) throw new Error(`missing image: ${f}`);
    }
    const rootImage = path.join(tmpDir, "root-overlay.qcow2");
    const workspaceImage = path.join(tmpDir, "workspace-overlay.qcow2");
    qemuImg(["create", "-f", "qcow2", "-F", "qcow2", "-b", baseRootImage, rootImage]);
    qemuImg(["create", "-f", "qcow2", "-F", "qcow2", "-b", baseWorkspaceImage, workspaceImage]);
    // Regression guard: the VM must write only to the tmpDir overlays.
    baseDigestsBefore = [baseRootImage, baseWorkspaceImage].map((f) => [f, sha256File(f)]);
    const profile = GUEST_ARCH === "aarch64"
      ? aarch64Profile(rootImage, workspaceImage, kernel, initrd)
      : x86_64Profile(rootImage, workspaceImage, kernel, initrd);

    // Host-side share + proxy (denylist policy; loopback listeners).
    share = new HttpShare();
    const shareCfg = await share.start(workspaceDir);
    fs.writeFileSync(path.join(workspaceDir, ".valence-sync-marker"), "");
    console.log(`[share] WebDAV on 127.0.0.1:${shareCfg.port}`);

    const proxyCfg: EgressRuntimeConfig = {
      policy: "denylist", allowHosts: [], denyHosts: ["blocked.valencebox.test"], allowPorts: [],
      allowAll: false, enableMitm: false, secrets: [], port: 0,
      authToken: "testtoken123", maxConnections: 64, rateLimitPerMin: 0,
    };
    proxy = new EgressProxy(proxyCfg, path.join(tmpDir, "ca"), path.join(tmpDir, "proxy.log"));
    await proxy.start();
    console.log(`[proxy] on 127.0.0.1:${proxy.port}`);

    // fw_cfg share config: in strict mode the port is the guest relay port.
    const GUEST_SHARE_RELAY_PORT = 8081;
    const GUEST_PROXY_RELAY_PORT = 3128;
    const shareConfigFile = path.join(tmpDir, "share-config.json");
    fs.writeFileSync(shareConfigFile, JSON.stringify({ port: GUEST_SHARE_RELAY_PORT, token: shareCfg.token }), { mode: 0o600 });

    // Item 28 (socket inversion): forwards are per-VM Unix sockets in the
    // runtime dir, not host TCP ports; ssh reaches the guest through a
    // ProxyCommand bridge (mirrors bridgeSocketToStdio).
    const sshForward = { guestPort: 22, name: "ssh", label: "SSH debug (mux)" };
    const sshSockPath = forwardSocketPath(tmpDir, sshForward);
    const bridgeJs = path.join(tmpDir, "ssh-bridge.js");
    fs.writeFileSync(
      bridgeJs,
      'const net = require("net");\n' +
        "const sock = net.createConnection(process.argv[2]);\n" +
        "sock.pipe(process.stdout);\n" +
        "process.stdin.pipe(sock);\n" +
        'sock.on("error", () => process.exit(1));\n' +
        'sock.on("close", () => process.exit(0));\n' +
        'process.stdin.on("end", () => sock.end());\n',
    );

    vm = new VmManager({
      memoryMB: 512,
      smp: 1,
      tmpDir,
      paths,
      accel: ACCEL as any,
      guestProfile: profile,
      kernel,
      initrd,
      rootImage,
      workspaceImage,
      kernelCmdline: profile.kernelCmdline,
      shareConfigFile,
      proxyPort: GUEST_PROXY_RELAY_PORT,
      sharePort: GUEST_SHARE_RELAY_PORT,
      proxyToken: proxyCfg.authToken,
      portForwards: [sshForward],
    });

    if (VERBOSE) {
      vm.on("serial:data", (data: string) => process.stdout.write(data));
    }

    console.log("booting (strict: -nic none)...");
    const t0 = Date.now();
    await vm.start();

    const mux = vm.mux;
    if (!mux) throw new Error("mux channel missing (strictNet had no transport?)");
    let helloSeen = false;
    mux.on("ready", () => { helloSeen = true; console.log("[mux] ready"); });
    mux.on("closed", () => { console.log("[mux] CHANNEL CLOSED"); });
    mux.on("error", (e) => { console.log("[mux] channel error:", e.message); });
    const seenTproxyTargets: string[] = [];
    // Route mux streams into the in-process servers, as main.ts does.
    mux.onStream((target, stream) => {
      if (target === "proxy" && proxy) proxy.injectConnection(stream);
      else if (target === "share" && share) share.injectConnection(stream);
      else if (target.startsWith("tproxy:") && proxy) {
        seenTproxyTargets.push(target);
        const parsed = parseTransparentTarget(target);
        if (!parsed) throw new Error(`malformed tproxy target '${target}'`);
        const dialHost = parsed.host === "tproxy.valencebox.test" ? "127.0.0.1" : parsed.host;
        proxy.injectTransparentConnection(stream, dialHost, parsed.port);
      } else throw new Error(`unknown mux target '${target}'`);
    });
    forwards = startForwardSockets(mux, tmpDir, [sshForward]);

    await vm.waitSerial(/login:/, LOGIN_TIMEOUT);
    console.log(`✓ boot to login prompt in ${((Date.now() - t0) / 1000).toFixed(1)}s`);
    await vm.waitSerial(/:~#/, 30000);
    console.log("✓ root login (bash)");

    const run = async (cmd: string, expect: RegExp, timeout = 30000) => {
      const from = vm!.serialLog.length;
      vm!.sendInput(cmd + "\n");
      return vm!.waitSerial(expect, timeout, from);
    };

    // Best-effort state dump for sync-failure messages (sentinel split so the
    // echoed command cannot satisfy anything; we just read the raw tail).
    const guestSyncDiag = async () => {
      // Ordered so that potentially-hanging davfs I/O comes last (a wedged
      // FUSE read would block the serial shell and hide everything after it;
      // `timeout` bounds it but a D-state process survives SIGTERM).
      // ps wchan distinguishes "cycles complete but blind" (unison S, fresh
      // log lines) from "stuck on I/O" (unison D + fuse/davfs wchan).
      // PrivateMounts=yes on workspace-sync.service: the serial shell's
      // /proc/mounts and ls /host-workspace show the OUTSIDE namespace, not
      // what unison sees. Reach into unison's namespace via /proc/<pid>/mounts
      // + nsenter, and pull dmesg for FUSE abort/unmount messages.
      const diag =
        "echo DIAG-START; date; " +
        "systemctl is-active workspace-sync; " +
        "tail -n 20 /var/log/unison.log 2>&1; " +
        "UPID=$(pgrep -f 'unison /host-workspace' | head -1); echo UNISON_PID=$UPID; " +
        "grep -E 'davfs|host-workspace' /proc/$UPID/mounts || echo NO-DAVFS-IN-UNISON-NS; " +
        "nsenter -t $UPID -m -- ls -la /host-workspace 2>&1 | head -10; " +
        "nsenter -t $UPID -m -- stat -c '%s %n' /host-workspace/host-to-guest.txt 2>&1; " +
        "ps -eo pid,stat,wchan:24,args | grep -E 'unison|davfs' | grep -v grep; " +
        "dmesg 2>/dev/null | grep -iE 'davfs|reachable' | tail -4; " +
        "dmesg 2>/dev/null | tail -8; " +
        "echo DIAG-DONE";
      try {
        vm!.sendInput(diag + "\n");
      } catch { /* serial may be wedged */ }
      await sleep(15000);
      return "[serial tail]\n" + vm!.serialLog.slice(-6000);
    };

    await run("hostname", /sandbox/);
    console.log("✓ hostname set");

    // No NIC: only lo may exist. Sentinels are split (LINKS_"DONE") so the
    // echoed command cannot satisfy the match before real output arrives.
    const links = await run(
      `echo "LINKS_"'DONE'"'"; ip -o link show | awk -F': ' '{print $2}'`,
      /LINKS_DONE[\s\S]*?[\r\n](lo[\s\S]*?)[\r\n]/,
      15000,
    );
    const ifaces = links.split(/\r?\n/).map((l) => l.trim()).filter((l) => /^[a-z0-9@]+$/.test(l));
    if (!ifaces.includes("lo")) throw new Error(`lo missing: ${ifaces.join(",")}`);
    if (ifaces.some((i) => i !== "lo")) throw new Error(`unexpected interfaces in strict mode: ${ifaces.join(",")}`);
    console.log("✓ no network interfaces except lo (strict containment)");

    await run("systemctl is-active valencebox-mux; echo MUX_DONE", /[\r\n]active[\r\n][\s\S]*MUX_DONE/, 30000);
    console.log("✓ valencebox-mux service active");

    // Wait for the daemon to come up and greet the host.
    const helloDeadline = Date.now() + 60000;
    while (!helloSeen && Date.now() < helloDeadline) await sleep(200);
    if (!helloSeen) throw new Error("mux HELLO not received");
    console.log("✓ mux HELLO received (tunnel up)");

    await run("findmnt -no SOURCE,FSTYPE /workspace; echo MNT_DONE", /\/dev\/vdb\s+ext4[\s\S]*MNT_DONE/);
    console.log("✓ /workspace mounted from second disk (ext4)");

    await run("systemctl is-active mount-share; echo STATUS_DONE", /[\r\n]active[\r\n][\s\S]*STATUS_DONE/);
    console.log("✓ mount-share service started");

    // workspace-sync over the tunnel: davfs2 → 127.0.0.1 relay → mux → host share.
    let syncActive = false;
    const activeDeadline = Date.now() + SYNC_TIMEOUT;
    while (!syncActive) {
      try {
        await run("systemctl is-active workspace-sync; echo SYNC_DONE", /[\r\n]active[\r\n][\s\S]*SYNC_DONE/, 5000);
        syncActive = true;
      } catch {
        if (Date.now() > activeDeadline) break;
        await sleep(2000);
      }
    }
    if (!syncActive) throw new Error(`workspace-sync did not reach active state within ${SYNC_TIMEOUT}ms\n${await guestSyncDiag()}`);
    console.log("✓ workspace-sync active (WebDAV over the mux tunnel)");

    // Host→guest sync direction: drop a nonce file in the host workspace, it
    // must appear in the guest /workspace over the tunnel (unison poll cycle).
    // Each direction gets its own SYNC_TIMEOUT budget.
    console.log(`[test] T0=${new Date().toISOString()} wrote host-to-guest.txt (nonce ${SYNC_NONCE})`);
    fs.writeFileSync(path.join(workspaceDir, "host-to-guest.txt"), SYNC_NONCE + "\n");
    // Host-side proof that the share serves the file (rules out the share
    // when the guest-side sync fails): direct WebDAV GET, no guest involved.
    const probeShare = async (tag: string) => {
      try {
        const cred = Buffer.from(`valence:${shareCfg.token}`).toString("base64");
        const r = await fetch(`http://127.0.0.1:${shareCfg.port}/host-to-guest.txt`, {
          headers: { Authorization: `Basic ${cred}` },
        });
        const body = r.ok ? (await r.text()).trim() : "";
        console.log(`[share-probe ${tag}] GET host-to-guest.txt -> ${r.status} ${body === SYNC_NONCE ? "(nonce ok)" : `(body: ${body.slice(0, 40)})`}`);
      } catch (e) {
        console.log(`[share-probe ${tag}] failed: ${(e as Error).message}`);
      }
    };
    await probeShare("t0");
    let sawHostFile = false;
    const h2gDeadline = Date.now() + SYNC_TIMEOUT;
    while (!sawHostFile) {
      try {
        await run("cat /workspace/host-to-guest.txt; echo H2G_DONE", new RegExp(`${SYNC_NONCE}[\\s\\S]*H2G_DONE`), 8000);
        sawHostFile = true;
      } catch {
        if (Date.now() > h2gDeadline) break;
        await sleep(2000);
      }
    }
    if (!sawHostFile) {
      await probeShare("fail");
      throw new Error(`host file never appeared in guest /workspace within ${SYNC_TIMEOUT}ms\n${await guestSyncDiag()}`);
    }
    console.log("✓ host→guest sync (file written on host visible in guest)");

    // Guest→host direction (same nonce, opposite way).
    await run(`echo ${SYNC_NONCE} > /workspace/guest-to-host.txt; echo G2H_DONE`, /G2H_DONE/, 15000);
    const g2hPath = path.join(workspaceDir, "guest-to-host.txt");
    let sawGuestFile = false;
    const g2hDeadline = Date.now() + SYNC_TIMEOUT;
    while (!sawGuestFile) {
      try {
        sawGuestFile = fs.readFileSync(g2hPath, "utf8").includes(SYNC_NONCE);
      } catch {
        /* not synced yet */
      }
      if (!sawGuestFile) {
        if (Date.now() > g2hDeadline) break;
        await sleep(2000);
      }
    }
    if (!sawGuestFile) throw new Error(`guest file never appeared on host workspace within ${SYNC_TIMEOUT}ms\n${await guestSyncDiag()}`);
    console.log("✓ guest→host sync (file written in guest visible on host)");

    // Egress round trip: guest curl → proxy relay → mux → host proxy → share.
    const curlCmd =
      `no_proxy=' ' NO_PROXY=' ' code=$(curl -s -o /dev/null -w '%{http_code}' ` +
      `-u valence:${shareCfg.token} -X PROPFIND -H 'Depth: 0' ` +
      `-x http://valencebox:testtoken123@127.0.0.1:${GUEST_PROXY_RELAY_PORT} ` +
      `http://127.0.0.1:${shareCfg.port}/); echo "HTTPCODE_$code"`;
    const curlOut = await run(curlCmd, /HTTPCODE_\d{3}/, 30000);
    const code = curlOut.match(/HTTPCODE_(\d{3})/)?.[1];
    if (code !== "207") throw new Error(`PROPFIND via proxy relay returned ${code ?? "?"} (expected 207)`);
    console.log("✓ egress round trip: curl → proxy relay → mux → EgressProxy → WebDAV (207)");

    // Transparent proxy gate:
    // 1. Fake-DNS on 127.0.0.1:53 resolves synthetic hostnames into 198.18.0.0/15.
    const dnsOut = await run(
      `getent ahostsv4 tproxy.valencebox.test | head -1 | awk '{print $1}'; echo "DNS_"'DONE'`,
      /198\.18\.\d+\.\d+[\s\S]*DNS_DONE/,
      15000,
    );
    const fakeIp = dnsOut.match(/(198\.18\.\d+\.\d+)/)?.[1];
    if (!fakeIp) throw new Error(`Fake-DNS did not return 198.18.x.y: ${dnsOut}`);
    console.log(`✓ Fake-DNS resolved tproxy.valencebox.test → ${fakeIp}`);

    // 2. Non-proxy-aware client (env -i strips HTTP_PROXY/http_proxy, no -x flag)
    //    connects to hostname → Fake-DNS → lo OUTPUT REDIRECT → valencebox-mux:3129
    //    (SO_ORIGINAL_DST) → mux "tproxy:<host>:<port>" → EgressProxy → WebDAV (207).
    const tproxyAllowCmd =
      `tcode=$(env -i PATH=/usr/bin:/bin curl -s -o /dev/null -w '%{http_code}' ` +
      `-u valence:${shareCfg.token} -X PROPFIND -H 'Depth: 0' ` +
      `-H 'Host: 127.0.0.1:${shareCfg.port}' ` +
      `http://tproxy.valencebox.test:${shareCfg.port}/); echo "TPROXY_ALLOW_$tcode"`;
    const tproxyAllowOut = await run(tproxyAllowCmd, /TPROXY_ALLOW_\d{3}/, 30000);
    const tAllowCode = tproxyAllowOut.match(/TPROXY_ALLOW_(\d{3})/)?.[1];
    if (tAllowCode !== "207") {
      throw new Error(`transparent PROPFIND (no HTTP_PROXY) returned ${tAllowCode ?? "?"} (expected 207)`);
    }
    if (!seenTproxyTargets.includes(`tproxy:tproxy.valencebox.test:${shareCfg.port}`)) {
      throw new Error(`expected tproxy:tproxy.valencebox.test:${shareCfg.port} in ${JSON.stringify(seenTproxyTargets)}`);
    }
    console.log("✓ transparent proxy: env-stripped curl → Fake-DNS → iptables REDIRECT → tproxy → WebDAV (207)");

    // 3. Disallowed host fails closed over the transparent path.
    const tproxyDenyCmd =
      `dcode=$(env -i PATH=/usr/bin:/bin curl -s -o /dev/null -w '%{http_code}' --max-time 5 ` +
      `http://blocked.valencebox.test:${shareCfg.port}/ || true); echo "TPROXY_DENY_$dcode"`;
    const tproxyDenyOut = await run(tproxyDenyCmd, /TPROXY_DENY_\d{3}/, 20000);
    const tDenyCode = tproxyDenyOut.match(/TPROXY_DENY_(\d{3})/)?.[1];
    if (tDenyCode !== "000" && tDenyCode !== "403") {
      throw new Error(`transparent denied host returned ${tDenyCode ?? "?"} (expected 000 or 403)`);
    }
    if (!seenTproxyTargets.includes(`tproxy:blocked.valencebox.test:${shareCfg.port}`)) {
      throw new Error(`expected tproxy:blocked.valencebox.test:${shareCfg.port} in ${JSON.stringify(seenTproxyTargets)}`);
    }
    console.log(`✓ transparent proxy policy: denied host blocked (${tDenyCode})`);

    // Raw probe of the SSH forward socket (captures the mux failure reason).
    console.log("[probe] starting; state:", mux.connected, (mux as any).stopped);
    const probe = await new Promise<string>((res) => {
      const s = net.createConnection(sshSockPath);
      let buf = "";
      s.on("connect", () => { buf += "connected;"; });
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("SSH-")) { s.destroy(); res(buf); } });
      s.on("error", (e) => { buf += `err:${e.message}`; res(buf + "err"); });
      s.on("close", () => { if (!buf.includes("SSH-") && !buf.startsWith("err:")) res(buf + "closed-no-banner"); });
      setTimeout(() => { s.destroy(); res(buf + "timeout"); }, 20000);
    });
    console.log("[probe]", probe, "mux.connected =", mux.connected, "stopped =", (mux as any).stopped);
    if (!probe.includes("SSH-")) throw new Error(`ssh forward probe failed: ${probe}`);
    console.log("✓ SSH banner received over host-initiated mux forward");

    // Full ssh login over the forward socket. execFile (async) — the mux
    // channel and forward listeners must keep serving while ssh runs;
    // execFileSync would freeze the event loop and starve the tunnel.
    const keyPath = path.join(paths.imagesDir(), "vm-debug");
    // cmd.exe (ssh's ProxyCommand shell on win32) takes plain double quotes;
    // JSON.stringify would double the backslashes of \\.\pipe\ paths.
    const q = (s: string): string =>
      process.platform === "win32" ? `"${s}"` : JSON.stringify(s);
    const proxyCmd = `${q(process.execPath)} ${q(bridgeJs)} ${q(sshSockPath)}`;
    const sshOut = await new Promise<string>((res, rej) => {
      execFile(
        "ssh",
        [
          "-o", "StrictHostKeyChecking=no", "-o", `UserKnownHostsFile=${DEV_NULL}`,
          "-o", `ProxyCommand=${proxyCmd}`,
          "-o", "ConnectTimeout=10",
          "-i", keyPath, "root@127.0.0.1", "echo SSH_OVER_MUX",
        ],
        { encoding: "utf8", timeout: 45000 },
        (err, stdout, stderr) => {
          if (err)
            rej(
              new Error(
                `ssh failed (exit ${(err as { code?: number }).code}): ${
                  String(stderr).trim().slice(0, 600) || err.message.slice(0, 200)
                }`,
              ),
            );
          else res(String(stdout));
        },
      );
    });
    if (!sshOut.includes("SSH_OVER_MUX")) throw new Error(`ssh over mux forward failed: ${sshOut}`);
    console.log("✓ SSH debug access over host-initiated mux forward");

  } finally {
    if (vm) await vm.stop();
    forwards?.close();
    await proxy?.stop();
    await share?.stop();
    try {
      if (baseDigestsBefore) {
        for (const [f, before] of baseDigestsBefore) {
          if (sha256File(f) !== before) throw new Error(`boot must not mutate the base image: ${f}`);
        }
        console.log("✓ base root + workspace images unchanged (sha256)");
      }
    } finally {
      // Nested finally: a failed digest check must neither leak SCRATCH nor
      // mask the original failure from the try block.
      fs.rmSync(SCRATCH, { recursive: true, force: true });
    }
  }
  console.log("ALL PORTABLE STRICT BOOT TESTS PASSED");
}

main().catch((e) => {
  console.error("FAIL:", e.message ?? e);
  process.exit(1);
});
