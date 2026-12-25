import { ChildProcess, spawn, spawnSync, execSync } from "child_process";
import * as fs from "fs";
import * as path from "path";
import * as fsp from "fs/promises";
import { EventEmitter } from "events";
import { Paths } from "./paths";
import { allocSerialTransport, allocQmpTransport, allocPtyTransport, allocMuxTransport, VmTransport } from "./transports";
import { QmpClient } from "./qmp";
import { GuestProfile } from "./guest-profile";
import { createLogger } from "./logger";

const log = createLogger({ subsystem: "qemu" });

export interface QemuOptions {
  memoryMB: number;
  smp: number;
  tmpDir: string;
  /**
   * Injected host-location resolver (design P1 item 9): the core never
   * discovers asset paths itself; the host layer constructs `Paths` with an
   * explicit resource root and passes it here.
   */
  paths: Paths;
  accel?: "auto" | "kvm" | "hvf" | "whpx" | "tcg";
  freeze?: boolean;
  guestProfile: GuestProfile;
  kernel?: string;
  initrd?: string;
  kernelCmdline?: string;
  rootImage?: string;
  workspaceImage?: string;
  sharePort?: number;
  shareToken?: string;
  shareConfigFile?: string;
  proxyPort?: number;
  proxyToken?: string;
  proxySecrets?: string;
  mitmCaFile?: string;
  /**
   * Read-only base image the overlay backs onto (content-addressed
   * `bases/<hash>/root.qcow2`). When present the root chain is emitted as an
   * explicit `-blockdev` graph with the base node `read-only=on` (design
   * item 27); when absent the overlay opens with its recorded backing chain.
   */
  baseImage?: string;
  /** Cloud-init NoCloud seed (CIDATA), attached as virtio-blk index 2. */
  seedImage?: string;
  /**
   * Guest tunnel-loss action delivered on the cmdline (item 27; the guest
   * daemon consumes it in item 30). v1 value: `poweroff`.
   */
  tunnelLoss?: string;
}

export interface QemuStats {
  running: boolean;
  pid: number | undefined;
  bootMs: number | undefined;
}

export class QemuProcess extends EventEmitter {
  private proc: ChildProcess | null = null;
  private startedAt = 0;
  private _qmp: QmpClient | null = null;
  private stopPromise: Promise<void> | null = null;
  private stopping = false;
  private _paths: Paths | null = null;

  /** Expose QMP client for balloon control and other direct QMP calls. */
  get qmp(): QmpClient | null { return this._qmp; }
  public serialTransport: VmTransport | null = null;
  public qmpTransport: VmTransport | null = null;
  public ptyTransport: VmTransport | null = null;
  public muxTransport: VmTransport | null = null;
  public machineType: "microvm" | "pc" | "virt" = "pc";

  get running(): boolean {
    return this.proc !== null && this.proc.exitCode === null && this.proc.signalCode === null;
  }

  get pid(): number | undefined {
    return this.proc?.pid;
  }

  get bootMs(): number | undefined {
    return this.startedAt ? Date.now() - this.startedAt : undefined;
  }

  stats(): QemuStats {
    return { running: this.running, pid: this.pid, bootMs: this.bootMs };
  }

  async start(opts: QemuOptions): Promise<void> {
    if (this.stopping) throw new Error("QEMU is stopping");
    // Hard resolution FIRST: qemuBinaryPath()/firmwareDir() throw when the
    // staged build is missing, and that error (with build instructions) must
    // surface before anything else — transport allocation, the WHPX probe
    // (which would log a misleading "whpx (unavailable)" when the binary is
    // simply absent), or argument building. There is deliberately no $PATH
    // fallback — a system QEMU of unknown version must never end up running
    // a ValenceBox guest.
    const paths = opts.paths;
    this._paths = paths;
    const binPath = paths.qemuBinaryPath(opts.guestProfile.arch);
    const fwDir = paths.firmwareDir();
    log.info(`binary: ${binPath}`);
    log.info(`firmware: ${fwDir}`);

    this.startedAt = Date.now();
    this.serialTransport = await allocSerialTransport(opts.tmpDir);
    this.qmpTransport = await allocQmpTransport(opts.tmpDir);
    this.ptyTransport = await allocPtyTransport(opts.tmpDir);
    this.muxTransport = await allocMuxTransport(opts.tmpDir);
    if (this.stopping) throw new Error("QEMU startup cancelled");

    const detected = QemuProcess.checkAccel(process.platform, opts.guestProfile.arch, paths);
    const hw = opts.accel && opts.accel !== "auto" && opts.accel !== "tcg"
      ? { name: opts.accel, available: opts.accel === detected.name && detected.available, hint: detected.hint }
      : detected;
    log.info(`accel: ${hw.name}${hw.available ? "" : " (unavailable)"}`);
    if (hw.hint) log.info(`${hw.hint}`);
    this.emit("accel", hw);

    const args = this.buildArgs(opts, fwDir);
    log.info(`machine: ${this.machineType}`);

    // Test-only spawn override: when VALENCEBOX_TEST_QEMU_NODE_SCRIPT points at
    // a Node script, the staged "QEMU binary" runs as `node <script> <args>`.
    // win32 cannot exec a shell-less script as a process image (EINVAL since
    // CVE-2024-27980 hardening), so the worker integration suite stages a copy
    // of node.exe as the binary and routes execution through this hook. On
    // win32 the staged copy IS the spawn target: the process image keeps the
    // qemu-system-* name that reconcile's CIM enumeration matches.
    // Production never sets it; a caller able to set worker env already controls
    // the resource roots, so this adds no attack surface.
    const nodeScript = process.env.VALENCEBOX_TEST_QEMU_NODE_SCRIPT;
    const spawnBin = nodeScript && process.platform !== "win32" ? process.execPath : binPath;
    const spawnArgs = nodeScript ? [nodeScript, ...args] : args;

    const spawnEnv: NodeJS.ProcessEnv = { ...process.env };
    if (process.platform === "darwin") {
      const libDir = path.join(paths.qemuPlatformDir(), "lib");
      if (fs.existsSync(libDir)) {
        spawnEnv.DYLD_LIBRARY_PATH = [libDir, spawnEnv.DYLD_LIBRARY_PATH].filter(Boolean).join(":");
      }
    }
    const probeArgs = nodeScript ? [nodeScript] : [];
    this.logBinaryIdentity(spawnBin, probeArgs, spawnEnv);

    this.proc = spawn(spawnBin, spawnArgs, {
      stdio: ["ignore", "pipe", "pipe"],
      env: spawnEnv,
      // win32: a non-detached child shares the worker's console job and is
      // killed with it when the worker is force-killed (TerminateProcess).
      // The orphan-reap design requires the QEMU to OUTLIVE a crashed worker
      // so reconcile can find and reap it — matching POSIX semantics.
      // windowsHide keeps the new console from flashing. POSIX keeps the
      // current process-group semantics (detached false).
      detached: process.platform === "win32",
      windowsHide: true,
    });

    const stderrChunks: Buffer[] = [];
    this.proc.stderr?.on("data", (chunk: Buffer) => {
      stderrChunks.push(chunk);
      process.stderr.write(chunk);
    });
    this.proc.on("exit", () => {
      if (stderrChunks.length > 0) {
        const msg = Buffer.concat(stderrChunks).toString("utf8").trim();
        if (msg) this.emit("stderr", msg);
      }
    });

    const proc = this.proc;

    proc.on("exit", (code, signal) => {
      const reason = signal ? `signal ${signal}` : `exit code ${code}`;
      log.info(`process exited: ${reason}`);
      this.emit("exit", { code, signal, reason });
      if (this.proc === proc) this.proc = null;
    });

    proc.on("error", (err) => {
      log.error(`process error: ${err}`);
      this.emit("error", err);
    });

    // chmod Unix sockets after QEMU creates them
    if (this.serialTransport.type === "unix") {
      this.chmodSocket(this.serialTransport.connectPath).catch(() => {});
      this.chmodSocket(this.qmpTransport.connectPath).catch(() => {});
      this.chmodSocket(this.ptyTransport.connectPath).catch(() => {});
      if (this.muxTransport?.type === "unix") {
        this.chmodSocket(this.muxTransport.connectPath).catch(() => {});
      }
    }

    const qmpLabel = this.qmpTransport.type === "unix"
      ? this.qmpTransport.connectPath
      : `127.0.0.1:${this.qmpTransport.connectPath}`;
    log.info(`spawned PID ${proc.pid}, waiting for QMP on ${qmpLabel}`);

    const qmp = new QmpClient();
    this._qmp = qmp;
    try {
      if (this.qmpTransport.type === "unix") {
        await qmp.connectPath(this.qmpTransport.connectPath, 15_000);
      } else {
        await qmp.connect(Number(this.qmpTransport.connectPath), "127.0.0.1", 15_000);
      }
    } catch (e) {
      if (this.proc?.exitCode !== null && stderrChunks.length > 0) {
        const msg = Buffer.concat(stderrChunks).toString("utf8").trim();
        throw new Error(`QEMU exited during startup (exit code ${proc.exitCode ?? "?"}): ${msg}`);
      }
      throw e;
    }
    await qmp.execute("qmp_capabilities");
    log.info(`QMP handshake complete (${this.bootMs}ms)`);

    qmp.on("event", (event: string) => {
      this.emit("qmp:event", event);
    });
  }

  async queryStatus(): Promise<{ status: string; running: boolean }> {
    if (!this.qmp?.connected) throw new Error("QMP not connected");
    return this.qmp.execute("query-status") as Promise<{ status: string; running: boolean }>;
  }

  stop(timeoutMs = 10_000): Promise<void> {
    this.stopping = true;
    if (!this.stopPromise) this.stopPromise = this.stopProcess(timeoutMs);
    return this.stopPromise;
  }

  /** Synchronous last resort, also cancels QMP startup retries. */
  forceStop(): void {
    this.stopping = true;
    this._qmp?.disconnect();
    this._qmp = null;
    if (this.proc && !this.hasExited(this.proc)) this.proc.kill("SIGKILL");
  }

  private async stopProcess(timeoutMs: number): Promise<void> {
    const proc = this.proc;
    if (!proc) {
      this._qmp?.disconnect();
      this._qmp = null;
      return;
    }

    try {
      if (this.qmp?.connected) {
        const qmp = this.qmp;
        const commandTimeout = Math.min(timeoutMs, 2_000);
        const status = await qmp.execute<{ running: boolean }>("query-status", undefined, commandTimeout);
        if (status.running) {
          await qmp.execute("system_powerdown", undefined, commandTimeout);
          await this.waitForExit(proc, timeoutMs);
        }
      }
    } catch (err) {
      log.warn(`QMP powerdown failed; terminating QEMU: ${err}`);
      // QMP failed — fall through to kill
    }
    this._qmp?.disconnect();
    this._qmp = null;

    if (!this.hasExited(proc)) {
      log.info("QEMU: sending SIGTERM");
      proc.kill("SIGTERM");
      await this.waitForExit(proc, timeoutMs);
    }
    if (!this.hasExited(proc)) {
      log.info("QEMU: sending SIGKILL");
      proc.kill("SIGKILL");
      await this.waitForExit(proc, 5_000);
    }
    if (!this.hasExited(proc)) throw new Error("QEMU did not exit after SIGKILL");
  }

  private buildArgs(opts: QemuOptions, fwDir: string): string[] {
    const profile = opts.guestProfile;
    const accels = this.resolveAccels(opts.accel, profile);
    const resolvedAccel = accels[0];
    const machineType = profile.machineFor(resolvedAccel);
    this.machineType = machineType;

    const args: string[] = [];

    if (opts.freeze) args.push("-S");
    for (const a of accels) args.push("-accel", a);

    // QMP transport
    const qmpTr = this.qmpTransport!;
    const qmpArg = qmpTr.type === "unix"
      ? `unix:${qmpTr.local},server,nowait`
      : `tcp:127.0.0.1:${qmpTr.local},server,nowait`;
    args.push("-qmp", qmpArg);

    // Serial transport
    const serialTr = this.serialTransport!;
    const serialLog = process.env.VALENCEBOX_SERIAL_LOGFILE;
    if (serialLog && serialTr.type === "unix") {
      args.push(
        "-chardev", `socket,id=serial0,path=${serialTr.local},server,nowait,logfile=${serialLog}`,
        "-serial", "chardev:serial0",
      );
    } else {
      const serialArg = serialTr.type === "unix"
        ? `unix:${serialTr.local},server,nowait`
        : `tcp:127.0.0.1:${serialTr.local},server,nowait`;
      args.push("-serial", serialArg);
    }

    args.push("-L", fwDir);

    // Delegate pure-argument construction to the static method (testable)
    args.push(...QemuProcess.buildArgs(opts, machineType, resolvedAccel, this.ptyTransport, this.muxTransport));

    return args;
  }

  /** Poll for a Unix socket to appear, then chmod 0600 to restrict access. */
  private async chmodSocket(sockPath: string): Promise<void> {
    const deadline = Date.now() + 5000;
    while (Date.now() < deadline) {
      try {
        await fsp.chmod(sockPath, 0o600);
        return;
      } catch {
        await new Promise((r) => setTimeout(r, 50));
      }
    }
    // Non-fatal — socket works, just less restrictive
  }

  static buildArgs(opts: QemuOptions, machineType: string, resolvedAccel?: string, ptyTransport?: VmTransport | null, muxTransport?: VmTransport | null): string[] {
    const profile = opts.guestProfile;
    const args: string[] = [];

    const accel = resolvedAccel ?? "tcg,thread=multi";
    const machineArg = machineType === "virt" && profile.arch === "aarch64"
      ? `${machineType},gic-version=3`
      : machineType;
    args.push(
      "-machine", machineArg,
      "-m", `${opts.memoryMB}`,
      "-smp", `${opts.smp}`,
      "-no-user-config",
      "-nographic",
      "-no-reboot",
    );
    // -nodefaults is safe for pc and microvm (built-in serial devices survive)
    // but strips the PL011 UART from -machine virt (aarch64). Skip it for virt.
    if (machineType !== "virt") args.push("-nodefaults");
    const cpuModel = profile.cpuFor(accel);
    if (cpuModel) args.push("-cpu", cpuModel);

    const kernel = opts.kernel ?? profile.kernel;
    if (kernel) args.push("-kernel", kernel);
    const initrd = opts.initrd ?? profile.initrd;
    if (initrd) args.push("-initrd", initrd);
    if (opts.kernelCmdline) {
      const extra = profile.extraCmdline(machineType);
      let cmdline = extra ? `${opts.kernelCmdline} ${extra}` : opts.kernelCmdline;
      // Share config is passed via fw_cfg below, not on cmdline.
      if (opts.proxyPort && opts.proxyToken) {
        cmdline += ` valencebox.proxy_port=${opts.proxyPort} valencebox.proxy_token=${opts.proxyToken}`;
        if (opts.proxySecrets) {
          cmdline += ` valencebox.secrets=${opts.proxySecrets}`;
        }
      }
      // Strict mode: guest-side relay ports for the mux daemon (the WebDAV
      // share port inside fw_cfg carries the same guest relay port).
      if (opts.sharePort) {
        cmdline += ` valencebox.share_port=${opts.sharePort}`;
      }
      // Tunnel-loss action (item 27; guest daemon consumes it in item 30).
      cmdline += ` valencebox.tunnel_loss=${opts.tunnelLoss ?? "poweroff"}`;
      args.push("-append", cmdline);
    }

    // fw_cfg entries: pass sensitive guest boot config outside the visible
    // command line.
    if (opts.shareConfigFile) {
      args.push("-fw_cfg", `name=opt/org.valencebox.config,file=${opts.shareConfigFile}`);
    }
    if (opts.mitmCaFile) {
      args.push("-fw_cfg", `name=opt/org.valencebox.mitm-ca,file=${opts.mitmCaFile}`);
    }

    const suffix = profile.virtioSuffix(machineType);
    const blkDev = `virtio-blk${suffix}`;
    const rngDev = `virtio-rng${suffix}`;

    // Block graph via -blockdev (design item 27). Device ORDER is the guest
    // device order: root=/dev/vda, workspace=/dev/vdb, seed=/dev/vdc — the
    // seed must never shift the fixed names, so it attaches last. Every disk
    // also carries a virtio `serial=` so the guest resolves root/workspace via
    // /dev/disk/by-id/virtio-<serial> (guest mount-share.sh + kernel root= use
    // it; design item 27).
    const rootImg = opts.rootImage ?? profile.rootImage;
    if (rootImg) {
      if (opts.baseImage) {
        // Explicit read-only base node under the writable overlay.
        args.push(
          `-blockdev`, `driver=file,node-name=vb-root-base,filename=${opts.baseImage},read-only=on`,
          `-blockdev`, `driver=qcow2,node-name=vb-root-backing,file=vb-root-base,read-only=on`,
        );
      }
      args.push(
        `-blockdev`, `driver=file,node-name=vb-root-ovl,filename=${rootImg}`,
        `-blockdev`, `driver=qcow2,node-name=vb-root,file=vb-root-ovl${opts.baseImage ? ",backing=vb-root-backing" : ""}`,
        `-device`, `${blkDev},drive=vb-root,serial=vbroot`,
      );
    }

    const wsImg = opts.workspaceImage ?? profile.workspaceImage;
    if (wsImg) {
      args.push(
        `-blockdev`, `driver=file,node-name=vb-ws-file,filename=${wsImg}`,
        `-blockdev`, `driver=qcow2,node-name=vb-ws,file=vb-ws-file`,
        `-device`, `${blkDev},drive=vb-ws,serial=vbws`,
      );
    }

    // Cloud-init seed (item 26a decision): raw CIDATA volume, read-only,
    // virtio-blk index 2. NoCloud discovers it by the CIDATA label.
    if (opts.seedImage) {
      args.push(
        `-blockdev`, `driver=file,node-name=vb-seed-file,filename=${opts.seedImage},read-only=on`,
        `-blockdev`, `driver=raw,node-name=vb-seed,file=vb-seed-file,read-only=on`,
        `-device`, `${blkDev},drive=vb-seed,serial=vbseed`,
      );
    }

    // Strict network containment is the only emitted shape (design P1 item
    // 13): no NIC at all. `-nic none` is mandatory on `virt` (which skips
    // -nodefaults above) and explicit everywhere else. The only guest↔host
    // path is the virtio-serial mux port below; TCP port forwards are
    // host-side listeners bridged over the mux channel.
    args.push("-nic", "none");
    args.push("-device", rngDev);
    // Free page reporting (design: docs/designs/host-memory-overcommit-ballooning.md):
    // the guest hands QEMU the pages it no longer uses, QEMU discards them, and
    // the host RSS of an idle VM shrinks without any controller. Guest MemTotal
    // is unchanged (the guest never gives up memory it needs → no OOM mode).
    args.push("-device", `virtio-balloon${suffix},free-page-reporting=on`);

    // PTY channel via virtio-serial / virtserialport
    if (ptyTransport) {
      const ptyTr = ptyTransport;
      const ptyArg = ptyTr.type === "unix"
        ? `socket,id=pty,path=${ptyTr.local},server=on,wait=off`
        : `socket,id=pty,host=127.0.0.1,port=${ptyTr.local},server=on,wait=off`;
      args.push("-chardev", ptyArg);
      args.push("-device", `virtio-serial${suffix}`);
      args.push("-device", `virtserialport,chardev=pty,name=pty`);
    }

    // Mux tunnel via a second virtio-serial port (the only guest↔host path).
    if (muxTransport) {
      const muxTr = muxTransport;
      const muxArg = muxTr.type === "unix"
        ? `socket,id=mux,path=${muxTr.local},server=on,wait=off`
        : `socket,id=mux,host=127.0.0.1,port=${muxTr.local},server=on,wait=off`;
      args.push("-chardev", muxArg);
      args.push("-device", `virtio-serial${suffix}`);
      args.push("-device", `virtserialport,chardev=mux,name=mux`);
    }

    return args;
  }

  static checkAccel(platform: string, arch?: string, paths?: Paths | null): { name: string; available: boolean; hint?: string } {
    if (platform === "linux") {
      try {
        fs.accessSync("/dev/kvm", fs.constants.R_OK | fs.constants.W_OK);
        return { name: "kvm", available: true };
      } catch {
        return {
          name: "kvm", available: false,
          hint: "user not in kvm group? try: sudo usermod -aG kvm $USER && logout/login",
        };
      }
    }
    if (platform === "darwin") {
      // HVF can accelerate aarch64 guests only on Apple Silicon hosts.
      // On Intel Macs, HVF is unavailable for any guest (not aarch64-capable).
      if (arch === "aarch64" && process.arch === "arm64") {
        return { name: "hvf", available: true };
      }
      return { name: "tcg", available: true };
    }
    if (platform === "win32") {
      // WHPX is x86_64-only; aarch64 guests always use TCG on Windows.
      if (arch === "aarch64") {
        return { name: "tcg", available: true };
      }
      // The probe needs the staged binary; without injected Paths there is
      // no legitimate way to find it (never $PATH) — report unavailable.
      const whpxAvailable = paths ? QemuProcess.checkWhpx(paths) : false;
      return whpxAvailable
        ? { name: "whpx", available: true }
        : { name: "whpx", available: false, hint: "WHPX not available — enable Windows Hypervisor Platform (Windows Features) or use -accel tcg" };
    }
    return { name: "tcg", available: true };
  }

  /**
   * Probe WHPX by briefly starting QEMU with `-accel whpx`.
   *
   * Do NOT probe with `-machine none`: the x86 target aborts on the
   * X86_MACHINE cast (fail-fast, ~320-390 ms) without ever initializing the
   * accelerator, so "still alive at N ms" there just measures process startup
   * — it raced the 300 ms timeout by ~15 ms and flipped to a false negative
   * (silent TCG fallback) on warm caches. Instead start a real machine held
   * in prelaunch with `-incoming defer`: accelerator init happens during
   * machine creation, so a working WHPX parks QEMU indefinitely (only our
   * timeout ends it) while an unavailable accelerator exits non-zero in
   * ~150 ms.
   */
  private static whpxProbe: boolean | undefined;
  private static checkWhpx(paths: Paths): boolean {
    if (QemuProcess.whpxProbe !== undefined) return QemuProcess.whpxProbe;
    try {
      const qemu = paths.qemuBinaryPath("x86_64");
      const res = spawnSync(
        qemu,
        [
          "-accel", "whpx",
          "-machine", "pc", "-m", "512",
          "-display", "none", "-nodefaults",
          "-L", paths.firmwareDir(),
          "-incoming", "defer",
        ],
        { timeout: 1500, windowsHide: true }
      );
      return (QemuProcess.whpxProbe = (res.error as NodeJS.ErrnoException | undefined)?.code === "ETIMEDOUT");
    } catch {
      return (QemuProcess.whpxProbe = false);
    }
  }

  /**
   * Log the resolved binary's version and cross-check it against the staged
   * MANIFEST.json emitted by the build scripts. Mismatch or missing manifest
   * is a warning, not a boot failure: the binary is authoritative, the
   * manifest is provenance.
   */
  private logBinaryIdentity(binPath: string, prefixArgs: string[] = [], env?: NodeJS.ProcessEnv): void {
    try {
      // Same env as the real spawn (DYLD_LIBRARY_PATH for bundled dylibs).
      const res = spawnSync(binPath, [...prefixArgs, "--version"], { timeout: 5000, windowsHide: true, env });
      // spawnSync reports exec failures (EACCES, ETIMEDOUT, missing loader)
      // on res.error rather than throwing.
      if (res.error) {
        log.warn(`could not run --version: ${res.error.message}`);
        return;
      }
      const first = (res.stdout?.toString("utf8") ?? "").split("\n")[0]?.trim();
      if (res.status !== 0 || !first) {
        log.warn(`--version failed (exit ${res.status}) — cannot verify binary provenance`);
        return;
      }
      log.info(`version: ${first}`);
      const manifest = this._paths?.qemuManifest() ?? null;
      if (!manifest) {
        log.warn("WARNING: no MANIFEST.json beside the staged binary — build provenance unknown (rebuild with scripts/build-qemu.*)");
      } else if (!first.includes(manifest.qemuVersion)) {
        log.warn(`WARNING: binary version does not match MANIFEST.json (${manifest.qemuVersion}) — stale or mixed resources/qemu/${process.platform}?`);
      }
    } catch (e) {
      log.warn(`could not read binary version: ${(e as Error).message}`);
    }
  }

  private resolveAccels(override: string | undefined, profile: GuestProfile): string[] {
    if (override && override !== "auto") {
      if (override === "tcg") return ["tcg,thread=multi"];
      const accelInfo = QemuProcess.checkAccel(process.platform, profile.arch, this._paths);
      if (accelInfo.name === override && accelInfo.available) {
        return [override, "tcg,thread=multi"];
      }
      return ["tcg,thread=multi"];
    }
    const accels: string[] = [];
    {
      const info = QemuProcess.checkAccel(process.platform, profile.arch, this._paths);
      if (info.available) accels.push(info.name);
    }
    accels.push("tcg,thread=multi");
    return accels;
  }

  private async waitForExit(proc: ChildProcess, timeoutMs: number): Promise<void> {
    if (this.hasExited(proc)) return;
    await new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(timer);
        proc.removeListener("exit", done);
        resolve();
      };
      const timer = setTimeout(done, timeoutMs);
      proc.once("exit", done);
    });
  }

  private hasExited(proc: ChildProcess): boolean {
    return proc.exitCode !== null || proc.signalCode !== null;
  }
}
