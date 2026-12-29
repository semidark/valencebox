// Golden-argument test: verifies QemuProcess.buildArgs produces the correct
// argument vector for each guest arch + machine type combination.
// Calls the real static method directly — no duplication.
//
// Strict-only (design P1 item 18): every emitted vector carries `-nic none`
// and never a SLIRP `-netdev user` / `hostfwd` — that invariant is asserted
// for every case. Port forwards are host-side mux listeners (port-forwards.ts),
// not QEMU arguments, so the old hostfwd cases are gone.
import { QemuProcess, QemuOptions } from "../src/core/qemu";
import { x86_64Profile, aarch64Profile, GuestProfile } from "../src/core/guest-profile";
import { VmTransport } from "../src/core/transports";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function buildOpts(p: GuestProfile, overrides: Partial<QemuOptions> = {}): QemuOptions {
  return {
    memoryMB: 512,
    smp: 2,
    guestProfile: p,
    ...overrides,
  } as QemuOptions;
}

const muxTrUnix: VmTransport = { type: "unix", local: "/tmp/mux.sock", connectPath: "/tmp/mux.sock" };
const muxTrTcp: VmTransport = { type: "tcp", local: "47000", connectPath: "47000" };

function testCase(
  name: string,
  opts: QemuOptions,
  machine: string,
  checks: (args: string[]) => void,
  resolvedAccel?: string,
  muxTransport?: VmTransport | null,
) {
  // Runtime always allocates a mux transport; golden cases model that unless
  // they explicitly pass null.
  const args = QemuProcess.buildArgs(opts, machine, resolvedAccel, null, muxTransport === undefined ? muxTrUnix : muxTransport);

  // Strict-only invariants (every emitted vector):
  const nicIdx = args.indexOf("-nic");
  assert(nicIdx !== -1 && args[nicIdx + 1] === "none", `${name}: -nic none`);
  assert(!args.includes("-netdev"), `${name}: no -netdev (SLIRP deleted)`);
  assert(!args.some((a) => a.includes("hostfwd")), `${name}: no hostfwd`);
  assert(!args.some((a) => a.startsWith("virtio-net")), `${name}: no virtio-net device`);

  checks(args);
  console.log(`✓ ${name}: ${args.length} args`);
}

const p = x86_64Profile("/images/root.qcow2", "/images/ws.qcow2");

// Case 1: minimal invocation (no kernel/cmdline)
testCase("minimal x86_64 TCG", buildOpts(p, {
  memoryMB: 1024,
  rootImage: p.rootImage,
  workspaceImage: p.workspaceImage,
}), "pc", (args) => {
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1, "x86_64 TCG has -cpu flag");
  assert(args[cpuIdx + 1] === "max", "cpu = max under TCG");
  assert(!args.includes("-append"), "no -append without kernelCmdline");
});

// Case 2: full invocation with kernel, initrd, cmdline, share port+token
const pFull = x86_64Profile(
  "/images/root.qcow2",
  "/images/ws.qcow2",
  "/images/vmlinuz-virt",
  "/images/initramfs-virt",
);
testCase("full x86_64 TCG", buildOpts(pFull, {
  memoryMB: 2048,
  smp: 4,
  rootImage: pFull.rootImage,
  workspaceImage: pFull.workspaceImage,
  kernelCmdline: "console=ttyS0 root=/dev/vda quiet",
  proxyPort: 3128,
  proxyToken: "abc123def456",
  sharePort: 8081,
}), "pc", (args) => {
  const appendIdx = args.indexOf("-append");
  assert(appendIdx !== -1, "cmdline present");
  assert(!args[appendIdx + 1].includes("reboot=t"), "no reboot=t under pc");
  assert(args[appendIdx + 1].includes("valencebox.proxy_port=3128"), "guest proxy relay port on cmdline");
  assert(args[appendIdx + 1].includes("valencebox.proxy_token=abc123def456"), "proxy_token on cmdline");
  assert(args[appendIdx + 1].includes("valencebox.share_port=8081"), "guest share relay port on cmdline");
  assert(args.some(a => a === "virtio-balloon-pci,free-page-reporting=on"), "virtio-balloon-pci + free-page-reporting for pc");
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1 && args[cpuIdx + 1] === "max", "cpu = max under TCG");
});

// Case 2b: per-VM blockdev graph (design item 27): explicit read-only base
// node under the overlay, seed attached as virtio-blk index 2 (after root and
// workspace — the fixed guest device names must not shift), by-id serials,
// tunnel-loss action on the cmdline, and NO legacy -drive anywhere.
const BASE = "/state/bases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/root.qcow2";
testCase("blockdev + seed x86_64 TCG", buildOpts(pFull, {
  rootImage: "/vms/dev1/overlay.qcow2",
  baseImage: BASE,
  seedImage: "/vms/dev1/seed.img",
  workspaceImage: "/vms/dev1/workspace.qcow2",
  kernelCmdline: "console=ttyS0 root=/dev/vda quiet",
}), "pc", (args) => {
  assert(!args.includes("-drive"), "no legacy -drive");
  assert(args.some(a => a === `driver=file,node-name=vb-root-base,filename=${BASE},read-only=on`), "base file node read-only");
  assert(args.some(a => a === "driver=qcow2,node-name=vb-root-backing,file=vb-root-base,read-only=on"), "base qcow2 node read-only");
  assert(args.some(a => a === "driver=qcow2,node-name=vb-root,file=vb-root-ovl,backing=vb-root-backing"), "overlay backs explicit base node");
  assert(args.some(a => a === "driver=raw,node-name=vb-seed,file=vb-seed-file,read-only=on"), "seed raw node read-only");
  const devIdx = args.map((a, i) => a.startsWith("virtio-blk") ? i : -1).filter((i) => i >= 0);
  assert(devIdx.length === 3, `three virtio-blk devices: ${devIdx.length}`);
  assert(args[devIdx[0]].includes("drive=vb-root,serial=vbroot"), "root first (vda) + by-id serial");
  assert(args[devIdx[1]].includes("drive=vb-ws,serial=vbws"), "workspace second (vdb)");
  assert(args[devIdx[2]].includes("drive=vb-seed,serial=vbseed"), "seed third (vdc)");
  const appendIdx = args.indexOf("-append");
  assert(args[appendIdx + 1].includes("valencebox.tunnel_loss=poweroff"), "tunnel-loss action on cmdline");
});

// Case 2c: no base image (Electron single-VM path) → overlay opens with its
// recorded backing chain, no explicit base node.
testCase("blockdev no-base x86_64 TCG", buildOpts(pFull, {
  rootImage: "/images/root.qcow2",
  workspaceImage: "/images/ws.qcow2",
}), "pc", (args) => {
  assert(!args.some(a => a.includes("vb-root-backing")), "no explicit base node without baseImage");
  assert(args.some(a => a === "driver=qcow2,node-name=vb-root,file=vb-root-ovl"), "plain overlay node");
  assert(!args.some(a => a.includes("vb-seed")), "no seed device when seedImage absent");
});

// Case 3: no kernel, no cmdline (still works)
const pNoKernel = x86_64Profile("/r.qcow2", "/w.qcow2");
testCase("no-kernel x86_64 TCG", buildOpts(pNoKernel, {
  memoryMB: 512,
  smp: 1,
  rootImage: "/r.qcow2",
  workspaceImage: "/w.qcow2",
}), "pc", (args) => {
  assert(!args.includes("-append"), "no -append without kernelCmdline");
});

// Case 4: microvm machine type (appends reboot=t, MMIO virtio devices)
testCase("microvm x86_64 TCG", buildOpts(pFull, {
  kernelCmdline: "console=ttyS0 root=/dev/vda quiet",
}), "microvm", (args) => {
  const appendIdx = args.indexOf("-append");
  assert(appendIdx !== -1, "cmdline present");
  assert(args[appendIdx + 1].includes("reboot=t"), "reboot=t under microvm");
  const microSuffix = "-device";
  assert(args.some(a => a.startsWith(`virtio-blk${microSuffix}`)), "virtio-blk-device for microvm");
  assert(args.some(a => a.startsWith(`virtio-rng${microSuffix}`)), "virtio-rng-device for microvm");
  assert(args.some(a => a === "virtio-balloon-device,free-page-reporting=on"), "virtio-balloon-device + free-page-reporting for microvm");
  assert(args.some(a => a === "virtio-serial-device"), "virtio-serial-device for microvm");
});

// Case 4b: x86_64 microvm under KVM → -cpu host (native ISA extensions)
testCase("microvm x86_64 KVM", buildOpts(pFull, {
  kernelCmdline: "console=ttyS0 root=/dev/vda quiet",
}), "microvm", (args) => {
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1, "-cpu present under KVM");
  assert(args[cpuIdx + 1] === "host", "cpu = host under KVM");
}, "kvm");

// Case 4c: x86_64 under WHPX → -cpu host (pinned QEMU 11.1.4 accepts host under WHPX; 9.2.4 rejected it)
testCase("pc x86_64 WHPX", buildOpts(pFull, {
  kernelCmdline: "console=ttyS0 root=/dev/vda quiet",
}), "pc", (args) => {
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1, "-cpu present under WHPX");
  assert(args[cpuIdx + 1] === "host", "cpu = host under WHPX");
}, "whpx");

// ---- aarch64 profile tests ----

const pa = aarch64Profile("/images/root-arm64.qcow2", "/images/ws-arm64.qcow2");

// Case 5: aarch64 virt under HVF (resolvedAccel = "hvf")
testCase("aarch64 virt HVF", buildOpts(pa, {
  kernelCmdline: "console=ttyAMA0 root=/dev/vda quiet",
}), "virt", (args) => {
  const machineIdx = args.indexOf("-machine");
  assert(machineIdx !== -1, "-machine present");
  assert(args[machineIdx + 1].includes("virt,gic-version=3"), "virt + gic-version=3");
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1, "-cpu present for aarch64");
  assert(args[cpuIdx + 1] === "host", "cpu = host under HVF");
  const appendIdx = args.indexOf("-append");
  assert(appendIdx !== -1, "cmdline present");
  assert(args[appendIdx + 1].includes("console=ttyAMA0"), "ARM serial console");
  assert(!args[appendIdx + 1].includes("reboot=t"), "no reboot=t for virt");
  assert(args.some(a => a.startsWith("virtio-blk-pci")), "virtio-blk-pci for virt");
  assert(args.some(a => a === "virtio-balloon-pci,free-page-reporting=on"), "virtio-balloon-pci + free-page-reporting for virt");
  assert(args.some(a => a === "virtio-serial-pci"), "virtio-serial-pci for virt");
}, "hvf");

// Case 6: aarch64 virt under TCG (resolvedAccel = "tcg,thread=multi")
testCase("aarch64 virt TCG", buildOpts(pa, {
  kernelCmdline: "console=ttyAMA0 root=/dev/vda quiet",
}), "virt", (args) => {
  const cpuIdx = args.indexOf("-cpu");
  assert(cpuIdx !== -1, "-cpu present");
  assert(args[cpuIdx + 1] === "max", "cpu = max under TCG");
}, "tcg,thread=multi");

// ---- Mux tunnel (the only guest↔host path) ----

// Case 7: pc — mux chardev + virtserialport on the PCI bus
testCase("mux unix transport pc", buildOpts(p), "pc", (args) => {
  const chardevIdx = args.indexOf("-chardev");
  assert(chardevIdx !== -1, "mux -chardev present");
  assert(args[chardevIdx + 1].includes("id=mux,path=/tmp/mux.sock,server=on,wait=off"), "unix mux chardev args");
  assert(args.some(a => a === "virtio-serial-pci"), "virtio-serial-pci bus for pc");
  assert(args.some(a => a === "virtserialport,chardev=mux,name=mux"), "mux virtserialport");
});

// Case 8: microvm — MMIO virtio-serial device suffix
testCase("mux microvm", buildOpts(p), "microvm", (args) => {
  assert(args.some(a => a === "virtio-serial-device"), "virtio-serial-device for microvm");
});

// Case 9: aarch64 virt — virtio-serial on PCI (-nic none mandatory, virt skips -nodefaults)
testCase("mux aarch64 virt", buildOpts(pa), "virt", (args) => {
  assert(args.some(a => a === "virtio-serial-pci"), "virtio-serial-pci for virt");
});

// Case 10: TCP (Windows) mux transport
testCase("mux tcp transport", buildOpts(p), "pc", (args) => {
  const chardevIdx = args.indexOf("-chardev");
  assert(chardevIdx !== -1, "mux -chardev present");
  assert(args[chardevIdx + 1].includes("id=mux,host=127.0.0.1,port=47000,server=on,wait=off"), "tcp mux chardev args");
}, undefined, muxTrTcp);

// Case 11: no mux transport (defensive: builder called without one) — no mux args
testCase("without mux transport", buildOpts(p), "pc", (args) => {
  assert(!args.some(a => a.includes("chardev=mux")), "no mux virtserialport without transport");
}, undefined, null);

console.log("ALL GOLDEN ARGS TESTS PASSED");
