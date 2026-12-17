import { contextBridge, ipcRenderer } from "electron";
import { IPC, OpResult, UiStatus } from "../shared/ipc";

contextBridge.exposeInMainWorld("sandbox", {
  getStatus: (): Promise<UiStatus> => ipcRenderer.invoke(IPC.getStatus),
  refresh: (): Promise<UiStatus> => ipcRenderer.invoke(IPC.refresh),
  select: (id: string): Promise<OpResult> => ipcRenderer.invoke(IPC.select, id),
  start: (id: string): Promise<OpResult> => ipcRenderer.invoke(IPC.start, id),
  stop: (id: string): Promise<OpResult> => ipcRenderer.invoke(IPC.stop, id),
  onStatus: (cb: (s: UiStatus) => void) =>
    ipcRenderer.on(IPC.onStatus, (_e, s) => cb(s)),
  onSerial: (cb: (chunk: string) => void) =>
    ipcRenderer.on(IPC.onSerial, (_e, c) => cb(c)),
  sendInput: (data: string): void => ipcRenderer.send(IPC.serialInput, data),
  // Clipboard (terminal copy/paste via Ctrl+Shift+C/V; routed through main
  // so it works regardless of renderer secure-context / permission state)
  clipboardRead: (): Promise<string> => ipcRenderer.invoke(IPC.clipboardRead),
  clipboardWrite: (text: string): void => ipcRenderer.send(IPC.clipboardWrite, text),
});
