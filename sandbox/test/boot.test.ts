// QEMU rewrite boot test: boot to Ubuntu serial login, verify disk layout,
// and confirm key guest services are running (systemd). Strict-only (design
// P1 item 13): the VM boots with `-nic none` and reaches the host share
// through the virtio-serial mux tunnel.
//
// Runs WITH a real host WebDAV share so the fw_cfg share-config path is
// exercised end-to-end: the guest must load qemu_fw_cfg, read the share
// config from /sys/firmware, mount /host-workspace over the mux relay, and
// bring workspace-sync to a stable `active` state. Without a share the sync
// script exits on the missing davfs secrets and the `active` window is too
// short to sample.
import * as fs from "fs";
import * as path from "path";
import * as os from "os";
import * as crypto from "crypto";
import { spawnSync } from "child_process";
import { VmManager } from "../src/core/vm-manager";
import { HttpShare } from "../src/core/http-share";
import { Paths } from "../src/core/paths";
import { DEFAULT_WORKSPACE_MB } from "../src/core/registry";
import { buildSeedImage, defaultSeedFiles } from "../src/core/seed";

// Explicit asset roots (design P1 item 9): tests construct Paths directly,
// exactly like the future `vb` CLI will — no Electron discovery involved.
const paths = new Paths({
  resourceRoot: path.resolve(__dirname, "..", "resources"),
  imagesRoot: path.resolve(__dirname, "..", "images"),
});
import { x86_64Profile } from "../src/core/guest-profile";

const VERBOSE = !!process.env.VERBOSE;
const SCRATCH = process.env.SCRATCH ?? fs.mkdtempSync(path.join(os.tmpdir(), "boot-"));
const ACCEL = process.env.ACCEL;

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

/** Stream-hashed sha256 (root.qcow2 is hundreds of MB; never buffer it whole). */
function sha256File(file: string): string {
  const hash = crypto.createHash("sha256");
  const fd = fs.openSync(file, "r");
  try {
    const buf = Buffer.alloc(1 << 20);
    let n: number;
    while ((n = fs.readSync(fd, buf, 0, buf.length, null)) > 0) {
      hash.update(buf.subarray(0, n));
    }
  } finally {
    fs.closeSync(fd);
  }
  return hash.digest("hex");
}

/** Staged qemu-img only (paths.qemuImgPath() throws if the build is missing). */
function qemuImg(args: string[]): void {
  const res = spawnSync(paths.qemuImgPath(), args, { encoding: "utf8" });
  if (res.status !== 0) {
    throw new Error(`qemu-img ${args.join(" ")} failed (exit ${res.status}): ${(res.stderr ?? res.error?.message ?? "").toString().trim()}`);
  }
}

async function main() {
  const tmpDir = fs.mkdtempSync(path.join(SCRATCH, "boot-test-"));
  const hostWorkspace = fs.mkdtempSync(path.join(SCRATCH, "host-ws-"));
  let vm: VmManager | undefined;
  let share: HttpShare | undefined;
  let baseDigestBefore: string | undefined;

  try {
    const kernel = path.join(paths.imagesDir(), "vmlinuz.bin");
    const initrd = path.join(paths.imagesDir(), "initramfs.bin");
    const baseRootImage = paths.rootQcow2Path();

    if (!fs.existsSync(kernel)) throw new Error(`Kernel not found: ${kernel}`);
    if (!fs.existsSync(initrd)) throw new Error(`Initrd not found: ${initrd}`);
    if (!fs.existsSync(baseRootImage)) throw new Error(`Root image not found: ${baseRootImage}`);

    // Throwaway disks (test hygiene): booting mutates the writable root image
    // (qcow2 dirty bit) and the guest formats + writes the workspace disk, so
    // neither may be the shared asset under images/ — a mutated base desyncs
    // it from base-manifest.json and breaks Registry.importBase() consumers.
    // Mirror the production overlay pattern (registry.ts): writable overlay
    // backed by the base, base passed as an explicit read-only backing node.
    const rootImage = path.join(tmpDir, "root-overlay.qcow2");
    const workspaceImage = path.join(tmpDir, "workspace.qcow2");
    qemuImg(["create", "-f", "qcow2", "-F", "qcow2", "-b", baseRootImage, rootImage]);
    qemuImg(["create", "-f", "qcow2", workspaceImage, `${DEFAULT_WORKSPACE_MB}M`]);
    if (!fs.existsSync(rootImage)) throw new Error(`Root overlay not created: ${rootImage}`);
    if (!fs.existsSync(workspaceImage)) throw new Error(`Workspace image not created: ${workspaceImage}`);

    // ---- Host share: seed a file + the sync marker the guest waits for ----
    fs.writeFileSync(path.join(hostWorkspace, "host-seed.txt"), "hello-from-host");
    fs.writeFileSync(path.join(hostWorkspace, ".valence-sync-marker"), "");
    share = new HttpShare();
    const shareCfg = await share.start(hostWorkspace);
    // Strict mode: the guest reaches the share through its local mux relay,
    // so the fw_cfg port is the guest relay port (8081), not the host port.
    const GUEST_SHARE_RELAY = 8081;
    const shareConfigFile = path.join(tmpDir, "share-config.json");
    fs.writeFileSync(shareConfigFile, JSON.stringify({ port: GUEST_SHARE_RELAY, token: shareCfg.token }), { mode: 0o600 });
    console.log(`[test] host share on 127.0.0.1:${shareCfg.port} (guest relay :${GUEST_SHARE_RELAY})`);

    const profile = x86_64Profile(rootImage, workspaceImage, kernel, initrd);

    // Cloud-init seed (design item 26a): a real CIDATA NoCloud volume, built
    // exactly as `vb create` builds it, attached read-only as virtio-blk index
    // 2. The boot below is therefore a *seeded* boot, which is what the 3×
    // boot-time gate must measure. The seed's instance hostname is what the
    // guest reports from `hostname` (cloud-init owns it once a seed is present),
    // so it uses the guest's expected name.
    const seedImage = path.join(tmpDir, "seed.img");
    const seed = buildSeedImage("CIDATA", defaultSeedFiles({ vmId: "sandbox", generation: "test" }));
    const seedFd = fs.openSync(seedImage, "w", 0o600);
    try {
      seed.write(seedFd);
    } finally {
      fs.closeSync(seedFd);
    }
    console.log(`[test] cloud-init seed attached (${seed.size} bytes, CIDATA)`);

    vm = new VmManager({
      memoryMB: 512,
      smp: 1,
      tmpDir,
      paths,
      accel: (ACCEL as any) ?? "tcg",
      guestProfile: profile,
      kernel,
      initrd,
      rootImage,
      baseImage: baseRootImage,
      workspaceImage,
      kernelCmdline: profile.kernelCmdline,
      shareConfigFile,
      sharePort: GUEST_SHARE_RELAY,
      portForwards: [],
      seedImage,
    });

    if (VERBOSE) {
      vm.on("serial:data", (data: string) => process.stdout.write(data));
    }

    console.log("booting (strict: -nic none)...");
    // Regression guard: the VM must write only to the tmpDir overlay. Record
    // the base digest pre-boot and re-check it after the VM is stopped.
    baseDigestBefore = sha256File(baseRootImage);
    const t0 = Date.now();
    await vm.start();

    // Route the guest's share streams into the in-process HttpShare (as
    // main.ts does). No egress proxy is needed for this test's scope.
    const mux = vm.mux;
    if (!mux) throw new Error("mux channel missing");
    mux.onStream((target, stream) => {
      if (target === "share") share!.injectConnection(stream);
      else throw new Error(`unexpected mux target '${target}'`);
    });

    await vm.waitSerial(/login:/, 120000);
    const bootMs = Date.now() - t0;
    console.log(`✓ seeded boot to login prompt in ${(bootMs / 1000).toFixed(1)}s`);

    // Cloud-init boot-time verification gate (design item 26a): a seeded boot
    // must stay within 3× of the recorded fixture baselines (512 MB/1 vCPU:
    // 0.9 s HVF, 3.4 s KVM). The seed is a local virtio-blk device — no fetch,
    // no timeout — so its cost is structurally negligible; a regression past
    // 3× means the seed path broke in a way that stalls boot. TCG/WHPX are far
    // outside the budget and noisy, so they are logged, not gated (the design
    // states the acceptance criterion for HVF/KVM). Override: BASELINE_BOOT_MS.
    const BASELINES_MS: Record<string, number> = { kvm: 3400, hvf: 900 };
    const baseline = process.env.BASELINE_BOOT_MS
      ? Number(process.env.BASELINE_BOOT_MS)
      : BASELINES_MS[ACCEL ?? "tcg"];
    if (baseline && Number.isFinite(baseline)) {
      const limit = baseline * 3;
      if (bootMs > limit) {
        throw new Error(
          `seeded boot ${bootMs}ms exceeds 3× fixture baseline ${baseline}ms (limit ${limit}ms) — cloud-init boot-time regression (item 26a)`,
        );
      }
      console.log(`✓ seeded boot ${bootMs}ms within 3× baseline ${baseline}ms (limit ${limit}ms)`);
    } else {
      console.log(`· seeded boot ${bootMs}ms logged, not gated (accel '${ACCEL ?? "tcg"}' has no fixture baseline; gate covers kvm/hvf)`);
    }

    // root auto-login (agetty -a root), no password prompt
    await vm.waitSerial(/:~#/, 10000);
    console.log("✓ root login (bash)");

    // Track the length of the serial log before each command so waitSerial only
    // matches output produced *after* the command is sent (not the echoed cmd or
    // earlier boot noise). Commands append a unique sentinel so we match the
    // command's own output, not the typed command line echoed back.
    const run = async (cmd: string, expect: RegExp, timeout = 15000) => {
      const from = vm!.serialLog.length;
      vm!.sendInput(cmd + "\n");
      return vm!.waitSerial(expect, timeout, from);
    };

    await run("hostname", /sandbox/);
    console.log("✓ hostname set");

    // Ubuntu aliases `grep` to `grep --color=auto` for interactive shells, which
    // injects ANSI escapes into the match. Use findmnt (stable, uncolored output)
    // to assert the /workspace mount source + fstype.
    await run("findmnt -no SOURCE,FSTYPE /workspace; echo MNT_DONE", /\/dev\/vdb\s+ext4[\s\S]*MNT_DONE/);
    console.log("✓ /workspace mounted from second disk (ext4)");

    // `is-active` prints `active\r\n`; match `active` bounded by CR/LF so it does
    // not also match `activating`.
    await run("systemctl is-active mount-share; echo STATUS_DONE", /[\r\n]active[\r\n][\s\S]*STATUS_DONE/);
    console.log("✓ mount-share service started");

    // ---- Fix #1: fw_cfg delivered the share config to the guest ----
    // qemu_fw_cfg must be loaded (baked into initramfs) so the sysfs tree
    // exists and mount-share.sh could read the port/token from it.
    await run(
      "cat /sys/firmware/qemu_fw_cfg/by_name/opt/org.valencebox.config/raw; echo FWCFG_DONE",
      new RegExp(`"port":${GUEST_SHARE_RELAY}[\\s\\S]*"token":"${shareCfg.token}"[\\s\\S]*FWCFG_DONE`),
      15000
    );
    console.log("✓ fw_cfg share config readable in guest (qemu_fw_cfg loaded)");

    // ---- Fix #4: /host-workspace (davfs) mounts and unison syncs ----
    // With the share + marker present, workspace-sync reaches a stable `active`
    // (unison running), not the old no-share exit-and-restart race.
    let syncActive = false;
    for (let i = 0; i < 20 && !syncActive; i++) {
      try {
        await run("systemctl is-active workspace-sync; echo SYNC_DONE", /[\r\n]active[\r\n][\s\S]*SYNC_DONE/, 3000);
        syncActive = true;
      } catch {
        await new Promise((r) => setTimeout(r, 2000));
      }
    }
    if (!syncActive) throw new Error("workspace-sync did not reach active state");
    console.log("✓ workspace-sync service active");

    // Host seed file must propagate into the guest's native /workspace.
    let synced = false;
    for (let i = 0; i < 15 && !synced; i++) {
      try {
        await run("cat /workspace/host-seed.txt 2>/dev/null; echo SEED_DONE", /hello-from-host[\s\S]*SEED_DONE/, 3000);
        synced = true;
      } catch {
        await new Promise((r) => setTimeout(r, 2000));
      }
    }
    if (!synced) throw new Error("host seed file did not sync into /workspace");
    console.log("✓ host→guest sync round-trip");

    // Guest edits must propagate back to the host workspace (bidirectional sync).
    // Write via a dedicated file in /tmp then mv to prevent partial writes.
    // Use a unique per-run filename and payload so previous runs on persistent qcow2 cannot false-pass.
    const guestRunId = Date.now().toString(36);
    const guestFileName = `guest-created-${guestRunId}.txt`;
    const guestPayload = `hello-from-guest-${guestRunId}`;
    await run(
      `echo ${guestPayload} > /tmp/guest-tmp && mv /tmp/guest-tmp /workspace/${guestFileName}; echo GUEST_SYNC_READY`,
      /[\r\n]GUEST_SYNC_READY[\r\n]/,
      5000
    );
    const guestFilePath = path.join(hostWorkspace, guestFileName);
    let guestSynced = false;
    for (let i = 0; i < 20 && !guestSynced; i++) {
      if (fs.existsSync(guestFilePath)) {
        try {
          const content = fs.readFileSync(guestFilePath, "utf-8").trim();
          if (content === guestPayload) {
            guestSynced = true;
            break;
          }
        } catch {
          // File may be midway through write
        }
      }
      await new Promise((r) => setTimeout(r, 1000));
    }
    if (!guestSynced) throw new Error("guest file did not sync back to host workspace");
    console.log("✓ guest→host sync round-trip");

    // No .nephelemeta sidecars leaked into the guest workspace or host tree (recursive check).
    // find runs without pipe to wc so errors (e.g. unreadable/missing dir) exit non-zero and fail.
    await run(
      "find_out=$(find /workspace -name '*nephelemeta*') && [ -z \"$find_out\" ] && echo META_CHECK_OK || echo META_CHECK_FAIL; echo META_CHECK_DONE",
      /[\r\n]META_CHECK_OK[\r\n][\s\S]*META_CHECK_DONE/,
      10000
    );

    const hasNepheleMeta = (dir: string): boolean => {
      const entries = fs.readdirSync(dir, { withFileTypes: true });
      for (const entry of entries) {
        if (entry.name.includes("nephelemeta")) return true;
        if (entry.isDirectory()) {
          if (hasNepheleMeta(path.join(dir, entry.name))) return true;
        }
      }
      return false;
    };
    if (hasNepheleMeta(hostWorkspace)) {
      throw new Error(".nephelemeta sidecars detected in host workspace tree");
    }
    console.log("✓ no .nephelemeta sidecars in /workspace or host tree");
  } finally {
    if (vm) await vm.stop();
    if (share) await share.stop();
    if (baseDigestBefore) {
      assert(sha256File(paths.rootQcow2Path()) === baseDigestBefore, "boot must not mutate the base root image");
      console.log("✓ base root image unchanged (sha256)");
    }
    fs.rmSync(SCRATCH, { recursive: true, force: true });
  }
  console.log("ALL BOOT TESTS PASSED");
}

main().catch((e) => {
  console.error("FAIL:", e.message ?? e);
  process.exit(1);
});
