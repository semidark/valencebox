// Reconcile/doctor unit tests (design item 22 crash-truth pass). A fake
// "staged QEMU" (a sleep script named qemu-system-x86_64 under a fake
// resource root, with qemu-img symlinked to the staged one) stands in for
// real QEMU processes: ownership is matched by the VM dir path in argv, so
// the fake exercises the exact guard path. Linux/macOS only (process
// enumeration); skips elsewhere. Part of test:unit.
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { spawn, execFileSync, ChildProcess } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry } from "../src/core/registry";
import { resolveVmSpec } from "../src/core/spec";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const SANDBOX = path.resolve(__dirname, "..");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "reconcile-test-"));

async function main(): Promise<void> {
  if (process.platform !== "linux" && process.platform !== "darwin") {
    console.log(`platform ${process.platform} — SKIPPING reconcile tests`);
    return;
  }
  let realQemuImg: string;
  try {
    realQemuImg = new Paths({
      resourceRoot: path.join(SANDBOX, "resources"),
      imagesRoot: path.join(SANDBOX, "images"),
      stateRoot: path.join(tmp, "unused"),
      runtimeRoot: path.join(tmp, "unused"),
    }).qemuImgPath();
  } catch {
    console.log("staged qemu-img missing — SKIPPING reconcile tests");
    return;
  }

  // Fake staged QEMU tree: qemu-system-x86_64 is a sleep script; qemu-img
  // symlinks to the real staged binary (doctor needs it).
  const qemuDir = path.join(tmp, "res", "qemu", process.platform);
  fs.mkdirSync(qemuDir, { recursive: true });
  const fakeQemu = path.join(qemuDir, "qemu-system-x86_64");
  fs.writeFileSync(fakeQemu, "#!/bin/sh\nsleep 3600\n", { mode: 0o755 });
  try {
    fs.symlinkSync(realQemuImg, path.join(qemuDir, "qemu-img"));
  } catch {
    fs.copyFileSync(realQemuImg, path.join(qemuDir, "qemu-img"));
  }

  const paths = new Paths({
    resourceRoot: path.join(tmp, "res"),
    imagesRoot: path.join(SANDBOX, "images"),
    stateRoot: path.join(tmp, "state"),
    runtimeRoot: path.join(tmp, "run"),
  });
  const reg = new Registry({ paths });

  // Base + VMs.
  const src = path.join(tmp, "base-src");
  fs.mkdirSync(src, { recursive: true });
  execFileSync(realQemuImg, ["create", "-f", "qcow2", path.join(src, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src, "vmlinuz.bin"), "k");
  fs.writeFileSync(path.join(src, "initramfs.bin"), "i");
  const { hash } = await reg.importBase(src, "x86_64", "t");
  const ws = path.join(tmp, "ws");
  fs.mkdirSync(ws);
  const mk = (id: string) =>
    reg.create({ id, guest: "x86_64", baseHash: hash, workspaceDir: ws, spec: resolveVmSpec({}), workspaceMb: 512 });
  await mk("orph1");
  await mk("live1");
  await mk("hs1");
  await mk("fresh1");

  const spawned: ChildProcess[] = [];
  const spawnFakeQemu = (arg: string): number => {
    // detached → own process group, so cleanup can kill the script AND its
    // sleep child (reconcile's SIGKILL only reaches the script itself).
    const p = spawn(fakeQemu, [arg], { stdio: "ignore", detached: true });
    spawned.push(p);
    return p.pid!;
  };
  const alive = (pid: number): boolean => {
    try {
      process.kill(pid, 0);
    } catch {
      return false;
    }
    // Our own killed children linger as zombies (we must reap them); a
    // zombie is dead for reconcile purposes (real QEMUs are the worker's
    // children, reaped by init).
    if (process.platform === "linux") {
      try {
        const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
        return stat.slice(stat.lastIndexOf(")") + 2)[0] !== "Z";
      } catch {
        return false;
      }
    }
    if (process.platform === "darwin") {
      try {
        return !execFileSync("ps", ["-o", "stat=", "-p", String(pid)]).toString().trim().startsWith("Z");
      } catch {
        return false;
      }
    }
    return true;
  };
  const settle = () => new Promise((r) => setTimeout(r, 300));

  // ---- orphan: QEMU with VM dir in argv, no worker → reaped + reason ----
  fs.writeFileSync(path.join(paths.vmDir("orph1"), "boot-generation"), "gen-x:boot-1\n");
  const orphanPid = spawnFakeQemu(path.join(paths.vmDir("orph1"), "overlay.qcow2"));
  // ---- live worker: same shape but a live pidfile → skipped, never killed ----
  const sleeper = spawn("sleep", ["3600"], { stdio: "ignore" });
  spawned.push(sleeper);
  const rtLive = paths.vmRuntimeDir("live1");
  fs.mkdirSync(rtLive, { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(rtLive, "worker.pid"), JSON.stringify({ pid: sleeper.pid, nonce: "n", startedAt: "", protocolVersion: 1 }));
  const livePid = spawnFakeQemu(path.join(paths.vmDir("live1"), "overlay.qcow2"));
  // ---- foreign: staged-path QEMU matching no VM dir → reported, NOT killed ----
  const foreignPid = spawnFakeQemu(path.join(tmp, "deleted-vm-dir", "overlay.qcow2"));
  // ---- host-shutdown: booted marker, no worker/QEMU/exit hint ----
  fs.writeFileSync(path.join(paths.vmDir("hs1"), "boot-generation"), "gen-a:boot-9\n");
  await settle();

  const rep = await reg.reconcile();
  assert(rep.reaped.some((r) => r.id === "orph1" && r.pid === orphanPid), `orphan reaped: ${JSON.stringify(rep.reaped)}`);
  assert(!alive(orphanPid), "orphan QEMU is dead");
  const orphExit = JSON.parse(fs.readFileSync(path.join(paths.vmDir("orph1"), "state", "last-exit"), "utf8"));
  assert(orphExit.kind === "stopped" && orphExit.reason === "reaped", "orphan marked stopped(reaped)");
  assert(rep.skipped.some((s) => s.id === "live1" && s.why === "worker live"), "live worker skipped");
  assert(alive(livePid), "live VM's QEMU untouched");
  assert(rep.foreign.some((f) => f.pid === foreignPid), "foreign-qemu reported");
  assert(alive(foreignPid), "foreign-qemu NEVER killed");
  assert(rep.recorded.some((r) => r.id === "hs1" && r.reason === "host-shutdown"), "host-shutdown recorded");
  assert(!rep.recorded.some((r) => r.id === "fresh1"), "never-booted VM gets no reason");
  const hsStatus = await reg.status("hs1");
  assert(hsStatus.status.state === "stopped" && hsStatus.status.reason === "host-shutdown", "hs1 derives stopped(host-shutdown)");

  // Second pass is idempotent: reasons exist, nothing re-recorded.
  const rep2 = await reg.reconcile();
  assert(!rep2.recorded.some((r) => r.id === "hs1"), "no double-record");

  // ---- doctor: stale locks cleaned, tmp sweep, overlay check ----
  const rtHs = paths.vmRuntimeDir("hs1");
  fs.mkdirSync(rtHs, { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(rtHs, "worker.pid"), JSON.stringify({ pid: 999999, nonce: "n", startedAt: "", protocolVersion: 1 }));
  fs.writeFileSync(path.join(rtHs, "worker.sock"), "stale"); // not a live socket
  fs.mkdirSync(path.join(paths.vmsDir(), ".tmp-deadpid-999998"), { recursive: true });
  const doc = await reg.doctor();
  assert(!fs.existsSync(path.join(rtHs, "worker.pid")), "stale pidfile cleaned");
  assert(!fs.existsSync(path.join(rtHs, "worker.sock")), "stale socket cleaned");
  assert(!fs.existsSync(path.join(paths.vmsDir(), ".tmp-deadpid-999998")), "dead-pid tmp dir swept");
  const overlayCheck = doc.overlays.find((o) => o.overlay.includes("orph1"));
  assert(overlayCheck !== undefined && overlayCheck.clean, `clean overlay: ${JSON.stringify(overlayCheck)}`);
  assert(doc.errors.length === 0, `doctor errors: ${doc.errors.join("; ")}`);

  // Cleanup: kill strays we spawned (process groups for the fake QEMUs).
  for (const p of spawned) {
    try {
      process.kill(-p.pid!, "SIGKILL"); // detached → negative pid = group
    } catch {
      try {
        p.kill("SIGKILL");
      } catch {
        /* gone */
      }
    }
  }
  console.log("ALL RECONCILE TESTS PASSED");
}

main()
  .then(() => fs.rmSync(tmp, { recursive: true, force: true }))
  .catch((err) => {
    fs.rmSync(tmp, { recursive: true, force: true });
    console.error("RECONCILE TESTS FAILED:", err);
    process.exit(1);
  });
