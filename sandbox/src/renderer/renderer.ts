// Plain browser script (no imports/exports) so tsc emits no CommonJS wrapper.
// Terminal + FitAddon come from the xterm.js UMD bundles loaded before this
// script (globals: window.Terminal, window.FitAddon.FitAddon).
//
// Electron is one client among equals (design item 36): the renderer shows the
// same VM list `vb ls` prints and drives the selected VM over the worker
// socket via the main process. The console is the serial attach stream.
interface RVmCondition {
  name: string;
  code: string;
  message: string;
  at: number;
}
interface RVmRow {
  id: string;
  state: string;
  running: boolean;
  egress: string;
  resources: string;
  workspace: string;
  conditions?: RVmCondition[];
  metaError?: string;
}
interface RUiStatus {
  vms: RVmRow[];
  selected?: string;
  attached: boolean;
  error?: string;
  swapCtrlCmd?: boolean;
}
interface ROpResult {
  ok: boolean;
  error?: string;
}
interface SandboxAPI {
  getStatus(): Promise<RUiStatus>;
  refresh(): Promise<RUiStatus>;
  select(id: string): Promise<ROpResult>;
  start(id: string): Promise<ROpResult>;
  stop(id: string): Promise<ROpResult>;
  onStatus(cb: (s: RUiStatus) => void): void;
  onSerial(cb: (chunk: string) => void): void;
  sendInput(data: string): void;
  clipboardRead(): Promise<string>;
  clipboardWrite(text: string): void;
}
declare const Terminal: any;
declare const FitAddon: any;
const api: SandboxAPI = (window as unknown as { sandbox: SandboxAPI }).sandbox;

const $ = <T extends HTMLElement = HTMLElement>(id: string): T => document.getElementById(id) as T;

// ---- interactive terminal (serial console of the selected VM) ----
const term = new Terminal({
  fontSize: 13,
  fontFamily: "ui-monospace, Menlo, monospace",
  cursorBlink: true,
  scrollback: 5000,
  theme: {
    background: "#0b0d10",
    foreground: "#cdd3da",
    cursor: "#cdd3da",
    selectionBackground: "#264056",
  },
});
const fitAddon = new FitAddon.FitAddon();
term.loadAddon(fitAddon);
term.open($("term"));
fitAddon.fit();
(window as any).__term = term; // debug hook (same convention as the earlier window.vm)

let attached = false;
let currentStatus: RUiStatus = { vms: [], attached: false };
let lastSelected: string | undefined;
// Which modifier represents the physical Ctrl key, from host config.
// false (default, standard macOS): ctrlKey. true (swapped): metaKey.
let swapCtrlCmd = false;

api.onSerial((chunk) => term.write(chunk));
term.onData((data: string) => {
  if (attached) api.sendInput(data);
});
term.focus();

const refit = () => {
  try {
    fitAddon.fit();
  } catch {
    /* container not laid out yet */
  }
};
window.addEventListener("resize", refit);

// ---- status rendering ----
function stateBadgeClass(state: string): string {
  if (state === "running") return "running";
  if (state === "starting" || state === "stopping") return "starting";
  if (state.startsWith("failed")) return "failed";
  return "";
}

let errorTimer: ReturnType<typeof setTimeout> | undefined;
function showError(msg: string): void {
  $("error").textContent = msg;
  if (errorTimer) clearTimeout(errorTimer);
  errorTimer = setTimeout(() => $("error").textContent = "", 8_000);
}

function renderVmList(s: RUiStatus): void {
  const list = $("vm-list");
  list.textContent = "";
  if (!s.vms.length) {
    const div = document.createElement("div");
    div.className = "empty";
    div.textContent = "no vms — create one: vb create <id> --workspace <dir>";
    list.appendChild(div);
    return;
  }
  for (const vm of s.vms) {
    const row = document.createElement("div");
    row.className = "vm-row" + (vm.id === s.selected ? " selected" : "");
    const head = document.createElement("div");
    const idEl = document.createElement("span");
    idEl.className = "vm-id";
    idEl.textContent = vm.id;
    const badge = document.createElement("span");
    badge.className = "badge " + stateBadgeClass(vm.state);
    badge.textContent = vm.state;
    badge.style.marginLeft = "8px";
    head.appendChild(idEl);
    head.appendChild(badge);
    const line1 = document.createElement("div");
    line1.className = "vm-line";
    line1.textContent = `${vm.egress} · ${vm.resources}`;
    const line2 = document.createElement("div");
    line2.className = "vm-line";
    line2.textContent = vm.workspace;
    row.appendChild(head);
    row.appendChild(line1);
    row.appendChild(line2);
    // Structured VM conditions from the worker (design item 4(c)/5): same
    // shape `vb ls` prints, so host and UI agree on what a VM reports.
    for (const c of vm.conditions ?? []) {
      const cond = document.createElement("div");
      cond.className = "vm-line vm-condition";
      cond.textContent = `! ${c.name}/${c.code}: ${c.message}`;
      row.appendChild(cond);
    }
    row.addEventListener("click", () => {
      void api.select(vm.id).then((r) => {
        if (!r.ok && r.error) showError(r.error);
      });
    });
    list.appendChild(row);
  }
}

function render(s: RUiStatus): void {
  currentStatus = s;
  swapCtrlCmd = s.swapCtrlCmd ?? false;
  renderVmList(s);

  const sel = s.vms.find((v) => v.id === s.selected);
  const badge = $("sel");
  badge.textContent = sel ? `${sel.id} · ${sel.state}` : "no vm";
  badge.className = "badge " + (sel ? stateBadgeClass(sel.state) : "");
  // A newly selected VM starts a clean terminal (the old console is gone).
  if (s.selected !== lastSelected) {
    lastSelected = s.selected;
    term.reset();
    if (s.selected) term.write(`\x1b[90m[console: ${s.selected}]\x1b[0m\r\n`);
  }
  attached = s.attached;
  $<HTMLButtonElement>("start-btn").disabled = !sel || sel.running;
  $<HTMLButtonElement>("stop-btn").disabled = !sel || !sel.running;

  const overlay = $("overlay");
  if (s.attached) {
    overlay.classList.add("hidden");
  } else {
    overlay.classList.remove("hidden");
    $("overlay-text").textContent = s.error
      ? s.error
      : !sel
        ? "No VM selected"
        : sel.state === "running"
          ? "Connecting…"
          : sel.state === "starting"
            ? "Booting…"
            : `VM ${sel.state} — press Start`;
  }
}

api.onStatus(render);

$("start-btn").addEventListener("click", () => {
  const id = currentStatus.selected;
  if (!id) return;
  const btn = $<HTMLButtonElement>("start-btn");
  btn.disabled = true;
  btn.textContent = "Starting…";
  void api.start(id).then((r) => {
    btn.textContent = "Start";
    if (!r.ok) {
      showError(r.error ?? "start failed");
      void api.refresh().then(render);
    }
  });
});
$("stop-btn").addEventListener("click", () => {
  const id = currentStatus.selected;
  if (!id) return;
  const btn = $<HTMLButtonElement>("stop-btn");
  btn.disabled = true;
  btn.textContent = "Stopping…";
  void api.stop(id).then((r) => {
    btn.textContent = "Stop";
    if (!r.ok) {
      showError(r.error ?? "stop failed");
      void api.refresh().then(render);
    }
  });
});
$("refresh-btn").addEventListener("click", () => void api.refresh().then(render));

// Custom key routing. `swapCtrlCmd` (from host config) selects which modifier
// represents the physical Ctrl key for terminal control:
//   - false (default, standard macOS): physical Ctrl = ctrlKey.
//   - true (user swapped Ctrl/Cmd in system settings): physical Ctrl = metaKey.
// Terminal control chars and Ctrl+Shift+C/V copy/paste use that modifier; the
// other modifier + letter is suppressed so it doesn't leak control chars.
term.attachCustomKeyEventHandler((e: KeyboardEvent) => {
  if (e.type !== "keydown") return true;

  // Modifier that represents the physical Ctrl key for terminal control.
  const termCtrl = swapCtrlCmd ? e.metaKey : e.ctrlKey;
  // The other modifier (physical Cmd) — suppress its control chars.
  const otherMod = swapCtrlCmd ? e.ctrlKey : e.metaKey;

  // Copy: physical Ctrl + Shift + C.
  if (e.shiftKey && e.code === "KeyC" && termCtrl) {
    const text = term.getSelection();
    if (text) api.clipboardWrite(text);
    return false;
  }
  // Paste: physical Ctrl + Shift + V.
  if (e.shiftKey && e.code === "KeyV" && termCtrl) {
    void api.clipboardRead().then((text) => {
      if (text) term.paste(text);
    });
    return false;
  }
  // Terminal control chars: physical Ctrl + A–Z.
  if (termCtrl && !e.shiftKey && e.keyCode >= 65 && e.keyCode <= 90) {
    const ch = String.fromCharCode(e.keyCode - 64);
    if (attached) api.sendInput(ch);
    return false;
  }
  // Suppress physical Cmd + A–Z so xterm doesn't send control chars for it.
  if (otherMod && !termCtrl && !e.shiftKey && e.keyCode >= 65 && e.keyCode <= 90) {
    return false;
  }
  // Everything else (arrows, Enter, Tab, Escape, …) → let xterm handle it.
  return true;
});

api.getStatus().then((s) => s && render(s));
