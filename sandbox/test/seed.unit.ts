// Cloud-init seed image unit tests (design item 26a decision): the pure-Node
// FAT16 CIDATA writer must produce a structurally valid volume — verified
// here with an independent minimal FAT16 reader (boot sector fields, label,
// LFN entries, cluster chains, FAT duplication). Part of test:unit.
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { buildSeedImage, defaultSeedFiles } from "../src/core/seed";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

interface ParsedFile {
  longName: string;
  shortName: string;
  content: string;
}

/** Minimal independent FAT16 reader: enough to verify our writer. */
function readFat16(img: Buffer): { label: string; files: ParsedFile[] } {
  assert(img.readUInt8(0x0) === 0xeb, "jump boot");
  assert(img.readUInt16LE(0x1fe) === 0xaa55, "boot signature");
  const sectorSize = img.readUInt16LE(0x0b);
  const spc = img.readUInt8(0x0d);
  const reserved = img.readUInt16LE(0x0e);
  const fats = img.readUInt8(0x10);
  const rootEntries = img.readUInt16LE(0x11);
  let totalSectors = img.readUInt16LE(0x13);
  if (totalSectors === 0) totalSectors = img.readUInt32LE(0x20);
  const fatSectors = img.readUInt16LE(0x16);
  const media = img.readUInt8(0x15);
  const label = img.subarray(0x2b, 0x2b + 11).toString("ascii").trim();
  assert(media === 0xf8, `media byte 0x${media.toString(16)}`);
  assert(img.subarray(0x36, 0x3e).toString("ascii") === "FAT16   ", "FAT16 fs name");
  assert(img.length === totalSectors * sectorSize, `size ${img.length} vs ${totalSectors} sectors`);

  const fatOff = (n: number): number => (reserved + n * fatSectors) * sectorSize;
  const fatGet = (n: number): number => img.readUInt16LE(fatOff(0) + n * 2);
  const rootDirOff = (reserved + fats * fatSectors) * sectorSize;
  const dataOff = rootDirOff + ((rootEntries * 32) / sectorSize) * sectorSize;
  const clusterOff = (c: number): number => dataOff + (c - 2) * spc * sectorSize;

  // FAT1 and FAT2 must be identical copies.
  for (let s = 0; s < fats; s++) {
    assert(
      img.subarray(fatOff(0), fatOff(0) + fatSectors * sectorSize).equals(
        img.subarray(fatOff(s), fatOff(s) + fatSectors * sectorSize),
      ),
      `FAT${s + 1} copy identical`,
    );
  }
  // Cluster count must be in the FAT16 range (else blkid would call it FAT12).
  const clusters = (totalSectors - reserved - fats * fatSectors - (rootEntries * 32) / sectorSize) / spc;
  assert(clusters >= 4086, `cluster count ${clusters} must be >= 4086 for FAT16`);

  const files: ParsedFile[] = [];
  let pendingLong = "";
  for (let i = 0; i < rootEntries; i++) {
    const e = img.subarray(rootDirOff + i * 32, rootDirOff + (i + 1) * 32);
    if (e.readUInt8(0) === 0x00) break;
    const attr = e.readUInt8(11);
    if (attr === 0x0f) {
      // LFN entry: collect 13 UTF-16 chars across the three slots.
      const chars: number[] = [];
      const readChars = (off: number, n: number): void => {
        for (let j = 0; j < n; j++) chars.push(e.readUInt16LE(off + j * 2));
      };
      readChars(1, 5);
      readChars(14, 6);
      readChars(28, 2);
      const seq = e.readUInt8(0);
      const piece = chars
        .slice(0, (seq & 0x40) !== 0 ? undefined : 13)
        .filter((c) => c !== 0x0000 && c !== 0xffff)
        .map((c) => String.fromCharCode(c))
        .join("");
      pendingLong = piece + pendingLong;
      continue;
    }
    const shortName = `${e.subarray(0, 8).toString("ascii").trim()}${
      e.subarray(8, 11).toString("ascii").trim() ? "." + e.subarray(8, 11).toString("ascii").trim() : ""
    }`;
    if ((attr & 0x08) !== 0) continue; // volume label entry
    const cluster = e.readUInt16LE(26);
    const size = e.readUInt32LE(28);
    const buf = Buffer.alloc(size);
    let c = cluster;
    let written = 0;
    while (size > 0 && c < 0xfff8) {
      const n = Math.min(spc * sectorSize, size - written);
      img.copy(buf, written, clusterOff(c), clusterOff(c) + n);
      written += n;
      c = fatGet(c);
    }
    assert(written === size, `chain read ${written} of ${size} for ${shortName}`);
    files.push({ longName: pendingLong || shortName, shortName, content: buf.toString("utf8") });
    pendingLong = "";
  }
  return { label, files };
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "seed-test-"));
try {
  // ---- default file set ----
  const files = defaultSeedFiles({
    vmId: "dev1",
    generation: "gen-42",
    userData: "#cloud-config\nusers:\n  - name: root\n",
  });
  const img = buildSeedImage("CIDATA", files);
  const file = path.join(tmp, "seed.img");
  const fd = fs.openSync(file, "w");
  img.write(fd);
  fs.closeSync(fd);
  const st = fs.statSync(file);
  assert(st.size === img.size, `image size ${st.size} == ${img.size}`);
  assert(st.size >= 2 * 1024 * 1024, "FAT16 minimum keeps the image >= 2 MiB");

  const parsed = readFat16(fs.readFileSync(file));
  assert(parsed.label === "CIDATA", "volume label CIDATA");
  const byName = new Map(parsed.files.map((f) => [f.longName, f]));
  assert(byName.has("user-data"), "user-data present with LFN");
  assert(byName.has("meta-data"), "meta-data present with LFN");
  assert(byName.get("user-data")!.content === "#cloud-config\nusers:\n  - name: root\n", "user-data content round-trip");
  assert(
    byName.get("meta-data")!.content.includes("instance-id: valencebox-dev1-gen-42"),
    "instance-id carries vm id + generation (rebuild separation)",
  );
  // Short names are the canonical ~n collapses (LFN carries the real name).
  const shortNames = parsed.files.map((f) => f.shortName).sort();
  assert(shortNames.includes("USER-D~1") && shortNames.includes("META-D~1"), `short names ${shortNames}`);

  // ---- multi-sector file + network-config ----
  const big = `#!/bin/sh\n${"echo x;\n".repeat(2000)}`; // > 8 KiB → multi-cluster
  const files2 = defaultSeedFiles({ vmId: "vm.2", generation: "g2", userData: big, networkConfig: "version: 1\n" });
  const img2 = buildSeedImage("CIDATA", files2);
  const file2 = path.join(tmp, "seed2.img");
  const fd2 = fs.openSync(file2, "w");
  img2.write(fd2);
  fs.closeSync(fd2);
  const parsed2 = readFat16(fs.readFileSync(file2));
  const byName2 = new Map(parsed2.files.map((f) => [f.longName, f]));
  assert(byName2.get("user-data")!.content === big, "multi-cluster content round-trip");
  assert(byName2.get("network-config")!.content === "version: 1\n", "network-config present when given");
  assert(byName2.get("meta-data")!.content.includes("local-hostname: vm-2"), "hostname sanitized from id");

  // ---- label validation ----
  let threw = false;
  try {
    buildSeedImage("bad label!", []);
  } catch {
    threw = true;
  }
  assert(threw, "invalid volume label rejected");

  console.log("ALL SEED TESTS PASSED");
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
