// Arbitration unit tests (design item 25): canonical workspace uniqueness,
// free-disk refusal (exit 3), memory-overcommit warning, and the fail-closed
// confirmation gate. Part of test:unit.
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { execFileSync } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry } from "../src/core/registry";
import { resolveVmSpec } from "../src/core/spec";
import {
  ArbitrationError,
  FREE_DISK_FLOOR_BYTES,
  canonicalWorkspace,
  checkFreeDisk,
  checkMemoryCommitment,
  checkWorkspaceUniqueness,
  defaultHostProbe,
  defaultWorkspaceDir,
  gateWorkspaceDir,
  runArbitration,
  workspaceConflict,
} from "../src/core/arbitration";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const SANDBOX = path.resolve(__dirname, "..");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "arb-test-"));

async function expectError(fn: () => Promise<unknown> | void, label: string, check?: (e: any) => void): Promise<void> {
  try {
    await fn();
  } catch (e) {
    if (check) check(e);
    return;
  }
  throw new Error(`ASSERTION FAILED: expected error (${label})`);
}

async function main(): Promise<void> {
  // ---- pure path logic ----
  const a = path.join(tmp, "proj");
  const sub = path.join(a, "sub");
  fs.mkdirSync(sub, { recursive: true });
  assert(workspaceConflict(a, a) === "equal", "equal detected");
  assert(workspaceConflict(sub, a) === "nested" && workspaceConflict(a, sub) === "nested", "nested both directions");
  assert(workspaceConflict(path.join(tmp, "other"), a) === undefined, "siblings fine");
  assert(workspaceConflict(path.join(tmp, "projx"), a) === undefined, "prefix string is not nesting");
  const link = path.join(tmp, "link-to-proj");
  try {
    fs.symlinkSync(a, link);
    assert(canonicalWorkspace(link) === canonicalWorkspace(a), "symlink canonicalizes to target");
  } catch {
    /* symlink-less platform; realpath test skipped */
  }
  assert(defaultWorkspaceDir(new Paths({ resourceRoot: "r", imagesRoot: "i", stateRoot: "/s", runtimeRoot: "/r" }), "vm1") === path.join("/s", "workspaces", "vm1"), "default workspace under state dir");

  // ---- registry-backed uniqueness ----
  let qemuImg: string;
  try {
    qemuImg = new Paths({
      resourceRoot: path.join(SANDBOX, "resources"),
      imagesRoot: path.join(SANDBOX, "images"),
      stateRoot: tmp,
      runtimeRoot: tmp,
    }).qemuImgPath();
  } catch {
    console.log("staged qemu-img missing — SKIPPING arbitration registry tests");
    return;
  }
  const paths = new Paths({
    resourceRoot: path.join(SANDBOX, "resources"),
    imagesRoot: path.join(SANDBOX, "images"),
    stateRoot: path.join(tmp, "state"),
    runtimeRoot: path.join(tmp, "run"),
  });
  const reg = new Registry({ paths });
  const src = path.join(tmp, "base-src");
  fs.mkdirSync(src, { recursive: true });
  execFileSync(qemuImg, ["create", "-f", "qcow2", path.join(src, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src, "vmlinuz.bin"), "k");
  fs.writeFileSync(path.join(src, "initramfs.bin"), "i");
  const { hash } = await reg.importBase(src, "x86_64", "t");
  const wsA = path.join(tmp, "ws-a");
  const wsB = path.join(tmp, "ws-b");
  fs.mkdirSync(wsA, { recursive: true });
  fs.mkdirSync(wsB, { recursive: true });
  await reg.create({ id: "one", guest: "x86_64", baseHash: hash, workspaceDir: wsA, spec: resolveVmSpec({}) });
  await reg.create({ id: "two", guest: "x86_64", baseHash: hash, workspaceDir: wsB, spec: resolveVmSpec({}) });

  const uniq = (vmId: string, workspaceDir: string) =>
    checkWorkspaceUniqueness({ paths, registry: reg, vmId, workspaceDir });
  await uniq("three", path.join(tmp, "ws-c")); // disjoint → ok
  await uniq("one", wsA); // a VM's own workspace is excluded by id (start path)
  await expectError(() => uniq("one", wsB), "other VM's dir conflicts even for own id", (e) =>
    assert(/two/.test((e as Error).message), "names the conflicting vm"));
  await expectError(() => uniq("three", wsA), "equal workspace rejected", (e) =>
    assert(e instanceof ArbitrationError && /same dir/.test(e.message), `equal msg: ${e}`));
  await expectError(() => uniq("three", path.join(wsA, "nested")), "nested workspace rejected");
  await expectError(() => uniq("three", path.dirname(wsA)), "parent-of-workspace rejected");

  // ---- free disk (injected probe) ----
  const probe = (free: number, ramMb = 1 << 20) => ({ freeBytes: () => free, totalMemMb: () => ramMb });
  checkFreeDisk({ stateDir: tmp, overlayActualBytes: 0, probe: probe(FREE_DISK_FLOOR_BYTES + 1) });
  await expectError(
    () => checkFreeDisk({ stateDir: tmp, overlayActualBytes: 2 * 1024 ** 3, probe: probe(11 * 1024 ** 3) }),
    "disk floor + reserve",
    (e) => {
      assert(e instanceof ArbitrationError, "ArbitrationError");
      assert(e.exitCode === 3, `exit code 3: ${e.exitCode}`);
      assert(/GiB free/.test(e.message) && /growth reserve/.test(e.message), `numbers in message: ${e.message}`);
    },
  );
  // The real probe must at least answer (statvfs behind the abstraction).
  assert(defaultHostProbe.freeBytes(tmp) > 0, "real statvfs answers");

  // ---- memory commitment ----
  assert(checkMemoryCommitment({ committedSpecs: [{ memMb: 4096, balloonFloorMb: 512 }], probe: probe(0, 8192) }) === undefined, "under RAM: silent");
  const warn = checkMemoryCommitment({
    committedSpecs: [
      { memMb: 4096, balloonFloorMb: 512 },
      { memMb: 4096, balloonFloorMb: 512 },
    ],
    probe: probe(0, 4096),
  });
  assert(warn !== undefined && /overcommit/.test(warn), `overcommit warns: ${warn}`);

  // ---- confirmation gate ----
  const allowedRoot = path.join(tmp, "allowed");
  fs.mkdirSync(allowedRoot, { recursive: true });
  await gateWorkspaceDir({ workspaceDir: path.join(allowedRoot, "vm"), allowlist: [allowedRoot], stdinIsTty: false });
  await expectError(
    () => gateWorkspaceDir({ workspaceDir: wsA, allowlist: [allowedRoot], stdinIsTty: false }),
    "non-TTY fails closed",
    (e) => assert(/--yes/.test(String((e as Error).message)), "names --yes"),
  );
  await gateWorkspaceDir({ workspaceDir: wsA, allowlist: [allowedRoot], stdinIsTty: false, yes: true });
  await expectError(
    () => gateWorkspaceDir({ workspaceDir: wsA, allowlist: [allowedRoot], stdinIsTty: true, confirm: async () => false }),
    "declined confirmation",
  );
  await gateWorkspaceDir({ workspaceDir: wsA, allowlist: [allowedRoot], stdinIsTty: true, confirm: async () => true });

  // ---- full pass: warnings surface, gate skipped in worker context ----
  const res = await runArbitration({
    paths,
    registry: reg,
    vmId: "three",
    workspaceDir: path.join(tmp, "ws-c"),
    memMb: 1 << 20, // absurd: forces the overcommit warning
    balloonFloorMb: 512,
    skipGate: true,
    probe: probe(FREE_DISK_FLOOR_BYTES + 1, 1024),
  });
  assert(res.warnings.length === 1 && /overcommit/.test(res.warnings[0]), `warning surfaced: ${JSON.stringify(res.warnings)}`);
  await expectError(
    () => runArbitration({ paths, registry: reg, vmId: "three", workspaceDir: wsA, memMb: 512, balloonFloorMb: 512, skipGate: true, probe: probe(FREE_DISK_FLOOR_BYTES + 1) }),
    "uniqueness inside full pass",
  );

  console.log("ALL ARBITRATION TESTS PASSED");
}

main()
  .then(() => fs.rmSync(tmp, { recursive: true, force: true }))
  .catch((err) => {
    fs.rmSync(tmp, { recursive: true, force: true });
    console.error("ARBITRATION TESTS FAILED:", err);
    process.exit(1);
  });
