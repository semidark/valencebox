// Shared IPC contract between main and renderer.
//
// Electron is a CLIENT among equals (design item 36): the renderer sees the
// same view the `vb` CLI prints — a list of VMs with state and effective
// egress policy — and every operation goes through core/client.ts over the
// per-VM worker socket. There is no in-process engine status anymore.

/**
 * A structured VM condition (design P0 item 4/5): a named, coded,
 * human-readable problem on the VM that is not fatal — e.g. a port-forward
 * bind failure. Surfaced here and via the worker's `vm.get` RPC, so `vb`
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

/** One row of the VM list (mirrors `vb ls`). */
export interface VmRow {
  id: string;
  /** One-line state: `running` / `starting` / `stopping` / `stopped(reason)` / `failed(...)`. */
  state: string;
  /** True for running/starting/stopping (worker owns the VM right now). */
  running: boolean;
  /** Effective egress policy summary, e.g. `allowlist(2)` / `OPEN (policy none)`. */
  egress: string;
  /** `4096MiB/2cpu` rendering, or `—` when meta.json is unreadable. */
  resources: string;
  /** Host workspace dir (canonical copy), or a `(...)` error note. */
  workspace: string;
  /** Structured VM conditions from the worker (`vm.get`); empty/absent when
   * no worker answers or none were recorded. */
  conditions?: VmCondition[];
  /** Set when meta.json is missing/unparseable. */
  metaError?: string;
}

/** Full UI snapshot, pushed on every refresh and returned by getStatus. */
export interface UiStatus {
  vms: VmRow[];
  /** Currently selected vm id (attach target). */
  selected?: string;
  /** True while the serial console bridge to the selected VM is live. */
  attached: boolean;
  /** Enumeration/reconcile failure (fail-closed display); operation errors
   * are returned to the caller of start/stop instead. */
  error?: string;
  /** True when the host config swaps physical Ctrl/Cmd for terminal control. */
  swapCtrlCmd?: boolean;
}

/** Result of an async operation invoked from the renderer. */
export interface OpResult {
  ok: boolean;
  error?: string;
}

export const IPC = {
  getStatus: "sandbox:getStatus", // renderer→main: current UiStatus
  refresh: "sandbox:refresh", // renderer→main: rescan registry now → UiStatus
  select: "sandbox:select", // renderer→main: select vm id (re-attaches console)
  start: "sandbox:start", // renderer→main: spawn worker (same path as `vb start`)
  stop: "sandbox:stop", // renderer→main: vm.stop over the worker socket
  onStatus: "sandbox:status", // main→renderer: UiStatus push
  onSerial: "sandbox:serial", // main→renderer: serial console bytes (utf8)
  serialInput: "sandbox:serialInput", // raw keystrokes renderer→guest serial (fire-and-forget)
  // Clipboard (terminal copy/paste via Ctrl+Shift+C/V; routed through main
  // so it works regardless of renderer secure-context / permission state)
  clipboardRead: "sandbox:clipboard:read", // renderer→main: read clipboard → string
  clipboardWrite: "sandbox:clipboard:write", // renderer→main: write clipboard (fire-and-forget)
} as const;
