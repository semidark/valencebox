// Registry unit tests (design item 22): base import, atomic create, list/status
// derivation, destroy/rebuild refusal semantics. Uses the staged qemu-img for
// real qcow2 operations; skips itself when the staged build is missing (same
// rule as the guest-mux integration test). Part of test:unit.
import * as fs from "fs";
import * as os from "os";
import * as net from "net";
import * as path from "path";
import { spawn, execFileSync } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry, BOOT_NEVER, computeBaseHash, verifyBaseImage, uncleanStartBlock, baseUpgradeHint } from "../src/core/registry";
import { controlSocket } from "../src/core/sock";
import { resolveVmSpec } from "../src/core/spec";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const SANDBOX = path.resolve(__dirname, "..");
const RESOURCE_ROOT = path.join(SANDBOX, "resources");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "registry-test-"));
const paths = new Paths({
  resourceRoot: RESOURCE_ROOT,
  imagesRoot: path.join(SANDBOX, "images"),
  stateRoot: path.join(tmp, "state"),
  runtimeRoot: path.join(tmp, "run"),
});

async function main(): Promise<void> {
  let qemuImg: string;
  try {
    qemuImg = paths.qemuImgPath();
  } catch {
    console.log("staged qemu-img missing — SKIPPING registry tests");
    return;
  }
  const reg = new Registry({ paths });

  // ---- fake base source (small real qcow2 + junk kernel/initrd) ----
  const src = path.join(tmp, "base-src");
  fs.mkdirSync(src, { recursive: true });
  execFileSync(qemuImg, ["create", "-f", "qcow2", path.join(src, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src, "vmlinuz.bin"), "fake-kernel");
  fs.writeFileSync(path.join(src, "initramfs.bin"), "fake-initrd");

  // ---- importBase: atomic, content-addressed, idempotent ----
  const imp = await reg.importBase(src, "x86_64", "test-1");
  assert(/^[0-9a-f]{64}$/.test(imp.hash), `base hash ${imp.hash}`);
  assert(!imp.already, "first import is new");
  assert(fs.existsSync(path.join(imp.dir, "root.qcow2")), "base root copied");
  const manifest = JSON.parse(fs.readFileSync(path.join(imp.dir, "base-manifest.json"), "utf8"));
  assert(manifest.hash === imp.hash && manifest.version === "test-1", "manifest written");
  assert((fs.statSync(path.join(imp.dir, "root.qcow2")).mode & 0o444) === 0o444, "base files read-only");
  const imp2 = await reg.importBase(src, "x86_64", "test-1");
  assert(imp2.already && imp2.hash === imp.hash, "second import is idempotent");
  assert(verifyBaseImage(paths.basesDir(), imp.hash).ok, "verifyBaseImage ok");
  assert(!verifyBaseImage(paths.basesDir(), "0".repeat(64)).ok, "missing base refused");
  // Tampered manifest → hash mismatch.
  const badDir = path.join(paths.basesDir(), imp.hash);
  const origManifest = fs.readFileSync(path.join(badDir, "base-manifest.json"));
  fs.writeFileSync(path.join(badDir, "base-manifest.json"), JSON.stringify({ hash: "deadbeef" }));
  assert(!verifyBaseImage(paths.basesDir(), imp.hash).ok, "manifest hash mismatch detected");
  fs.writeFileSync(path.join(badDir, "base-manifest.json"), origManifest);
  // computeBaseHash is deterministic over content.
  assert(computeBaseHash(src, "x86_64").hash === imp.hash, "hash deterministic");

  // ---- create ----
  const ws = path.join(tmp, "host-ws");
  fs.mkdirSync(ws);
  fs.writeFileSync(path.join(ws, "keep.txt"), "canonical host dir");
  const meta = await reg.create({
    id: "dev1",
    guest: "x86_64",
    baseHash: imp.hash,
    workspaceDir: ws,
    spec: resolveVmSpec({}),
    workspaceMb: 512,
    userData: "#cloud-config\npackages: [htop]\n",
  });
  const vmDir = paths.vmDir("dev1");
  assert(meta.generation.startsWith("gen-"), "generation stamped");
  for (const f of ["meta.json", "overlay.qcow2", "workspace.qcow2", "seed.img", "boot-generation"]) {
    assert(fs.existsSync(path.join(vmDir, f)), `create wrote ${f}`);
  }
  assert(fs.existsSync(path.join(vmDir, "logs")) && fs.existsSync(path.join(vmDir, "state")), "logs/ + state/ dirs");
  assert(fs.readFileSync(path.join(vmDir, "boot-generation"), "utf8").trim() === BOOT_NEVER, "boot marker starts 'never'");
  // win32: mkdir mode bits are ignored (NTFS ACLs don't map to 0700); skip.
  if (process.platform !== "win32") {
    assert((fs.statSync(vmDir).mode & 0o077) === 0, "vm dir is 0700");
  }
  assert(!fs.readdirSync(paths.vmsDir()).some((n) => n.startsWith(".tmp-")), "no tmp dirs left behind");

  // Overlay: relative backing path resolving to the content-addressed base.
  const info = await reg.imageInfo(path.join(vmDir, "overlay.qcow2"));
  assert(
    info["backing-filename"] === `../../bases/${imp.hash}/root.qcow2`,
    `relative backing path: ${JSON.stringify(info["backing-filename"])}`,
  );
  assert(info["backing-filename-format"] === "qcow2", "backing format recorded (-F qcow2)");
  const wsInfo = await reg.imageInfo(path.join(vmDir, "workspace.qcow2"));
  assert(wsInfo["virtual-size"] === 512 * 1024 * 1024, `workspace sized 512 MiB: ${wsInfo["virtual-size"]}`);
  assert(!wsInfo["format"] || wsInfo["format"] === "qcow2", "workspace is qcow2 (unformatted inside)");
  assert(fs.statSync(path.join(vmDir, "seed.img")).size >= 2 * 1024 * 1024, "seed.img written");

  // Refusals: duplicate id, bad ids, missing base, relative workspace.
  await assertReject(() => reg.create({ id: "dev1", guest: "x86_64", baseHash: imp.hash, workspaceDir: ws, spec: resolveVmSpec({}) }), "already exists");
  await assertReject(() => reg.create({ id: "Bad Id!", guest: "x86_64", baseHash: imp.hash, workspaceDir: ws, spec: resolveVmSpec({}) }), "invalid id");
  await assertReject(() => reg.create({ id: "x", guest: "x86_64", baseHash: "f".repeat(64), workspaceDir: ws, spec: resolveVmSpec({}) }), "unknown base");
  await assertReject(() => reg.create({ id: "x", guest: "x86_64", baseHash: imp.hash, workspaceDir: "rel/path", spec: resolveVmSpec({}) }), "relative workspaceDir");

  // ---- list / status derivation ----
  let entries = await reg.list();
  assert(entries.length === 1 && entries[0].id === "dev1", "list enumerates the VM");
  // Created but never booted (BOOT_NEVER marker, no hint): plain stopped.
  assert(entries[0].status.state === "stopped" && entries[0].status.reason === undefined, "never booted → plain stopped");
  // Marker missing (fail closed): no hint + no marker stays worker-crash.
  fs.rmSync(path.join(vmDir, "boot-generation"));
  const noMarker = await reg.status("dev1");
  assert(noMarker.status.reason === "worker-crash", "no marker, no hint → stopped(worker-crash)");
  fs.writeFileSync(path.join(vmDir, "boot-generation"), "gen-x:boot-1\n");
  const bootedNoHint = await reg.status("dev1");
  assert(bootedNoHint.status.reason === "worker-crash", "booted marker, no hint → stopped(worker-crash)");
  fs.writeFileSync(path.join(vmDir, "boot-generation"), `${BOOT_NEVER}\n`);

  // Fake a live worker: pidfile with a live foreign pid + live worker.sock.
  // (node timer instead of `sleep`: win32 has no sleep binary.)
  const sleeper = spawn(process.execPath, ["-e", "setTimeout(() => {}, 60_000)"], { stdio: "ignore" });
  const rtDir = paths.vmRuntimeDir("dev1");
  fs.mkdirSync(rtDir, { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(rtDir, "worker.pid"), JSON.stringify({ pid: sleeper.pid, nonce: "n", startedAt: "", protocolVersion: 1 }));
  const fakeSockPath = controlSocket(rtDir, "worker");
  const fakeServer = net.createServer();
  await new Promise<void>((r) => fakeServer.listen(fakeSockPath, r));
  const live = await reg.status("dev1");
  assert(live.status.state === "starting", `live worker → starting (got ${live.status.state})`);
  assert(live.workerPid === sleeper.pid, "worker pid surfaced");

  // destroy refuses on a live VM; force kills the worker and deletes dirs.
  await assertReject(() => reg.destroy("dev1"), "destroy refuses on live vm");
  await reg.destroy("dev1", { force: true });
  fakeServer.close();
  assert(!fs.existsSync(vmDir), "vm dir deleted");
  assert(!fs.existsSync(rtDir), "runtime dir deleted");
  assert(fs.existsSync(path.join(ws, "keep.txt")), "host workspaceDir NEVER deleted");
  // killWorker already waited for the pid to die; verify without a racy
  // 'exit' listener (it may have fired before we could attach).
  let sleeperDead = false;
  try {
    process.kill(sleeper.pid!, 0);
  } catch {
    sleeperDead = true;
  }
  assert(sleeperDead, "force destroy killed the worker");

  // ---- rebuild (CUJ 4: re-materializes from the current images base) ----
  // The registry resolves the base at rebuild from its images root, so run the
  // rebuild cases against registries whose images root is the (fake) source —
  // identical content keeps the registered base; a newer source rebases.
  const rebuildPaths = new Paths({
    resourceRoot: RESOURCE_ROOT,
    imagesRoot: src,
    stateRoot: paths.stateRoot,
    runtimeRoot: paths.runtimeRoot,
  });
  const regRebuild = new Registry({ paths: rebuildPaths });
  const meta2 = await regRebuild.create({ id: "rb", guest: "x86_64", baseHash: imp.hash, workspaceDir: ws, spec: resolveVmSpec({}), workspaceMb: 512 });
  const rebuilt = await regRebuild.rebuild("rb");
  assert(rebuilt.generation !== meta2.generation, "rebuild bumps generation (new instance-id)");
  assert(rebuilt.baseHash === imp.hash, "same images source keeps the registered base");
  assert(fs.readFileSync(path.join(vmDirFor("rb"), "boot-generation"), "utf8").trim() === BOOT_NEVER, "marker reset");
  const exitHint = JSON.parse(fs.readFileSync(path.join(vmDirFor("rb"), "state", "last-exit"), "utf8"));
  assert(exitHint.kind === "stopped" && exitHint.reason === "user-stop", "last-exit updated");
  const rbInfo = await regRebuild.imageInfo(path.join(vmDirFor("rb"), "overlay.qcow2"));
  assert(rbInfo["backing-filename"] === `../../bases/${imp.hash}/root.qcow2`, "rebuild keeps relative backing");
  // rebuild refuses while a worker is live (the live gate fires before any
  // base re-resolution, so the main registry's real images root is never hit).
  fs.mkdirSync(paths.vmRuntimeDir("rb"), { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(paths.vmRuntimeDir("rb"), "worker.pid"), JSON.stringify({ pid: process.pid, nonce: "n", startedAt: "", protocolVersion: 1 }));
  await assertReject(() => reg.rebuild("rb"), "rebuild refuses on live vm");
  fs.unlinkSync(path.join(paths.vmRuntimeDir("rb"), "worker.pid"));

  // ---- base upgrade (CUJ 4): hint + rebuild rebases onto newer images ----
  // Matching images → no upgrade hint; a newer source → hint present + rebuild
  // re-backs the overlay onto the new base.
  assert(baseUpgradeHint(src, paths.basesDir(), "x86_64", imp.hash) === undefined, "matching images: no upgrade hint");
  const src2 = path.join(tmp, "base-src-2");
  fs.mkdirSync(src2, { recursive: true });
  execFileSync(qemuImg, ["create", "-f", "qcow2", path.join(src2, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src2, "vmlinuz.bin"), "fake-kernel-2");
  fs.writeFileSync(path.join(src2, "initramfs.bin"), "fake-initrd-2");
  assert(baseUpgradeHint(src2, paths.basesDir(), "x86_64", imp.hash) !== undefined, "newer images: upgrade hint present");
  const paths2 = new Paths({
    resourceRoot: RESOURCE_ROOT,
    imagesRoot: src2,
    stateRoot: paths.stateRoot,
    runtimeRoot: paths.runtimeRoot,
  });
  const reg2 = new Registry({ paths: paths2 });
  const meta3 = await reg2.create({ id: "rb2", guest: "x86_64", baseHash: (await reg2.importBase(src2, "x86_64", "test-2")).hash, workspaceDir: ws, spec: resolveVmSpec({}), workspaceMb: 512 });
  const hashBefore = meta3.baseHash;
  fs.writeFileSync(path.join(src2, "vmlinuz.bin"), "fake-kernel-2-upgraded"); // ship a newer image
  const rebuilt2 = await reg2.rebuild("rb2");
  assert(rebuilt2.baseHash !== hashBefore, "rebuild adopts a newer images base");
  const rb2Info = await reg2.imageInfo(path.join(vmDirFor("rb2"), "overlay.qcow2"));
  assert(rb2Info["backing-filename"] === `../../bases/${rebuilt2.baseHash}/root.qcow2`, "rebased overlay points at the new base");

  // ---- uncleanStartBlock: pure dirty-overlay start gate (item 3) ----
  // Only an unclean derived reason (host-shutdown/unknown) AND a failing
  // overlay blocks; everything else allows the start.
  assert(uncleanStartBlock("user-stop", { clean: false }) === undefined, "clean stop reason never blocks");
  assert(uncleanStartBlock(undefined, { clean: false }) === undefined, "no reason never blocks");
  assert(uncleanStartBlock("host-shutdown", { clean: true }) === undefined, "clean overlay never blocks");
  assert(uncleanStartBlock("worker-crash", { clean: false }) === undefined, "crash reason not gated here");
  const blocked = uncleanStartBlock("host-shutdown", { clean: false, output: "corrupt" });
  assert(!!blocked && blocked.includes("doctor --repair") && blocked.includes("--allow-unclean"), "host-shutdown + dirty overlay blocks with repair hint");
  assert(!!uncleanStartBlock("unknown", { clean: false }), "unknown reason + dirty overlay blocks");

  console.log("ALL REGISTRY TESTS PASSED");
}

function vmDirFor(id: string): string {
  return paths.vmDir(id);
}

async function assertReject(fn: () => Promise<unknown>, label: string): Promise<void> {
  try {
    await fn();
  } catch {
    return;
  }
  throw new Error(`ASSERTION FAILED: expected rejection (${label})`);
}

main()
  .then(() => fs.rmSync(tmp, { recursive: true, force: true }))
  .catch((err) => {
    fs.rmSync(tmp, { recursive: true, force: true });
    console.error("REGISTRY TESTS FAILED:", err);
    process.exit(1);
  });
