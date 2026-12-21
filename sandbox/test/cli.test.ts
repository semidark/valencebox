// CLI integration tests (design item 37): the `vb` surface is user- AND
// agent-facing, so the refusal contract must be STABLE. Runs the built CLI
// as a child process against a throwaway state dir. No VMs: create/rm/refusal
// paths are pure registry/arbitration work (qemu-img only). Skips itself
// when the staged qemu-img is missing.
//
// Exit-code contract asserted here: 0 ok/no-op · 1 generic · 2 base mismatch
// · 4 workspace conflict/nested. (3 is arbitration.unit's probe-injected
// case; 5/6 need a live worker and are covered by worker.integration.)
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { execFileSync, spawnSync } from "child_process";
import { buildSshProxyCommand, egressSummary, parseEgressFlag } from "../src/cli/vb";

const SANDBOX = path.resolve(__dirname, "..");
const VB = path.join(SANDBOX, "dist", "cli", "vb.js");
const STAGED_IMG = path.join(SANDBOX, "resources", "qemu", process.platform, process.platform === "win32" ? "qemu-img.exe" : "qemu-img");

let failures = 0;
function assert(cond: boolean, msg: string): void {
  if (!cond) {
    failures++;
    console.error(`✗ ${msg}`);
  } else {
    console.log(`✓ ${msg}`);
  }
}

interface Run {
  code: number;
  out: string;
  err: string;
}

function vb(stateDir: string, imagesDir: string, args: string[]): Run {
  const r = spawnSync(
    process.execPath,
    [VB, "--state-dir", stateDir, "--resources-root", path.join(SANDBOX, "resources"), "--images-root", imagesDir, ...args],
    { encoding: "utf8", timeout: 60_000, input: "" },
  );
  return { code: r.status ?? -1, out: r.stdout ?? "", err: r.stderr ?? "" };
}

/**
 * Run vb on a REAL pty (the interactive gate path — `stdin.isTTY` must be
 * true). util-linux `script` first, BSD script next, then a python3
 * `pty.fork` helper (BSD script calls tcgetattr on the parent's stdin and
 * chokes on the harness's input pipe; pty.fork does not need one). Null when
 * nothing is available (Windows) so the caller can skip. Output merged on stdout.
 */
const PTY_PY = [
  "import os, pty, select, sys",
  "argv = sys.argv[1:]",
  "pid, master = pty.fork()",
  "if pid == 0:",
  "    os.execvp(argv[0], argv)",
  "os.write(master, sys.stdin.buffer.read())",
  "out = b''",
  "while True:",
  "    r, _, _ = select.select([master], [], [], 60)",
  "    if not r: break",
  "    try:",
  "        chunk = os.read(master, 65536)",
  "    except OSError:",
  "        break",
  "    if not chunk: break",
  "    out += chunk",
  "_, st = os.waitpid(pid, 0)",
  "sys.stdout.buffer.write(out)",
  "sys.stdout.buffer.flush()",
  "os._exit(os.waitstatus_to_exitcode(st))",
].join("\n");

function vbPty(stateDir: string, imagesDir: string, args: string[], input: string): Run | null {
  // win32 has no pty helper: `script` is absent and python's pty module is
  // POSIX-only (and a `python3` on PATH may be the Microsoft Store stub, which
  // exits 9009 rather than ENOENT).
  if (process.platform === "win32") return null;
  const base = [
    process.execPath, VB,
    "--state-dir", stateDir,
    "--resources-root", path.join(SANDBOX, "resources"),
    "--images-root", imagesDir,
    ...args,
  ];
  const shellQuote = (s: string): string => `'${s.replace(/'/g, `'\\''`)}'`;
  let r = spawnSync("script", ["-qec", base.map(shellQuote).join(" "), "/dev/null"], { input, encoding: "utf8", timeout: 60_000 });
  // util-linux accepts -qec; BSD script (macOS) rejects it with a usage error
  // and exit 1 — that must trigger the fallback too, not just a missing binary.
  if (r.error || r.status === null || /illegal option|usage: script/i.test(r.stderr ?? "")) {
    r = spawnSync("script", ["-q", "/dev/null", ...base], { input, encoding: "utf8", timeout: 60_000 });
  }
  if (!r.error && r.status !== null && !/tcgetattr/i.test(r.stderr ?? "")) {
    return { code: r.status, out: (r.stdout ?? "") + (r.stderr ?? ""), err: "" };
  }
  const py = spawnSync("python3", ["-c", PTY_PY, ...base], { input, encoding: "utf8", timeout: 60_000 });
  if (py.error || py.status === null) return null;
  return { code: py.status, out: (py.stdout ?? "") + (py.stderr ?? ""), err: "" };
}

function mkFakeImages(qemuImg: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "vb-cli-img-"));
  execFileSync(qemuImg, ["create", "-f", "qcow2", path.join(dir, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(dir, "vmlinuz.bin"), "k");
  fs.writeFileSync(path.join(dir, "initramfs.bin"), "i");
  return dir;
}

async function main(): Promise<void> {
  if (!fs.existsSync(VB)) throw new Error("dist/cli/vb.js missing — run npm run build first");
  if (!fs.existsSync(STAGED_IMG)) {
    console.log(`SKIP: staged qemu-img missing (${STAGED_IMG})`);
    return;
  }
  const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), "vb-cli-"));
  const S = path.join(SCRATCH, "state");
  const IMG = mkFakeImages(STAGED_IMG);
  try {
    // ---- ls on an empty state dir ----
    let r = vb(S, IMG, ["ls"]);
    assert(r.code === 0 && r.out.includes("no vms"), `ls empty: exit 0 + hint (got ${r.code}: ${r.out.trim()})`);

    // ---- create with sentinel host workspace + egress grammar ----
    const ws1 = path.join(SCRATCH, "ws1");
    fs.mkdirSync(ws1);
    fs.writeFileSync(path.join(ws1, "sentinel.txt"), "do-not-touch");
    r = vb(S, IMG, ["create", "t1", "--workspace", ws1, "--egress", "allowlist:a.com,b.com", "--mem", "1024", "--yes"]);
    assert(r.code === 0, `create t1: exit 0 (got ${r.code}: ${r.out}${r.err})`);
    const vmDir = path.join(S, "vms", "t1");
    assert(fs.existsSync(path.join(vmDir, "meta.json")), "create: meta.json written");
    assert(fs.existsSync(path.join(vmDir, "overlay.qcow2")), "create: overlay.qcow2 written");
    const meta = JSON.parse(fs.readFileSync(path.join(vmDir, "meta.json"), "utf8"));
    assert(meta.spec.memMb === 1024, "create: --mem flows into the spec");
    assert(meta.spec.egress.policy === "allowlist" && meta.spec.egress.allowHosts.length === 2, "create: --egress flows into the spec");
    assert(fs.readFileSync(path.join(ws1, "sentinel.txt"), "utf8") === "do-not-touch", "create: host workspace untouched");

    // ---- ls populated: id + state + one-line egress policy ----
    r = vb(S, IMG, ["ls"]);
    assert(r.code === 0 && /\bt1\b/.test(r.out) && r.out.includes("allowlist(2)"), `ls populated shows t1 + allowlist(2) (got: ${r.out})`);

    // ---- workspace conflict contract (exit 4) ----
    r = vb(S, IMG, ["create", "t2", "--workspace", ws1, "--yes"]);
    assert(r.code === 4, `create with SAME workspace: exit 4 (got ${r.code}: ${r.err})`);
    r = vb(S, IMG, ["create", "t2", "--workspace", path.join(ws1, "nested"), "--yes"]);
    assert(r.code === 4, `create with NESTED workspace: exit 4 (got ${r.code}: ${r.err})`);
    assert(!fs.existsSync(path.join(ws1, "nested")), "refused create leaves no directory behind");
    assert(!fs.existsSync(path.join(S, "vms", "t2")), "refused create left no vm dir");

    // ---- gate fails closed on non-TTY without --yes ----
    const ws2 = path.join(SCRATCH, "ws2");
    fs.mkdirSync(ws2);
    r = vb(S, IMG, ["create", "t3", "--workspace", ws2]);
    assert(r.code === 1 && r.err.includes("not a TTY"), `gate non-TTY refusal without --yes (got ${r.code}: ${r.err})`);

    // ---- gate PROMPTS on a real TTY ----
    // Regression: verbCreate once passed no confirm handler to runArbitration,
    // so an interactive terminal got "no confirmation handler available"
    // instead of the [y/N] prompt (only --yes worked).
    const wsPty = path.join(SCRATCH, "ws-pty");
    const pDecline = vbPty(S, IMG, ["create", "tpty", "--workspace", wsPty], "n\n");
    if (!pDecline) {
      console.log("SKIP: no pty helper (script/python3) for the gate test");
    } else {
      assert(
        pDecline.code === 1 && pDecline.out.includes("[y/N]") && pDecline.out.includes("declined"),
        `gate prompts on TTY, "n" declines (got ${pDecline.code}: ${pDecline.out})`,
      );
      assert(!fs.existsSync(path.join(S, "vms", "tpty")), "declined pty create left no vm dir");
      const pAccept = vbPty(S, IMG, ["create", "tpty", "--workspace", wsPty], "y\n");
      assert(
        pAccept !== null && pAccept.code === 0 && pAccept.out.includes("created vm 'tpty'"),
        `gate prompts on TTY, "y" proceeds (got ${pAccept?.code}: ${pAccept?.out})`,
      );
      assert(fs.existsSync(wsPty) && !fs.existsSync(path.join(wsPty, "sentinel.txt")), "pty create leaves the host workspace untouched");
      r = vb(S, IMG, ["rm", "tpty", "--yes"]);
      assert(r.code === 0, `cleanup tpty (got ${r.code}: ${r.err})`);
    }

    // ---- default workspace (inside the allowlist) needs no gate ----
    r = vb(S, IMG, ["create", "t4"]);
    assert(r.code === 0, `create with default workspace: exit 0 (got ${r.code}: ${r.err})`);
    assert(fs.existsSync(path.join(S, "workspaces", "t4")), "default workspace lives under <state>/workspaces");

    // ---- base-hash mismatch contract (exit 2) ----
    const baseDir = path.join(S, "bases", meta.baseHash);
    const manifestPath = path.join(baseDir, "base-manifest.json");
    const manifestOriginal = fs.readFileSync(manifestPath, "utf8");
    fs.writeFileSync(manifestPath, JSON.stringify({ ...JSON.parse(manifestOriginal), hash: "f".repeat(64) }));
    r = vb(S, IMG, ["start", "t1"]);
    assert(r.code === 2, `start with base mismatch: exit 2 (got ${r.code}: ${r.out}${r.err})`);
    assert(r.err.includes("--allow-base-mismatch"), "mismatch message names the override");
    fs.writeFileSync(manifestPath, manifestOriginal);

    // ---- base upgrade refusal contract (CUJ 4, exit 2) ----
    // A VM registered against the current images starts fine; once the images
    // change (a "shipped upgrade"), start must refuse and name `vb rebuild`
    // as the adoption path and --allow-base-mismatch as the override.
    r = vb(S, IMG, ["create", "tu", "--workspace", path.join(SCRATCH, "wsu"), "--yes"]);
    assert(r.code === 0, `create tu: exit 0 (got ${r.code}: ${r.err})`);
    const vmlOriginal = fs.readFileSync(path.join(IMG, "vmlinuz.bin"));
    fs.writeFileSync(path.join(IMG, "vmlinuz.bin"), "k-upgraded");
    r = vb(S, IMG, ["start", "tu"]);
    assert(
      r.code === 2 && r.err.includes("vb rebuild") && r.err.includes("--allow-base-mismatch"),
      `start with newer images: exit 2 + names rebuild/override (got ${r.code}: ${r.err})`,
    );
    fs.writeFileSync(path.join(IMG, "vmlinuz.bin"), vmlOriginal);
    r = vb(S, IMG, ["rm", "tu", "--yes"]);
    assert(r.code === 0, `cleanup tu: exit 0 (got ${r.code}: ${r.err})`);

    // ---- dirty-overlay start gate (design crash-cleanup item 3) ----
    // After an unclean host shutdown (derived reason host-shutdown), start
    // refuses until the overlay passes `qemu-img check` again (i.e. until
    // `vb doctor --repair`), unless --allow-unclean. No worker is spawned.
    r = vb(S, IMG, ["create", "td"]);
    assert(r.code === 0, `create td: exit 0 (got ${r.code}: ${r.err})`);
    const tdDir = path.join(S, "vms", "td");
    fs.mkdirSync(path.join(tdDir, "state"), { recursive: true });
    fs.writeFileSync(
      path.join(tdDir, "state", "last-exit"),
      JSON.stringify({ kind: "stopped", reason: "host-shutdown", at: new Date().toISOString() }),
    );
    // Corrupt the overlay so `qemu-img check` fails (garbage where the qcow2
    // header should be).
    fs.writeFileSync(path.join(tdDir, "overlay.qcow2"), "this-is-not-a-qcow2-file");
    r = vb(S, IMG, ["start", "td"]);
    assert(
      r.code === 1 && r.err.includes("doctor --repair") && r.err.includes("--allow-unclean"),
      `start with dirty overlay after host-shutdown: exit 1 + repair/override hint (got ${r.code}: ${r.err})`,
    );

    // ---- rebuild a stopped VM: regenerates overlay/seed, new generation ----
    // (Design verb semantics: rebuild on a RUNNING vm needs --force; on a
    // stopped one it proceeds after confirm. The running-refusal path needs a
    // live worker and is exercised in worker.integration's stop-grace case.)
    const genBefore = JSON.parse(fs.readFileSync(path.join(vmDir, "meta.json"), "utf8")).generation;
    r = vb(S, IMG, ["rebuild", "t1", "--yes"]);
    assert(r.code === 0, `rebuild stopped t1 --yes: exit 0 (got ${r.code}: ${r.out}${r.err})`);
    const genAfter = JSON.parse(fs.readFileSync(path.join(vmDir, "meta.json"), "utf8")).generation;
    assert(typeof genAfter === "string" && genAfter !== genBefore, `rebuild bumps the boot generation (${genBefore} → ${genAfter})`);
    // --force is a recognized flag (no-op on a non-running VM).
    r = vb(S, IMG, ["rebuild", "t1", "--force", "--yes"]);
    assert(r.code === 0, `rebuild --force on a stopped vm: exit 0 (got ${r.code}: ${r.err})`);

    // ---- stop no-op on a never-started VM (exit 0) ----
    r = vb(S, IMG, ["stop", "t1"]);
    assert(r.code === 0 && r.out.includes("not running"), `stop no-op: exit 0 (got ${r.code})`);

    // ---- rm: vm dir gone, host workspace NEVER touched ----
    r = vb(S, IMG, ["rm", "t1", "--yes"]);
    assert(r.code === 0, `rm t1 --yes: exit 0 (got ${r.code}: ${r.err})`);
    assert(!fs.existsSync(vmDir), "rm: vm dir deleted");
    assert(fs.readFileSync(path.join(ws1, "sentinel.txt"), "utf8") === "do-not-touch", "rm: host workspace sentinel intact");
    r = vb(S, IMG, ["rm", "t1", "--yes"]);
    assert(r.code === 1, `rm missing vm: exit 1 (got ${r.code})`);

    // ---- ssh ProxyCommand generation ----
    const pc = buildSshProxyCommand("t9", "ssh", "/opt/vb/dist/cli/vb.js");
    assert(pc.includes("__sshbridge t9 ssh"), `ssh ProxyCommand names the bridge verb (got: ${pc})`);
    assert(pc.includes("/opt/vb/dist/cli/vb.js"), "ProxyCommand names the vb entry script");
    assert(pc.includes(process.execPath), "ProxyCommand invokes this node binary");
    const pcFlags = buildSshProxyCommand("t9", "ssh", "/opt/vb/dist/cli/vb.js", ["--runtime-dir", "/tmp/my run"]);
    const flagsQuote = process.platform === "win32" ? '--runtime-dir "/tmp/my run"' : "--runtime-dir '/tmp/my run'";
    assert(
      pcFlags.includes(`vb.js ${flagsQuote} __sshbridge t9 ssh`),
      `ProxyCommand forwards global dir flags before the verb, quoted (got: ${pcFlags})`,
    );
    if (process.platform === "win32") {
      // cmd.exe: single quotes are literal, so spaces need double quotes.
      const pcWin = buildSshProxyCommand("t9", "ssh", "/opt/vb/dist/cli/vb.js", ["--state-dir", "C:\\Users\\Jane Doe\\vb"]);
      assert(pcWin.includes('"C:\\Users\\Jane Doe\\vb"'), `win32 ProxyCommand double-quotes spaced paths (got: ${pcWin})`);
    } else {
      // sh: metacharacters without whitespace must still be quoted; % doubled
      // for OpenSSH token expansion.
      const pcMeta = buildSshProxyCommand("t9", "ssh", "/opt/vb/dist/cli/vb.js", ["--state-dir", "/tmp/it's $(x) %h"]);
      assert(pcMeta.includes(`'/tmp/it'\\''s $(x) %%h'`), `POSIX ProxyCommand quotes shell metachars and doubles % (got: ${pcMeta})`);
    }

    // ---- ssh bridge clean failure (no raw stack on stderr) ----
    // Regression: a missing/dropped forward socket used to crash the bridge
    // with an unhandled 'error' event (stack trace relayed by ssh).
    r = vb(S, IMG, ["__sshbridge", "tnone", "ssh"]);
    assert(
      r.code === 1 && r.err.includes("error: ssh bridge: connect ENOENT") && !r.err.includes("at Pipe"),
      `__sshbridge missing socket: exit 1 + one-line error (got ${r.code}: ${r.err})`,
    );

    // ---- pure helpers ----
    assert(egressSummary({ policy: "allowlist", allowHosts: ["a"] }) === "allowlist(1)", "egressSummary allowlist(N)");
    assert(egressSummary({ policy: "denylist", denyHosts: ["a", "b"] }) === "denylist(2)", "egressSummary denylist(M)");
    assert(egressSummary({ policy: "none" }) === "OPEN (policy none)", "egressSummary policy none");
    assert(egressSummary({ policy: "allowlist", allowHosts: ["a"], allowAll: true }) === "OPEN (allowAll)", "egressSummary allowAll");
    assert(parseEgressFlag("none").policy === "none", "parseEgressFlag none");
    let egressGrammarRejected = false;
    try {
      parseEgressFlag("bogus");
    } catch {
      egressGrammarRejected = true;
    }
    assert(egressGrammarRejected, "parseEgressFlag rejects bad grammar");
    let r2 = vb(S, IMG, ["create", "t5", "--egress", "denylist:x"]);
    assert(r2.code === 1, `--egress bad grammar: exit 1 (got ${r2.code})`);

    // ---- unknown verb ----
    r = vb(S, IMG, ["frobnicate"]);
    assert(r.code === 1 && r.err.includes("unknown verb"), "unknown verb: exit 1");
  } finally {
    if (!process.env.KEEP_SCRATCH) fs.rmSync(SCRATCH, { recursive: true, force: true });
    else console.log(`scratch kept at ${SCRATCH}`);
  }
  if (failures) {
    console.error(`CLI TESTS FAILED (${failures})`);
    process.exit(1);
  }
  console.log("ALL CLI TESTS PASSED");
}

main().catch((err) => {
  console.error("CLI TESTS ERRORED:", err);
  process.exit(1);
});
