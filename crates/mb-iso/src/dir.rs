//! ISO 9660 directory trees: the primary one (names from Rock Ridge `NM`
//! entries when present) and each Joliet one, with where every directory
//! record lies, so that a file can be found and repointed.
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::ReadAt;

use crate::{Error, Result, SECTOR};

/// A file or directory, as one tree records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Absolute path, `/`-separated (Rock Ridge or Joliet name; else the
    /// ISO 9660 name without its version, lower-cased).
    pub path: String,
    /// Byte offset of the directory record in the image.
    pub record_at: u64,
    /// First 2048-byte sector of the data.
    pub extent: u32,
    pub size: u32,
    pub is_dir: bool,
    /// Which tree: 0 for the primary one, then each Joliet one.
    pub tree: u8,
}

/// Bounds, against malformed or hostile images.
const MAX_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 200_000;
const MAX_DIR_BYTES: u32 = 4 << 20;

/// Calls `f` for every entry of every tree (directories before their
/// contents; `.` and `..` skipped).
pub fn walk(dev: &mut impl ReadAt, image_len: u64, mut f: impl FnMut(&DirEntry)) -> Result<()> {
    let mut roots = Vec::new();
    let mut sec = vec![0u8; SECTOR as usize];
    for lba in 16..64u64 {
        if (lba + 1) * SECTOR > image_len {
            break;
        }
        dev.read_at(lba * SECTOR, &mut sec)?;
        if &sec[1..6] != b"CD001" {
            break;
        }
        let joliet = sec[0] == 2 && sec[88] == 0x25 && sec[89] == 0x2F;
        if sec[0] == 1 || joliet {
            let root = &sec[156..190];
            roots.push((
                u32::from_le_bytes(root[2..6].try_into().unwrap()),
                u32::from_le_bytes(root[10..14].try_into().unwrap()),
                joliet,
            ));
        }
        if sec[0] == 255 {
            break;
        }
    }
    if roots.is_empty() {
        return Err(Error::NotIso);
    }
    let mut count = 0usize;
    for (tree, &(extent, size, joliet)) in roots.iter().enumerate() {
        let mut seen = BTreeSet::new();
        let mut stack = vec![(String::new(), extent, size, 0usize)];
        while let Some((dir, extent, size, depth)) = stack.pop() {
            if depth > MAX_DEPTH || !seen.insert(extent) || size > MAX_DIR_BYTES {
                continue;
            }
            if u64::from(extent) * SECTOR + u64::from(size) > image_len {
                return Err(Error::Invalid("directory beyond the image"));
            }
            let mut data = vec![0u8; size as usize];
            dev.read_at(u64::from(extent) * SECTOR, &mut data)?;
            let mut subdirs = Vec::new();
            let mut pos = 0usize;
            while pos < data.len() {
                let len = data[pos] as usize;
                if len == 0 {
                    // Records do not cross sectors: on to the next one.
                    pos = (pos / SECTOR as usize + 1) * SECTOR as usize;
                    continue;
                }
                // ECMA-119 6.8.1.1: a record ends in the sector it begins
                // in (callers rewrite records in place, sector by sector).
                if len < 34
                    || pos + len > data.len()
                    || pos % SECTOR as usize + len > SECTOR as usize
                {
                    return Err(Error::Invalid("directory record"));
                }
                let r = &data[pos..pos + len];
                let name_len = r[32] as usize;
                if 33 + name_len > len {
                    return Err(Error::Invalid("directory record name"));
                }
                let raw = &r[33..33 + name_len];
                if !(name_len == 1 && raw[0] <= 1) {
                    let name = if joliet {
                        ucs2(raw)
                    } else {
                        let su = 33 + name_len + (1 - name_len % 2);
                        rock_ridge_name(&r[su.min(len)..]).unwrap_or_else(|| plain(raw))
                    };
                    let e = DirEntry {
                        path: alloc::format!("{dir}/{name}"),
                        record_at: u64::from(extent) * SECTOR + pos as u64,
                        extent: u32::from_le_bytes(r[2..6].try_into().unwrap()),
                        size: u32::from_le_bytes(r[10..14].try_into().unwrap()),
                        is_dir: r[25] & 2 != 0,
                        tree: tree as u8,
                    };
                    count += 1;
                    if count > MAX_ENTRIES {
                        return Err(Error::Invalid("too many directory entries"));
                    }
                    f(&e);
                    if e.is_dir {
                        subdirs.push((e.path, e.extent, e.size, depth + 1));
                    }
                }
                pos += len;
            }
            // Depth first, in name order.
            stack.extend(subdirs.into_iter().rev());
        }
    }
    Ok(())
}

/// An ISO 9660 identifier without its version, lower-cased.
fn plain(raw: &[u8]) -> String {
    let s: String = raw.iter().map(|&b| char::from(b)).collect();
    let s = s.split(';').next().unwrap_or("");
    let s = s.strip_suffix('.').unwrap_or(s);
    s.to_ascii_lowercase()
}

fn ucs2(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let s = String::from_utf16_lossy(&units);
    match s.rsplit_once(';') {
        Some((n, v)) if v.bytes().all(|b| b.is_ascii_digit()) => String::from(n),
        _ => s,
    }
}

/// The Rock Ridge `NM` name in a system use area (single-record names).
fn rock_ridge_name(mut su: &[u8]) -> Option<String> {
    let mut name = Vec::new();
    while su.len() >= 4 {
        let len = su[2] as usize;
        if len < 4 || len > su.len() {
            break;
        }
        if &su[..2] == b"NM" && len >= 5 {
            let flags = su[4];
            if flags & 0x06 != 0 {
                // "." or "..": not a real name.
                return None;
            }
            name.extend_from_slice(&su[5..len]);
            if flags & 1 == 0 {
                break;
            }
        }
        su = &su[len..];
    }
    (!name.is_empty()).then(|| String::from_utf8_lossy(&name).into_owned())
}

/// Rewrites the extent and size (both byte orders) of the directory record
/// at `rec` (its bytes, at least 34).
pub fn repoint(rec: &mut [u8], extent: u32, size: u32) {
    rec[2..6].copy_from_slice(&extent.to_le_bytes());
    rec[6..10].copy_from_slice(&extent.to_be_bytes());
    rec[10..14].copy_from_slice(&size.to_le_bytes());
    rec[14..18].copy_from_slice(&size.to_be_bytes());
}
