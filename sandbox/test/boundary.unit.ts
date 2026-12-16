// Engine boundary test (design P1 item 17) — this test IS the single-package
// boundary: without it the core seam rots.
//
// Rules enforced:
//  1. No module reachable (transitively) from src/core/** or src/cli/** may
//     import `electron` — directly, via `require("electron")`, via dynamic
//     `import("electron")`, or through a chain like core → src/main → electron
//     (which item 8's split makes possible). The whole relative-import graph
//     is walked, not just direct core files.
//  2. No file under src/core/** may import anything from src/main/**.
//
// Bonus (when a build exists): the emitted dist/core/*.js must never
// `require("electron")` either — catches anything the source scan missed.
//
// Runs in `npm run test:unit` and CI.
import * as fs from "fs";
import * as path from "path";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const SRC = path.resolve(__dirname, "..", "src");
const CORE = path.join(SRC, "core");
const CLI = path.join(SRC, "cli"); // lands in P3; absent is fine
const MAIN = path.join(SRC, "main");

/** All .ts files under a directory (recursive). */
function tsFiles(dir: string): string[] {
  if (!fs.existsSync(dir)) return [];
  const out: string[] = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...tsFiles(p));
    else if (entry.isFile() && entry.name.endsWith(".ts")) out.push(p);
  }
  return out;
}

/**
 * Extract module specifiers from a TS/JS source file: static imports and
 * exports (`from "..."`), bare side-effect imports (`import "..."`),
 * `require("...")`, and dynamic `import("...")`.
 */
function specifiers(file: string): string[] {
  const src = fs.readFileSync(file, "utf-8");
  const specs = new Set<string>();
  const patterns = [
    /(?:import|export)\s[^;]*?from\s*["']([^"']+)["']/g,
    /import\s*["']([^"']+)["']/g,
    /require\s*\(\s*["']([^"']+)["']\s*\)/g,
    /import\s*\(\s*["']([^"']+)["']\s*\)/g,
  ];
  for (const re of patterns) {
    let m: RegExpExecArray | null;
    while ((m = re.exec(src)) !== null) specs.add(m[1]);
  }
  return [...specs];
}

/** Resolve a relative specifier to a .ts file (file, extension, or index). */
function resolveRelative(fromFile: string, spec: string): string | null {
  const base = path.resolve(path.dirname(fromFile), spec);
  const candidates = [base, `${base}.ts`, `${base}.tsx`, path.join(base, "index.ts")];
  for (const c of candidates) {
    if (fs.existsSync(c) && fs.statSync(c).isFile()) return c;
  }
  return null;
}

function isElectronSpec(spec: string): boolean {
  return spec === "electron" || spec.startsWith("electron/");
}

function rel(p: string): string {
  return path.relative(path.resolve(__dirname, ".."), p);
}

// ---- Rule 1 + 2: transitive walk from the engine roots ----

const roots = [...tsFiles(CORE), ...tsFiles(CLI)];
assert(roots.length > 0, "src/core contains .ts files (walk is not vacuous)");

const visited = new Set<string>();
const queue = [...roots];
const electronViolations: string[] = [];
const mainImportViolations: string[] = [];

while (queue.length > 0) {
  const file = queue.shift()!;
  if (visited.has(file)) continue;
  visited.add(file);

  const inCore = file.startsWith(CORE + path.sep);
  for (const spec of specifiers(file)) {
    if (isElectronSpec(spec)) {
      // Only engine-reachable modules are in the walk, so any hit is a violation.
      electronViolations.push(`${rel(file)} imports '${spec}'`);
      continue;
    }
    if (!spec.startsWith(".")) continue; // bare (node builtins, npm deps) or absolute
    const target = resolveRelative(file, spec);
    if (!target) continue; // unresolvable (e.g. .js emitted-only) — not our problem here
    if (inCore && (target === MAIN || target.startsWith(MAIN + path.sep))) {
      mainImportViolations.push(`${rel(file)} imports from src/main (${rel(target)})`);
    }
    queue.push(target);
  }
}

for (const v of mainImportViolations) {
  assert(false, `core → main import: ${v}`);
}
for (const v of electronViolations) {
  assert(false, `electron import reachable from engine roots: ${v}`);
}
console.log(`✓ no electron import reachable from src/core + src/cli (${visited.size} modules walked)`);
console.log(`✓ no core → src/main imports (${roots.length} engine files)`);

// ---- Bonus: emitted dist/core must not require electron (when built) ----

const distCore = path.resolve(__dirname, "..", "dist", "core");
if (fs.existsSync(distCore)) {
  const jsFiles = (function walk(dir: string): string[] {
    const out: string[] = [];
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, entry.name);
      if (entry.isDirectory()) out.push(...walk(p));
      else if (entry.isFile() && entry.name.endsWith(".js")) out.push(p);
    }
    return out;
  })(distCore);
  for (const f of jsFiles) {
    const src = fs.readFileSync(f, "utf-8");
    assert(
      !/require\(\s*["']electron["']\s*\)/.test(src) && !/import\(\s*["']electron["']\s*\)/.test(src),
      `dist/core module requires electron: ${rel(f)}`,
    );
  }
  console.log(`✓ dist/core/*.js never requires electron (${jsFiles.length} emitted files)`);
} else {
  console.log("· dist/core not built — emitted-JS scan skipped (source walk above still enforced)");
}

console.log("ALL BOUNDARY TESTS PASSED");
