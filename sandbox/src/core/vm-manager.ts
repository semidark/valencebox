import { EventEmitter } from "events";
import * as net from "net";
import { QemuProcess, QemuOptions } from "./qemu";
import { GuestProfile } from "./guest-profile";
import { Paths } from "./paths";
import { PortForward } from "../config";
import { PtyChannel } from "./pty-channel";
import { MuxChannel } from "./mux-channel";
import { createLogger } from "./logger";

const muxLog = createLogger({ subsystem: "mux" });
const ptyLog = createLogger({ subsystem: "pty" });


export interface VmManagerOptions {
  memoryMB: number;
  smp: number;
  tmpDir: string;
  /** Injected host-location resolver (passed through to QemuProcess). */
  paths: Paths;
  accel?: "auto" | "kvm" | "hvf" | "whpx" | "tcg";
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
  /** Read-only base under the root overlay (explicit -blockdev base node). */
  baseImage?: string;
  /** Cloud-init seed attached as virtio-blk index 2 (item 26a/27). */
  seedImage?: string;
  /** Guest tunnel-loss action (cmdline; item 27). */
  tunnelLoss?: string;
  /** Cooperative-balloon floor in MB (HostConfig.balloonFloorMb, default 512). */
  balloonFloorMb?: number;
  portForwards: PortForward[];
}

export class VmManager extends EventEmitter {
  private qemu: QemuProcess;
  private serialClient: net.Socket | null = null;
  private _serialLog = "";
  private ptyChannel: PtyChannel | null = null;
  private muxChannel: MuxChannel | null = null;
  private stopPromise: Promise<void> | null = null;

  constructor(private opts: VmManagerOptions) {
    super();
    this.qemu = new QemuProcess();
  }

  async start(): Promise<void> {
    this.qemu.on("qmp:event", (event: string) => this.emit("qmp:event", event));
    this.qemu.on("accel", (info: { name: string; available: boolean }) => this.emit("accel", info));
    await this.qemu.start(this.opts as QemuOptions);
    if (this.stopPromise) return;
    this.connectSerial();
    this.connectPty();
    this.connectMux();
  }

  get qemuProcess(): QemuProcess {
    return this.qemu;
  }

  stop(): Promise<void> {
    if (!this.stopPromise) this.stopPromise = this.stopVm();
    return this.stopPromise;
  }

  forceStop(): void {
    this.disconnectChannels();
    this.qemu.forceStop();
  }

  private disconnectChannels(): void {
    this.ptyChannel?.disconnect();
    this.ptyChannel = null;
    this.muxChannel?.disconnect();
    this.muxChannel = null;
    this.serialClient?.destroy();
    this.serialClient = null;
  }

  private async stopVm(): Promise<void> {
    this.disconnectChannels();
    await this.qemu.stop();
  }

  sendInput(data: string): void {
    if (this.serialClient && this.serialClient.writable) {
      this.serialClient.write(data);
    }
  }

  get running(): boolean {
    return this.qemu.running;
  }

  get pid(): number | undefined {
    return this.qemu.pid;
  }

  get bootMs(): number | undefined {
    return this.qemu.bootMs;
  }

  get serialLog(): string {
    return this._serialLog;
  }

  private get balloonFloorMb(): number {
    return this.opts.balloonFloorMb ?? 512;
  }

  /** Set balloon target in MB. Clamped to [balloonFloorMb, memoryMB]. */
  async setBalloon(mb: number): Promise<void> {
    const clamped = Math.max(this.balloonFloorMb, Math.min(this.opts.memoryMB, mb));
    await this.qemu.qmp?.setBalloon(clamped);
  }

  sendPtyInput(data: Uint8Array): void {
    this.ptyChannel?.sendInput(data);
  }

  resizePty(cols: number, rows: number): void {
    this.ptyChannel?.resize(cols, rows);
  }

  get ptyConnected(): boolean {
    return this.ptyChannel?.connected ?? false;
  }

  /** The virtio-serial mux channel (strict network mode), or null. */
  get mux(): MuxChannel | null {
    return this.muxChannel;
  }

  private connectMux(): void {
    const transport = this.qemu.muxTransport;
    if (!transport) return;
    this.muxChannel = new MuxChannel("host", transport);
    this.muxChannel.on("error", (err) => muxLog.error(`channel error: ${err}`));
    this.muxChannel.on("ready", () => this.emit("mux:ready"));
    this.muxChannel.on("closed", () => this.emit("mux:closed"));
    this.muxChannel.connect();
  }

  /** Query current balloon state. Returns { currentMB, ceilingMB, minMB } or null. */
  async getBalloon(): Promise<{ currentMB: number; ceilingMB: number; minMB: number } | null> {
    if (!this.qemu.qmp?.connected) return null;
    const result = await this.qemu.qmp.queryBalloon();
    return { currentMB: Math.round(result.actual / (1024 * 1024)), ceilingMB: this.opts.memoryMB, minMB: this.balloonFloorMb };
  }

  /** Wait for a regex match in the serial log. Returns the full matched text. */
  waitSerial(re: RegExp, timeoutMs: number, from?: number): Promise<string> {
    const start = Date.now();
    return new Promise((resolve, reject) => {
      const poll = () => {
        const haystack = from !== undefined ? this._serialLog.slice(from) : this._serialLog;
        const m = haystack.match(re);
        if (m) return resolve(m[0]);
        if (Date.now() - start >= timeoutMs) {
          return reject(new Error(`waitSerial timeout ${timeoutMs}ms for ${re}`));
        }
        setTimeout(poll, 200);
      };
      poll();
    });
  }

  private connectPty(): void {
    const transport = this.qemu.ptyTransport;
    if (!transport) return;
    this.ptyChannel = new PtyChannel(transport);
    this.ptyChannel.on("data", (chunk: Uint8Array) => this.emit("pty:data", chunk));
    this.ptyChannel.on("closed", () => this.emit("pty:closed"));
    this.ptyChannel.on("error", (err) => ptyLog.error(`channel error: ${err}`));
    this.ptyChannel.connect();
  }

  private connectSerial(): void {
    const transport = this.qemu.serialTransport;
    if (!transport) return;

    if (transport.type === "unix") {
      this.serialClient = net.createConnection(transport.connectPath);
    } else {
      this.serialClient = net.createConnection(Number(transport.connectPath), "127.0.0.1");
    }

    this.serialClient.on("connect", () => {
      this.emit("serial:connected");
    });

    this.serialClient.on("data", (data: Buffer) => {
      const text = data.toString("utf8");
      this._serialLog += text;
      if (this._serialLog.length > 65536) {
        this._serialLog = this._serialLog.slice(-65536);
      }
      this.emit("serial:data", text);
    });

    this.serialClient.on("close", () => {
      this.emit("serial:closed");
      this.serialClient = null;
    });

    this.serialClient.on("error", (err) => {
      this.emit("serial:error", err);
    });
  }
}
