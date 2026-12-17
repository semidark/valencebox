// Headless Electron smoke test for the renderer: loads the real index.html
// with a stub sandbox API (via preload), replays the UiStatus pushes the main
// process sends (multi-VM client contract, design item 36), and reads back
// the rendered DOM + xterm state.
const { app, BrowserWindow } = require("electron");
const path = require("path");

app.disableHardwareAcceleration();

app.whenReady().then(async () => {
  const win = new BrowserWindow({
    show: false,
    webPreferences: {
      offscreen: true,
      contextIsolation: false,
      nodeIntegration: true,
      preload: path.join(__dirname, "fake-preload.js"),
    },
  });
  await win.loadFile(path.join(__dirname, "..", "dist", "renderer", "index.html"));

  const result = await win.webContents.executeJavaScript(`
    (async () => {
      const cbs = globalThis.__cbs;
      // empty registry first: the create hint must show
      cbs.status({ vms: [], attached: false });
      const emptyHint = document.getElementById("vm-list").textContent.includes("vb create");
      // populated: one running VM (selected, attached) + one stopped VM
      const status = {
        vms: [
          { id: "web", state: "running", running: true, egress: "allowlist(2)", resources: "1024MiB/2cpu", workspace: "/home/u/ws-web" },
          { id: "dev", state: "stopped(user-stop)", running: false, egress: "OPEN (policy none)", resources: "4096MiB/2cpu", workspace: "/home/u/ws-dev" },
        ],
        selected: "web", attached: true,
      };
      cbs.status(status);
      const overlayHiddenWhenAttached = document.getElementById("overlay").classList.contains("hidden");
      // serial output → terminal via the real api.onSerial wiring, then
      // flush xterm's async write queue before reading the buffer back
      cbs.serial("root@web:~# echo hi\\r\\nhi\\r\\n");
      await new Promise(r => window.__term.write("", r));
      // simulate a keystroke: xterm paste() fires onData → api.sendInput
      window.__term.paste("whoami\\n");
      await new Promise(r => setTimeout(r, 50));
      // click the stopped VM row → select IPC must fire
      const rows = document.querySelectorAll(".vm-row");
      rows[1].click();
      await new Promise(r => setTimeout(r, 50));
      // read the terminal buffer back
      const buf = window.__term.buffer.active;
      let termText = "";
      for (let i = 0; i < buf.length; i++) {
        const line = buf.getLine(i);
        if (line) termText += line.translateToString(true) + "\\n";
      }
      // detached while the selected VM claims running → console bridge down
      cbs.status({ ...status, attached: false });
      await new Promise(r => setTimeout(r, 20));
      return {
        emptyHint,
        rowCount: rows.length,
        webState: rows[0].textContent.includes("running"),
        webEgress: rows[0].textContent.includes("allowlist(2)"),
        devState: rows[1].textContent.includes("stopped(user-stop)"),
        selBadge: document.getElementById("sel").textContent,
        startDisabled: document.getElementById("start-btn").disabled,
        stopDisabled: document.getElementById("stop-btn").disabled,
        xtermMounted: !!document.querySelector("#term .xterm"),
        termHasSerial: termText.includes("hi"),
        lastInput: globalThis.__lastInput,
        selectCalls: globalThis.__calls.filter(c => c[0] === "select").map(c => c[1]).join(","),
        overlayHiddenWhenAttached,
        overlayShownWhenDetached: !document.getElementById("overlay").classList.contains("hidden"),
        overlayText: document.getElementById("overlay-text").textContent,
      };
    })()
  `);

  const checks = [
    ["empty-list create hint", result.emptyHint === true],
    ["two vm rows rendered", result.rowCount === 2],
    ["web row shows running", result.webState === true],
    ["web row shows allowlist(2)", result.webEgress === true],
    ["dev row shows stopped(user-stop)", result.devState === true],
    ["header badge 'web · running'", result.selBadge === "web · running"],
    ["start disabled while running", result.startDisabled === true],
    ["stop enabled while running", result.stopDisabled === false],
    ["xterm mounted", result.xtermMounted === true],
    ["serial reached terminal", result.termHasSerial === true],
    ["keystroke → sendInput IPC", result.lastInput === "whoami\r"],
    ["row click → select IPC", result.selectCalls === "dev"],
    ["overlay hidden when attached", result.overlayHiddenWhenAttached === true],
    ["overlay shown when detached", result.overlayShownWhenDetached === true],
    ["overlay says Connecting…", result.overlayText === "Connecting…"],
  ];
  let ok = true;
  for (const [name, pass] of checks) {
    console.log(`${pass ? "PASS" : "FAIL"} ${name}`);
    if (!pass) ok = false;
  }
  console.log(ok ? "UI_SMOKE_PASSED" : "UI_SMOKE_FAILED");
  app.exit(ok ? 0 : 1);
});
