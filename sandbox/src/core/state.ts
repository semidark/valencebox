// Derived VM state machine (design item 23).
//
// State is **derived at read time** from worker pid liveness, nonce-matched
// QEMU liveness, worker-socket reachability, and the recorded `state/last-exit`
// hint — never stored authoritatively, so nothing can drift after a crash
// (design "Directory-as-truth": no authoritative runtime state).
//
// The worker-reported facts (`helloObserved`, `stopInProgress`) come from the
// `vm.get` RPC: HELLO-observed and stop-in-progress are worker-side facts a
// client probe cannot derive alone. When the socket is unreachable they are
// simply unknown, which the derivation treats as "not yet running".

export type VmState =
  | "starting"
  | "running"
  | "stopping"
  | "stopped"
  | "orphaned"
  | "failed";

/**
 * Reasons recorded for `stopped` (design state table). `host-shutdown` /
 * `unknown` are written only by reconcile (unclean host reboot/power loss:
 * boot marker shows a boot with no recorded exit / marker itself missing).
 */
export type StopReason =
  | "user-stop"
  | "grace-timeout"
  | "worker-crash"
  | "reaped"
  | "host-shutdown"
  | "unknown";

/** Failure subtypes recorded for `failed` (design state table). */
export type FailureKind = "boot-timeout" | "qemu-exit" | "config-error";

export const STOP_REASONS: readonly StopReason[] = [
  "user-stop",
  "grace-timeout",
  "worker-crash",
  "reaped",
  "host-shutdown",
  "unknown",
];

export const FAILURE_KINDS: readonly FailureKind[] = [
  "boot-timeout",
  "qemu-exit",
  "config-error",
];

/**
 * Contents of `<vm-dir>/state/last-exit`. Written only by the worker's exit
 * path and by reconcile (single-writer rule in the verb × file matrix).
 */
export type LastExit =
  | { kind: "stopped"; reason: StopReason; at: string }
  | { kind: "failed"; failure: FailureKind; exitCode?: number; at: string };

/** Raw observations a caller gathers before calling `deriveState`. */
export interface StateInputs {
  /** Worker pidfile pid is alive (or `worker.sock` connect proved a live worker). */
  workerAlive: boolean;
  /** A live QEMU process carrying this VM's identity nonce exists. */
  qemuAlive: boolean;
  /** `worker.sock` accepted a connection (control plane reachable). */
  socketReachable: boolean;
  /** Worker reported the guest's mux HELLO (only known via `vm.get`). */
  helloObserved?: boolean;
  /** Worker reported its stop sequence in progress (only known via `vm.get`). */
  stopInProgress?: boolean;
  /** Parsed `state/last-exit` hint; reconcile may overwrite it. */
  lastExit?: LastExit;
  /** `boot-generation` marker is `never`: the VM was created but never booted. */
  neverStarted?: boolean;
}

/** Derived status: the state enum plus the reason/failure detail. */
export interface VmStatus {
  state: VmState;
  /** Present for `stopped`. */
  reason?: StopReason;
  /** Present for `failed`. */
  failure?: FailureKind;
  /** QEMU exit code for `failed` with `qemu-exit`. */
  exitCode?: number;
}

/** One-line state rendering shared by `vb` and the Electron UI. */
export function stateLine(s: VmStatus): string {
  if (s.state === "stopped" && s.reason) return `stopped(${s.reason})`;
  if (s.state === "failed") return `failed(${s.failure ?? "unknown"}${s.exitCode !== undefined ? ` code=${s.exitCode}` : ""})`;
  return s.state;
}

/**
 * Derive the VM state from the observation inputs (design state table):
 *
 * | `starting` | worker alive, no mux HELLO yet                        |
 * | `running`  | worker alive + QEMU alive + HELLO recorded            |
 * | `stopping` | worker alive, stop in progress                      |
 * | `stopped`  | no worker, no nonce-matched QEMU; reason recorded   |
 * | `stopped` (plain) | created, never booted, no exit hint          |
 * | `orphaned` | QEMU found with nonce, worker dead                  |
 * | `failed`   | recorded failure + no live processes                |
 *
 * Precedence: worker-side facts win while the worker is alive (it owns the
 * truth); a live nonce-matched QEMU without a worker is `orphaned` even if a
 * stale last-exit exists (reconcile reaps it and rewrites the reason); with
 * no live processes, a recorded failure outranks a recorded stop; a VM that
 * was created but never booted (BOOT_NEVER marker, no hint) is plain
 * `stopped` — nothing ever ran, so no crash reason applies; with no hint at
 * all, a dead worker with no exit record is `worker-crash`.
 */
export function deriveState(inputs: StateInputs): VmStatus {
  if (inputs.workerAlive) {
    if (inputs.stopInProgress) return { state: "stopping" };
    if (inputs.socketReachable && inputs.helloObserved && inputs.qemuAlive) {
      return { state: "running" };
    }
    return { state: "starting" };
  }
  if (inputs.qemuAlive) return { state: "orphaned" };
  const last = inputs.lastExit;
  if (inputs.neverStarted && !last) return { state: "stopped" };
  if (last && last.kind === "failed") {
    return { state: "failed", failure: last.failure, exitCode: last.exitCode };
  }
  if (last && last.kind === "stopped") {
    return { state: "stopped", reason: last.reason };
  }
  return { state: "stopped", reason: "worker-crash" };
}

/** States in which a worker process is expected to be alive. */
export function isWorkerState(state: VmState): boolean {
  return state === "starting" || state === "running" || state === "stopping";
}

/** True when the VM holds no live processes (safe to rebuild/destroy without stop). */
export function isTerminalState(state: VmState): boolean {
  return state === "stopped" || state === "failed";
}

/** Serialize a `last-exit` record for atomic write to `state/last-exit`. */
export function formatLastExit(exit: LastExit): string {
  return JSON.stringify(exit);
}

/**
 * Parse the `state/last-exit` file contents. Returns `undefined` for anything
 * malformed or unknown (fail-closed: an unparseable hint is treated as no
 * hint, which derives `stopped(worker-crash)` — the honest worst case for a
 * worker that died mid-write).
 */
export function parseLastExit(text: string): LastExit | undefined {
  let obj: unknown;
  try {
    obj = JSON.parse(text);
  } catch {
    return undefined;
  }
  if (typeof obj !== "object" || obj === null || Array.isArray(obj)) return undefined;
  const rec = obj as Record<string, unknown>;
  if (typeof rec.at !== "string") return undefined;
  if (rec.kind === "stopped") {
    if (typeof rec.reason !== "string" || !STOP_REASONS.includes(rec.reason as StopReason)) {
      return undefined;
    }
    return { kind: "stopped", reason: rec.reason as StopReason, at: rec.at };
  }
  if (rec.kind === "failed") {
    if (typeof rec.failure !== "string" || !FAILURE_KINDS.includes(rec.failure as FailureKind)) {
      return undefined;
    }
    const exitCode = typeof rec.exitCode === "number" ? rec.exitCode : undefined;
    return { kind: "failed", failure: rec.failure as FailureKind, exitCode, at: rec.at };
  }
  return undefined;
}
