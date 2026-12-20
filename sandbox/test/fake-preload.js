// Stub window.sandbox before the renderer script runs, and capture the
// callbacks it registers so the smoke test can replay main-process events.
const { contextBridge } = require("electron");
const cbs = {};
globalThis.__cbs = cbs;
globalThis.__calls = [];
const api = {
  getStatus: async () => globalThis.__status ?? { vms: [], attached: false },
  refresh: async () => globalThis.__status ?? { vms: [], attached: false },
  select: async (id) => { globalThis.__calls.push(["select", id]); return { ok: true }; },
  start: async (id) => { globalThis.__calls.push(["start", id]); return { ok: true }; },
  stop: async (id) => { globalThis.__calls.push(["stop", id]); return { ok: true }; },
  onStatus: (cb) => { cbs.status = cb; },
  onSerial: (cb) => { cbs.serial = cb; },
  sendInput: (d) => { globalThis.__lastInput = (globalThis.__lastInput || "") + d; },
  clipboardRead: async () => "",
  clipboardWrite: () => {},
};
// contextIsolation is off in the smoke harness, so a plain assignment works
window.sandbox = api;
try { contextBridge.exposeInMainWorld("sandbox", api); } catch { /* isolation off */ }
