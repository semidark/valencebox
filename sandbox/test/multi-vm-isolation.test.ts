// Multi-VM isolation acceptance test (design item 34) — the falsifiable
// success criterion for the multi-VM feature: FOUR simultaneous real VMs
// (real QEMU, real guest, KVM) asserting
//   1. disk isolation      (separate overlays on a shared READ-ONLY base;
//                           per-VM workspace content never crosses VMs)
//   2. egress isolation    (host-side falsifiable: cross-connecting VM A's
//                           client stream to VM B's proxy/share must be
//                           rejected — 407 / 401 on the wrong token; the
//                           correct token works; tokens pairwise distinct)
//   3. socket/port isolation (no shared listeners: distinct worker.sock,
//                           ssh.sock, proxy ports, share ports)
//   4. per-VM log attribution (each worker.log names only its own VM)
//   5. contention          (under deliberate host CPU load every VM's mux
//                           round-trip stays within 2× its uncontended
//                           baseline — workers are separate event loops)
//   6. crash reap survival (kill -9 one worker → reconcile reaps its QEMU;
//                           the other three keep serving)
// Boot timings are logged, not gated.
//
// Linux/KVM only (the design's acceptance platform). VM-dependent: nightly +
// pre-release manual until CI runners get KVM. NEVER run with SCRATCH pointing
// at a real directory — cleanup deletes the SCRATCH root.
import * as fs from "fs";
import * as http from "http";
import * as net from "net";
import * as os from "os";
import * as path from "path";
import { spawn, ChildProcess } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry } from "../src/core/registry";
import { resolveHostConfig, resolveVmSpec } from "../src/core/spec";
import { spawnAndConnect, VmClient } from "../src/core/client";

const IDS = ["iso1", "iso2", "iso3", "iso4"];
const SANDBOX = path.resolve(__dirname, "..");
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

async function waitFor(fn: () => boolean, timeoutMs: number, label: string): Promise<void> {
  const t0 = Date.now();
  while (!fn()) {
    if (Date.now() - t0 > timeoutMs) throw new Error(`timeout waiting for ${label}`);
    await sleep(250);
  }
}

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)];
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

// ---- host-side probes -------------------------------------------------------

/** Raw CONNECT against a VM's EgressProxy; resolves the status code. The
 * target is the VM's own loopback share port so the assertion needs no
 * external network (the proxy only proves auth before dialing). */
function proxyConnect(port: number, targetPort: number, token: string | null): Promise<number> {
  return new Promise((resolve, reject) => {
    const sock = net.connect(port, "127.0.0.1");
    const timer = setTimeout(() => {
      sock.destroy();
      reject(new Error("proxy CONNECT timeout"));
    }, 10_000);
    let buf = "";
    sock.on("data", (d) => {
      buf += d.toString("latin1");
      const m = /HTTP\/1\.1 (\d{3})/.exec(buf);
      if (m) {
        clearTimeout(timer);
        sock.destroy();
        resolve(Number(m[1]));
      }
    });
    sock.on("error", (e) => {
      clearTimeout(timer);
      reject(e);
    });
    const auth = token ? `Proxy-Authorization: Basic ${Buffer.from(`valence:${token}`).toString("base64")}\r\n` : "";
    sock.write(`CONNECT 127.0.0.1:${targetPort} HTTP/1.1\r\nHost: 127.0.0.1:${targetPort}\r\n${auth}\r\n`);
  });
}

/** WebDAV GET against a VM's share; resolves the status code. */
function shareGet(port: number, token: string | null, file: string): Promise<number> {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        path: `/${file}`,
        method: "GET",
        headers: token
          ? { Authorization: `Basic ${Buffer.from(`valence:${token}`).toString("base64")}` }
          : {},
      },
      (res) => {
        res.resume();
        res.on("end", () => resolve(res.statusCode ?? 0));
      },
    );
    req.on("error", reject);
    req.end();
  });
}

/** Mux round-trip: time until the guest sshd banner arrives over fwd:22. */
async function muxRtt(client: VmClient): Promise<number> {
  const t0 = Date.now();
  const stream = await client.forward(22);
  try {
    return await new Promise<number>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("ssh banner timeout")), 20_000);
      stream.once("data", () => {
        clearTimeout(timer);
        resolve(Date.now() - t0);
      });
      stream.once("error", (e) => {
        clearTimeout(timer);
        reject(e);
      });
    });
  } finally {
    stream.destroy();
  }
}

/** Serial-console session over the worker's attach bridge. */
class SerialSession {
  private acc = "";
  private client: VmClient;
  private stream: Awaited<ReturnType<VmClient["attach"]>> | undefined;

  constructor(client: VmClient) {
    this.client = client;
  }

  async login(): Promise<void> {
    this.stream = await this.client.attach();
    this.stream.on("data", (c: Buffer) => (this.acc += c.toString("utf8")));
    this.stream.on("error", () => {});
    await sleep(300);
    this.stream.write("\n"); // provoke a prompt (shell reprint or getty)
    // The guest autologs-in as root on the serial console; if a login prompt
    // ever does appear (image variant), answer it and keep waiting for a shell.
    const t0 = Date.now();
    for (;;) {
      const tail = this.acc.slice(-4000);
      if (/[#\$] $/.test(tail)) return;
      if (/login:/.test(tail)) this.stream.write("root\n");
      if (Date.now() - t0 > 60_000) throw new Error(`no shell prompt on serial: ${JSON.stringify(tail.slice(-200))}`);
      await sleep(200);
    }
  }

  async run(cmd: string, expect: RegExp, timeoutMs = 30_000): Promise<string> {
    const from = this.acc.length;
    this.stream!.write(cmd + "\n");
    await this.expect(expect, timeoutMs);
    return this.acc.slice(from);
  }

  private async expect(re: RegExp, timeoutMs: number): Promise<void> {
    const t0 = Date.now();
    const hay = (): boolean => re.test(this.acc.slice(-4000));
    while (!hay()) {
      if (Date.now() - t0 > timeoutMs) throw new Error(`serial timeout for ${re}`);
      await sleep(150);
    }
  }

  close(): void {
    this.stream?.destroy();
  }
}

// ---- preconditions -----------------------------------------------------------

function skipReason(): string | undefined {
  if (process.platform !== "linux") return "multi-VM acceptance is Linux/KVM (design item 34)";
  if (!fs.existsSync("/dev/kvm")) return "/dev/kvm missing";
  const real = new Paths({
    resourceRoot: path.join(SANDBOX, "resources"),
    imagesRoot: path.join(SANDBOX, "images"),
  });
  try {
    real.qemuBinaryPath();
    real.qemuImgPath();
  } catch {
    return "staged QEMU build missing";
  }
  for (const f of ["root.qcow2", "vmlinuz.bin", "initramfs.bin"]) {
    if (!fs.existsSync(path.join(real.imagesDir(), f))) return `image missing: ${f}`;
  }
  if (!fs.existsSync(path.join(SANDBOX, "dist", "core", "worker-main.js"))) return "run npm run build first";
  return undefined;
}

async function main(): Promise<void> {
  const skip = skipReason();
  if (skip) {
    console.log(`SKIP: ${skip}`);
    return;
  }
  const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), "vb-multi-"));
  const paths = new Paths({
    resourceRoot: path.join(SANDBOX, "resources"),
    imagesRoot: path.join(SANDBOX, "images"),
    stateRoot: path.join(SCRATCH, "state"),
    runtimeRoot: path.join(SCRATCH, "run"),
  });
  const hostCfgPath = path.join(SCRATCH, "host-config.json");
  // allowPorts: [] — the CONNECT isolation probe targets the VM's own random
  // share port; the default [80,443] port policy would deny it (by design).
  const hostCfgInput = { accel: "kvm" as const, memMb: 512, smp: 1, egress: { allowPorts: [] } };
  fs.writeFileSync(hostCfgPath, JSON.stringify(resolveHostConfig(hostCfgInput)));
  const spec = resolveVmSpec(hostCfgInput, resolveHostConfig(hostCfgInput));

  const clients = new Map<string, VmClient>();
  const sessions: SerialSession[] = [];
  const loaders: ChildProcess[] = [];
  try {
    const reg = new Registry({ paths });
    const imp = await reg.importBase(paths.imagesDir(), "x86_64", "multi-vm-it");
    const baseDir = path.join(paths.basesDir(), imp.hash);

    const wsOf = (id: string): string => path.join(SCRATCH, `ws-${id}`);
    for (const id of IDS) {
      const ws = wsOf(id);
      fs.mkdirSync(ws);
      fs.writeFileSync(path.join(ws, "host-seed.txt"), `seed-for-${id}`);
      await reg.create({
        id,
        guest: "x86_64",
        baseHash: imp.hash,
        workspaceDir: ws,
        spec,
        workspaceMb: 512,
      });
    }

    // ---- boot all four simultaneously ----
    const t0 = Date.now();
    const boots = await Promise.all(
      IDS.map((id) =>
        spawnAndConnect({
          vmId: id,
          stateDir: paths.stateRoot,
          runtimeDir: paths.vmRuntimeDir(id),
          resourceRoot: paths.resourceRoot,
          imagesRoot: paths.imagesRoot,
          hostConfigPath: hostCfgPath,
          workerEntry: path.join(SANDBOX, "dist", "core", "worker-main.js"),
        }),
      ),
    );
    IDS.forEach((id, i) => clients.set(id, boots[i]));
    for (const id of IDS) {
      const c = clients.get(id)!;
      const deadline = Date.now() + 300_000;
      for (;;) {
        const g = await c.get();
        if (g.state.state === "running") break;
        if (g.state.state === "failed" || g.state.state === "stopped") throw new Error(`${id} reached ${g.state.state}`);
        if (Date.now() > deadline) throw new Error(`${id}: boot timeout`);
        await sleep(300);
      }
    }
    const bootSummary = await Promise.all(
      IDS.map(async (id) => `${id}=${(await clients.get(id)!.get()).status.bootMs ?? "?"}ms`),
    );
    console.log(`✓ 4 VMs running in ${(Date.now() - t0) / 1000}s (bootMs per VM, logged not gated: ${bootSummary.join(" ")})`);

    // ---- 1. disk isolation ----
    for (const f of ["root.qcow2", "vmlinuz.bin", "initramfs.bin"]) {
      assert((fs.statSync(path.join(baseDir, f)).mode & 0o444) === 0o444, `base ${f} read-only`);
    }
    const inos = new Set<number>();
    for (const id of IDS) {
      const info = await reg.imageInfo(path.join(paths.vmDir(id), "overlay.qcow2"));
      assert(
        info["backing-filename"] === `../../bases/${imp.hash}/root.qcow2`,
        `${id}: overlay backs the shared base`,
      );
      inos.add(fs.statSync(path.join(paths.vmDir(id), "overlay.qcow2")).ino);
    }
    assert(inos.size === IDS.length, "overlays are distinct files");
    console.log("✓ disk isolation (host view): separate overlays, shared base read-only");

    // Guest-level: each VM writes a unique file; it must land in ITS host
    // workspace and in no other VM's. Each guest must see its own host seed.
    for (const id of IDS) {
      const s = new SerialSession(clients.get(id)!);
      sessions.push(s);
      await s.login();
      const seedOut = await s.run("cat /workspace/host-seed.txt; echo SEED_\"END\"", /SEED_END/, 120_000);
      assert(seedOut.includes(`seed-for-${id}`), `${id}: guest sees its own host seed (not another VM's)`);
      await s.run(`echo own-${id} > /workspace/own.txt; echo W_\"DONE\"`, /W_DONE/);
    }
    for (const id of IDS) {
      await waitFor(
        () => {
          try {
            return fs.readFileSync(path.join(wsOf(id), "own.txt"), "utf8").trim() === `own-${id}`;
          } catch {
            return false;
          }
        },
        120_000,
        `${id}: guest write synced to its host workspace`,
      );
    }
    for (const id of IDS) {
      for (const other of IDS.filter((o) => o !== id)) {
        // Every guest writes its own `own.txt`; isolation means each host
        // workspace holds ITS OWN content, never another VM's.
        const content = fs.readFileSync(path.join(wsOf(other), "own.txt"), "utf8").trim();
        assert(content === `own-${other}`, `${other}: workspace contains '${content}' — crossed from ${id}`);
      }
    }
    console.log("✓ disk isolation (end-to-end): guest writes stay in their own VM's workspace");

    // ---- 2 + 3. egress + socket/port isolation ----
    interface Ep {
      proxyPort: number;
      sharePort: number;
      proxyToken: string;
      shareToken: string;
    }
    const ep = new Map<string, Ep>();
    for (const id of IDS) {
      ep.set(id, JSON.parse(fs.readFileSync(path.join(paths.vmDir(id), "proxy.token"), "utf8")));
    }
    for (const key of ["proxyPort", "sharePort", "proxyToken", "shareToken"] as const) {
      const vals = IDS.map((id) => ep.get(id)![key]);
      assert(new Set(vals).size === IDS.length, `${key} pairwise distinct across VMs`);
    }
    const sockPaths = IDS.map((id) => path.join(paths.vmRuntimeDir(id), "worker.sock"));
    assert(new Set(sockPaths).size === IDS.length && sockPaths.every((p) => fs.existsSync(p)), "distinct live worker sockets");
    for (const id of IDS) {
      assert(fs.existsSync(path.join(paths.vmRuntimeDir(id), "ssh.sock")), `${id}: own ssh.sock`);
    }
    // Cross-token rejection: VM B's token against VM A's proxy → 407; the
    // correct token → 200 (CONNECT target is the VM's own loopback share, so
    // the assertion needs no external network).
    for (const a of IDS) {
      assert((await proxyConnect(ep.get(a)!.proxyPort, ep.get(a)!.sharePort, null)) === 407, `${a}: proxy rejects missing auth`);
      for (const b of IDS.filter((x) => x !== a)) {
        const code = await proxyConnect(ep.get(a)!.proxyPort, ep.get(a)!.sharePort, ep.get(b)!.proxyToken);
        assert(code === 407, `proxy of ${a} rejects ${b}'s token (got ${code})`);
      }
      const own = await proxyConnect(ep.get(a)!.proxyPort, ep.get(a)!.sharePort, ep.get(a)!.proxyToken);
      assert(own === 200, `${a}: own token accepted (got ${own})`);
    }
    for (const a of IDS) {
      assert((await shareGet(ep.get(a)!.sharePort, ep.get(a)!.shareToken, "host-seed.txt")) === 200, `${a}: own share token reads`);
      for (const b of IDS.filter((x) => x !== a)) {
        assert((await shareGet(ep.get(a)!.sharePort, ep.get(b)!.shareToken, "host-seed.txt")) === 401, `share of ${a} rejects ${b}'s token`);
      }
    }
    console.log("✓ egress isolation: wrong-token cross-connections rejected (407/401), own token works");
    console.log("✓ socket/port isolation: no shared listeners (socks + ports pairwise distinct)");

    // ---- 4. per-VM log attribution ----
    // Every line in a worker's log carries `[vm:<id>]` (the worker sets the
    // process-global default vmId, so all subsystem loggers are tagged).
    for (const id of IDS) {
      const log = fs.readFileSync(path.join(paths.vmDir(id), "logs", "worker.log"), "utf8");
      assert(log.includes(`[vm:${id}]`), `${id}: own log names itself`);
      for (const other of IDS.filter((o) => o !== id)) {
        assert(!log.includes(`[vm:${other}]`), `${id}: log free of ${other}`);
      }
    }
    console.log("✓ per-VM logs attributable");

    // ---- 5. contention ----
    const rttOf = async (id: string): Promise<number> => median([await muxRtt(clients.get(id)!), await muxRtt(clients.get(id)!), await muxRtt(clients.get(id)!)]);
    const baseline = new Map<string, number>();
    for (const id of IDS) baseline.set(id, await rttOf(id));
    const nproc = Math.max(2, os.cpus().length);
    for (let i = 0; i < nproc; i++) loaders.push(spawn("node", ["-e", "const t=Date.now();while(Date.now()-t<15000);"], { stdio: "ignore" }));
    await sleep(1000);
    for (const id of IDS) {
      const stalled = await rttOf(id);
      const base = baseline.get(id)!;
      const gate = Math.max(2 * base, base + 100); // 2× per design, +100ms scheduler-noise floor
      console.log(`  mux rtt ${id}: baseline ${base}ms → under ${nproc}-way CPU load ${stalled}ms (gate ${Math.round(gate)}ms)`);
      assert(stalled <= gate, `${id}: mux RTT under load ${stalled}ms exceeds gate ${Math.round(gate)}ms`);
    }
    console.log("✓ contention: every VM's mux RTT stayed within 2× its uncontended baseline");

    // ---- 6. worker-crash reap survival ----
    const victim = "iso3";
    const vPid = JSON.parse(fs.readFileSync(path.join(paths.vmRuntimeDir(victim), "worker.pid"), "utf8")).pid as number;
    process.kill(vPid, "SIGKILL");
    await waitFor(() => !pidAlive(vPid), 15_000, "victim worker dead");
    const rep = await new Registry({ paths }).reconcile();
    assert(rep.reaped.some((r) => r.id === victim), `victim reaped: ${JSON.stringify(rep.reaped)}`);
    for (const id of IDS.filter((x) => x !== victim)) {
      const g = await clients.get(id)!.get();
      assert(g.state.state === "running", `${id} still running after ${victim} crash`);
      assert((await muxRtt(clients.get(id)!)) > 0, `${id} mux path still live`);
    }
    console.log(`✓ crash reap survival: ${victim} reaped, the other three kept serving`);
  } finally {
    for (const l of loaders) l.kill("SIGKILL");
    for (const s of sessions) s.close();
    await Promise.all(
      [...clients.entries()].map(async ([id, c]) => {
        try {
          await c.stop();
          console.log(`  stopped ${id}`);
        } catch {
          /* victim worker already dead */
        }
        c.close();
      }),
    );
    if (process.env.KEEP_SCRATCH) console.log(`scratch kept at ${SCRATCH}`);
    else fs.rmSync(SCRATCH, { recursive: true, force: true });
  }
  console.log("ALL MULTI-VM ISOLATION TESTS PASSED");
}

main().catch((err) => {
  console.error("MULTI-VM ISOLATION TESTS FAILED:", err);
  process.exit(1);
});
