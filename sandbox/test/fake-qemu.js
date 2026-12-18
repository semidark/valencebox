#!/usr/bin/env node
// Fake QEMU for the worker integration suite (design item 33). Placed at
// <fake-resource-root>/qemu/<platform>/qemu-system-x86_64 and spawned by the
// real QemuProcess code path: it binds the unix transports named in argv
// (-qmp/-serial/-chardev), speaks just enough QMP and mux framing for
// VmInstance to reach `running`, and honors system_powerdown and the mux
// `shutdown` channel open (exit 0) unless FAKE_QEMU_STALL=1 (grace-timeout
// fixture: answers both but never exits, so the worker's stop grace must
// kill it).
//
// Env:
//   FAKE_QEMU_STALL=1       ignore system_powerdown (grace-timeout test)
//   FAKE_QEMU_SPAWN_LOG=f   append "<pid>" per spawn ("2 starts → 1 QEMU")
'use strict';
const net = require('net');
const fs = require('fs');

const argv = process.argv.slice(2);

// Probes (logBinaryIdentity runs `--version` via spawnSync before the real
// spawn): answer and exit so the fixture is never mistaken for a boot.
if (argv.includes("--version")) {
  console.log("QEMU emulator version 11.1.4 (fake-qemu)");
  process.exit(0);
}

function argAfter(flag) {
  const i = argv.indexOf(flag);
  return i >= 0 ? argv[i + 1] : undefined;
}
function unixPathOf(spec) {
  return spec && spec.startsWith('unix:') ? spec.slice(5).split(',')[0] : undefined;
}
function chardevPath(id) {
  for (let i = 0; i < argv.length - 1; i++) {
    if (argv[i] === '-chardev' && argv[i + 1].startsWith(`socket,id=${id},`)) {
      const m = /(?:^|,)path=([^,]+)/.exec(argv[i + 1]);
      if (m) return m[1];
    }
  }
  return undefined;
}

const qmpPath = unixPathOf(argAfter('-qmp'));
const serialPath = unixPathOf(argAfter('-serial'));
const ptyPath = chardevPath('pty');
const muxPath = chardevPath('mux');
const STALL = process.env.FAKE_QEMU_STALL === '1';

if (process.env.FAKE_QEMU_SPAWN_LOG) {
  fs.appendFileSync(process.env.FAKE_QEMU_SPAWN_LOG, `${process.pid}\n`);
}

function bindUnix(p, onConn) {
  if (!p) return;
  try { fs.unlinkSync(p); } catch { /* fresh */ }
  const srv = net.createServer(onConn);
  srv.on('error', (err) => { console.error(`fake-qemu: bind ${p}: ${err.message}`); });
  srv.listen(p);
}

// ---- QMP: greeting, capabilities, query-status, powerdown/quit ----
bindUnix(qmpPath, (sock) => {
  sock.write(JSON.stringify({
    QMP: { version: { qemu: { major: 11, minor: 1, micro: 0 }, package: 'fake-qemu' }, capabilities: [] },
  }) + '\n');
  let buf = '';
  sock.on('data', (d) => {
    buf += d.toString('utf8');
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i).trim();
      buf = buf.slice(i + 1);
      if (!line) continue;
      let req;
      try { req = JSON.parse(line); } catch { continue; }
      const reply = (obj) => { try { sock.write(JSON.stringify(Object.assign({ id: req.id }, obj)) + '\n'); } catch { /* gone */ } };
      switch (req.execute) {
        case 'qmp_capabilities': reply({ return: {} }); break;
        case 'query-status': reply({ return: { status: 'running', running: true, singlestep: false } }); break;
        case 'system_powerdown':
          reply({ return: {} });
          if (!STALL) setTimeout(() => process.exit(0), 50);
          break;
        case 'quit': reply({ return: {} }); setTimeout(() => process.exit(0), 10); break;
        default: reply({ error: { class: 'GenericError', desc: `fake-qemu: unsupported command '${req.execute}'` } });
      }
    }
  });
  sock.on('error', () => {});
});

// ---- Serial: a login prompt satisfies the boot detector ----
bindUnix(serialPath, (sock) => {
  sock.write('\r\nUbuntu 24.04.1 LTS\r\n\r\nsandbox login: ');
  sock.on('error', () => {});
});

// ---- PTY: accepted, silent ----
bindUnix(ptyPath, (sock) => sock.on('error', () => {}));

// ---- Mux: guest-role HELLO, then PING→PONG (frame: u32 len, u8 type, u32 id)
// and OPEN handling: the real guest answers OPEN_OK and powers off on the
// `shutdown` target (the tunnel dies with the guest); STALL mode accepts the
// open but never exits, preserving the grace-timeout fixture. ----
const MT_OPEN = 2;
const MT_OPEN_OK = 3;
const MT_PING = 9;
const MT_PONG = 10;
function frame(type, id, payload) {
  const h = Buffer.alloc(9);
  h.writeUInt32BE(payload ? payload.length : 0, 0);
  h.writeUInt8(type, 4);
  h.writeUInt32BE(id, 5);
  return payload && payload.length ? Buffer.concat([h, payload]) : h;
}
bindUnix(muxPath, (sock) => {
  sock.write(frame(1, 0, Buffer.from('1'))); // MT_HELLO "1"
  let buf = Buffer.alloc(0);
  sock.on('data', (d) => {
    buf = Buffer.concat([buf, d]);
    while (buf.length >= 9) {
      const len = buf.readUInt32BE(0);
      const type = buf.readUInt8(4);
      const id = buf.readUInt32BE(5);
      if (buf.length < 9 + len) break;
      const payload = Buffer.from(buf.subarray(9, 9 + len));
      buf = buf.subarray(9 + len);
      if (type === MT_PING) sock.write(frame(MT_PONG, id));
      if (type === MT_OPEN) {
        sock.write(frame(MT_OPEN_OK, id));
        if (payload.toString('utf8') === 'shutdown' && !STALL) {
          setTimeout(() => process.exit(0), 50);
        }
      }
    }
  });
  sock.on('error', () => {});
});
