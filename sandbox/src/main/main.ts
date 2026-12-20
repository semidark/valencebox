// Electron main process — a CLIENT among equals (design item 36). There is no
// in-process engine path: VM enumeration goes through the directory registry
// (core/registry.ts) and every VM operation goes through core/client.ts over
// the per-VM worker socket — the exact code path `vb` uses. Workers own their
// VMs, so closing this window never stops a VM (CUJ 6).
import { app, BrowserWindow, clipboard, dialog, ipcMain, Menu } from "electron";
import * as crypto from "crypto";
import * as fs from "fs";
import * as path from "path";
import { MuxStream } from "../core/mux-channel";
import { Registry, verifyBaseImage } from "../core/registry";
import { VmClient, spawnAndConnect } from "../core/client";
import { runArbitration } from "../core/arbitration";
import { egressSummary, resolveHostConfig, HostConfig } from "../core/spec";
import { stateLine } from "../core/state";
import {
  SandboxAppConfig,
  ConfigLoadError,
  loadAppConfigFile,
  resolveAppConfig,
  validateNetworkConfig,
} from "../config";
import { discoverPaths } from "./asset-paths";
import { IPC, OpResult, UiStatus, VmCondition, VmRow } from "../shared/ipc";

/**
 * Operation id for one UI action (design: Per-VM observability). The UI is a
 * long-running process, so unlike `vb` (one id per invocation) each start/stop
 * click gets its own id, threaded to the worker so the action's trail is
 * greppable in the per-VM worker.log.
 */
function actionOp(): string {
  return crypto.randomBytes(4).toString("hex");
}

const paths = discoverPaths();
const registry = new Registry({ paths, log: (m) => console.log(`[registry] ${m}`) });

let win: BrowserWindow | null = null;
// Loaded once at startup (fail-closed); shared by the IPC handlers and start.
let appCfg: SandboxAppConfig = {};
let hostCfg: HostConfig = resolveHostConfig({});
let rows: VmRow[] = [];
let selected: string | undefined;
/** Enumeration/reconcile failure shown in the UI (fail-closed display). */
let uiError: string | undefined;
/** Live serial-console bridge to the selected VM's worker (attach stream). */
let attach: { id: string; client: VmClient; stream: MuxStream } | undefined;
let pollTimer: NodeJS.Timeout | undefined;
let refreshing = false;
let quitting = false;

function appVersion(): string {
  try {
    return String(JSON.parse(fs.readFileSync(path.resolve(__dirname, "..", "..", "package.json"), "utf8")).version ?? "0.0.0");
  } catch {
    return "0.0.0";
  }
}

/**
 * Config precedence (design "HostConfig"): VALENCEBOX_CONFIG >
 * `<state-dir>/sandbox.config.json`; the Electron userData location remains a
 * compatibility fallback read ONLY by this shell. Fail-closed either way.
 */
function loadElectronConfig(): { cfg: SandboxAppConfig; source: string } {
  const stateFile = path.join(paths.stateRoot, "sandbox.config.json");
  if (process.env.VALENCEBOX_CONFIG || fs.existsSync(stateFile)) {
    return resolveAppConfig({ stateDir: paths.stateRoot });
  }
  const userData = app.getPath("userData");
  return { cfg: loadAppConfigFile(userData), source: path.join(userData, "sandbox.config.json") };
}

// GPU acceleration must be toggled before app "ready". The renderer only uses
// the DOM/canvas path (xterm without the WebGL addon), so disabling it is safe
// and silences GLX errors on displays without XFree86-VidModeExtension (e.g.
// SSH-forwarded X sessions).
try {
  if (loadAppConfigFile(app.getPath("userData")).gpuEnabled === false) {
    app.disableHardwareAcceleration();
  }
} catch {
  // userData path unavailable this early, or a broken config — the fail-closed
  // load in whenReady surfaces the error to the user and refuses to start.
}

// Single-instance guard: one UI window per machine profile. Engine-level
// contention (two clients starting the same VM) is arbitrated by the per-VM
// worker lock, not here.
if (!app.requestSingleInstanceLock()) {
  console.error("[startup] another ValenceBox instance is already running — this instance will exit.");
  quitting = true;
  app.quit();
} else {
  app.on("second-instance", () => {
    if (win) {
      if (win.isMinimized()) win.restore();
      win.focus();
    }
  });
}

// Minimal menu: drops the default reload (Ctrl/Cmd+R) and force-reload
// accelerators (which would reload the renderer and drop the serial console
// bridge) and the edit menu (Cmd+C/V would steal terminal copy/paste — the
// terminal now uses Ctrl+Shift+C/V instead).
function buildMenu() {
  const template: Electron.MenuItemConstructorOptions[] = [
    ...(process.platform === "darwin" ? [{ role: "appMenu" as const }] : []),
    { role: "fileMenu" },
    {
      label: "View",
      submenu: [
        // No accelerator on purpose: reloads the renderer (to test console
        // re-attach) without re-introducing the Ctrl/Cmd+R binding.
        { label: "Reload Window", click: () => win?.webContents.reload() },
        { role: "toggleDevTools" },
        { type: "separator" },
        { role: "resetZoom" },
        { role: "zoomIn" },
        { role: "zoomOut" },
        { type: "separator" },
        { role: "togglefullscreen" },
      ],
    },
    { role: "windowMenu" },
  ];
  return Menu.buildFromTemplate(template);
}

async function createWindow() {
  win = new BrowserWindow({
    width: 1100,
    height: 720,
    title: "ValenceBox",
    webPreferences: {
      preload: path.join(__dirname, "preload.js"),
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: false, // preload needs require(); renderer stays isolated
    },
  });
  Menu.setApplicationMenu(buildMenu());
  win.on("closed", () => {
    win = null;
  });
  await win.loadFile(path.join(__dirname, "..", "renderer", "index.html"));
}

function sendToWindow(channel: string, ...args: any[]) {
  if (win && !win.isDestroyed()) win.webContents.send(channel, ...args);
}

function statusSnapshot(): UiStatus {
  return {
    vms: rows,
    selected,
    attached: !!attach,
    error: uiError,
    swapCtrlCmd: appCfg.swapCtrlCmd ?? false,
  };
}

function pushStatus() {
  sendToWindow(IPC.onStatus, statusSnapshot());
}

// ---- registry view (reconcile-on-touch: Electron enumeration is a v1
// reconcile trigger, exactly like `vb ls`) ----

async function refresh(): Promise<void> {
  if (refreshing || quitting) return;
  refreshing = true;
  try {
    try {
      await registry.reconcile({ reap: true });
    } catch (err: any) {
      uiError = `reconcile failed: ${err.message}`;
    }
    const entries = await registry.list();
    const next: VmRow[] = [];
    for (const e of entries) {
      let status = e.status;
      let conditions: VmCondition[] | undefined;
      if (e.meta) {
        // Live probe over the worker socket (same as `vb ls`); the
        // registry-derived status stands when nothing answers.
        try {
          const c = await VmClient.connect({ runtimeDir: paths.vmRuntimeDir(e.id), connectTimeoutMs: 1_500, buildVersion: appVersion() });
          const g = await c.get();
          status = g.state;
          conditions = ((g.status as { conditions?: VmCondition[] })?.conditions) ?? [];
          c.close();
        } catch {
          /* not running / unreachable — derived status stands */
        }
      }
      next.push({
        id: e.id,
        state: stateLine(status),
        running: ["running", "starting", "stopping"].includes(status.state),
        egress: e.meta ? egressSummary(e.meta.spec.egress) : "—",
        resources: e.meta ? `${e.meta.spec.memMb}MiB/${e.meta.spec.smp}cpu` : "—",
        workspace: e.meta ? e.meta.workspaceDir : `(${e.metaError ?? "no meta"})`,
        conditions,
        metaError: e.metaError,
      });
    }
    rows = next;
    if (!selected || !rows.some((r) => r.id === selected)) {
      selected = rows.find((r) => r.running)?.id ?? rows[0]?.id;
    }
    uiError = undefined;
  } catch (err: any) {
    uiError = `enumerate failed: ${err.message}`;
  } finally {
    refreshing = false;
    await syncAttach();
    pushStatus();
  }
}

// ---- serial console bridge (attach stream of the selected VM) ----

function teardownAttach(): void {
  const a = attach;
  attach = undefined;
  if (!a) return;
  try {
    a.stream.destroy();
  } catch {
    /* already down */
  }
  a.client.close();
}

async function syncAttach(): Promise<void> {
  const row = rows.find((r) => r.id === selected);
  const want = !!row && row.running;
  if (attach && (!want || attach.id !== selected)) teardownAttach();
  if (!want || attach) return;
  const client = await VmClient.connect({ runtimeDir: paths.vmRuntimeDir(selected!), connectTimeoutMs: 3_000, buildVersion: appVersion() }).catch(() => undefined);
  if (!client) return; // not attachable this tick (starting, or the worker just died): next refresh retries
  try {
    const stream = await client.attach();
    attach = { id: selected!, client, stream };
    stream.on("data", (chunk: Buffer) => sendToWindow(IPC.onSerial, chunk.toString("utf8")));
    const drop = () => {
      if (attach?.stream === stream) {
        teardownAttach();
        pushStatus();
      }
    };
    stream.once("close", drop);
    stream.once("error", drop);
  } catch {
    client.close();
  }
}

// ---- VM operations (identical code path to the vb verbs) ----

async function startVm(id: string): Promise<OpResult> {
  try {
    validateNetworkConfig(appCfg);
    const entry = await registry.status(id);
    if (!entry.meta) {
      throw new Error(`cannot start '${id}': ${entry.metaError ?? "no meta"} — create it first ('vb create ${id} --workspace <dir>')`);
    }
    const st = entry.status.state;
    if (st === "running" || st === "starting" || st === "stopping") {
      throw new Error(`vm '${id}' is already ${st}${entry.workerPid ? ` (worker pid ${entry.workerPid})` : ""}`);
    }
    const base = verifyBaseImage(paths.basesDir(), entry.meta.baseHash);
    const extraArgs: string[] = [];
    if (!base.ok) {
      // The UI deliberately offers no override button: the override is an
      // explicit terminal action so it cannot be clicked by accident.
      throw new Error(`base image check failed: ${base.reason} — override from a terminal: vb start ${id} --allow-base-mismatch`);
    }
    const spec = entry.meta.spec;
    let overlayActualBytes = 0;
    try {
      const info = await registry.imageInfo(path.join(paths.vmDir(id), "overlay.qcow2"));
      overlayActualBytes = Number(info["actual-size"] ?? 0);
    } catch {
      /* size unknown — floor-only check */
    }
    const arb = await runArbitration({
      paths,
      registry,
      vmId: id,
      workspaceDir: spec.workspaceDir ?? entry.meta.workspaceDir,
      memMb: spec.memMb,
      balloonFloorMb: spec.balloonFloorMb,
      overlayActualBytes,
      stdinIsTty: false,
      yes: true,
      skipGate: true, // the workspace gate ran at create; meta is authoritative
    });
    for (const w of arb.warnings) console.warn(`[start:${id}] warning: ${w}`);

    // The worker reads its HostConfig from this file; per-VM runtime dir keeps
    // concurrent starts of different VMs independent.
    fs.mkdirSync(paths.vmRuntimeDir(id), { recursive: true, mode: 0o700 });
    const hostConfigPath = path.join(paths.vmRuntimeDir(id), "host-config.json");
    fs.writeFileSync(hostConfigPath, JSON.stringify(hostCfg));

    const client = await spawnAndConnect({
      vmId: id,
      stateDir: paths.stateRoot,
      runtimeDir: paths.vmRuntimeDir(id),
      resourceRoot: paths.resourceRoot,
      imagesRoot: paths.imagesRoot,
      hostConfigPath,
      workerEntry: path.join(__dirname, "..", "core", "worker-main.js"),
      extraArgs,
      op: actionOp(),
      // nodeBinary omitted: spawnWorker resolves the system Node (never the
      // Electron binary) via findNodeBinary().
    });
    client.close();
    selected = id;
    void refresh();
    return { ok: true };
  } catch (err: any) {
    console.error(`[start:${id}] failed:`, err);
    return { ok: false, error: err.message };
  }
}

async function stopVm(id: string): Promise<OpResult> {
  let client: VmClient;
  try {
    client = await VmClient.connect({ runtimeDir: paths.vmRuntimeDir(id), connectTimeoutMs: 3_000, buildVersion: appVersion(), op: actionOp() });
  } catch {
    return { ok: true }; // no-op contract (same as `vb stop`): stopping a stopped VM succeeds
  }
  try {
    await client.stop();
  } catch (err: any) {
    client.close();
    console.error(`[stop:${id}] failed:`, err);
    return { ok: false, error: err.message };
  }
  client.close();
  // The worker runs out its stop grace on its own; the poll loop shows
  // stopping → stopped. The UI never blocks on it.
  void refresh();
  return { ok: true };
}

function registerIpc() {
  ipcMain.handle(IPC.getStatus, () => statusSnapshot());
  ipcMain.handle(IPC.refresh, async () => {
    await refresh();
    return statusSnapshot();
  });
  ipcMain.handle(IPC.select, async (_e, id: unknown): Promise<OpResult> => {
    if (typeof id !== "string" || !rows.some((r) => r.id === id)) return { ok: false, error: "unknown vm" };
    if (attach && attach.id !== id) teardownAttach();
    selected = id;
    await syncAttach();
    pushStatus();
    return { ok: true };
  });
  ipcMain.handle(IPC.start, (_e, id: unknown) => (typeof id === "string" ? startVm(id) : Promise.resolve({ ok: false, error: "bad id" } as OpResult)));
  ipcMain.handle(IPC.stop, (_e, id: unknown) => (typeof id === "string" ? stopVm(id) : Promise.resolve({ ok: false, error: "bad id" } as OpResult)));
  ipcMain.on(IPC.serialInput, (_e, data: unknown) => {
    if (typeof data === "string" && attach) attach.stream.write(data);
  });
  // Terminal copy/paste (Ctrl+Shift+C/V) — main-process clipboard so it works
  // regardless of renderer secure-context / permission state on file://.
  ipcMain.handle(IPC.clipboardRead, () => clipboard.readText());
  ipcMain.on(IPC.clipboardWrite, (_e, text: string) => {
    if (typeof text === "string") clipboard.writeText(text);
  });
}

app.whenReady().then(async () => {
  if (quitting) return;
  // Fail-closed config load (design P0 item 3/4a): a broken config aborts with
  // a dialog + log line naming the file and parse position — never `{}` = open
  // egress.
  try {
    const { cfg, source } = loadElectronConfig();
    appCfg = cfg;
    validateNetworkConfig(cfg);
    hostCfg = resolveHostConfig(cfg);
    console.log(`[config] loaded from ${source}`);
  } catch (err: any) {
    const msg = err instanceof ConfigLoadError ? err.message : String(err?.message ?? err);
    console.error(`[config] ${msg}`);
    dialog.showErrorBox("ValenceBox: invalid sandbox.config.json", msg);
    app.exit(1);
    return;
  }
  registerIpc();
  await createWindow();
  await refresh().catch((err) => console.error("[startup] enumerate failed:", err));
  // Client-side view refresh: registry rescan + live probe. The workers own
  // their VMs; the UI only watches and commands over the sockets.
  pollTimer = setInterval(() => void refresh(), 2_000);
}).catch((err) => {
  if (!quitting) console.error("[startup] failed:", err);
});

app.on("window-all-closed", () => {
  if (process.platform !== "darwin") app.quit();
});

app.on("will-quit", () => {
  quitting = true;
  if (pollTimer) clearInterval(pollTimer);
  // Deliberately NO VM shutdown here: VMs outlive the UI (design CUJ 6). The
  // only local resources are our client sockets.
  teardownAttach();
});
