//! Cloud-init NoCloud seed image — byte-exact port of `sandbox/src/core/seed.ts`
//! (design item 26a): a pure FAT16 volume labeled CIDATA, 512 B sectors,
//! 1 sector/cluster, LFN entries for the lowercase cloud-init names.
//!
//! The only intentional input difference: the TS oracle stamps the volume
//! serial with `crypto.randomBytes(4)`; here the serial is a parameter so
//! golden tests can reproduce TS bytes exactly (the create path feeds it
//! from `/dev/urandom`).

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

const SECTOR: usize = 512;
const RESERVED_SECTORS: usize = 1;
const NUM_FATS: usize = 2;
const ROOT_ENTRIES: usize = 512;
const ROOT_DIR_SECTORS: usize = (ROOT_ENTRIES * 32) / SECTOR;
/// Below this cluster count the type heuristic says FAT12.
const MIN_FAT16_CLUSTERS: usize = 4086;

/// One seed file (long name as cloud-init expects it + UTF-8 content).
pub struct SeedFile {
    pub name: String,
    pub content: String,
}

/// The standard NoCloud file set for a VM boot generation
/// (`defaultSeedFiles`). `network_config` mirrors the TS truthiness check:
/// `None` or an empty string omits the entry.
pub fn default_seed_files(
    vm_id: &str,
    generation: &str,
    user_data: Option<&str>,
    network_config: Option<&str>,
) -> Vec<SeedFile> {
    let mut files = vec![
        SeedFile {
            name: "meta-data".to_string(),
            content: format!(
                "instance-id: valencebox-{vm_id}-{generation}\nlocal-hostname: {}\n",
                sanitize_hostname(vm_id)
            ),
        },
        SeedFile {
            name: "user-data".to_string(),
            content: user_data.unwrap_or("#cloud-config\n").to_string(),
        },
    ];
    if let Some(nc) = network_config.filter(|s| !s.is_empty()) {
        files.push(SeedFile {
            name: "network-config".to_string(),
            content: nc.to_string(),
        });
    }
    files
}

/// `id.replace(/[^a-zA-Z0-9-]/g, "-").replace(/^-+|-+$/g, "")` with the
/// `"valencebox"` fallback for the empty result.
fn sanitize_hostname(id: &str) -> String {
    let h: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let h = h.trim_matches('-').to_string();
    if h.is_empty() {
        "valencebox".to_string()
    } else {
        h
    }
}

/// The 8.3 short name (11 bytes, space padded) with the `~1` collapse.
/// The JS `toUpperCase()` is Unicode-aware, so `to_uppercase()` (not the
/// ASCII-only variant) keeps exotic names byte-identical.
fn short_name(long: &str) -> String {
    let upper = long.to_uppercase();
    let dot = upper.rfind('.');
    let (base, ext) = match dot {
        Some(d) if d > 0 => (&upper[..d], &upper[d + 1..]),
        _ => (upper.as_str(), ""),
    };
    // JS class [^A-Z0-9!#$%&'()-@^_`{}~]: the `)-@` token is a code-unit
    // RANGE (0x29..=0x40), not three literals — it admits * + , - . / : ;
    // < = > ? as well.
    let allowed = |c: char| {
        c.is_ascii_uppercase()
            || c.is_ascii_digit()
            || matches!(c, '!' | '#' | '$' | '%' | '&' | '\'' | '(')
            || ('\u{29}'..='\u{40}').contains(&c)
            || matches!(c, '^' | '_' | '`' | '{' | '}')
    };
    let mut base: String = base.chars().map(|c| if allowed(c) { c } else { '-' }).collect();
    let ext: String = ext.chars().take(3).collect();
    if base.chars().count() > 8 {
        let head: String = base.chars().take(6).collect();
        base = format!("{head}~1");
    }
    let base = format!("{:8}", base.chars().take(8).collect::<String>());
    let ext = format!("{:3}", ext.chars().take(3).collect::<String>());
    base + &ext
}

/// LFN checksum over the 11 short-name bytes (rotate-right-add).
fn lfn_checksum(short11: &str) -> u8 {
    let mut sum: u32 = 0;
    for b in short11.bytes() {
        sum = ((sum & 1) * 0x80 + (sum >> 1) + u32::from(b)) & 0xff;
    }
    sum as u8
}

/// Encode one long name into LFN entries in sequence order (the caller
/// stores them reversed, per the FAT convention). JS iterates code points
/// and keeps only `charCodeAt(0)` — for supplementary characters that is
/// the HIGH surrogate alone, which this port reproduces.
fn lfn_entries(long: &str, short11: &str) -> Vec<[u8; 32]> {
    let mut chars: Vec<u16> = long
        .chars()
        .map(|c| {
            let cp = c as u32;
            if cp > 0xFFFF {
                (0xD800 + ((cp - 0x1_0000) >> 10)) as u16
            } else {
                cp as u16
            }
        })
        .chain(std::iter::once(0x0000))
        .collect();
    const PER_ENTRY: usize = 13; // 5 + 6 + 2 UTF-16 code units
    let count = chars.len().div_ceil(PER_ENTRY);
    let checksum = lfn_checksum(short11);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mut e = [0u8; 32];
        let mut slice: Vec<u16> =
            chars.drain(..chars.len().min(PER_ENTRY)).collect();
        while slice.len() < PER_ENTRY {
            slice.push(0xffff); // pad with 0xFFFF
        }
        e[0] = (i + 1 + if i == count - 1 { 0x40 } else { 0 }) as u8;
        // slots: [1..10] chars 0-4, [14..25] chars 5-10, [28..31] chars 11-12
        let write_chars = |e: &mut [u8; 32], offset: usize, from: usize, n: usize| {
            for j in 0..n {
                let unit = slice.get(from + j).copied().unwrap_or(0xffff);
                e[offset + j * 2] = (unit & 0xff) as u8;
                e[offset + j * 2 + 1] = (unit >> 8) as u8;
            }
        };
        write_chars(&mut e, 1, 0, 5);
        e[11] = 0x0f; // attr: LFN
        e[12] = 0x00; // type (none)
        e[13] = checksum;
        write_chars(&mut e, 14, 5, 6);
        // e[26..28] stays 0x0000
        write_chars(&mut e, 28, 11, 2);
        out.push(e);
    }
    out
}

/// The built image: total size plus a sparse-friendly writer (gaps between
/// regions are seeked over, then the file is truncated to `size`).
#[derive(Debug)]
pub struct SeedImage {
    pub size: u64,
    boot: Vec<u8>,
    fat: Vec<u8>,
    fat_sectors: usize,
    root: Vec<u8>,
    data_chunks: Vec<(u64, Vec<u8>)>,
}

impl SeedImage {
    /// Write the image to `file` (opened by the caller with the final mode).
    /// Mirrors the oracle's `pwrite`-at-offset sequence + `ftruncate`.
    pub fn write_to(&self, file: &mut File) -> std::io::Result<()> {
        let mut write_at = |offset: u64, buf: &[u8]| -> std::io::Result<()> {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(buf)
        };
        write_at(0, &self.boot)?;
        for f in 0..NUM_FATS {
            write_at(((RESERVED_SECTORS + f * self.fat_sectors) * SECTOR) as u64, &self.fat)?;
        }
        write_at(((RESERVED_SECTORS + NUM_FATS * self.fat_sectors) * SECTOR) as u64, &self.root)?;
        for (offset, chunk) in &self.data_chunks {
            write_at(*offset, chunk)?;
        }
        file.flush()?;
        file.set_len(self.size)
    }
}

/// `buildSeedImage(label, files)` with the volume serial injected (see the
/// module header). Errors carry the oracle's exact messages.
pub fn build_seed_image(
    label: &str,
    files: &[SeedFile],
    volume_serial: [u8; 4],
) -> Result<SeedImage, String> {
    if label.is_empty()
        || label.len() > 11
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "seed label '{label}' not representable as a FAT volume label"
        ));
    }
    let encoded: Vec<(&SeedFile, Vec<u8>)> = files
        .iter()
        .map(|f| (f, f.content.as_bytes().to_vec()))
        .collect();
    for (f, buf) in &encoded {
        if buf.is_empty() {
            return Err(format!("seed file '{}' is empty", f.name));
        }
    }

    let spc = 1usize; // sectors per cluster
    let needed_clusters: usize = encoded.iter().map(|(_, b)| b.len().div_ceil(SECTOR)).sum();
    let clusters = needed_clusters.max(MIN_FAT16_CLUSTERS);
    let fat_sectors = ((clusters + 2) * 2).div_ceil(SECTOR);
    let total_sectors =
        RESERVED_SECTORS + NUM_FATS * fat_sectors + ROOT_DIR_SECTORS + clusters * spc;
    let data_start_sector = RESERVED_SECTORS + NUM_FATS * fat_sectors + ROOT_DIR_SECTORS;

    // ---- FAT ----
    let mut fat = vec![0u8; fat_sectors * SECTOR];
    fat[0] = 0xf8;
    fat[1] = 0xff;
    fat[2] = 0xff;
    fat[3] = 0xff;
    // Cluster N's entry lives at byte N*2 — the reserved entries FAT[0]/FAT[1]
    // already occupy bytes 0 and 2.
    let set_fat = |fat: &mut [u8], cluster: usize, next: u16| {
        fat[cluster * 2] = (next & 0xff) as u8;
        fat[cluster * 2 + 1] = (next >> 8) as u8;
    };

    // ---- root directory ----
    let mut root = vec![0u8; ROOT_DIR_SECTORS * SECTOR];
    let mut root_off = 0usize;
    let mut push_entry = |root: &mut [u8], e: &[u8; 32]| {
        root[root_off..root_off + 32].copy_from_slice(e);
        root_off += 32;
    };
    // Volume label entry.
    let mut label_entry = [0u8; 32];
    let label11 = format!("{:11}", label.chars().take(11).collect::<String>());
    label_entry[..11].copy_from_slice(label11.as_bytes());
    label_entry[11] = 0x08;
    push_entry(&mut root, &label_entry);

    // File entries with LFNs, data into sequential clusters.
    let mut next_cluster = 2usize;
    let mut data_chunks: Vec<(u64, Vec<u8>)> = Vec::new();
    for (f, buf) in &encoded {
        let short11 = short_name(&f.name);
        let file_clusters = buf.len().div_ceil(SECTOR);
        if next_cluster + file_clusters > clusters + 2 {
            return Err("seed image too small for file set".to_string());
        }
        // LFN entries are stored in reverse order on disk (the entry carrying
        // the last piece of the name comes first and holds the 0x40 bit).
        for lfn in lfn_entries(&f.name, &short11).into_iter().rev() {
            push_entry(&mut root, &lfn);
        }
        let mut de = [0u8; 32];
        de[..11].copy_from_slice(short11.as_bytes());
        de[26] = (next_cluster as u16 & 0xff) as u8; // first cluster (FAT16 low 16)
        de[27] = (next_cluster as u16 >> 8) as u8;
        let len = buf.len() as u32;
        de[28..32].copy_from_slice(&len.to_le_bytes());
        push_entry(&mut root, &de);
        for c in 0..file_clusters {
            let offset = ((data_start_sector + (next_cluster - 2 + c) * spc) * SECTOR) as u64;
            let end = ((c + 1) * SECTOR).min(buf.len());
            data_chunks.push((offset, buf[c * SECTOR..end].to_vec()));
            let next = if c == file_clusters - 1 { 0xffff } else { (next_cluster + c + 1) as u16 };
            set_fat(&mut fat, next_cluster + c, next);
        }
        next_cluster += file_clusters;
    }

    // ---- boot sector ----
    let mut boot = vec![0u8; SECTOR];
    boot[0] = 0xeb;
    boot[1] = 0x3c;
    boot[2] = 0x90;
    boot[3..11].copy_from_slice(b"MSDOS5.1");
    boot[0x0b] = (SECTOR & 0xff) as u8;
    boot[0x0c] = (SECTOR >> 8) as u8;
    boot[0x0d] = spc as u8;
    boot[0x0e] = RESERVED_SECTORS as u8;
    boot[0x0f] = 0;
    boot[0x10] = NUM_FATS as u8;
    boot[0x11] = (ROOT_ENTRIES & 0xff) as u8;
    boot[0x12] = (ROOT_ENTRIES >> 8) as u8;
    let total16 = if total_sectors < 0x10000 { total_sectors as u16 } else { 0 };
    boot[0x13..0x15].copy_from_slice(&total16.to_le_bytes());
    boot[0x15] = 0xf8;
    boot[0x16..0x18].copy_from_slice(&(fat_sectors as u16).to_le_bytes());
    // 0x1c: hidden sectors (0)
    let total32: u32 = if total_sectors >= 0x10000 { total_sectors as u32 } else { 0 };
    boot[0x20..0x24].copy_from_slice(&total32.to_le_bytes());
    boot[0x24] = 0x80; // drive number
    boot[0x26] = 0x29; // extended boot signature
    boot[0x27..0x2b].copy_from_slice(&volume_serial);
    boot[0x2b..0x36].copy_from_slice(label11.as_bytes());
    boot[0x36..0x3e].copy_from_slice(b"FAT16   ");
    boot[0x1fe] = 0x55;
    boot[0x1ff] = 0xaa;

    Ok(SeedImage {
        size: (total_sectors * SECTOR) as u64,
        boot,
        fat,
        fat_sectors,
        root,
        data_chunks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_hostname_matches_js_regex() {
        assert_eq!(sanitize_hostname("vm.test-1"), "vm-test-1");
        assert_eq!(sanitize_hostname("---"), "valencebox");
        assert_eq!(sanitize_hostname(""), "valencebox");
        assert_eq!(sanitize_hostname("a_b"), "a-b");
    }

    #[test]
    fn short_name_collapses_like_js() {
        assert_eq!(short_name("user-data"), "USER-D~1   ");
        assert_eq!(short_name("meta-data"), "META-D~1   ");
        assert_eq!(short_name("network-config"), "NETWOR~1   ");
        assert_eq!(short_name("readme.txt"), "README  TXT");
    }

    #[test]
    fn lfn_checksum_matches_known_value() {
        // Node: sum over the 11 short-name bytes of ((sum&1?0x80:0)+(sum>>1)+b)&0xff
        assert_eq!(lfn_checksum("USER-D~1   "), 0xb0);
    }

    #[test]
    fn default_files_shape() {
        let files = default_seed_files("vm1", "gen-1", None, None);
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0].content,
            "instance-id: valencebox-vm1-gen-1\nlocal-hostname: vm1\n"
        );
        assert_eq!(files[1].content, "#cloud-config\n");
        let with_net = default_seed_files("vm1", "gen-1", None, Some("x"));
        assert_eq!(with_net.len(), 3);
        let empty_net = default_seed_files("vm1", "gen-1", None, Some(""));
        assert_eq!(empty_net.len(), 2);
    }

    #[test]
    fn label_and_empty_file_gates() {
        let f = |name: &str, content: &str| SeedFile {
            name: name.to_string(),
            content: content.to_string(),
        };
        assert!(build_seed_image("CIDATA", &[f("a", "x")], [1, 2, 3, 4]).is_ok());
        assert_eq!(
            build_seed_image("TOOLONG/LABEL!", &[], [0; 4]).unwrap_err(),
            "seed label 'TOOLONG/LABEL!' not representable as a FAT volume label"
        );
        assert_eq!(
            build_seed_image("CIDATA", &[f("user-data", "")], [0; 4]).unwrap_err(),
            "seed file 'user-data' is empty"
        );
    }
}
