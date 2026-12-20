// Derived state machine unit tests (design item 23/32): every cell of the
// state table plus precedence edges and the last-exit codec. Part of test:unit.
import {
  deriveState,
  isTerminalState,
  isWorkerState,
  formatLastExit,
  parseLastExit,
  StateInputs,
  LastExit,
  VmStatus,
} from "../src/core/state";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function eq(actual: VmStatus, expected: VmStatus, msg: string): void {
  assert(
    JSON.stringify(actual) === JSON.stringify(expected),
    `${msg}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
  );
}

function derive(overrides: Partial<StateInputs>): VmStatus {
  return deriveState({
    workerAlive: false,
    qemuAlive: false,
    socketReachable: false,
    ...overrides,
  });
}

// --- worker-alive states ----------------------------------------------------

// starting: worker up, booting QEMU; no mux HELLO yet.
eq(derive({ workerAlive: true }), { state: "starting" }, "worker alive, no hello");
// Socket not yet bound (worker binds first, but a probe can race the bind).
eq(derive({ workerAlive: true, qemuAlive: true }), { state: "starting" }, "no hello yet");
// HELLO without QEMU-alive is not running (defensive: hello implies QEMU).
eq(
  derive({ workerAlive: true, socketReachable: true, helloObserved: true }),
  { state: "starting" },
  "hello but qemu not alive",
);
// Socket unreachable means worker facts are unknown → starting.
eq(
  derive({ workerAlive: true, qemuAlive: true, helloObserved: true, socketReachable: false }),
  { state: "starting" },
  "hello unknown without socket",
);

// running: worker alive + QEMU alive + mux HELLO recorded.
eq(
  derive({ workerAlive: true, qemuAlive: true, socketReachable: true, helloObserved: true }),
  { state: "running" },
  "running",
);

// stopping: worker alive, stop in progress — outranks running.
eq(
  derive({
    workerAlive: true,
    qemuAlive: true,
    socketReachable: true,
    helloObserved: true,
    stopInProgress: true,
  }),
  { state: "stopping" },
  "stopping outranks running",
);
eq(
  derive({ workerAlive: true, stopInProgress: true }),
  { state: "stopping" },
  "stopping during boot",
);
// A stale last-exit does not override live worker states.
eq(
  derive({
    workerAlive: true,
    stopInProgress: true,
    lastExit: { kind: "failed", failure: "boot-timeout", at: "2026-12-16T00:00:00Z" },
  }),
  { state: "stopping" },
  "worker facts outrank stale hint",
);

// --- worker-dead states -----------------------------------------------------

// orphaned: QEMU alive with the VM's nonce, worker dead.
eq(derive({ qemuAlive: true }), { state: "orphaned" }, "orphaned");
// orphaned outranks any recorded hint (reconcile rewrites the reason after reap).
eq(
  derive({
    qemuAlive: true,
    lastExit: { kind: "stopped", reason: "user-stop", at: "2026-12-16T00:00:00Z" },
  }),
  { state: "orphaned" },
  "orphaned outranks stale stop hint",
);

// stopped: no live processes, reason from the last-exit file.
for (const reason of ["user-stop", "grace-timeout", "worker-crash", "reaped"] as const) {
  const hint: LastExit = { kind: "stopped", reason, at: "2026-12-16T00:00:00Z" };
  eq(derive({ lastExit: hint }), { state: "stopped", reason }, `stopped(${reason})`);
}
// No hint at all: worker died without recording an exit → worker-crash.
eq(derive({}), { state: "stopped", reason: "worker-crash" }, "no hint → worker-crash");

// Created but never booted (BOOT_NEVER marker): nothing ever ran → plain stopped.
eq(derive({ neverStarted: true }), { state: "stopped" }, "never started → plain stopped");
// A real hint outranks the marker (rebuild resets the marker AND writes a hint).
eq(
  derive({ neverStarted: true, lastExit: { kind: "stopped", reason: "user-stop", at: "2026-12-16T00:00:00Z" } }),
  { state: "stopped", reason: "user-stop" },
  "hint outranks never-started",
);

// failed: recorded failure + no live processes; subtypes from the table.
eq(
  derive({ lastExit: { kind: "failed", failure: "boot-timeout", at: "2026-12-16T00:00:00Z" } }),
  { state: "failed", failure: "boot-timeout" },
  "failed(boot-timeout)",
);
eq(
  derive({
    lastExit: { kind: "failed", failure: "qemu-exit", exitCode: 1, at: "2026-12-16T00:00:00Z" },
  }),
  { state: "failed", failure: "qemu-exit", exitCode: 1 },
  "failed(qemu-exit(1))",
);
eq(
  derive({ lastExit: { kind: "failed", failure: "config-error", at: "2026-12-16T00:00:00Z" } }),
  { state: "failed", failure: "config-error" },
  "failed(config-error)",
);

// --- helpers -----------------------------------------------------------------

assert(isWorkerState("starting") && isWorkerState("running") && isWorkerState("stopping"), "worker states");
assert(!isWorkerState("stopped") && !isWorkerState("orphaned") && !isWorkerState("failed"), "non-worker states");
assert(isTerminalState("stopped") && isTerminalState("failed"), "terminal states");
assert(!isTerminalState("orphaned"), "orphaned is not terminal (reconcile acts on it)");

// --- last-exit codec -----------------------------------------------------------

for (const hint of [
  { kind: "stopped", reason: "user-stop", at: "2026-12-16T00:00:00Z" },
  { kind: "failed", failure: "qemu-exit", exitCode: 3, at: "2026-12-16T00:00:00Z" },
] as LastExit[]) {
  const round = parseLastExit(formatLastExit(hint));
  assert(JSON.stringify(round) === JSON.stringify(hint), `round-trip ${JSON.stringify(hint)}`);
}

// Malformed or unknown content parses to undefined (fail-closed → worker-crash).
assert(parseLastExit("") === undefined, "empty");
assert(parseLastExit("not json") === undefined, "not json");
assert(parseLastExit("[]") === undefined, "array");
assert(parseLastExit('"str"') === undefined, "scalar");
assert(parseLastExit('{"kind":"stopped","reason":"nope","at":"x"}') === undefined, "unknown reason");
assert(parseLastExit('{"kind":"failed","failure":"nope","at":"x"}') === undefined, "unknown failure");
assert(parseLastExit('{"kind":"stopped","reason":"user-stop"}') === undefined, "missing at");
assert(parseLastExit('{"kind":"other","at":"x"}') === undefined, "unknown kind");
// exitCode is optional for failed.
const noCode = parseLastExit('{"kind":"failed","failure":"boot-timeout","at":"x"}');
assert(noCode?.kind === "failed" && noCode.exitCode === undefined, "optional exitCode");

console.log("ALL STATE TESTS PASSED");
