// Shared IPC contract between main and renderer.

/**
 * A structured VM condition (design P0 item 4/5): a named, coded, human-readable
 * problem on the VM that is not fatal — e.g. a port-forward bind failure.
 * Surfaced over IPC here and (from P2) via the worker's `vm.get` RPC, so `vb`
 * and the UI can print the same shape.
 */
export interface VmCondition {
  /** Subsystem that raised it, e.g. "port-forward". */
  name: string;
  /** Stable machine code, e.g. "EADDRINUSE". */
  code: string;
  /** Human-readable detail (port, guest target, underlying error). */
  message: string;
  /** Epoch ms when the condition was recorded. */
  at: number;
}

export interface SandboxStatus {
  phase: "boot" | "restore" | "hydrating" | "ready" | "stopped" | "error";
  bootMs?: number;
  accel?: string;
  accelAvailable?: boolean;
  restored?: boolean;
  guest?: { root: string; version: number };
  net?: { relayUrl: string; policyHosts: string[]; dataPlane?: boolean };
  sync?: {
    pushed: number;
    pulled: number;
    deleted: number;
    conflicts: number;
    bytesOut: number;
    bytesIn: number;
    throughput?: { out: number; in: number };
  };
  snapshot?: { at: number; compressedBytes: number } | null;
  ptyConnected?: boolean;
  /** True when the host config swaps physical Ctrl/Cmd for terminal control. */
  swapCtrlCmd?: boolean;
  /** Non-fatal VM conditions (structured, see VmCondition). */
  conditions?: VmCondition[];
  error?: string;
}

export interface ConflictRecordDTO {
  path: string;
  winner: "local" | "remote";
  at: number;
}

export interface BalloonStatus {
  currentMB: number;
  ceilingMB: number;
  minMB: number;
}

export const IPC = {
  getStatus: "sandbox:getStatus",
  onStatus: "sandbox:status",
  onSerial: "sandbox:serial",
  onConflict: "sandbox:conflict",
  saveSnapshot: "sandbox:saveSnapshot",
  serialInput: "sandbox:serialInput", // raw keystrokes renderer→guest serial (fire-and-forget)
  // PTY terminal (opens after sandbox reaches "ready" phase)
  onPtyData: "sandbox:pty:data", // guest→renderer: PTY output bytes
  onPtyClosed: "sandbox:pty:closed", // guest→renderer: PTY session ended
  ptyInput: "sandbox:pty:input", // renderer→guest: keystrokes (fire-and-forget)
  ptyResize: "sandbox:pty:resize", // renderer→guest: {cols, rows}
  // Memory balloon control
  setBalloon: "sandbox:setBalloon", // renderer→main: set balloon to N MB
  getBalloon: "sandbox:getBalloon", // renderer→main: get current balloon status → BalloonStatus
  // Clipboard (terminal copy/paste via Ctrl+Shift+C/V; routed through main
  // so it works regardless of renderer secure-context / permission state)
  clipboardRead: "sandbox:clipboard:read", // renderer→main: read clipboard → string
  clipboardWrite: "sandbox:clipboard:write", // renderer→main: write clipboard (fire-and-forget)
} as const;
