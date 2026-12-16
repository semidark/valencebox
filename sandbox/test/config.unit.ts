// Config validation unit tests: strict-mode fail-closed rules and upstream
// proxy parsing. Part of test:unit.
import { validateNetworkConfig, parseUpstreamProxy, SandboxAppConfig } from "../src/config";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function assertThrows(fn: () => void, match: string, msg: string): void {
  try {
    fn();
  } catch (err: any) {
    assert(err.message.includes(match), `${msg}: expected error containing '${match}', got '${err.message}'`);
    return;
  }
  throw new Error(`ASSERTION FAILED: ${msg}: expected throw`);
}

// Default (no config) is strict — UDP forwards must be rejected.
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ hostPort: 5353, guestPort: 53, protocol: "udp" }] }),
  'protocol: "udp"',
  "udp forward rejected by default",
);

// TCP forwards are fine in strict mode.
validateNetworkConfig({ portForwards: [{ hostPort: 2222, guestPort: 22 }] });
validateNetworkConfig({ portForwards: [] });
validateNetworkConfig({});

// Legacy opt-out accepts UDP forwards.
validateNetworkConfig({
  egress: { enforce: false },
  portForwards: [{ hostPort: 5353, guestPort: 53, protocol: "udp" }],
});

// Mixed list: one UDP entry fails the whole config (fail-closed).
assertThrows(
  () => validateNetworkConfig({
    egress: { enforce: true },
    portForwards: [
      { hostPort: 2222, guestPort: 22 },
      { hostPort: 5353, guestPort: 53, protocol: "udp" },
    ],
  }),
  "hostPort 5353",
  "mixed list rejected",
);

// Explicit enforce: true behaves like the default.
assertThrows(
  () => validateNetworkConfig({
    egress: { enforce: true },
    portForwards: [{ hostPort: 53, guestPort: 53, protocol: "udp" }],
  }),
  'protocol: "udp"',
  "explicit strict rejects udp",
);

// upstreamProxy parsing: valid URL with credentials.
const up = parseUpstreamProxy("http://user:p%40ss@proxy.corp.example:8080");
assert(up.host === "proxy.corp.example", "upstream host parsed");
assert(up.port === 8080, "upstream port parsed");
assert(up.authHeader === "Basic " + Buffer.from("user:p@ss").toString("base64"), "upstream basic auth header");

// Defaults: no port → 80, no creds → no auth header.
const up2 = parseUpstreamProxy("http://proxy.corp.example");
assert(up2.port === 80 && up2.authHeader === undefined, "upstream defaults");

// Invalid URLs throw.
assertThrows(() => parseUpstreamProxy("https://proxy.corp.example"), "http://", "https upstream rejected");
assertThrows(() => parseUpstreamProxy("not a url"), "invalid URL", "garbage upstream rejected");
assertThrows(() => parseUpstreamProxy("http://"), "egress.upstreamProxy", "hostless upstream rejected");

// validateNetworkConfig parses upstreamProxy eagerly.
validateNetworkConfig({ egress: { upstreamProxy: "http://proxy.corp.example:3128" } });
assertThrows(
  () => validateNetworkConfig({ egress: { upstreamProxy: "socks5://proxy:1080" } }),
  "http://",
  "socks upstream rejected at config load",
);

// ---- upstreamNoProxy: parsing + matching ----
import { parseUpstreamNoProxy, matchesUpstreamNoProxy, UPSTREAM_NO_PROXY_LOOPBACK } from "../src/config";

// Malformed entries fail at config load.
assertThrows(
  () => validateNetworkConfig({ egress: { upstreamNoProxy: "10.0.0.0/64" } }),
  "exceeds /32",
  "bad v4 CIDR rejected",
);
assertThrows(
  () => validateNetworkConfig({ egress: { upstreamNoProxy: "not a host!" } }),
  "invalid host entry",
  "garbage host rejected",
);
validateNetworkConfig({ egress: { upstreamNoProxy: "localhost, .corp.example ,10.0.0.0/8, ::1" } });
validateNetworkConfig({ egress: { upstreamNoProxy: ["web.internal", "192.168.0.0/16"] } });

const np = parseUpstreamNoProxy("localhost, .corp.example , 192.168.10.28, 127.0.0.0/8, fe80::/10");
// Domain suffix semantics: .corp.example matches subdomains AND the bare domain.
assert(matchesUpstreamNoProxy("svc.corp.example", np), "suffix subdomain match");
assert(matchesUpstreamNoProxy("corp.example", np), "suffix bare-domain match");
assert(matchesUpstreamNoProxy("CORP.EXAMPLE:8080", np), "case+port insensitive");
assert(!matchesUpstreamNoProxy("notcorp.example", np), "suffix is dot-anchored");
// Hostname entries match the host and its subdomains.
const np2 = parseUpstreamNoProxy("registry.internal");
assert(matchesUpstreamNoProxy("registry.internal", np2), "exact hostname");
assert(matchesUpstreamNoProxy("mirror.registry.internal", np2), "hostname subdomain");
// IP literals and CIDRs (v4 + v6), brackets and ports tolerated.
assert(matchesUpstreamNoProxy("192.168.10.28", np), "ip literal");
assert(matchesUpstreamNoProxy("127.200.1.2", np), "v4 cidr in range");
assert(!matchesUpstreamNoProxy("128.0.0.1", np), "v4 cidr out of range");
assert(matchesUpstreamNoProxy("fe80::1234", np), "v6 cidr in range");
assert(!matchesUpstreamNoProxy("fec0::1", np), "v6 cidr out of range");
assert(matchesUpstreamNoProxy("[::1]:8081", parseUpstreamNoProxy("::1")), "bracketed v6 with port");
// Loopback default is always direct.
const loopback = parseUpstreamNoProxy(UPSTREAM_NO_PROXY_LOOPBACK);
assert(matchesUpstreamNoProxy("localhost", loopback), "loopback default: localhost");
assert(matchesUpstreamNoProxy("127.0.0.1", loopback), "loopback default: 127.0.0.1");
assert(matchesUpstreamNoProxy("[::1]", loopback), "loopback default: ::1");
assert(!matchesUpstreamNoProxy("example.com", loopback), "loopback default: external not matched");
// Wildcard bypasses everything.
assert(matchesUpstreamNoProxy("anything.example", parseUpstreamNoProxy("*")), "wildcard matches all");

// ---- loadAppConfigFile: fail-closed loader (design P0 item 3) ----
import { loadAppConfigFile, ConfigLoadError } from "../src/config";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";

function withConfigRoot(fn: (root: string) => void, label: string): void {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "vb-cfg-"));
  try {
    fn(root);
  } catch (err: any) {
    throw new Error(`${label}: ${err.message}`);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

function writeCfg(root: string, content: string): string {
  const p = path.join(root, "sandbox.config.json");
  fs.writeFileSync(p, content, "utf8");
  return p;
}

function assertConfigThrows(root: string, msg: string, match: string): void {
  try {
    loadAppConfigFile(root);
  } catch (err: any) {
    assert(err instanceof ConfigLoadError, `${msg}: throws ConfigLoadError (got ${err.name})`);
    assert(err.message.includes(path.join(root, "sandbox.config.json")), `${msg}: names the file`);
    if (match) assert(err.message.includes(match), `${msg}: expected '${match}', got '${err.message}'`);
    return;
  }
  throw new Error(`ASSERTION FAILED: ${msg}: expected throw`);
}

// Missing file = "no config" → documented defaults, not an error.
withConfigRoot((root) => {
  assert(Object.keys(loadAppConfigFile(root)).length === 0, "missing file returns {}");
}, "loader: missing file");

// Valid config parses through.
withConfigRoot((root) => {
  writeCfg(root, JSON.stringify({ egress: { policy: "allowlist", allowHosts: ["pypi.org"] }, portForwards: [] }));
  const cfg = loadAppConfigFile(root);
  assert(cfg.egress?.policy === "allowlist", "valid config parsed");
}, "loader: valid config");

// Malformed JSON throws with file path AND parse position (never {} = open egress).
withConfigRoot((root) => {
  writeCfg(root, '{ "egress": {"policy": "allowlist" } '); // missing closing brace
  assertConfigThrows(root, "malformed JSON", "invalid JSON");
}, "loader: malformed JSON");

// Non-object JSON documents are rejected (array, string, null).
for (const [doc, label] of [["[]", "array"], ['"hi"', "string"], ["null", "null"]] as const) {
  withConfigRoot((root) => {
    writeCfg(root, doc);
    assertConfigThrows(root, `JSON ${label} rejected`, "must be a JSON object");
  }, `loader: ${label}`);
}

// Mangled blocks fail closed: a broken egress block must not boot with policy=none.
withConfigRoot((root) => {
  writeCfg(root, '{"egress": "allowlist"}');
  assertConfigThrows(root, "egress as string rejected", '"egress" must be an object');
}, "loader: egress shape");

withConfigRoot((root) => {
  writeCfg(root, '{"portForwards": {"2222": 22}}');
  assertConfigThrows(root, "portForwards as object rejected", '"portForwards" must be an array');
}, "loader: portForwards shape");

console.log("ALL CONFIG VALIDATION TESTS PASSED");
