#!/usr/bin/env node
// `vb` — the ValenceBox CLI (design item 35). The second consumer that
// proves the core contract: every verb is a thin layer over core/registry
// (directory-as-truth state) and core/client (per-VM worker socket). No
// engine logic lives here.
//
// Exit-code contract (asserted by test/cli.test.ts — stable surface):
//   0 success/no-op · 1 generic error · 2 base-hash mismatch (override:
//   --allow-base-mismatch) · 3 free-disk floor · 4 workspace conflict/nested
//   · 5 already running · 6 protocol-version mismatch.
// Every confirmation/gate has a non-interactive path (--yes); gates fail
// closed when stdin is not a TTY.

import * as crypto from "crypto";
import * as fs from "fs";
import * as path from "path";
import * as readline from "readline";
import { spawn } from "child_process";
import { Paths } from "../core/paths";
import { resolveRuntimeLayout, RuntimeLayout } from "../runtime-layout";
import { Registry, verifyBaseImage, uncleanStartBlock, baseUpgradeHint } from "../core/registry";
import { resolveHostConfig, resolveVmSpec, egressSummary, configGenerationOf, HostConfig } from "../core/spec";
import { resolveAppConfig, SandboxAppConfig, ConfigLoadError, validateNetworkConfig } from "../config";
import { EgressConfig } from "../config";
import { runArbitration, ArbitrationError, defaultWorkspaceDir } from "../core/arbitration";
import {
  spawnAndConnect,
  VmClient,
  ProtocolMismatchError,
  bridgeSocketToStdio,
} from "../core/client";
import { GuestArch, selectGuest } from "../core/guest-profile";
import { controlSocket } from "../core/sock";
import { stateLine } from "../core/state";
import { VmCondition } from "../shared/ipc";

/**
 * Operation id for this `vb` invocation (design: Per-VM observability).
 * Threaded into every worker RPC and the spawn argv so the action's trail
 * is greppable in the per-VM worker.log (`grep 'op=<id>' worker.log`).
 */
const OP = crypto.randomBytes(4).toString("hex");

export const EXIT = {
  OK: 0,
  GENERIC: 1,
  BASE_MISMATCH: 2,
  DISK_FLOOR: 3,
  WORKSPACE_CONFLICT: 4,
  ALREADY_RUNNING: 5,
  PROTOCOL_MISMATCH: 6,
} as const;

export class CliError extends Error {
  constructor(message: string, readonly exitCode: number = EXIT.GENERIC) {
    super(message);
    this.name = "CliError";
  }
}

// ---- argument parsing (hand-rolled; no new dependency) ----------------------

class Args {
  verb: string;
  positional: string[] = [];
  private flags = new Map<string, string | boolean>();
  /** Trailing args after `--` (passed through, e.g. `vb ssh id -- -p 2222`). */
  passthrough: string[] = [];
  /** Flags that never take a value (else `vb start --flag id` eats the id). */
  private static readonly BOOL_FLAGS = new Set(["yes", "follow", "repair", "allow-base-mismatch", "allow-unclean", "force"]);

  constructor(argv: string[]) {
    // The first positional token is the verb wherever it appears, so global
    // flags work before or after it (`vb --state-dir X ls` == `vb ls --state-dir X`).
    let verbSet = false;
    this.verb = "help";
    let afterDashDash = false;
    for (let i = 0; i < argv.length; i++) {
      const a = argv[i];
      if (afterDashDash) {
        this.passthrough.push(a);
        continue;
      }
      if (a === "--") {
        afterDashDash = true;
        continue;
      }
      if (a.startsWith("--")) {
        const eq = a.indexOf("=");
        if (eq >= 0) {
          this.flags.set(a.slice(2, eq), a.slice(eq + 1));
        } else if (!Args.BOOL_FLAGS.has(a.slice(2)) && i + 1 < argv.length && !argv[i + 1].startsWith("-")) {
          this.flags.set(a.slice(2), argv[++i]);
        } else {
          this.flags.set(a.slice(2), true);
        }
      } else if (a === "-f") {
        this.flags.set("follow", true);
      } else if (a === "-y") {
        this.flags.set("yes", true);
      } else if (!verbSet) {
        this.verb = a;
        verbSet = true;
      } else {
        this.positional.push(a);
      }
    }
  }

  has(name: string): boolean {
    return this.flags.has(name);
  }
  str(name: string): string | undefined {
    const v = this.flags.get(name);
    return typeof v === "string" ? v : undefined;
  }
  num(name: string): number | undefined {
    const v = this.str(name);
    if (v === undefined) return undefined;
    const n = Number(v);
    if (!Number.isFinite(n)) throw new CliError(`--${name} must be a number, got '${v}'`);
    return n;
  }
  yes(): boolean {
    return this.has("yes");
  }
  needPos(i: number, what: string): string {
    const v = this.positional[i];
    if (!v) throw new CliError(`missing argument: ${what}`);
    return v;
  }
}

function expandHome(p: string): string {
  return p.startsWith("~") ? path.join(process.env.HOME ?? process.env.USERPROFILE ?? "", p.slice(1)) : p;
}

// ---- shared context ----------------------------------------------------------

/**
 * Package root for this `vb` invocation: dist/cli → package root. This stays
 * a plain relative path in BOTH layouts — packaged, the CLI lives at
 * `resources/app/dist/cli/vb.js` and the package root is `resources/app`.
 */
function cliPackageRoot(): string {
  return path.resolve(__dirname, "..", "..");
}

/**
 * Resolve the runtime layout from the package metadata marker (explicit,
 * never a directory-existence heuristic). Unsupported markers fail closed as
 * a CliError so the user sees one clean actionable line, not a stack.
 */
function cliLayout(): RuntimeLayout {
  try {
    return resolveRuntimeLayout(cliPackageRoot());
  } catch (err) {
    throw new CliError(err instanceof Error ? err.message : String(err));
  }
}

function makePaths(f: Args): Paths {
  // Precedence unchanged: CLI flag > env var > layout default. The layout
  // default is dev (`<pkgRoot>/resources`, `<pkgRoot>/images`) unless the
  // package metadata marker declares the packaged sibling layout.
  const layout = cliLayout();
  return new Paths({
    resourceRoot: f.str("resources-root") ?? process.env.VALENCEBOX_RESOURCES_ROOT ?? layout.resourceRoot,
    imagesRoot: f.str("images-root") ?? process.env.VALENCEBOX_IMAGES_ROOT ?? layout.imagesRoot,
    stateRoot: f.str("state-dir") ?? process.env.VALENCEBOX_STATE_DIR,
    runtimeRoot: f.str("runtime-dir") ?? process.env.VALENCEBOX_RUNTIME_DIR,
  });
}

/** Build `Paths` from raw argv (exported for the layout-precedence test). */
export function makePathsFromArgv(argv: string[]): Paths {
  return makePaths(new Args(argv));
}

/** Fail-closed host config (precedence: --config > VALENCEBOX_CONFIG > state dir). */
function loadHost(paths: Paths, f: Args): { cfg: SandboxAppConfig; host: HostConfig } {
  const { cfg } = resolveAppConfig({ configFlag: f.str("config"), stateDir: paths.stateRoot });
  validateNetworkConfig(cfg);
  return { cfg, host: resolveHostConfig(cfg) };
}

function workerEntry(): string {
  return path.resolve(__dirname, "..", "core", "worker-main.js");
}

async function connectVm(paths: Paths, id: string, timeoutMs = 5_000): Promise<VmClient> {
  return VmClient.connect({
    runtimeDir: paths.vmRuntimeDir(id),
    connectTimeoutMs: timeoutMs,
    buildVersion: vbVersion(),
    op: OP,
  });
}

function vbVersion(): string {
  try {
    return String(JSON.parse(fs.readFileSync(path.resolve(__dirname, "..", "..", "package.json"), "utf8")).version ?? "0.0.0");
  } catch {
    return "0.0.0";
  }
}

/** Ask [y/N] on the terminal; anything but y/yes declines. */
async function askYesNo(question: string): Promise<boolean> {
  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  const answer = (await new Promise<string>((resolve) => rl.question(`${question} [y/N] `, resolve))).trim().toLowerCase();
  rl.close();
  return answer === "y" || answer === "yes";
}

/** Non-interactive-safe confirmation; declines abort (gates fail closed). */
async function confirm(question: string, yes: boolean): Promise<void> {
  if (yes) return;
  if (!process.stdin.isTTY) {
    throw new CliError(`${question} — refusing: stdin is not a TTY (pass --yes to confirm non-interactively)`);
  }
  if (!(await askYesNo(question))) throw new CliError("aborted");
}

export { egressSummary } from "../core/spec";

/** `--egress` grammar: `allowlist:h1,h2[,...]` | `none`. */
export function parseEgressFlag(v: string): EgressConfig {
  if (v === "none") return { policy: "none" };
  const m = /^allowlist:(.+)$/.exec(v);
  if (m) {
    const hosts = m[1].split(",").map((h) => h.trim()).filter(Boolean);
    if (!hosts.length) throw new CliError(`--egress 'allowlist:' needs at least one host`);
    return { policy: "allowlist", allowHosts: hosts };
  }
  throw new CliError(`--egress must be 'none' or 'allowlist:h1,h2[,...]', got '${v}'`);
}

/**
 * The ssh ProxyCommand string (asserted by test/cli.test.ts). `nc -U` is
 * absent on Windows and not default on macOS, so the bridge is `vb` itself.
 *
 * Quoting rules (ssh executes ProxyCommand through a shell):
 * - OpenSSH expands %h/%p/... tokens in ProxyCommand BEFORE the shell runs,
 *   so every literal `%` in a path must be doubled (`%%`).
 * - POSIX (/bin/sh): single-quote anything a shell would touch — whitespace
 *   AND metacharacters (`'`, `"`, `$`, `(`, `;`, ...), not just whitespace.
 * - win32 (cmd.exe): single quotes are literal characters there, so use
 *   Win32 argument quoting (double quotes, `\"` for embedded quotes).
 */
export function buildSshProxyCommand(
  id: string,
  forwardName = "ssh",
  vbPath = process.argv[1] ?? "vb",
  globalFlags: string[] = [],
): string {
  const pct = (s: string): string => s.replace(/%/g, "%%");
  const q = process.platform === "win32"
    ? (s: string): string => pct(/[\s"]/.test(s) ? `"${s.replace(/"/g, '\\"')}"` : s)
    : (s: string): string => pct(/[^A-Za-z0-9_@+=:,./-]/.test(s) ? `'${s.replace(/'/g, `'\\''`)}'` : s);
  const flags = globalFlags.map((a) => ` ${q(a)}`).join("");
  return `${q(process.execPath)} ${q(vbPath)}${flags} __sshbridge ${id} ${forwardName}`;
}

// ---- verbs -------------------------------------------------------------------

async function verbLs(f: Args): Promise<number> {
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  // Reconcile-on-touch (design): client enumeration is the v1 trigger.
  const rep = await reg.reconcile({ reap: true });
  const entries = await reg.list();
  if (!entries.length) {
    console.log("no vms — create one: vb create <id> --workspace <dir>");
    return EXIT.OK;
  }
  // Config-generation baseline for the drift marker: a VM whose spec was
  // resolved from an older host config shows it (design Config section).
  let hostGen: string | undefined;
  try {
    hostGen = configGenerationOf(loadHost(paths, f).host);
  } catch {
    /* unreadable host config — no drift marker */
  }
  for (const e of entries) {
    let status = e.status;
    let conditions: VmCondition[] = [];
    if (e.meta) {
      try {
        const c = await connectVm(paths, e.id, 1_500);
        const g = await c.get();
        status = g.state;
        conditions = ((g.status as { conditions?: VmCondition[] })?.conditions) ?? [];
        c.close();
      } catch {
        /* registry-derived status stands */
      }
    }
    const meta = e.meta;
    const drift =
      meta && hostGen && meta.spec.configGeneration && meta.spec.configGeneration !== hostGen
        ? " (config changed)"
        : "";
    console.log(
      [
        e.id,
        stateLine(status),
        meta ? egressSummary(meta.spec.egress) : "—",
        meta ? `${meta.spec.memMb}MiB/${meta.spec.smp}cpu${drift}` : "—",
        meta ? meta.workspaceDir : `(${e.metaError ?? "no meta"})`,
      ].join("\t"),
    );
    for (const c of conditions) console.log(`\t! ${c.name}/${c.code}: ${c.message}`);
  }
  for (const r of rep.reaped) console.error(`reaped orphan qemu for '${r.id}' (pid ${r.pid})`);
  for (const rec of rep.recorded) console.error(`recorded '${rec.id}': ${rec.reason}`);
  for (const fq of rep.foreign) console.error(`foreign qemu (no vm dir): pid ${fq.pid}`);
  return EXIT.OK;
}

async function verbCreate(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const { cfg, host } = loadHost(paths, f);
  const reg = new Registry({ paths });
  const arch: GuestArch =
    (f.str("guest") as GuestArch | undefined) ??
    selectGuest(
      cfg.guest,
      (a) => paths.qemuBinaryExists(a),
      (a) => fs.existsSync(paths.rootQcow2Path(a)),
    );
  const spec = resolveVmSpec(cfg, host);
  if (f.num("mem") !== undefined) spec.memMb = f.num("mem")!;
  if (f.num("cpus") !== undefined) spec.smp = f.num("cpus")!;
  if (f.str("egress") !== undefined) spec.egress = parseEgressFlag(f.str("egress")!);
  const workspaceDir = expandHome(f.str("workspace") ?? defaultWorkspaceDir(paths, id));
  const imp = await reg.importBase(paths.imagesDir(), arch);
  await runArbitration({
    paths,
    registry: reg,
    vmId: id,
    workspaceDir,
    memMb: spec.memMb,
    balloonFloorMb: spec.balloonFloorMb,
    stdinIsTty: !!process.stdin.isTTY,
    yes: f.yes(),
    // Without this the interactive TTY path had no handler and the gate
    // aborted with "no confirmation handler available" instead of prompting.
    confirm: askYesNo,
  });
  // Only after arbitration: a refused create must not leave a directory
  // behind (it may sit inside another VM's workspace and get synced there).
  fs.mkdirSync(workspaceDir, { recursive: true });
  const userDataPath = f.str("user-data");
  const userData = userDataPath ? fs.readFileSync(expandHome(userDataPath), "utf8") : undefined;
  const meta = await reg.create({
    id,
    guest: arch,
    baseHash: imp.hash,
    workspaceDir,
    spec,
    workspaceMb: f.num("workspace-mb"),
    userData,
  });
  console.log(`created vm '${meta.id}' (base ${imp.hash.slice(0, 12)}${imp.already ? ", existing" : ""}, workspace ${meta.workspaceDir})`);
  return EXIT.OK;
}

async function verbStart(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  const entry = await reg.status(id);
  if (!entry.meta) throw new CliError(`cannot start '${id}': ${entry.metaError ?? "no meta"} (create it first)`);
  const base = verifyBaseImage(paths.basesDir(), entry.meta.baseHash);
  const upgrade = baseUpgradeHint(paths.imagesDir(), paths.basesDir(), entry.meta.guest, entry.meta.baseHash);
  const extraArgs: string[] = [];
  if ((!base.ok || upgrade) && !f.has("allow-base-mismatch")) {
    // Design CUJ 4: refuse rather than silently booting a stale base after a
    // shipped image upgrade; --allow-base-mismatch keeps the old base, and
    // `vb rebuild` now adopts the current base.
    const reason = !base.ok
      ? `base image check failed: ${base.reason}`
      : `base upgrade available (${upgrade}): vm '${id}' is registered to base ${entry.meta.baseHash.slice(0, 12)}`;
    throw new CliError(
      `${reason} — run 'vb rebuild ${id}' to adopt the current base, or --allow-base-mismatch to keep the registered base`,
      EXIT.BASE_MISMATCH,
    );
  }
  if (!base.ok || upgrade) extraArgs.push("--allow-base-mismatch");
  if (entry.status.state === "running" || entry.status.state === "starting" || entry.status.state === "stopping") {
    throw new CliError(
      `vm '${id}' is already ${entry.status.state}${entry.workerPid ? ` (worker pid ${entry.workerPid})` : ""}`,
      EXIT.ALREADY_RUNNING,
    );
  }
  // Dirty-overlay gate (design crash-cleanup item 3): after an unclean host
  // shutdown (reconcile reason host-shutdown/unknown) the overlay must pass
  // `qemu-img check` again — i.e. `vb doctor --repair` succeeded — before the
  // VM may boot, unless the user explicitly overrides.
  if (entry.status.state === "stopped" && (entry.status.reason === "host-shutdown" || entry.status.reason === "unknown")) {
    const check = await reg.overlayCheck(paths.vmDir(id));
    const block = uncleanStartBlock(entry.status.reason, check);
    if (block && !f.has("allow-unclean")) throw new CliError(block);
    if (block) console.error(`warning: ${block} — proceeding per --allow-unclean`);
  }
  const { host } = loadHost(paths, f);
  const spec = entry.meta.spec;
  let overlayActualBytes = 0;
  try {
    const info = await reg.imageInfo(path.join(paths.vmDir(id), "overlay.qcow2"));
    overlayActualBytes = Number(info["actual-size"] ?? 0);
  } catch {
    /* size unknown — floor-only check */
  }
  const arb = await runArbitration({
    paths,
    registry: reg,
    vmId: id,
    workspaceDir: spec.workspaceDir ?? entry.meta.workspaceDir,
    memMb: spec.memMb,
    balloonFloorMb: spec.balloonFloorMb,
    overlayActualBytes,
    stdinIsTty: !!process.stdin.isTTY,
    yes: f.yes(),
    skipGate: true, // the workspace gate ran at create; meta is authoritative
  });
  for (const w of arb.warnings) console.error(`warning: ${w}`);

  // The worker reads its HostConfig from this file; per-VM runtime dir keeps
  // concurrent starts of different VMs independent.
  fs.mkdirSync(paths.vmRuntimeDir(id), { recursive: true, mode: 0o700 });
  const hostConfigPath = path.join(paths.vmRuntimeDir(id), "host-config.json");
  fs.writeFileSync(hostConfigPath, JSON.stringify(host));

  const client = await spawnAndConnect({
    vmId: id,
    stateDir: paths.stateRoot,
    runtimeDir: paths.vmRuntimeDir(id),
    resourceRoot: paths.resourceRoot,
    imagesRoot: paths.imagesRoot,
    hostConfigPath,
    workerEntry: workerEntry(),
    extraArgs,
    op: OP,
  });
  const g = await client.get();
  client.close();
  console.log(`vm '${id}' ${stateLine(g.state)} — worker started (op=${OP}; poll with 'vb ls')`);
  return EXIT.OK;
}

async function verbStop(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  let client: VmClient;
  try {
    client = await connectVm(paths, id, 3_000);
  } catch {
    console.log(`vm '${id}' not running (no-op)`);
    return EXIT.OK; // no-op contract: stopping a stopped VM succeeds
  }
  try {
    await client.stop();
  } catch (err) {
    client.close();
    throw err;
  }
  // Wait out the stop grace so scripts can sequence on `vb stop` returning.
  const { host } = loadHost(paths, f);
  const deadline = Date.now() + host.stopGraceMs + 15_000;
  for (;;) {
    const entry = await reg.status(id);
    if (entry.status.state === "stopped" || entry.status.state === "failed") {
      console.log(`vm '${id}' ${stateLine(entry.status)}`);
      client.close();
      return EXIT.OK;
    }
    if (Date.now() > deadline) {
      client.close();
      throw new CliError(`vm '${id}' still ${entry.status.state} after stop grace window`);
    }
    await new Promise((r) => setTimeout(r, 500));
  }
}

/**
 * Graceful stop for a destructive verb (rebuild/rm) on a live VM: the SAME
 * shutdown flush as `vb stop` (full configured stop-grace), not the registry's
 * 15 s killWorker shortcut — a slow final sync must be allowed to complete
 * before the overlay is discarded. Tolerant of no worker answering: the
 * registry's force path (killWorker) is the fallback for a wedged worker.
 */
async function gracefulStop(paths: Paths, reg: Registry, id: string, host: HostConfig): Promise<void> {
  let client: VmClient;
  try {
    client = await connectVm(paths, id, 3_000);
  } catch {
    return; // no worker to ask; the registry force path reaps it
  }
  try {
    await client.stop();
  } catch (err) {
    client.close();
    throw err;
  }
  const deadline = Date.now() + host.stopGraceMs + 15_000;
  for (;;) {
    const entry = await reg.status(id);
    if (entry.status.state === "stopped" || entry.status.state === "failed") {
      client.close();
      return;
    }
    if (Date.now() > deadline) {
      client.close();
      throw new CliError(`vm '${id}' still ${entry.status.state} after stop grace window`);
    }
    await new Promise((r) => setTimeout(r, 500));
  }
}

async function verbAttach(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const client = await connectVm(paths, id);
  const stream = await client.attach();
  const rawWanted = process.stdin.isTTY === true;
  if (rawWanted) process.stdin.setRawMode(true);
  process.stdin.resume();
  const cleanup = (): void => {
    if (rawWanted) process.stdin.setRawMode(false);
    process.stdin.pause();
    stream.destroy();
    client.close();
  };
  process.stdin.pipe(stream);
  stream.pipe(process.stdout);
  await new Promise<void>((resolve) => {
    stream.once("close", resolve);
    stream.once("error", resolve);
  });
  cleanup();
  return EXIT.OK;
}

/**
 * Fail-closed credential check for `vb ssh` (exported for tests). The baked
 * `vm-debug` private key is a dev-only asset and is NEVER packaged (P0): a
 * packaged app can only ssh when the user points --images-root /
 * VALENCEBOX_IMAGES_ROOT at a source images dir. Per-VM release SSH
 * provisioning is not implemented — say so instead of letting ssh fail with
 * an opaque publickey error after the ProxyCommand bridge starts.
 * Returns undefined when the key is present.
 */
export function sshDebugKeyProblem(layout: RuntimeLayout, keyPath: string): string | undefined {
  if (fs.existsSync(keyPath)) return undefined;
  if (layout.packaged) {
    return (
      `ssh: debug key not found at ${keyPath}. Packaged releases never ship the vm-debug private key and ` +
        `per-VM release SSH provisioning is not implemented. For SSH debug access use a source checkout ` +
        `(key created by 'npm run images') or point --images-root/VALENCEBOX_IMAGES_ROOT at sandbox/images.`
    );
  }
  return (
    `ssh: debug key not found at ${keyPath} — build guest images first ('npm run images') ` +
      `or point --images-root/VALENCEBOX_IMAGES_ROOT at the images dir containing vm-debug`
  );
}

async function verbSsh(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const entry = await reg_status(paths, id);
  if (entry.status.state !== "running" && entry.status.state !== "starting") {
    throw new CliError(`vm '${id}' is ${stateLine(entry.status)} — start it first`);
  }
  // Check the credential BEFORE spawning ssh (and its bridge subprocess):
  // a packaged install has no vm-debug key and must fail with a clear,
  // actionable message rather than a delayed publickey failure over the bridge.
  const keyPath = path.join(paths.imagesDir(), "vm-debug");
  const keyProblem = sshDebugKeyProblem(cliLayout(), keyPath);
  if (keyProblem) throw new CliError(keyProblem);
  const sshArgs = [
    // The bridge is a separate process: it must resolve the same dirs as this
    // invocation (--state-dir/--runtime-dir overrides), not the defaults.
    "-o", `ProxyCommand=${buildSshProxyCommand(id, "ssh", undefined, [
      "--state-dir", paths.stateRoot,
      "--runtime-dir", paths.runtimeRoot,
    ])}`,
    "-o", "StrictHostKeyChecking=accept-new",
    "-o", `UserKnownHostsFile=${path.join(paths.stateRoot, "known_hosts")}`,
    // The baked debug key is the only credential the guest trusts; without
    // -i/IdentitiesOnly ssh may exhaust the agent's offers and fail publickey.
    "-i", keyPath,
    "-o", "IdentitiesOnly=yes",
    `root@${id}`,
    ...f.passthrough,
  ];
  const child = spawn("ssh", sshArgs, { stdio: "inherit" });
  child.on("error", (err) => {
    console.error(`error: ssh: ${err.message}`);
    process.exit(EXIT.GENERIC);
  });
  return new Promise<number>((resolve) => child.on("close", (code) => resolve(code ?? EXIT.GENERIC)));
}

async function reg_status(paths: Paths, id: string) {
  return new Registry({ paths }).status(id);
}

async function verbSshBridge(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const name = f.needPos(1, "<forward-name>");
  const paths = makePaths(f);
  try {
    await bridgeSocketToStdio(controlSocket(paths.vmRuntimeDir(id), name));
  } catch (err) {
    // ProxyCommand data path: one clean line on stderr (ssh relays it to the
    // user) instead of a raw stack for a missing socket or a mid-session drop.
    throw new CliError(`ssh bridge: ${err instanceof Error ? err.message : String(err)}`);
  }
  return EXIT.OK;
}

async function verbLogs(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const which = f.positional[1];
  const paths = makePaths(f);
  const logsDir = path.join(paths.vmDir(id), "logs");
  if (!fs.existsSync(logsDir)) throw new CliError(`no logs for '${id}' (${logsDir} missing)`);
  const files = fs.readdirSync(logsDir).filter((n) => n.endsWith(".log")).sort();
  if (!which) {
    console.log(files.length ? files.join("\n") : "(no log files)");
    return EXIT.OK;
  }
  const file = path.join(logsDir, which.endsWith(".log") ? which : `${which}.log`);
  if (!fs.existsSync(file)) throw new CliError(`log not found: ${file}`);
  let pos = 0;
  const drain = (): void => {
    const stat = fs.statSync(file);
    if (stat.size > pos) {
      const fd = fs.openSync(file, "r");
      const buf = Buffer.alloc(stat.size - pos);
      fs.readSync(fd, buf, 0, buf.length, pos);
      fs.closeSync(fd);
      pos = stat.size;
      process.stdout.write(buf);
    } else {
      pos = stat.size;
    }
  };
  drain();
  if (!f.has("follow")) return EXIT.OK;
  await new Promise<void>((resolve) => {
    const timer = setInterval(drain, 500);
    process.once("SIGINT", () => {
      clearInterval(timer);
      resolve();
    });
  });
  return EXIT.OK;
}

async function verbRebuild(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  const entry = await reg.status(id);
  if (!entry.meta) throw new CliError(`cannot rebuild '${id}': ${entry.metaError ?? "no meta"}`);
  const running = entry.status.state === "running" || entry.status.state === "starting" || entry.status.state === "stopping";
  // Design verb semantics: rebuild on a running VM refuses without --force;
  // with --force it runs the same shutdown flush as `stop` (full grace).
  if (running && !f.has("force")) {
    throw new CliError(`vm '${id}' is ${entry.status.state}; refusing to rebuild a running VM (use --force to stop it first)`, EXIT.ALREADY_RUNNING);
  }
  await confirm(
    `rebuild '${id}': discards the overlay and workspace disk and re-materializes from the current base image (adopts any base upgrade and re-runs cloud-init)${running ? " (the VM is running and will be stopped)" : ""}`,
    f.yes(),
  );
  if (running) {
    const { host } = loadHost(paths, f);
    await gracefulStop(paths, reg, id, host);
  }
  const meta = await reg.rebuild(id, { force: true });
  console.log(
    `rebuilt vm '${id}' (generation ${meta.generation}${meta.baseHash !== entry.meta.baseHash ? `, base ${entry.meta.baseHash.slice(0, 12)} → ${meta.baseHash.slice(0, 12)}` : ""})`,
  );
  return EXIT.OK;
}

async function verbRm(f: Args): Promise<number> {
  const id = f.needPos(0, "<id>");
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  const entry = await reg.status(id);
  if (!entry.meta) throw new CliError(`cannot delete '${id}': ${entry.metaError ?? "no meta"}`);
  const running = entry.status.state === "running" || entry.status.state === "starting" || entry.status.state === "stopping";
  // Design verb semantics: rm refuses on a running VM without --force.
  if (running && !f.has("force")) {
    throw new CliError(`vm '${id}' is ${entry.status.state}; refusing to delete a running VM (use --force)`, EXIT.ALREADY_RUNNING);
  }
  await confirm(
    `delete vm '${id}'? The VM dir and its disks are removed; the host workspace '${entry.meta.workspaceDir}' is NOT touched${running ? " (the VM is running and will be stopped)" : ""}`,
    f.yes(),
  );
  if (running) {
    const { host } = loadHost(paths, f);
    await gracefulStop(paths, reg, id, host);
  }
  await reg.destroy(id, { force: true });
  console.log(`deleted vm '${id}' (host workspace '${entry.meta.workspaceDir}' untouched)`);
  return EXIT.OK;
}

async function verbDoctor(f: Args): Promise<number> {
  const paths = makePaths(f);
  const reg = new Registry({ paths });
  const rep = await reg.doctor({ repair: f.has("repair") });
  console.log(`reconcile: reaped=${rep.reconcile.reaped.length} recorded=${rep.reconcile.recorded.length} foreign=${rep.reconcile.foreign.length} skipped=${rep.reconcile.skipped.length}`);
  for (const r of rep.reconcile.reaped) console.log(`  reaped ${r.id} (pid ${r.pid})`);
  for (const fq of rep.reconcile.foreign) console.log(`  foreign qemu pid ${fq.pid}: ${fq.cmdline.slice(0, 120)}`);
  for (const s of rep.reconcile.skipped) console.log(`  skipped ${s.id}: ${s.why}`);
  for (const o of rep.overlays) console.log(`overlay ${o.overlay}: ${o.clean ? "clean" : "DIRTY"}`);
  for (const c of rep.cleaned) console.log(`cleaned: ${c}`);
  for (const e of rep.errors) console.error(`error: ${e}`);
  return rep.errors.length ? EXIT.GENERIC : EXIT.OK;
}

function help(): number {
  console.log(`vb — ValenceBox CLI

usage: vb <verb> [args] [--flags]

verbs
  ls                                   list VMs (+ probe live state, egress policy)
  create <id> [--workspace <dir>] [--mem <MiB>] [--cpus <n>]
         [--egress none|allowlist:h1,h2] [--user-data <path>] [--guest x86_64|aarch64]
  start <id> [--allow-base-mismatch]  spawn the detached worker and connect
  stop <id>                            graceful stop (waits out the stop grace)
  attach <id>                          serial console over the worker socket
  ssh <id> [-- <ssh args...>]          ssh via ProxyCommand (vb __sshbridge)
  logs <id> [file] [-f]                per-VM log files (worker.log, proxy.log)
  rebuild <id> [--yes]                 discard overlay + workspace disk, re-materialize
  rm <id> [--yes]                      delete the VM (host workspace is NEVER touched)
  doctor [--repair]                    reconcile + integrity pass

global flags
  --state-dir <dir> --runtime-dir <dir> --resources-root <dir> --images-root <dir>
  --config <file>   --yes

exit codes
  0 ok/no-op · 1 error · 2 base-hash mismatch · 3 free-disk floor
  4 workspace conflict/nested · 5 already running · 6 protocol-version mismatch`);
  return EXIT.OK;
}

export async function run(argv: string[]): Promise<number> {
  const f = new Args(argv);
  switch (f.verb) {
    case "ls": return verbLs(f);
    case "create": return verbCreate(f);
    case "start": return verbStart(f);
    case "stop": return verbStop(f);
    case "attach": return verbAttach(f);
    case "ssh": return verbSsh(f);
    case "__sshbridge": return verbSshBridge(f);
    case "logs": return verbLogs(f);
    case "rebuild": return verbRebuild(f);
    case "rm": return verbRm(f);
    case "doctor": return verbDoctor(f);
    case "help": case "--help": return help();
    default:
      console.error(`unknown verb '${f.verb}' (vb help)`);
      return EXIT.GENERIC;
  }
}

export function exitCodeFor(err: unknown): number {
  if (err instanceof CliError) return err.exitCode;
  if (err instanceof ArbitrationError) return err.exitCode;
  if (err instanceof ProtocolMismatchError) return EXIT.PROTOCOL_MISMATCH;
  return EXIT.GENERIC;
}

if (require.main === module) {
  run(process.argv.slice(2))
    .then((code) => process.exit(code))
    .catch((err) => {
      if (!(err instanceof ConfigLoadError) && !(err instanceof CliError) && !(err instanceof ArbitrationError)) {
        // Unexpected: show the stack for bug reports.
        console.error(err instanceof Error ? (err.stack ?? err.message) : String(err));
      } else {
        console.error(`error: ${err instanceof Error ? err.message : String(err)}`);
      }
      process.exit(exitCodeFor(err));
    });
}
