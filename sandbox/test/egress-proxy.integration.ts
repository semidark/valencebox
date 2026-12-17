import * as http from "http";
import * as https from "https";
import * as net from "net";
import * as tls from "tls";
import * as fs from "fs";
import * as path from "path";
import * as os from "os";
import * as crypto from "crypto";
import { EgressProxy, ensureMitmCa, ensureLeafCertificate, MitmCa } from "../src/core/egress-proxy";
import { EgressRuntimeConfig, EgressConfig } from "../src/config";

// Scratch root (design item 6 / F1): honor the SCRATCH env like the boot
// suites so per-test dirs land in a disposable location instead of the
// package CWD (bare relative mkdtemp used to drop them in the repo). Per-test
// dirs are removed individually; the SCRATCH root itself is only removed when
// this suite created it (an env-provided SCRATCH may be shared).
const SCRATCH_OWNED = !process.env.SCRATCH;
const SCRATCH = SCRATCH_OWNED
  ? fs.mkdtempSync(path.join(os.tmpdir(), "egress-int-"))
  : process.env.SCRATCH!;
fs.mkdirSync(SCRATCH, { recursive: true });
const mkScratch = (prefix: string): string => fs.mkdtempSync(path.join(SCRATCH, prefix));

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function assertEq(actual: any, expected: any, msg: string): void {
  if (actual !== expected) {
    throw new Error(`ASSERTION FAILED: ${msg} — expected '${expected}', got '${actual}'`);
  }
}

/**
 * Wait until a condition becomes true, polling every 50ms.
 */
async function waitFor(cond: () => boolean, timeoutMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (cond()) return;
    await new Promise((r) => setTimeout(r, 50));
  }
  if (!cond()) throw new Error("waitFor timeout");
}

// ---- Helpers ----

async function createMitmCa(tempDir: string): Promise<MitmCa> {
  const caDir = path.join(tempDir, "ca");
  return ensureMitmCa(caDir);
}

/**
 * Generate a self-signed cert for localhost inside a caller-managed tmpDir.
 * The caller is responsible for removing tmpDir when done.
 */
function generateTestKeyPair(tmpDir: string): { key: string; cert: string } {
  const { spawnSync } = require("child_process") as typeof import("child_process");
  const keyFile = path.join(tmpDir, "key.pem");
  const certFile = path.join(tmpDir, "cert.pem");

  const { privateKey } = crypto.generateKeyPairSync("rsa", {
    modulusLength: 2048,
    publicKeyEncoding: { type: "spki", format: "pem" },
    privateKeyEncoding: { type: "pkcs8", format: "pem" },
  });
  fs.writeFileSync(keyFile, privateKey);

  const result = spawnSync("openssl", [
    "req", "-x509", "-new", "-nodes",
    "-key", keyFile,
    "-sha256",
    "-days", "1",
    "-subj", "/CN=localhost/O=Test",
    "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
  ], { encoding: "utf-8", timeout: 5000 });

  if (result.status !== 0) throw new Error(`openssl failed: ${result.stderr}`);
  fs.writeFileSync(certFile, result.stdout);

  return { key: keyFile, cert: certFile };
}

// ---- MITM CA + leaf cert generation ----

async function testMitmCertGeneration() {
  const tmpDir = mkScratch("mitm-test-");
  try {
    const ca = await createMitmCa(tmpDir);
    assert(fs.existsSync(ca.cert), "CA cert file exists");
    assert(fs.existsSync(ca.key), "CA key file exists");

    // CA must be a real CA (basicConstraints CA:TRUE).
    const caX = new crypto.X509Certificate(fs.readFileSync(ca.cert));
    assert(caX.subject.includes("ValenceBox MITM CA"), "CA subject correct");

    // Generate a leaf cert for a test host.
    const certCacheDir = path.join(tmpDir, "certs");
    const leaf = await ensureLeafCertificate("test.example.com", ca, certCacheDir);
    assert(fs.existsSync(leaf.cert), "leaf cert file exists");
    assert(fs.existsSync(leaf.key), "leaf key file exists");

    // Leaf must carry the DNS SAN and be signed by the CA.
    const leafX = new crypto.X509Certificate(fs.readFileSync(leaf.cert));
    assert(leafX.subjectAltName === "DNS:test.example.com", `leaf SAN correct (got ${leafX.subjectAltName})`);
    assert(leafX.issuer === caX.subject, "leaf issued by CA");
    assert(leafX.verify(caX.publicKey), "leaf signature verifies against CA public key");

    // Cached reuse: calling again should return the same files.
    const leaf2 = await ensureLeafCertificate("test.example.com", ca, certCacheDir);
    assertEq(leaf.cert, leaf2.cert, "leaf cert cache hit");
    assertEq(leaf.key, leaf2.key, "leaf key cache hit");

    // IP host gets an IP SAN, not a DNS SAN.
    const ipLeaf = await ensureLeafCertificate("127.0.0.1", ca, certCacheDir);
    const ipLeafX = new crypto.X509Certificate(fs.readFileSync(ipLeaf.cert));
    assert(ipLeafX.subjectAltName === "IP Address:127.0.0.1", `IP SAN correct (got ${ipLeafX.subjectAltName})`);

    console.log("✓ MITM CA and leaf cert generation (pure-Node)");
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- Auth token verification ----

/**
 * Send an HTTP request to the proxy (HTTP forward mode) and return the status.
 */
function proxyRequest(port: number, host: string, authHeader?: string): Promise<number> {
  return new Promise((resolve, reject) => {
    const headers: Record<string, string> = { "Host": host, "Connection": "close" };
    if (authHeader) headers["Proxy-Authorization"] = authHeader;
    const req = http.request({
      hostname: "127.0.0.1",
      port,
      path: "/",
      method: "GET",
      headers,
    }, (res) => {
      // Drain the response to avoid hanging.
      res.resume();
      resolve(res.statusCode || 0);
    });
    req.on("error", reject);
    req.end();
    setTimeout(() => { req.destroy(); reject(new Error("timeout")); }, 3000);
  });
}

async function testAuthTokenValidation() {
  const config: EgressRuntimeConfig = {
    policy: "none", allowHosts: [], denyHosts: [],
    allowPorts: [80, 443], allowAll: true, enableMitm: false,
    secrets: [], port: 0, authToken: "test-token",
    maxConnections: 256, rateLimitPerMin: 0,
  };
  const proxy = new EgressProxy(config);

  try {
    await proxy.start();
    const port = proxy.port;
    const goodAuth = "Basic " + Buffer.from("psbx:test-token").toString("base64");
    const badAuth = "Basic " + Buffer.from("user:wrong-token").toString("base64");

    // Valid auth → the request passes auth and the proxy processes it
    // (either 502 for a failed forward or 200 for a successful one — either
    // means auth didn't block it).
    const authOk = await proxyRequest(port, "example.com", goodAuth);
    assert(authOk !== 407, `authenticated request was not blocked by auth (got ${authOk})`);

    // Missing auth → 407.
    const missing = await proxyRequest(port, "example.com");
    assertEq(missing, 407, "missing auth returns 407");

    // Invalid token → 407.
    const invalid = await proxyRequest(port, "example.com", badAuth);
    assertEq(invalid, 407, "invalid token returns 407");

    console.log("✓ auth token validation");
  } finally {
    await proxy.stop();
  }
}

// ---- Policy enforcement on CONNECT ----

async function testConnectPolicyEnforcement() {
  const config: EgressRuntimeConfig = {
    policy: "allowlist", allowHosts: ["allowed.example.com"], denyHosts: [],
    allowPorts: [80, 443], allowAll: false, enableMitm: false,
    secrets: [], port: 0, authToken: "test",
    maxConnections: 256, rateLimitPerMin: 0,
  };
  const proxy = new EgressProxy(config);

  try {
    await proxy.start();
    const port = proxy.port;

    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    // Blocked host → 403.
    {
      const sock = net.connect(port, "127.0.0.1");
      sock.write(`CONNECT blocked.example.com:443 HTTP/1.1\r\nHost: blocked.example.com:443\r\nProxy-Authorization: ${auth}\r\n\r\n`);

      const data = await new Promise<Buffer>((resolve) => {
        sock.once("data", resolve);
        setTimeout(() => sock.destroy(), 2000);
      });

      const response = data.toString("utf-8");
      assert(response.includes("403"), `blocked host returns 403: ${response.slice(0, 50)}`);
      sock.destroy();
    }

    // Allowed host → policy passes (upstream will fail with 502, but not 403).
    {
      const sock = net.connect(port, "127.0.0.1");
      sock.write(`CONNECT allowed.example.com:443 HTTP/1.1\r\nHost: allowed.example.com:443\r\nProxy-Authorization: ${auth}\r\n\r\n`);

      const data = await new Promise<Buffer>((resolve) => {
        sock.once("data", resolve);
        setTimeout(() => sock.destroy(), 2000);
      });

      const response = data.toString("utf-8");
      assert(!response.includes("403"), `allowed host is not blocked by policy: ${response.slice(0, 50)}`);
      sock.destroy();
    }

    console.log("✓ CONNECT policy enforcement");
  } finally {
    await proxy.stop();
  }
}

// ---- MITM secret injection end-to-end ----

async function testMitmSecretInjection() {
  const tmpDir = mkScratch("mitm-test-");
  let upstreamServer: https.Server | undefined;
  let proxy: EgressProxy | undefined;

  try {
    // Create a self-signed cert for the upstream server inside tmpDir.
    const upstreamDir = path.join(tmpDir, "upstream");
    fs.mkdirSync(upstreamDir, { recursive: true });
    const upstreamKeyPair = generateTestKeyPair(upstreamDir);

    let capturedHeaders: http.IncomingHttpHeaders | undefined;
    let capturedBody = "";

    // Start a fake upstream HTTPS server that echoes back the Authorization header.
    upstreamServer = https.createServer(
      { key: fs.readFileSync(upstreamKeyPair.key), cert: fs.readFileSync(upstreamKeyPair.cert) },
      (req, res) => {
        capturedHeaders = req.headers;
        let body = "";
        req.on("data", (chunk) => { body += chunk; });
        req.on("end", () => {
          capturedBody = body;
          res.writeHead(200, { "Content-Type": "text/plain" });
          // Keep the response alive beyond the proxy's 5s TLS handshake timeout.
          // A server-side TLSSocket must clear that timer on its "secure" event.
          setTimeout(() => res.end(`ok: ${body}`), 5250);
        });
      },
    );

    await new Promise<void>((resolve) => upstreamServer!.listen(0, "127.0.0.1", resolve));
    const upstreamPort = (upstreamServer!.address() as any).port;

    const proxyConfig: EgressRuntimeConfig = {
      policy: "allowlist",
      allowHosts: ["127.0.0.1"],
      denyHosts: [],
      allowPorts: [upstreamPort, 443],
      allowAll: false,
      enableMitm: true,
      secrets: [
        { env: "TEST_TOKEN", value: "real-token-value", placeholder: "psbx-sec-test-abc", hosts: ["127.0.0.1"] },
      ],
      port: 0,
      authToken: "test",
      maxConnections: 256,
      rateLimitPerMin: 0,
    };

    const caDir = path.join(tmpDir, "ca");
    proxy = new EgressProxy(proxyConfig, caDir);
    await proxy.start();
    const proxyPort = proxy.port;

    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    // Connect to the proxy and issue a CONNECT for our upstream.
    const sock = net.connect(proxyPort, "127.0.0.1");
    sock.write(`CONNECT 127.0.0.1:${upstreamPort} HTTP/1.1\r\nHost: 127.0.0.1:${upstreamPort}\r\nProxy-Authorization: ${auth}\r\n\r\n`);

    // Read the CONNECT response.
    const connectResponse = await new Promise<Buffer>((resolve) => {
      const timer = setTimeout(() => sock.destroy(), 3000);
      sock.once("data", (data) => {
        clearTimeout(timer);
        resolve(data);
      });
    });

    assert(connectResponse.toString("utf-8").includes("200"), "CONNECT returns 200");

    // Wrap the socket with TLS (the proxy's MITM side).
    const clientTls = tls.connect({
      socket: sock,
      host: "127.0.0.1",
      rejectUnauthorized: false,
    });

    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("TLS timeout")), 3000);
      clientTls.once("secureConnect", () => {
        clearTimeout(timer);
        resolve();
      });
      clientTls.once("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });

    // Send an HTTPS request with a placeholder in a header and a streamed body.
    const requestBody = "payload-data-streamed";
    const request = [
      "POST /test HTTP/1.1",
      "Host: 127.0.0.1",
      "Authorization: Bearer psbx-sec-test-abc",
      `Content-Length: ${Buffer.byteLength(requestBody)}`,
      "Connection: close",
      "",
      requestBody,
    ].join("\r\n");

    clientTls.write(request);

    // Read the response.
    const response = await new Promise<Buffer>((resolve) => {
      const chunks: Buffer[] = [];
      clientTls.on("data", (chunk) => {
        chunks.push(chunk as Buffer);
      });
      clientTls.on("end", () => resolve(Buffer.concat(chunks)));
      clientTls.on("error", () => resolve(Buffer.concat(chunks)));
      setTimeout(() => resolve(Buffer.concat(chunks)), 7000);
    });

    clientTls.destroy();

    const responseStr = response.toString("utf-8");
    assert(responseStr.includes("200"), `MITM response includes 200 (got: ${responseStr.slice(0, 100).replace(/\n/g, "\\n")})`);
    assert(responseStr.includes("ok: "), "MITM response remains connected beyond the handshake timeout");

    // Wait briefly for the upstream to process.
    await new Promise((r) => setTimeout(r, 500));

    // Verify the upstream received the rewritten token (real value, not placeholder).
    assert(capturedHeaders !== undefined, "upstream received headers");
    assertEq(capturedBody, "payload-data-streamed", "body streamed through unmodified");
    if (capturedHeaders) {
      const authHeader = capturedHeaders["authorization"] as string | undefined;
      assert(authHeader !== undefined, "authorization header present in upstream");
      if (authHeader) {
        assert(authHeader === "Bearer real-token-value",
          `placeholder replaced in upstream: expected "Bearer real-token-value", got "${authHeader}"`);
      }
    }

    console.log("✓ MITM secret injection");
  } finally {
    await proxy?.stop();
    upstreamServer?.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- D8: max connection limit ----

async function testMaxConnectionLimit() {
  const config: EgressRuntimeConfig = {
    policy: "none", allowHosts: [], denyHosts: [],
    allowPorts: [80, 443], allowAll: true, enableMitm: false,
    secrets: [], port: 0, authToken: "test",
    maxConnections: 1, rateLimitPerMin: 0,
  };
  const proxy = new EgressProxy(config);
  try {
    await proxy.start();
    const port = proxy.port;

    // Occupy the single allowed connection.
    const sock1 = net.connect(port, "127.0.0.1");
    await new Promise<void>((resolve) => sock1.once("connect", resolve));

    // Second connection exceeds the limit → 503.
    const sock2 = net.connect(port, "127.0.0.1");
    const data = await new Promise<Buffer>((resolve) => {
      sock2.once("data", resolve);
      setTimeout(() => sock2.destroy(), 2000);
    });
    assert(data.toString("utf-8").includes("503"), `over-limit connection gets 503 (got ${data.toString("utf-8").slice(0, 40)})`);

    sock1.destroy();
    sock2.destroy();
    console.log("✓ max connection limit (503 over limit)");
  } finally {
    await proxy.stop();
  }
}

// ---- D8: per-client rate limit ----

async function testRateLimit() {
  const config: EgressRuntimeConfig = {
    policy: "none", allowHosts: [], denyHosts: [],
    allowPorts: [80, 443], allowAll: true, enableMitm: false,
    secrets: [], port: 0, authToken: "test",
    maxConnections: 256, rateLimitPerMin: 2,
  };
  const proxy = new EgressProxy(config);
  try {
    await proxy.start();
    const port = proxy.port;
    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    const good1 = await proxyRequest(port, "example.com", auth);
    const good2 = await proxyRequest(port, "example.com", auth);
    assert(good1 !== 429 && good2 !== 429, `first two requests not rate-limited (got ${good1}, ${good2})`);

    const limited = await proxyRequest(port, "example.com", auth);
    assertEq(limited, 429, "third request within the minute is rate-limited");

    console.log("✓ per-client rate limit (429 over limit)");
  } finally {
    await proxy.stop();
  }
}

// ---- D9: custom upstream CA verification ----

async function testCustomUpstreamCa() {
  const tmpDir = mkScratch("mitm-ca-test-");
  let upstreamServer: https.Server | undefined;
  let proxy: EgressProxy | undefined;

  try {
    const upstreamDir = path.join(tmpDir, "upstream");
    fs.mkdirSync(upstreamDir, { recursive: true });
    const upstreamKeyPair = generateTestKeyPair(upstreamDir);
    const upstreamCert = fs.readFileSync(upstreamKeyPair.cert, "utf-8");

    upstreamServer = https.createServer(
      { key: fs.readFileSync(upstreamKeyPair.key), cert: fs.readFileSync(upstreamKeyPair.cert) },
      (_req, res) => { res.writeHead(200, { "Content-Type": "text/plain" }); res.end("secure-ok"); },
    );
    await new Promise<void>((resolve) => upstreamServer!.listen(0, "127.0.0.1", resolve));
    const upstreamPort = (upstreamServer!.address() as any).port;

    const proxyConfig: EgressRuntimeConfig = {
      policy: "allowlist", allowHosts: ["127.0.0.1"], denyHosts: [],
      allowPorts: [upstreamPort, 443], allowAll: false, enableMitm: true,
      secrets: [{ env: "T", value: "real", placeholder: "psbx-sec-ca-1", hosts: ["127.0.0.1"] }],
      port: 0, authToken: "test",
      caCert: upstreamCert,
      maxConnections: 256, rateLimitPerMin: 0,
    };
    proxy = new EgressProxy(proxyConfig, path.join(tmpDir, "ca"));
    await proxy.start();
    const proxyPort = proxy.port;
    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    // Force strict upstream verification for this test (ignore ambient env).
    const savedEnv = process.env.NODE_TLS_REJECT_UNAUTHORIZED;
    delete process.env.NODE_TLS_REJECT_UNAUTHORIZED;
    try {
      const sock = net.connect(proxyPort, "127.0.0.1");
      sock.write(`CONNECT 127.0.0.1:${upstreamPort} HTTP/1.1\r\nHost: 127.0.0.1:${upstreamPort}\r\nProxy-Authorization: ${auth}\r\n\r\n`);
      await new Promise<void>((resolve) => sock.once("data", () => resolve()));

      const clientTls = tls.connect({ socket: sock, host: "127.0.0.1", rejectUnauthorized: false });
      await new Promise<void>((resolve, reject) => {
        clientTls.once("secureConnect", () => resolve());
        clientTls.once("error", reject);
        setTimeout(() => reject(new Error("TLS timeout")), 3000);
      });

      clientTls.write("GET /x HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Token: psbx-sec-ca-1\r\nConnection: close\r\n\r\n");
      const resp = await new Promise<Buffer>((resolve) => {
        const chunks: Buffer[] = [];
        clientTls.on("data", (c) => chunks.push(c as Buffer));
        clientTls.on("end", () => resolve(Buffer.concat(chunks)));
        clientTls.on("error", () => resolve(Buffer.concat(chunks)));
        setTimeout(() => resolve(Buffer.concat(chunks)), 4000);
      });
      clientTls.destroy();

      const s = resp.toString("utf-8");
      // With the custom CA configured, the self-signed upstream verifies under
      // strict checking → 200, not a 502 verification failure.
      assert(s.includes("200") && s.includes("secure-ok"), `custom CA upstream verified (got ${s.slice(0, 60)})`);
      assert(!s.includes("502"), "no 502 (upstream CA verification passed)");
    } finally {
      if (savedEnv !== undefined) process.env.NODE_TLS_REJECT_UNAUTHORIZED = savedEnv;
    }

    console.log("✓ custom upstream CA verification (strict)");
  } finally {
    await proxy?.stop();
    upstreamServer?.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- C2: log file sink ----

async function testLogFileSink() {
  const tmpDir = mkScratch("proxylog-");
  const logFile = path.join(tmpDir, "proxy.log");
  const config: EgressRuntimeConfig = {
    policy: "allowlist", allowHosts: [], denyHosts: ["blocked.example.com"],
    allowPorts: [80, 443], allowAll: false, enableMitm: false,
    secrets: [], port: 0, authToken: "test",
    maxConnections: 256, rateLimitPerMin: 0,
  };
  const proxy = new EgressProxy(config, path.join(tmpDir, "ca"), logFile);
  try {
    await proxy.start();
    const port = proxy.port;
    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");
    // Trigger a DENY (blocked host) which logs to the file.
    await proxyRequest(port, "blocked.example.com", auth);

    assert(fs.existsSync(logFile), "log file created");
    const contents = fs.readFileSync(logFile, "utf-8");
    assert(contents.includes("DENY"), `log file contains DENY entry (got: ${contents.slice(0, 120)})`);
    assert(contents.includes("blocked.example.com"), "log file names the blocked host");
    console.log("✓ log file sink (DENY persisted)");
  } finally {
    await proxy.stop();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- Strict-only bind + periodic stats line (design P1 item 14) ----

async function testLoopbackBindAndStatsLine() {
  const tmpDir = mkScratch("proxystats-");
  const logFile = path.join(tmpDir, "proxy.log");
  const config: EgressRuntimeConfig = {
    policy: "none", allowHosts: [], denyHosts: [],
    allowPorts: [], allowAll: true, enableMitm: false,
    secrets: [], port: 0, authToken: "test",
    maxConnections: 256, rateLimitPerMin: 0,
  };
  // 50 ms stats interval so the test does not wait 30 s for the line.
  const proxy = new EgressProxy(config, path.join(tmpDir, "ca"), logFile, 50);
  try {
    await proxy.start();
    const addr = (proxy as any).server.address();
    assert(addr && typeof addr === "object", "server has an address");
    assert(addr.address === "127.0.0.1", `proxy binds loopback only (got ${addr.address})`);
    await waitFor(() => fs.existsSync(logFile) && fs.readFileSync(logFile, "utf-8").includes("STATS"), 5000);
    const contents = fs.readFileSync(logFile, "utf-8");
    assert(contents.includes("active_connections="), "stats line carries connection counter");
    assert(contents.includes("not a complete resource-accounting guarantee"), "stats line carries the accounting caveat");
    const s = proxy.getStats();
    assert(typeof s.activeConnections === "number" && s.hosts !== undefined, "getStats shape");
    console.log("✓ loopback-only bind + periodic stats line");
  } finally {
    await proxy.stop();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- Repeated headers preservation on HTTP & MITM forwarding ----

async function testRepeatedHeadersPreserved() {
  let capturedPlainHeaders: http.IncomingHttpHeaders | undefined;
  let capturedMitmHeaders: http.IncomingHttpHeaders | undefined;
  let plainUpstream: http.Server | undefined;
  let mitmUpstream: https.Server | undefined;
  let proxy: EgressProxy | undefined;
  let tmpDir: string | undefined;

  try {
    plainUpstream = http.createServer((req, res) => {
      capturedPlainHeaders = req.headers;
      req.resume();
      req.on("end", () => {
        res.writeHead(200, { "Content-Type": "text/plain" });
        res.end("plain-ok");
      });
    });
    await new Promise<void>((resolve, reject) => {
      plainUpstream!.once("error", reject);
      plainUpstream!.listen(0, "127.0.0.1", () => resolve());
    });
    const plainPort = (plainUpstream.address() as any).port;

    tmpDir = mkScratch("mitm-rep-");
    const upstreamDir = path.join(tmpDir, "upstream");
    fs.mkdirSync(upstreamDir, { recursive: true });
    const upstreamKeyPair = generateTestKeyPair(upstreamDir);

    mitmUpstream = https.createServer(
      { key: fs.readFileSync(upstreamKeyPair.key), cert: fs.readFileSync(upstreamKeyPair.cert) },
      (req, res) => {
        capturedMitmHeaders = req.headers;
        req.resume();
        req.on("end", () => {
          res.writeHead(200, { "Content-Type": "text/plain" });
          res.end("mitm-ok");
        });
      },
    );
    await new Promise<void>((resolve, reject) => {
      mitmUpstream!.once("error", reject);
      mitmUpstream!.listen(0, "127.0.0.1", () => resolve());
    });
    const mitmPort = (mitmUpstream.address() as any).port;

    const proxyConfig: EgressRuntimeConfig = {
      policy: "allowlist",
      allowHosts: ["127.0.0.1"],
      denyHosts: [],
      allowPorts: [plainPort, mitmPort, 443],
      allowAll: false,
      enableMitm: true,
      secrets: [
        { env: "SEC", value: "real-secret", placeholder: "psbx-sec-rep-1", hosts: ["127.0.0.1"] },
      ],
      port: 0,
      authToken: "test",
      maxConnections: 256,
      rateLimitPerMin: 0,
    };

    proxy = new EgressProxy(proxyConfig, path.join(tmpDir, "ca"));
    await proxy.start();
    const proxyPort = proxy.port;
    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    // 1. Plain HTTP forward with repeated Cookie and Accept headers
    const plainSock = net.connect(proxyPort, "127.0.0.1");
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("plainSock connect timeout")), 3000);
      plainSock.once("connect", () => {
        clearTimeout(timer);
        resolve();
      });
      plainSock.once("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });

    const plainReq = [
      `GET http://127.0.0.1:${plainPort}/ HTTP/1.1`,
      `Host: 127.0.0.1:${plainPort}`,
      `Proxy-Authorization: ${auth}`,
      "Cookie: session=abc",
      "Cookie: csrf=xyz",
      "Accept: application/json",
      "Accept: text/plain",
      "Connection: close",
      "",
      "",
    ].join("\r\n");
    plainSock.write(plainReq);

    const plainResp = await new Promise<string>((resolve, reject) => {
      let data = "";
      const timer = setTimeout(() => {
        plainSock.destroy();
        reject(new Error("plainResp read timeout"));
      }, 4000);
      plainSock.on("data", (c) => (data += c.toString("utf-8")));
      plainSock.on("end", () => {
        clearTimeout(timer);
        resolve(data);
      });
      plainSock.on("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });
    plainSock.destroy();

    assert(plainResp.includes("200 OK"), "plain HTTP responded 200 OK");
    assert(capturedPlainHeaders !== undefined, "plain upstream received headers");
    assertEq(capturedPlainHeaders!["cookie"], "session=abc; csrf=xyz", "repeated Cookie preserved on plain HTTP");
    assertEq(capturedPlainHeaders!["accept"], "application/json, text/plain", "repeated Accept preserved on plain HTTP");

    // 2. MITM HTTPS forward with repeated Cookie and Accept headers plus secret injection
    const mitmSock = net.connect(proxyPort, "127.0.0.1");
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("mitmSock connect timeout")), 3000);
      mitmSock.once("connect", () => {
        clearTimeout(timer);
        resolve();
      });
      mitmSock.once("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });

    mitmSock.write(`CONNECT 127.0.0.1:${mitmPort} HTTP/1.1\r\nHost: 127.0.0.1:${mitmPort}\r\nProxy-Authorization: ${auth}\r\n\r\n`);
    const connectResp = await new Promise<string>((resolve, reject) => {
      let buf = "";
      const cleanup = () => {
        clearTimeout(timer);
        mitmSock.removeListener("data", onData);
        mitmSock.removeListener("error", onError);
        mitmSock.removeListener("close", onClose);
      };
      const onData = (data: Buffer) => {
        buf += data.toString("utf-8");
        if (buf.includes("\r\n\r\n")) {
          cleanup();
          resolve(buf);
        }
      };
      const onError = (err: Error) => {
        cleanup();
        reject(err);
      };
      const onClose = () => {
        cleanup();
        reject(new Error("mitm socket closed before CONNECT response finished"));
      };
      const timer = setTimeout(() => {
        cleanup();
        mitmSock.destroy();
        reject(new Error("mitm CONNECT response timeout"));
      }, 3000);

      mitmSock.on("data", onData);
      mitmSock.on("error", onError);
      mitmSock.on("close", onClose);
    });
    assert(connectResp.startsWith("HTTP/1.1 200 Connection Established"), `mitm CONNECT responded 200 (got: ${connectResp.slice(0, 50)})`);

    const clientTls = tls.connect({ socket: mitmSock, host: "127.0.0.1", rejectUnauthorized: false });
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("TLS timeout")), 3000);
      clientTls.once("secureConnect", () => {
        clearTimeout(timer);
        resolve();
      });
      clientTls.once("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });

    const mitmReq = [
      "GET / HTTP/1.1",
      `Host: 127.0.0.1:${mitmPort}`,
      "Authorization: Bearer psbx-sec-rep-1",
      "Cookie: session=abc",
      "Cookie: csrf=xyz",
      "Accept: application/json",
      "Accept: text/plain",
      "Connection: close",
      "",
      "",
    ].join("\r\n");
    clientTls.write(mitmReq);

    const mitmResp = await new Promise<string>((resolve, reject) => {
      let data = "";
      const timer = setTimeout(() => {
        clientTls.destroy();
        reject(new Error("mitmResp read timeout"));
      }, 4000);
      clientTls.on("data", (c) => (data += c.toString("utf-8")));
      clientTls.on("end", () => {
        clearTimeout(timer);
        resolve(data);
      });
      clientTls.on("error", (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });
    clientTls.destroy();

    assert(mitmResp.includes("200 OK"), "MITM responded 200 OK");
    assert(capturedMitmHeaders !== undefined, "MITM upstream received headers");
    assertEq(capturedMitmHeaders!["cookie"], "session=abc; csrf=xyz", "repeated Cookie preserved on MITM");
    assertEq(capturedMitmHeaders!["accept"], "application/json, text/plain", "repeated Accept preserved on MITM");
    assertEq(capturedMitmHeaders!["authorization"], "Bearer real-secret", "secret placeholder replaced on MITM");

    console.log("✓ repeated headers preserved across plain HTTP and MITM");
  } finally {
    if (proxy) await proxy.stop();
    if (plainUpstream) await new Promise<void>((resolve) => plainUpstream!.close(() => resolve()));
    if (mitmUpstream) await new Promise<void>((resolve) => mitmUpstream!.close(() => resolve()));
    if (tmpDir) fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---- Run all ----

async function testSecretForwardThroughUpstreamChain() {
  let capturedSecretHeaders: http.IncomingHttpHeaders | undefined;
  let capturedUpstreamAuth: string | undefined;
  let targetServer: http.Server | undefined;
  let upstreamProxy: http.Server | undefined;
  let proxy: EgressProxy | undefined;
  let tmpDir: string | undefined;

  try {
    // Final origin server (the real destination behind the corp proxy).
    targetServer = http.createServer((req, res) => {
      capturedSecretHeaders = req.headers;
      req.resume();
      req.on("end", () => {
        res.writeHead(200, { "Content-Type": "text/plain" });
        res.end("secret-ok");
      });
    });
    await new Promise<void>((resolve, reject) => {
      targetServer!.once("error", reject);
      targetServer!.listen(0, "127.0.0.1", () => resolve());
    });
    const targetPort = (targetServer.address() as any).port;

    // The corporate upstream proxy: EgressProxy sends absolute-form requests
    // here with the upstream Proxy-Authorization; it forwards to the origin.
    // The target is a synthetic hostname so the proxy engages the chain
    // (loopback targets are always dialed direct), and the upstream maps it to
    // the loopback origin server.
    upstreamProxy = http.createServer((req, res) => {
      capturedUpstreamAuth = (req.headers["proxy-authorization"] as string) || undefined;
      // Relay to the final origin (the proxy's request line is absolute-form).
      const destUrl = new URL(req.url!);
      const originHost = destUrl.hostname === "chain-target.test" ? "127.0.0.1" : destUrl.hostname;
      const dest = http.request(
        {
          hostname: originHost,
          port: destUrl.port || 80,
          path: destUrl.pathname + destUrl.search,
          method: req.method,
          headers: { ...req.headers, host: destUrl.host },
        },
        (upRes) => {
          res.writeHead(upRes.statusCode || 200, upRes.headers);
          upRes.pipe(res);
        },
      );
      dest.on("error", () => { res.writeHead(502); res.end(); });
      req.pipe(dest);
    });
    await new Promise<void>((resolve, reject) => {
      upstreamProxy!.once("error", reject);
      upstreamProxy!.listen(0, "127.0.0.1", () => resolve());
    });
    const upstreamPort = (upstreamProxy.address() as any).port;

    tmpDir = mkScratch("secret-chain-");
    const proxyConfig: EgressRuntimeConfig = {
      policy: "allowlist",
      allowHosts: ["chain-target.test"],
      denyHosts: [],
      allowPorts: [targetPort, 80],
      allowAll: false,
      enableMitm: false,
      secrets: [
        { env: "SEC", value: "real-secret", placeholder: "psbx-sec-chain-1", hosts: ["chain-target.test"] },
      ],
      upstreamProxy: `http://corp-user:corp-pass@127.0.0.1:${upstreamPort}`,
      upstreamNoProxy: "",
      port: 0,
      authToken: "test",
      maxConnections: 256,
      rateLimitPerMin: 0,
    };
    proxy = new EgressProxy(proxyConfig, path.join(tmpDir, "ca"));
    await proxy.start();
    const proxyPort = proxy.port;
    const auth = "Basic " + Buffer.from("psbx:test").toString("base64");

    const sock = net.connect(proxyPort, "127.0.0.1");
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("connect timeout")), 3000);
      sock.once("connect", () => { clearTimeout(timer); resolve(); });
      sock.once("error", (e) => { clearTimeout(timer); reject(e); });
    });

    const request = [
      `GET http://chain-target.test:${targetPort}/ HTTP/1.1`,
      `Host: chain-target.test:${targetPort}`,
      `Proxy-Authorization: ${auth}`,
      "Authorization: Bearer psbx-sec-chain-1",
      "Connection: close",
      "",
      "",
    ].join("\r\n");
    sock.write(request);

    const resp = await new Promise<string>((resolve, reject) => {
      let data = "";
      const timer = setTimeout(() => { sock.destroy(); reject(new Error("response timeout")); }, 4000);
      sock.on("data", (c) => (data += c.toString("utf-8")));
      sock.on("end", () => { clearTimeout(timer); resolve(data); });
      sock.on("error", (e) => { clearTimeout(timer); reject(e); });
    });
    sock.destroy();

    assert(resp.includes("200 OK"), `chained secret forward responded 200 (got: ${resp.slice(0, 60).replace(/\n/g, "\\n")})`);
    assert(capturedSecretHeaders !== undefined, "origin received headers");
    assertEq(capturedSecretHeaders!["authorization"], "Bearer real-secret", "secret placeholder replaced at origin");
    // The corporate proxy must have received its own proxy credential — this
    // was silently dropped before the ordering fix.
    assert(capturedUpstreamAuth !== undefined, "upstream proxy received Proxy-Authorization");
    assertEq(capturedUpstreamAuth, "Basic " + Buffer.from("corp-user:corp-pass").toString("base64"),
      "upstream proxy credential forwarded");

    console.log("✓ secret forward chained through upstream proxy (origin rewrite + proxy auth)");
  } finally {
    if (proxy) await proxy.stop();
    if (targetServer) await new Promise<void>((resolve) => targetServer!.close(() => resolve()));
    if (upstreamProxy) await new Promise<void>((resolve) => upstreamProxy!.close(() => resolve()));
    if (tmpDir) fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  try {
    await testMitmCertGeneration();
    await testAuthTokenValidation();
    await testConnectPolicyEnforcement();
    await testMitmSecretInjection();
    await testRepeatedHeadersPreserved();
    await testSecretForwardThroughUpstreamChain();
    await testMaxConnectionLimit();
    await testRateLimit();
    await testCustomUpstreamCa();
    await testLogFileSink();
    await testLoopbackBindAndStatsLine();
    console.log("\nALL EGRESS PROXY INTEGRATION TESTS PASSED");
  } catch (err: any) {
    console.error("\nTEST FAILED:", err.message);
    if (SCRATCH_OWNED) fs.rmSync(SCRATCH, { recursive: true, force: true });
    process.exit(1);
  }
  if (SCRATCH_OWNED) fs.rmSync(SCRATCH, { recursive: true, force: true });
}

main();
