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

// Strict-only (design P1 item 11): UDP forwards are always rejected.
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ hostPort: 5353, guestPort: 53, protocol: "udp" }] }),
  'protocol: "udp"',
  "udp forward rejected",
);

// TCP forwards are fine.
validateNetworkConfig({ portForwards: [{ hostPort: 2222, guestPort: 22 }] });
validateNetworkConfig({ portForwards: [] });
validateNetworkConfig({});

// Item 28 (socket inversion): hostPort is optional (workers bind Unix
// sockets, not TCP ports); the name must be a safe socket file component;
// ports must be real integers (fail-closed).
validateNetworkConfig({ portForwards: [{ guestPort: 22, name: "ssh" }] });
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ guestPort: 22, name: "Bad Name" }] }),
  "name must match",
  "forward name with spaces rejected",
);
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ guestPort: 22, name: "../escape" }] }),
  "name must match",
  "forward name with path chars rejected",
);
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ guestPort: 0 }] }),
  "guestPort must be an integer",
  "guestPort 0 rejected",
);
assertThrows(
  () => validateNetworkConfig({ portForwards: [{ guestPort: 22, hostPort: 70000 }] }),
  "hostPort must be an integer",
  "hostPort out of range rejected",
);

// Mixed list: one UDP entry fails the whole config (fail-closed).
assertThrows(
  () => validateNetworkConfig({
    portForwards: [
      { hostPort: 2222, guestPort: 22 },
      { hostPort: 5353, guestPort: 53, protocol: "udp" },
    ],
  }),
  "hostPort 5353",
  "mixed list rejected",
);

// Dropped knobs (strict-only): listenPort / listenHost / enforce are config
// errors with actionable removal messages — never silently ignored.
for (const [key, value] of [["listenPort", 3128], ["listenHost", "0.0.0.0"], ["enforce", false]] as const) {
  assertThrows(
    () => validateNetworkConfig({ egress: { [key]: value } as any }),
    `egress.${key} is no longer supported`,
    `dropped knob egress.${key} rejected`,
  );
}

// balloonMinMb was renamed to balloonFloorMb.
assertThrows(
  () => validateNetworkConfig({ balloonMinMb: 1024 } as any),
  "renamed to balloonFloorMb",
  "balloonMinMb rename enforced",
);
validateNetworkConfig({ balloonFloorMb: 1024 });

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

// ---- core/spec.ts resolution (design P1 item 11) ----
import { resolveHostConfig, resolveVmSpec, resolvePortForwards, buildProxyConfig, shareConfigPayload, secretPlaceholdersArg, resolveStopGraceMs, configGenerationOf, DEFAULT_BALLOON_FLOOR_MB, DEFAULT_STOP_GRACE_MS } from "../src/core/spec";

// HostConfig defaults (C18: balloon floor 512 MB, configurable).
{
  const host = resolveHostConfig({});
  assert(host.schemaVersion === 1, "HostConfig versioned");
  assert(host.balloonFloorMb === DEFAULT_BALLOON_FLOOR_MB, "balloon floor defaults to 512");
  assert(host.defaultMemMb === 4096 && host.defaultSmp === 2, "mem/smp defaults");
  const host2 = resolveHostConfig({ balloonFloorMb: 1024, memMb: 2048, smp: 4 });
  assert(host2.balloonFloorMb === 1024 && host2.defaultMemMb === 2048 && host2.defaultSmp === 4, "host overrides");
}

// stopGraceMs (design item 21): default 120 s outer grace; fail-closed on junk.
{
  assert(DEFAULT_STOP_GRACE_MS === 120_000, "stop grace default is 120 s");
  assert(resolveStopGraceMs({}) === DEFAULT_STOP_GRACE_MS, "default applies");
  assert(resolveStopGraceMs({ stopGraceMs: 30_000 }) === 30_000, "override applies");
  assert(resolveHostConfig({ stopGraceMs: 45_000 }).stopGraceMs === 45_000, "host config carries it");
  assert(resolveVmSpec({ stopGraceMs: 50_000 }).stopGraceMs === 50_000, "vm spec carries it");
  for (const bad of [0, 999, 600_001, 1500.5, -1, NaN]) {
    assertThrows(() => resolveStopGraceMs({ stopGraceMs: bad }), "stopGraceMs", `rejects ${bad}`);
  }
}

// VmSpec: serializable, versioned, secrets stay references (never values).
{
  const cfg: SandboxAppConfig = {
    memMb: 1024,
    egress: { policy: "allowlist", allowHosts: ["pypi.org"], secrets: [{ env: "TOKEN", fromEnv: "REAL_TOKEN", hosts: ["api.example.com"] }] },
  };
  const spec = resolveVmSpec(cfg);
  assert(spec.schemaVersion === 1, "VmSpec versioned");
  assert(spec.memMb === 1024 && spec.smp === 2, "spec resolves mem/smp from config");
  const round = JSON.parse(JSON.stringify(spec));
  assert(round.egress.secrets[0].fromEnv === "REAL_TOKEN", "secret reference survives serialization");
  assert(!("value" in round.egress.secrets[0]), "no resolved secret value in the spec");
  assert(round.portForwards.length === 1 && round.portForwards[0].guestPort === 22, "default SSH forward in spec");
}

// Port-forward defaults: SSH debug access unless overridden; [] disables.
assert(resolvePortForwards({}).length === 1, "default forward list");
assert(resolvePortForwards({ portForwards: [] }).length === 0, "empty list respected");

// buildProxyConfig: strict-only shape — loopback bind, OS-assigned port,
// fresh token, secret references resolved at boot.
{
  process.env.VB_SPEC_TEST_SECRET = "s3cret";
  const pc = buildProxyConfig({ secrets: [{ env: "TOKEN", fromEnv: "VB_SPEC_TEST_SECRET", hosts: ["x.com"] }] });
  assert(!("listenHost" in pc), "no bind-host knob: the proxy always binds loopback");
  assert(pc.port === 0, "OS-assigned port");
  assert(pc.authToken.length >= 16, "auth token generated");
  assert(pc.secrets.length === 1 && pc.secrets[0].value === "s3cret", "secret resolved at boot");
  assert(pc.secrets[0].placeholder.startsWith("psbx-sec-"), "guest sees a placeholder, not the value");
  assert(pc.policy === "none", "policy defaults to none");
  delete process.env.VB_SPEC_TEST_SECRET;
}

// fw_cfg payload helpers.
{
  const payload = JSON.parse(shareConfigPayload(8081, "tok"));
  assert(payload.port === 8081 && payload.token === "tok", "share payload {port,token}");
  const ph = secretPlaceholdersArg([{ env: "A", value: "v", placeholder: "ph-a", hosts: [] }, { env: "B", value: "w", placeholder: "ph-b", hosts: [] }]);
  assert(ph === "A=ph-a,B=ph-b", "placeholders arg format");
}

// Config generation (design Config section): a stable digest of the resolved
// HostConfig, carried on the VmSpec so clients can surface config drift.
{
  const host = resolveHostConfig({});
  const gen = configGenerationOf(host);
  assert(/^[0-9a-f]{12}$/.test(gen), "generation is a 12-hex digest");
  assert(configGenerationOf(resolveHostConfig({})) === gen, "same config → same generation (key-stable)");
  // Key order must not matter: build the same effective config two ways.
  assert(configGenerationOf(resolveHostConfig({ memMb: 2048, smp: 4 })) === configGenerationOf(resolveHostConfig({ smp: 4, memMb: 2048 })), "key order independent");
  assert(configGenerationOf(resolveHostConfig({ memMb: 2048 })) !== gen, "different config → different generation");
  // resolveVmSpec stamps the generation it was resolved from.
  const spec = resolveVmSpec({});
  assert(spec.configGeneration === configGenerationOf(resolveHostConfig({})), "VmSpec carries its config generation");
}

console.log("ALL CONFIG VALIDATION TESTS PASSED");
