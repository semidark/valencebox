// EgressProxy injection + upstream chaining tests:
// - injectConnection: CONNECT + auth over an injected socket
// - policy still enforced on injected streams
// - upstream chaining: CONNECT tunneled through a mock upstream proxy (with auth)
// - plain-HTTP forward through the upstream (absolute-form)
// - policy checked BEFORE chaining (disallowed host never reaches upstream)
import * as net from "net";
import * as os from "os";
import * as http from "http";
import { AddressInfo } from "net";
import { EgressProxy, parseTransparentTarget } from "../src/core/egress-proxy";
import { EgressRuntimeConfig } from "../src/config";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

function cfg(overrides: Partial<EgressRuntimeConfig> = {}): EgressRuntimeConfig {
  return {
    policy: "none",
    allowHosts: [],
    denyHosts: [],
    allowPorts: [],
    allowAll: false,
    enableMitm: false,
    secrets: [],
    port: 0,
    authToken: "tok123",
    maxConnections: 64,
    rateLimitPerMin: 0,
    ...overrides,
  };
}

/** Echo server on a random port (loopback by default). */
async function echoServer(bindHost = "127.0.0.1"): Promise<number> {
  const srv = net.createServer((s) => s.pipe(s));
  await new Promise<void>((res) => srv.listen(0, bindHost, res));
  const port = (srv.address() as AddressInfo).port;
  (srv as any)._port = port;
  (srv as any).closeLater = () => srv.close();
  return port;
}

/**
 * Minimal upstream CONNECT proxy: relays to the requested target, counts CONNECTs.
 * With `echo`, it does NOT dial the target — after accepting the CONNECT it
 * echoes tunnel payload back itself. Spike F-M4: chaining tests must stay on
 * loopback (managed-macOS application firewalls kill accepted non-loopback
 * connections to node after the handshake), and loopback targets are always
 * dialed directly by the proxy, so a dialing upstream would never be chained.
 */
async function mockUpstreamProxy(opts: { requireAuth?: string; echo?: boolean } = {}): Promise<{ port: number; connectCount: () => number; close: () => void }> {
  let connects = 0;
  const srv = net.createServer((sock) => {
    let buf = Buffer.alloc(0);
    sock.on("data", function onData(chunk: Buffer) {
      buf = Buffer.concat([buf, chunk]);
      const idx = buf.indexOf("\r\n\r\n");
      if (idx === -1) return;
      sock.removeListener("data", onData);
      const reqLine = buf.subarray(0, buf.indexOf("\r\n")).toString();
      const m = reqLine.match(/^CONNECT ([^\s]+) HTTP/);
      if (!m) {
        sock.write("HTTP/1.1 405 Method Not Allowed\r\n\r\n");
        sock.destroy();
        return;
      }
      const auth = /proxy-authorization:\s*(.+)/i.exec(buf.subarray(0, idx).toString())?.[1]?.trim();
      if (opts.requireAuth && auth !== opts.requireAuth) {
        sock.write("HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
        sock.destroy();
        return;
      }
      connects++;
      const [host, portStr] = m[1].split(":");
      if (opts.echo) {
        // Echo mode: no dial-out. Accept the tunnel and bounce payload back.
        sock.write("HTTP/1.1 200 Connection Established\r\n\r\n");
        const pending = buf.subarray(idx + 4);
        if (pending.length > 0) sock.write(pending);
        sock.on("data", (c: Buffer) => sock.write(c));
        sock.on("error", () => sock.destroy());
        return;
      }
      const upstreamSock = net.createConnection(Number(portStr), host, () => {
        sock.write("HTTP/1.1 200 Connection Established\r\n\r\n");
        const rest = buf.subarray(idx + 4);
        if (rest.length > 0) upstreamSock.write(rest);
        sock.pipe(upstreamSock);
        upstreamSock.pipe(sock);
      });
      upstreamSock.on("error", () => sock.destroy());
      sock.on("error", () => upstreamSock.destroy());
    });
  });
  await new Promise<void>((res) => srv.listen(0, "127.0.0.1", res));
  const port = (srv.address() as AddressInfo).port;
  return { port, connectCount: () => connects, close: () => srv.close() };
}

async function main() {
  // ---- 1. injectConnection: CONNECT with token auth over an injected socket ----
  {
    const proxy = new EgressProxy(cfg());
    await proxy.start();
    const target = await echoServer();

    // A socket pair: one end is fed to the proxy as an injected connection.
    const sockSrv = net.createServer((s) => proxy.injectConnection(s));
    await new Promise<void>((res) => sockSrv.listen(0, "127.0.0.1", res));
    const sp = (sockSrv.address() as AddressInfo).port;
    const s = net.createConnection(sp, "127.0.0.1");
    const auth = "Basic " + Buffer.from(`valencebox:tok123`).toString("base64");
    s.write(`CONNECT 127.0.0.1:${target} HTTP/1.1\r\nHost: 127.0.0.1:${target}\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    const resp = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => {
        buf += c.toString();
        if (buf.includes("200 Connection Established")) res(buf);
      });
    });
    assert(resp.includes("200 Connection Established"), `CONNECT over injected socket (got '${resp.slice(0, 60)}')`);
    s.write("ping-inject");
    const echoed = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("ping-inject")) res(buf); });
    });
    assert(echoed.includes("ping-inject"), "tunnel relays over injected socket");
    s.destroy();
    await proxy.stop();
    sockSrv.close();
    console.log("✓ injectConnection: CONNECT + auth over injected stream");
  }

  // ---- 2. Policy enforced on injected streams (denylist) ----
  {
    const proxy = new EgressProxy(cfg({ policy: "denylist", denyHosts: ["evil.example"] }));
    await proxy.start();
    const sockSrv = net.createServer((s) => proxy.injectConnection(s));
    await new Promise<void>((res) => sockSrv.listen(0, "127.0.0.1", res));
    const sp = (sockSrv.address() as AddressInfo).port;
    const s = net.createConnection(sp, "127.0.0.1");
    const auth = "Basic " + Buffer.from("valencebox:tok123").toString("base64");
    s.write(`CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    const resp = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("\r\n\r\n") || buf.length > 200) res(buf); });
    });
    assert(resp.includes("403 Forbidden"), `denied host blocked over injected stream (got '${resp.slice(0, 60)}')`);
    s.destroy();
    sockSrv.close();
    await proxy.stop();
    console.log("✓ policy enforced on injected streams");
  }

  // ---- 3. Upstream chaining: CONNECT tunneled through upstream with auth ----
  // Spike F-M4: the echo target used to bind the host's LAN IP so the proxy
  // would chain it (loopback targets are always dialed directly, never
  // chained); managed-macOS application firewalls kill accepted non-loopback
  // connections to node after the handshake. The mock upstream now echoes
  // inside the tunnel, so the whole test stays on loopback.
  {
    const upstream = await mockUpstreamProxy({ requireAuth: "Basic " + Buffer.from("corp:p@ss").toString("base64"), echo: true });
    const proxy = new EgressProxy(cfg({
      upstreamProxy: `http://corp:p%40ss@127.0.0.1:${upstream.port}`,
    }));
    await proxy.start();

    const auth = "Basic " + Buffer.from("valencebox:tok123").toString("base64");
    const s = net.createConnection(proxy.port, "127.0.0.1");
    s.write(`CONNECT chained.example:4444 HTTP/1.1\r\nHost: chained.example:4444\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("200 Connection Established")) res(buf); });
    });
    s.write("chained-hello");
    const echoed = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("chained-hello")) res(buf); });
    });
    assert(echoed.includes("chained-hello"), "CONNECT tunnel through upstream relays");
    assert(upstream.connectCount() === 1, `upstream saw exactly one CONNECT (got ${upstream.connectCount()})`);
    s.destroy();
    await proxy.stop();
    upstream.close();
    console.log("✓ upstream chaining: CONNECT through upstream proxy with auth (loopback-only, echo mode)");
  }

  // ---- 4. Policy checked BEFORE chaining ----
  {
    const upstream = await mockUpstreamProxy({});
    const proxy = new EgressProxy(cfg({
      policy: "allowlist",
      allowHosts: ["good.example"],
      upstreamProxy: `http://127.0.0.1:${upstream.port}`,
    }));
    await proxy.start();
    const auth = "Basic " + Buffer.from("valencebox:tok123").toString("base64");
    const s = net.createConnection(proxy.port, "127.0.0.1");
    s.write(`CONNECT bad.example:443 HTTP/1.1\r\nHost: bad.example:443\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    const resp = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("\r\n\r\n")) res(buf); });
    });
    assert(resp.includes("403"), `disallowed host refused before chaining (got '${resp.slice(0, 40)}')`);
    await sleep(100);
    assert(upstream.connectCount() === 0, "upstream never contacted for denied host");
    s.destroy();
    await proxy.stop();
    upstream.close();
    console.log("✓ policy-before-chain: denied host never reaches upstream");
  }

  // ---- 5. Plain-HTTP forward through upstream (absolute-form) ----
  {
    let sawAbsolute = false;
    const upstreamSrv = http.createServer((req, res) => {
      // As an HTTP proxy, the upstream receives absolute-form URLs.
      sawAbsolute = req.url!.startsWith("http://");
      res.writeHead(200, { "Content-Type": "text/plain" });
      res.end("upstream-body");
    });
    await new Promise<void>((res) => upstreamSrv.listen(0, "127.0.0.1", res));
    const upstreamPort = (upstreamSrv.address() as AddressInfo).port;

    const proxy = new EgressProxy(cfg({ upstreamProxy: `http://127.0.0.1:${upstreamPort}` }));
    await proxy.start();

    const auth = "Basic " + Buffer.from("valencebox:tok123").toString("base64");
    const s = net.createConnection(proxy.port, "127.0.0.1");
    s.write(`GET http://example.com/test HTTP/1.1\r\nHost: example.com\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    const resp = await new Promise<string>((res) => {
      let buf = "";
      s.on("data", (c: Buffer) => { buf += c.toString(); if (buf.includes("upstream-body")) res(buf); });
      setTimeout(() => res(buf), 3000);
    });
    assert(resp.includes("upstream-body"), `plain HTTP forwarded through upstream (got '${resp.slice(0, 60)}')`);
    assert(sawAbsolute, "upstream received absolute-form URL");
    s.destroy();
    await proxy.stop();
    upstreamSrv.close();
    console.log("✓ plain-HTTP forward through upstream (absolute-form)");
  }

  // ---- 6. upstreamNoProxy: routing — matching targets dial direct, others chain ----
  {
    // Spy on the two dial paths; no real sockets needed for routing decisions.
    const proxy = new EgressProxy(cfg({
      upstreamProxy: "http://127.0.0.1:1",
      upstreamNoProxy: ".direct.test",
    }));
    const calls: string[] = [];
    (proxy as any).connectDirect = async () => { calls.push("direct"); return new net.Socket(); };
    (proxy as any).connectViaUpstreamProxy = async () => { calls.push("upstream"); return new net.Socket(); };

    await (proxy as any).connectUpstream("svc.direct.test", 443);   // matches suffix → direct
    await (proxy as any).connectUpstream("direct.test", 443);       // bare domain → direct
    await (proxy as any).connectUpstream("chained.example", 443);   // not matched → upstream
    await (proxy as any).connectUpstream("127.0.0.1", 8081);        // loopback default → direct
    await (proxy as any).connectUpstream("notdirect.test", 443);    // dot-anchored → upstream
    assert(
      JSON.stringify(calls) === JSON.stringify(["direct", "direct", "upstream", "direct", "upstream"]),
      `routing decisions (got ${JSON.stringify(calls)})`,
    );
    console.log("✓ upstreamNoProxy: suffix-matched and loopback targets dial direct, others chain");
  }

  // ---- 7. parseTransparentTarget ----
  {
    assert(
      JSON.stringify(parseTransparentTarget("tproxy:PyPI.org.:443")) === JSON.stringify({ host: "pypi.org", port: 443 }),
      "hostname + port normalized",
    );
    assert(
      JSON.stringify(parseTransparentTarget("tproxy:198.18.0.2:80")) === JSON.stringify({ host: "198.18.0.2", port: 80 }),
      "IPv4 + port",
    );
    assert(parseTransparentTarget("proxy") === null, "non-tproxy rejected");
    assert(parseTransparentTarget("tproxy:example.com:0") === null, "port 0 rejected");
    assert(parseTransparentTarget("tproxy:example.com:99999") === null, "port >65535 rejected");
    assert(parseTransparentTarget("tproxy::80") === null, "empty host rejected");
    console.log("✓ parseTransparentTarget: valid targets normalized, malformed rejected");
  }

  // ---- 8. injectTransparentConnection: origin-form plain HTTP + upstreamProxy chaining + policy ----
  {
    let seenUrl = "";
    const upstreamSrv = http.createServer((req, res) => {
      seenUrl = req.url || "";
      res.writeHead(200, { "Content-Type": "text/plain" });
      res.end("tproxy-http-ok");
    });
    await new Promise<void>((res) => upstreamSrv.listen(0, "127.0.0.1", res));
    const upstreamPort = (upstreamSrv.address() as AddressInfo).port;

    const proxy = new EgressProxy(cfg({
      policy: "allowlist",
      allowHosts: ["allowed.example"],
      allowPorts: [80, 443],
      upstreamProxy: `http://127.0.0.1:${upstreamPort}`,
    }));
    await proxy.start();

    // Allowed host over transparent connection (origin-form GET /v1/ping, no Proxy-Authorization)
    const allowSrv = net.createServer((s) => proxy.injectTransparentConnection(s, "allowed.example", 80));
    await new Promise<void>((res) => allowSrv.listen(0, "127.0.0.1", res));
    const allowPort = (allowSrv.address() as AddressInfo).port;
    const s1 = net.createConnection(allowPort, "127.0.0.1");
    s1.write("GET /v1/ping?a=1 HTTP/1.1\r\nHost: allowed.example\r\nConnection: close\r\n\r\n");
    const r1 = await new Promise<string>((res) => {
      let buf = "";
      s1.on("data", (c: Buffer) => { buf += c.toString(); });
      s1.on("close", () => res(buf));
    });
    assert(r1.includes("tproxy-http-ok"), `transparent HTTP response received (got '${r1.slice(0, 80)}')`);
    assert(seenUrl === "http://allowed.example:80/v1/ping?a=1", `origin-form rewritten to absolute URL for upstream proxy (got '${seenUrl}')`);

    // Denied host over transparent connection: a plaintext-HTTP client gets a
    // real 403 (curl/wget print it) instead of a bare reset; upstream is
    // never contacted either way.
    seenUrl = "";
    const denySrv = net.createServer((s) => proxy.injectTransparentConnection(s, "denied.example", 80));
    await new Promise<void>((res) => denySrv.listen(0, "127.0.0.1", res));
    const denyPort = (denySrv.address() as AddressInfo).port;
    const s2 = net.createConnection(denyPort, "127.0.0.1");
    s2.on("error", () => {});
    s2.write("GET / HTTP/1.1\r\nHost: denied.example\r\n\r\n");
    const r2 = await new Promise<string>((res) => {
      let buf = "";
      s2.on("data", (c: Buffer) => { buf += c.toString(); });
      s2.on("close", () => res(buf));
    });
    assert(
      r2.startsWith("HTTP/1.1 403 Forbidden") && r2.includes("Egress denied"),
      `denied transparent HTTP connection gets a 403 response (got '${r2.slice(0, 60)}')`,
    );
    assert(seenUrl === "", "upstream never contacted for denied transparent host");

    allowSrv.close();
    denySrv.close();
    await proxy.stop();
    upstreamSrv.close();
    console.log("✓ injectTransparentConnection: plain HTTP origin-form forwarded & policy enforced");
  }

  // ---- 9. injectTransparentConnection: raw TCP / TLS tunnel + port policy ----
  {
    const targetPort = await echoServer();
    const proxy = new EgressProxy(cfg({
      policy: "allowlist",
      allowHosts: ["127.0.0.1"],
      allowPorts: [targetPort],
    }));
    await proxy.start();

    const tSrv = net.createServer((s) => proxy.injectTransparentConnection(s, "127.0.0.1", targetPort));
    await new Promise<void>((res) => tSrv.listen(0, "127.0.0.1", res));
    const tp = (tSrv.address() as AddressInfo).port;
    const s = net.createConnection(tp, "127.0.0.1");
    // Send non-HTTP bytes (e.g. TLS ClientHello starts with 0x16 0x03 0x01)
    const payload = Buffer.from([0x16, 0x03, 0x01, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef]);
    s.write(payload);
    const echoed = await new Promise<Buffer>((res) => {
      const chunks: Buffer[] = [];
      let len = 0;
      s.on("data", (c: Buffer) => {
        chunks.push(c);
        len += c.length;
        if (len >= payload.length) res(Buffer.concat(chunks));
      });
    });
    assert(echoed.equals(payload), "transparent non-HTTP tunnel relays bytes intact");
    s.destroy();
    tSrv.close();
    await proxy.stop();
    console.log("✓ injectTransparentConnection: transparent TLS/TCP tunnel relays bytes intact");
  }

  console.log("ALL EGRESS INJECTION/CHAINING TESTS PASSED");
  process.exit(0);
}

main().catch((e) => {
  console.error("FAIL:", e);
  process.exit(1);
});
