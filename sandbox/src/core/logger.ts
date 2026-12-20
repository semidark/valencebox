// Minimal tagged logger (P0 groundwork, design item 7).
//
// Per-VM log attribution is required before multi-VM ships: every line carries
// `[vm:<id>][subsystem]` so per-VM log files and interleaved host logs stay
// attributable. The `<id>` tag is optional until P2 — the single-VM app has no
// VM id yet, so `createLogger({ subsystem: "qemu" })` renders `[qemu]`,
// matching the existing fixed-prefix convention the P1 migration replaces.
//
// This module is Electron-free by design (it lives under core/ and the P1
// boundary test forbids `electron` imports here).

export type LogLevel = "debug" | "info" | "warn" | "error";

const LEVEL_ORDER: Record<LogLevel, number> = { debug: 0, info: 1, warn: 2, error: 3 };

/**
 * Process-global VM id applied to every logger created without an explicit
 * `vmId`. A detached worker serves exactly one VM (design P2), so it sets this
 * once at startup and every subsystem logger in the process then renders
 * `[vm:<id>][subsystem]` — per-VM attribution without threading a logger
 * through every constructor. The Electron shell and tests never set it, so
 * their logs stay `[subsystem]`.
 */
let defaultVmId: string | undefined;
export function setDefaultVmId(id: string | undefined): void {
  defaultVmId = id;
}

export interface LoggerOptions {
  /** VM id for the `[vm:<id>]` tag. Omitted until P2 (single-VM app). */
  vmId?: string;
  /** Subsystem tag, e.g. "qemu", "mux", "egress-proxy", "share". */
  subsystem?: string;
  /** Lines below this level are dropped. Default: "info" (VERBOSE=1 → "debug"). */
  level?: LogLevel;
  /** Sink for rendered lines. Default: console (warn/error → stderr). Testable seam. */
  sink?: (line: string, level: LogLevel) => void;
}

export interface Logger {
  /** Derive a logger for a nested subsystem: base.child("qmp") → `[vm:x][mux][qmp]`. */
  child(subsystem: string): Logger;
  debug(msg: string): void;
  info(msg: string): void;
  warn(msg: string): void;
  error(msg: string): void;
}

export function createLogger(opts: LoggerOptions = {}): Logger {
  const level = opts.level
    ?? (process.env.VERBOSE === "1" ? "debug" : "info");
  const sink = opts.sink
    ?? ((line: string, lvl: LogLevel) => {
      if (lvl === "error") console.error(line);
      else if (lvl === "warn") console.warn(line);
      else console.log(line);
    });

  const vmId = opts.vmId ?? defaultVmId;
  const tags: string[] = [];
  if (vmId) tags.push(`vm:${vmId}`);
  if (opts.subsystem) tags.push(opts.subsystem);
  const prefix = tags.length > 0 ? tags.map((t) => `[${t}]`).join("") : "";

  const emit = (lvl: LogLevel, msg: string) => {
    if (LEVEL_ORDER[lvl] < LEVEL_ORDER[level]) return;
    sink(prefix ? `${prefix} ${msg}` : msg, lvl);
  };

  return {
    child(subsystem: string): Logger {
      return createLogger({
        vmId,
        subsystem: opts.subsystem ? `${opts.subsystem}.${subsystem}` : subsystem,
        level: opts.level,
        sink: opts.sink,
      });
    },
    debug: (msg) => emit("debug", msg),
    info: (msg) => emit("info", msg),
    warn: (msg) => emit("warn", msg),
    error: (msg) => emit("error", msg),
  };
}
