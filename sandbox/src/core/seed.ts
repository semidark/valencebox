// Cloud-init NoCloud seed image — a pure-Node FAT16 volume labeled CIDATA
// (design item 26a decision: vfat CIDATA attached as virtio-blk index 2; the
// seedfrom URL is infeasible under strict-only because the guest has no boot
// network). No host tooling is assumed ("Bundle, don't assume"): the image is
// written byte-exactly here, ~2 MB apparent size, sparse on POSIX.
//
// Layout (FAT16, 512 B sectors, 1 sector/cluster):
//   [boot sector][FAT1][FAT2][root dir 512 entries][data clusters...]
// Files are stored with long-file-name entries (cloud-init looks up the exact
// lowercase names `user-data` / `meta-data` / `network-config`, which do not
// fit 8.3), plus their canonical short names.
//
// The seed must never shift the guest's fixed device names: attachment is at
// virtio-blk index 2 (after root /dev/vda and workspace /dev/vdb) — see
// item 27 — and NoCloud discovers it by the CIDATA label.

import * as crypto from "crypto";
import * as fs from "fs";

const SECTOR = 512;
const RESERVED_SECTORS = 1;
const NUM_FATS = 2;
const ROOT_ENTRIES = 512;
const ROOT_DIR_SECTORS = (ROOT_ENTRIES * 32) / SECTOR;
const MIN_FAT16_CLUSTERS = 4086; // below this, the type heuristic says FAT12

export interface SeedFile {
  /** Long file name as cloud-init expects it (lowercase, e.g. "user-data"). */
  name: string;
  content: string;
}

/** Build the standard NoCloud file set for a VM boot generation. */
export function defaultSeedFiles(opts: {
  vmId: string;
  generation: string;
  userData?: string;
  networkConfig?: string;
}): SeedFile[] {
  const files: SeedFile[] = [
    {
      name: "meta-data",
      content:
        `instance-id: valencebox-${opts.vmId}-${opts.generation}\n` +
        `local-hostname: ${sanitizeHostname(opts.vmId)}\n`,
    },
    {
      name: "user-data",
      content: opts.userData ?? "#cloud-config\n",
    },
  ];
  if (opts.networkConfig) {
    files.push({ name: "network-config", content: opts.networkConfig });
  }
  return files;
}

function sanitizeHostname(id: string): string {
  const h = id.replace(/[^a-zA-Z0-9-]/g, "-").replace(/^-+|-+$/g, "");
  return h.length > 0 ? h : "valencebox";
}

/** 11-byte short name (8.3, space padded) for a long name, with ~n collapse. */
function shortName(long: string): string {
  const upper = long.toUpperCase();
  const dot = upper.lastIndexOf(".");
  let base = dot > 0 ? upper.slice(0, dot) : upper;
  let ext = dot > 0 ? upper.slice(dot + 1) : "";
  base = base.replace(/[^A-Z0-9!#$%&'()-@^_`{}~]/g, "-");
  ext = ext.slice(0, 3);
  if (base.length > 8) base = `${base.slice(0, 6)}~1`;
  return base.padEnd(8, " ").slice(0, 8) + ext.padEnd(3, " ").slice(0, 3);
}

function lfnChecksum(short11: string): number {
  let sum = 0;
  for (const b of Buffer.from(short11, "ascii")) {
    sum = ((sum & 1) === 1 ? 0x80 : 0) + (sum >> 1) + b;
    sum &= 0xff;
  }
  return sum;
}

/** Encode one long name into LFN entries (sequence order 1..count; the
 * caller stores them reversed, per the FAT convention). */
function lfnEntries(long: string, short11: string): Buffer[] {
  const chars: number[] = [];
  for (const ch of long) chars.push(ch.charCodeAt(0));
  chars.push(0x0000); // NUL terminator
  const perEntry = 13; // 5 + 6 + 2 UTF-16 code units
  const count = Math.ceil(chars.length / perEntry);
  const out: Buffer[] = [];
  const checksum = lfnChecksum(short11);
  for (let i = 0; i < count; i++) {
    const e = Buffer.alloc(32);
    const slice = chars.slice(i * perEntry, (i + 1) * perEntry);
    while (slice.length < perEntry) slice.push(0xffff); // pad with 0xFFFF
    e.writeUInt8(i + 1 + (i === count - 1 ? 0x40 : 0), 0);
    // slots: [1..10] chars 0-4, [14..25] chars 5-10, [28..31] chars 11-12
    const writeChars = (offset: number, from: number, n: number): void => {
      for (let j = 0; j < n; j++) e.writeUInt16LE(slice[from + j] ?? 0xffff, offset + j * 2);
    };
    writeChars(1, 0, 5);
    e.writeUInt8(0x0f, 11); // attr: LFN
    e.writeUInt8(0x00, 12); // type (none)
    e.writeUInt8(checksum, 13);
    writeChars(14, 5, 6);
    e.writeUInt16LE(0x0000, 26);
    writeChars(28, 11, 2);
    out.push(e);
  }
  return out;
}

export interface SeedImage {
  /** Total image size in bytes. */
  size: number;
  /** Write the image to `fd` (sparse-friendly: gaps are seeked over). */
  write(fd: number): void;
}

export function buildSeedImage(label: string, files: SeedFile[]): SeedImage {
  if (!/^[A-Za-z0-9_-]{1,11}$/.test(label)) {
    throw new Error(`seed label '${label}' not representable as a FAT volume label`);
  }
  const encoded = files.map((f) => ({ ...f, buf: Buffer.from(f.content, "utf8") }));
  for (const f of encoded) {
    if (f.buf.length === 0) throw new Error(`seed file '${f.name}' is empty`);
  }

  const spc = 1; // sectors per cluster
  const neededClusters = encoded.reduce((n, f) => n + Math.ceil(f.buf.length / SECTOR), 0);
  const clusters = Math.max(MIN_FAT16_CLUSTERS, neededClusters);
  const fatSectors = Math.ceil(((clusters + 2) * 2) / SECTOR);
  const totalSectors = RESERVED_SECTORS + NUM_FATS * fatSectors + ROOT_DIR_SECTORS + clusters * spc;
  const dataStartSector = RESERVED_SECTORS + NUM_FATS * fatSectors + ROOT_DIR_SECTORS;

  // ---- FAT ----
  const fat = Buffer.alloc(fatSectors * SECTOR);
  fat.writeUInt16LE(0xfff8, 0); // media (0xF8 fixed)
  fat.writeUInt16LE(0xffff, 2);
  // Cluster N's entry lives at byte N*2 — the reserved entries FAT[0]/FAT[1]
  // already occupy bytes 0 and 2.
  const setFat = (cluster: number, next: number): void => {
    fat.writeUInt16LE(next, cluster * 2);
  };

  // ---- root directory ----
  const root = Buffer.alloc(ROOT_DIR_SECTORS * SECTOR);
  let rootOff = 0;
  const pushEntry = (e: Buffer): void => {
    e.copy(root, rootOff);
    rootOff += 32;
  };
  // Volume label entry.
  const labelEntry = Buffer.alloc(32);
  labelEntry.write(label.padEnd(11, " ").slice(0, 11), 0, "ascii");
  labelEntry.writeUInt8(0x08, 11);
  pushEntry(labelEntry);

  // File entries with LFNs, data into sequential clusters.
  let nextCluster = 2;
  const dataChunks: Array<{ offset: number; buf: Buffer }> = [];
  for (const f of encoded) {
    const short11 = shortName(f.name);
    const fileClusters = Math.ceil(f.buf.length / SECTOR);
    if (nextCluster + fileClusters > clusters + 2) {
      throw new Error("seed image too small for file set");
    }
    // LFN entries are stored in reverse order on disk (the entry carrying
    // the last piece of the name comes first and holds the 0x40 bit).
    for (const lfn of lfnEntries(f.name, short11).reverse()) pushEntry(lfn);
    const de = Buffer.alloc(32);
    de.write(short11, 0, "ascii");
    de.writeUInt16LE(nextCluster, 26); // first cluster (low 16; FAT16 has no high)
    de.writeUInt32LE(f.buf.length, 28);
    pushEntry(de);
    for (let c = 0; c < fileClusters; c++) {
      const offset = (dataStartSector + (nextCluster - 2 + c) * spc) * SECTOR;
      dataChunks.push({ offset, buf: f.buf.subarray(c * SECTOR, (c + 1) * SECTOR) });
      setFat(nextCluster + c, c === fileClusters - 1 ? 0xffff : nextCluster + c + 1);
    }
    nextCluster += fileClusters;
  }

  // ---- boot sector ----
  const boot = Buffer.alloc(SECTOR);
  boot.writeUInt8(0xeb, 0);
  boot.writeUInt8(0x3c, 1);
  boot.writeUInt8(0x90, 2);
  boot.write("MSDOS5.1", 3, "ascii");
  boot.writeUInt16LE(SECTOR, 0x0b);
  boot.writeUInt8(spc, 0x0d);
  boot.writeUInt16LE(RESERVED_SECTORS, 0x0e);
  boot.writeUInt8(NUM_FATS, 0x10);
  boot.writeUInt16LE(ROOT_ENTRIES, 0x11);
  boot.writeUInt16LE(totalSectors < 0x10000 ? totalSectors : 0, 0x13);
  boot.writeUInt8(0xf8, 0x15);
  boot.writeUInt16LE(fatSectors, 0x16);
  boot.writeUInt32LE(0, 0x1c); // hidden sectors
  boot.writeUInt32LE(totalSectors >= 0x10000 ? totalSectors : 0, 0x20);
  boot.writeUInt8(0x80, 0x24); // drive number
  boot.writeUInt8(0x29, 0x26); // extended boot signature
  crypto.randomBytes(4).copy(boot, 0x27); // volume serial
  boot.write(label.padEnd(11, " ").slice(0, 11), 0x2b, "ascii");
  boot.write("FAT16   ", 0x36, "ascii");
  boot.writeUInt16LE(0xaa55, 0x1fe);

  const size = totalSectors * SECTOR;
  return {
    size,
    write(fd: number): void {
      fsWriteAt(fd, boot, 0);
      for (let f = 0; f < NUM_FATS; f++) {
        fsWriteAt(fd, fat, (RESERVED_SECTORS + f * fatSectors) * SECTOR);
      }
      fsWriteAt(fd, root, (RESERVED_SECTORS + NUM_FATS * fatSectors) * SECTOR);
      for (const chunk of dataChunks) fsWriteAt(fd, chunk.buf, chunk.offset);
      fsTruncate(fd, size);
    },
  };
}

function fsWriteAt(fd: number, buf: Buffer, position: number): void {
  let written = 0;
  while (written < buf.length) {
    written += fs.writeSync(fd, buf, written, buf.length - written, position + written);
  }
}

function fsTruncate(fd: number, size: number): void {
  fs.ftruncateSync(fd, size);
}
