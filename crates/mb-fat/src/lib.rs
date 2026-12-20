//! FAT32 file system: read access with extent queries (used by the boot
//! menus to locate image files on disk), the write operations the host tool
//! needs (contiguous file creation, directories with long names, deletion)
//! and a formatter. The same shape as `mb-exfat`, for drives whose data
//! partition is FAT32 (files of at most 4 GiB − 1 byte). [`fat16`]: small
//! FAT16 volumes (the EFI system partition), written whole and read back.
//!
//! Reference: Microsoft "FAT: General Overview of On-Disk Format" (FAT32
//! file system specification, 2000) and its long file name extension.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod fat16;
mod format;
#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::{BlockDevice, Extent, ReadAt};

pub use format::{FormatOptions, default_cluster_size, format};

const MASK: u32 = 0x0FFF_FFFF;
const EOC: u32 = 0x0FFF_FFFF;
const EOC_MIN: u32 = 0x0FFF_FFF8;
const BAD: u32 = 0x0FFF_FFF7;
const ENTRY: usize = 32;
/// Bytes of FAT kept in memory at a time.
const FAT_CHUNK: u64 = 64 * 1024;
/// FAT[1] bit 27 (ClnShutBitMask): set while the volume is consistent.
const CLEAN: u32 = 0x0800_0000;
/// Largest file size FAT32 can record.
pub const MAX_FILE_SIZE: u64 = 0xFFFF_FFFF;

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_HIDDEN: u8 = 0x02;
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0F;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    NotFat32,
    NotFat16,
    Invalid(&'static str),
    NotFound,
    NotADirectory,
    IsADirectory,
    Exists,
    NoSpace,
    InvalidName,
    /// FAT32 files are smaller than 4 GiB.
    TooLarge,
    /// (Formatting) fewer than the 65525 clusters FAT32 needs.
    TooSmall,
}

impl From<mb_blockdev::Error> for Error {
    fn from(e: mb_blockdev::Error) -> Self {
        Error::Io(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::NotFat32 => f.write_str("not a FAT32 volume"),
            Error::NotFat16 => f.write_str("not a FAT16 volume"),
            Error::TooSmall => f.write_str(
                "volume too small for this FAT type and cluster size \
                 (FAT32: 65525 clusters, FAT16: 4087)",
            ),
            Error::Invalid(s) => write!(f, "corrupt FAT32 volume: {s}"),
            Error::NotFound => f.write_str("no such file or directory"),
            Error::NotADirectory => f.write_str("not a directory"),
            Error::IsADirectory => f.write_str("is a directory"),
            Error::Exists => f.write_str("file exists"),
            Error::NoSpace => f.write_str("not enough contiguous free space"),
            Error::InvalidName => f.write_str("invalid file name"),
            Error::TooLarge => f.write_str("FAT32 cannot hold files of 4 GiB or more"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// The BIOS parameter block fields FAT32 uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bpb {
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub reserved_sectors: u32,
    pub fats: u32,
    pub total_sectors: u64,
    pub fat_sectors: u32,
    pub root_cluster: u32,
    pub fsinfo_sector: u32,
    pub volume_id: u32,
    pub label: [u8; 11],
}

impl Bpb {
    pub fn parse(s: &[u8]) -> Result<Self> {
        let u16_at = |o: usize| u32::from(u16::from_le_bytes([s[o], s[o + 1]]));
        let u32_at = |o: usize| u32::from_le_bytes(s[o..o + 4].try_into().unwrap());
        if s.len() < 512 || s[510] != 0x55 || s[511] != 0xAA {
            return Err(Error::NotFat32);
        }
        let bps = u16_at(11);
        let spc = u32::from(s[13]);
        let root_entries = u16_at(17);
        let fat16 = u16_at(22);
        let total16 = u16_at(19);
        let b = Bpb {
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            reserved_sectors: u16_at(14),
            fats: u32::from(s[16]),
            total_sectors: if total16 != 0 {
                u64::from(total16)
            } else {
                u64::from(u32_at(32))
            },
            fat_sectors: u32_at(36),
            root_cluster: u32_at(44),
            fsinfo_sector: u16_at(48),
            volume_id: u32_at(67),
            label: s[71..82].try_into().unwrap(),
        };
        if !bps.is_power_of_two()
            || !(512..=4096).contains(&bps)
            || spc == 0
            || !spc.is_power_of_two()
            || b.reserved_sectors == 0
            || !(1..=2).contains(&b.fats)
            || root_entries != 0
            || fat16 != 0
            || b.fat_sectors == 0
        {
            return Err(Error::NotFat32);
        }
        if b.cluster_count() < 65_525 || b.cluster_count() > 0x0FFF_FFF5 {
            return Err(Error::NotFat32);
        }
        if u64::from(b.fat_sectors) * u64::from(bps) / 4 < u64::from(b.cluster_count()) + 2 {
            return Err(Error::Invalid("FAT smaller than the cluster count"));
        }
        if b.root_cluster < 2 || b.root_cluster > b.cluster_count() + 1 {
            return Err(Error::Invalid("root directory cluster out of range"));
        }
        Ok(b)
    }

    pub fn data_start(&self) -> u64 {
        u64::from(self.reserved_sectors) + u64::from(self.fats) * u64::from(self.fat_sectors)
    }

    pub fn cluster_count(&self) -> u32 {
        let data = self.total_sectors.saturating_sub(self.data_start());
        (data / u64::from(self.sectors_per_cluster)).min(u64::from(u32::MAX)) as u32
    }
}

/// A file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub attributes: u8,
    pub first_cluster: u32,
    /// File size (0 for directories).
    pub data_length: u64,
    /// DOS date (high 16 bits) and time (low 16 bits) of the last write.
    pub timestamp: u32,
    /// The 8.3 name as stored.
    pub short_name: [u8; 11],
    /// Volume byte offsets of each 32-byte entry (long name entries, then
    /// the short entry; empty for the root directory).
    entry_offsets: Vec<u64>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }
    pub fn is_root(&self) -> bool {
        self.entry_offsets.is_empty()
    }
}

/// A run of consecutive clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub first: u32,
    pub count: u32,
}

/// Long name entries being collected: (checksum, part count, parts, slot offsets).
type LongName = (u8, u8, Vec<Option<[u16; 13]>>, Vec<u64>);

/// Raw directory slots.
struct DirScan {
    data: Vec<u8>,
    offsets: Vec<u64>,
}

/// A mounted FAT32 volume on `D` (typically a partition [`mb_blockdev::Slice`]).
pub struct Fat32<D> {
    dev: D,
    bpb: Bpb,
    label: String,
    /// One chunk of the (first) FAT: (byte offset in the FAT, bytes, dirty).
    fat_cache: Option<(u64, Vec<u8>, bool)>,
    /// Free cluster count, once known.
    free: Option<u32>,
    /// Where to start looking for a free cluster.
    next_free: u32,
    /// Validated FSInfo sector within the reserved area, if present.
    fsinfo_sector: Option<u32>,
    fsinfo_dirty: bool,
    /// Whether FAT[1] said "cleanly unmounted" at mount.
    clean_at_mount: bool,
    /// Whether metadata changed since mount or the last sync.
    dirty_set: bool,
    /// Timestamp stamped on new entries (DOS date << 16 | DOS time).
    pub timestamp: u32,
}

impl<D> fmt::Debug for Fat32<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fat32")
            .field("bpb", &self.bpb)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

fn trim_83(b: &[u8]) -> &[u8] {
    let n = b.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
    &b[..n]
}

/// The 8.3 name as text (lower-casing per the NT case flags).
fn short_to_string(n: &[u8; 11], case: u8) -> String {
    let mut base: Vec<u8> = trim_83(&n[..8]).to_vec();
    if base.first() == Some(&0x05) {
        base[0] = 0xE5;
    }
    let mut ext: Vec<u8> = trim_83(&n[8..]).to_vec();
    if case & 0x08 != 0 {
        base.make_ascii_lowercase();
    }
    if case & 0x10 != 0 {
        ext.make_ascii_lowercase();
    }
    // OEM bytes above 0x7F: shown as Latin-1 (best effort).
    let mut s: String = base.iter().map(|&b| char::from(b)).collect();
    if !ext.is_empty() {
        s.push('.');
        s.extend(ext.iter().map(|&b| char::from(b)));
    }
    s
}

/// (DOS date, DOS time) of a timestamp; date 0 (invalid) becomes 1980-01-01.
pub(crate) fn dos_date_time(t: u32) -> (u16, u16) {
    let date = (t >> 16) as u16;
    (if date == 0 { (1 << 5) | 1 } else { date }, t as u16)
}

/// Checksum of an 8.3 name, stored in its long name entries.
pub fn lfn_checksum(n: &[u8; 11]) -> u8 {
    n.iter().fold(0u8, |s, &c| {
        ((s & 1) << 7).wrapping_add(s >> 1).wrapping_add(c)
    })
}

/// Case-insensitive name comparison (simple Unicode upper-casing).
pub fn names_equal(a: &str, b: &str) -> bool {
    let up = |s: &str| s.chars().flat_map(char::to_uppercase).collect::<String>();
    a.chars().count() == b.chars().count() && up(a) == up(b)
}

fn valid_long_name(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| (c as u32) < 0x20 || "\"*/:<>?\\|".contains(c))
}

/// `name` as an exact 8.3 name: (11 bytes, NT case flags), if it is one.
fn as_short_name(name: &str) -> Option<([u8; 11], u8)> {
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    let ok = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'()-@^_`{}~".contains(&c))
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || !ok(base) || !ok(ext) {
        return None;
    }
    // One case per part (upper, or lower via the NT flags), as Windows does.
    let case_of = |s: &str, flag: u8| -> Option<u8> {
        if s.bytes().any(|c| c.is_ascii_lowercase()) {
            if s.bytes().any(|c| c.is_ascii_uppercase()) {
                None
            } else {
                Some(flag)
            }
        } else {
            Some(0)
        }
    };
    let case = case_of(base, 0x08)? | case_of(ext, 0x10)?;
    let mut n = [b' '; 11];
    n[..base.len()].copy_from_slice(base.to_ascii_uppercase().as_bytes());
    n[8..8 + ext.len()].copy_from_slice(ext.to_ascii_uppercase().as_bytes());
    Some((n, case))
}

/// A unique 8.3 alias for a long name (`BASENA~N.EXT`).
fn short_alias(name: &str, taken: &[[u8; 11]]) -> [u8; 11] {
    let clean = |s: &str| -> Vec<u8> {
        s.chars()
            .filter(|&c| c != ' ' && c != '.')
            .map(|c| {
                let u = c.to_ascii_uppercase();
                if u.is_ascii_alphanumeric() || "!#$%&'()-@^_`{}~".contains(u) {
                    u as u8
                } else {
                    b'_'
                }
            })
            .collect()
    };
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) if !b.trim_start_matches('.').is_empty() => (clean(b), clean(e)),
        _ => (clean(name), Vec::new()),
    };
    let mut n = [b' '; 11];
    let e = &ext[..ext.len().min(3)];
    n[8..8 + e.len()].copy_from_slice(e);
    for k in 1u32.. {
        let tail = alloc::format!("~{k}");
        let keep = base.len().min(8 - tail.len());
        let mut c = n;
        c[..8].fill(b' ');
        c[..keep].copy_from_slice(&base[..keep]);
        if keep == 0 {
            c[0] = b'_';
        }
        let at = keep.max(1);
        c[at..at + tail.len()].copy_from_slice(tail.as_bytes());
        if !taken.contains(&c) {
            return c;
        }
    }
    unreachable!()
}

impl<D: BlockDevice> Fat32<D> {
    /// Mounts the volume: validates the boot sector, reads the label.
    pub fn open(mut dev: D) -> Result<Self> {
        let mut bs = vec![0u8; 512];
        dev.read_at(0, &mut bs)?;
        let bpb = Bpb::parse(&bs)?;
        if bpb.bytes_per_sector != dev.block_size() {
            return Err(Error::Invalid("sector size differs from the device's"));
        }
        if bpb.total_sectors > dev.num_blocks() {
            return Err(Error::Invalid("volume larger than its partition"));
        }
        let mut fs = Fat32 {
            dev,
            label: String::new(),
            fat_cache: None,
            free: None,
            next_free: 2,
            fsinfo_sector: None,
            fsinfo_dirty: false,
            clean_at_mount: false,
            dirty_set: false,
            timestamp: 0,
            bpb,
        };
        fs.clean_at_mount = fs.fat_entry(1)? & CLEAN != 0;
        // Free cluster hint from FSInfo (the count is recomputed when needed).
        let mut fi = vec![0u8; 512];
        let fsinfo = fs.bpb.fsinfo_sector;
        if fsinfo != 0
            && fsinfo != 0xFFFF
            && fsinfo < fs.bpb.reserved_sectors
            && fs
                .dev
                .read_at(
                    u64::from(fsinfo) * u64::from(fs.bpb.bytes_per_sector),
                    &mut fi,
                )
                .is_ok()
            && fi[..4] == 0x4161_5252u32.to_le_bytes()
            && fi[484..488] == 0x6141_7272u32.to_le_bytes()
            && fi[508..512] == 0xAA55_0000u32.to_le_bytes()
        {
            fs.fsinfo_sector = Some(fsinfo);
            let next = u32::from_le_bytes(fi[492..496].try_into().unwrap());
            if (2..=fs.bpb.cluster_count() + 1).contains(&next) {
                fs.next_free = next;
            }
        }
        fs.label = fs.read_label()?;
        Ok(fs)
    }

    fn read_label(&mut self) -> Result<String> {
        let root = self.root();
        let scan = self.scan_dir(&root)?;
        for slot in scan.data.chunks(ENTRY) {
            if slot[0] == 0 {
                break;
            }
            if slot[0] != 0xE5 && slot[11] & 0x1F == ATTR_VOLUME_ID {
                let s: String = trim_83(&slot[..11])
                    .iter()
                    .map(|&b| char::from(b))
                    .collect();
                return Ok(s);
            }
        }
        let l = trim_83(&self.bpb.label);
        Ok(if l == b"NO NAME" {
            String::new()
        } else {
            l.iter().map(|&b| char::from(b)).collect()
        })
    }

    pub fn bpb(&self) -> &Bpb {
        &self.bpb
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn device(&mut self) -> &mut D {
        &mut self.dev
    }
    pub fn into_device(self) -> D {
        self.dev
    }
    pub fn cluster_size(&self) -> u64 {
        u64::from(self.bpb.sectors_per_cluster) * u64::from(self.bpb.bytes_per_sector)
    }
    pub fn cluster_count(&self) -> u32 {
        self.bpb.cluster_count()
    }

    /// Volume byte offset of cluster `c`.
    pub fn cluster_offset(&self, c: u32) -> Result<u64> {
        if c < 2 || c > self.bpb.cluster_count() + 1 {
            return Err(Error::Invalid("cluster out of range"));
        }
        Ok(self.bpb.data_start() * u64::from(self.bpb.bytes_per_sector)
            + u64::from(c - 2) * self.cluster_size())
    }

    pub fn root(&self) -> Node {
        Node {
            name: String::new(),
            attributes: ATTR_DIRECTORY,
            first_cluster: self.bpb.root_cluster,
            data_length: 0,
            timestamp: 0,
            short_name: [b' '; 11],
            entry_offsets: Vec::new(),
        }
    }

    // ---- FAT access ----

    fn fat_bytes(&self) -> u64 {
        u64::from(self.bpb.fat_sectors) * u64::from(self.bpb.bytes_per_sector)
    }

    fn fat_base(&self, copy: u32) -> u64 {
        (u64::from(self.bpb.reserved_sectors) + u64::from(copy) * u64::from(self.bpb.fat_sectors))
            * u64::from(self.bpb.bytes_per_sector)
    }

    fn flush_fat(&mut self) -> Result<()> {
        self.flush_fat_copies(false)
    }

    /// Writes the cached FAT chunk to every FAT copy: the first one first,
    /// or (`last_first`) the first one last.
    fn flush_fat_copies(&mut self, last_first: bool) -> Result<()> {
        let mut bases: Vec<u64> = (0..self.bpb.fats).map(|c| self.fat_base(c)).collect();
        if last_first {
            bases.reverse();
        }
        if let Some((start, data, dirty)) = &mut self.fat_cache
            && *dirty
        {
            for base in bases {
                self.dev.write_at(base + *start, data)?;
            }
            *dirty = false;
        }
        Ok(())
    }

    fn fat_slot(&mut self, c: u32) -> Result<usize> {
        let off = u64::from(c) * 4;
        if off + 4 > self.fat_bytes() {
            return Err(Error::Invalid("cluster beyond the FAT"));
        }
        let start = off / FAT_CHUNK * FAT_CHUNK;
        if self.fat_cache.as_ref().is_none_or(|(s, _, _)| *s != start) {
            self.flush_fat()?;
            let len = FAT_CHUNK.min(self.fat_bytes() - start) as usize;
            let mut buf = vec![0u8; len];
            let base = self.fat_base(0);
            self.dev.read_at(base + start, &mut buf)?;
            self.fat_cache = Some((start, buf, false));
        }
        Ok((off - start) as usize)
    }

    fn fat_entry(&mut self, c: u32) -> Result<u32> {
        let i = self.fat_slot(c)?;
        let d = &self.fat_cache.as_ref().unwrap().1;
        Ok(u32::from_le_bytes(d[i..i + 4].try_into().unwrap()) & MASK)
    }

    /// Clears the clean-shutdown bit (on disk, at once) before the first
    /// metadata change, so an interrupted change makes Windows and
    /// `fsck.fat` check the volume. [`Fat32::sync`] sets it back.
    fn mark_dirty(&mut self) -> Result<()> {
        if !self.dirty_set {
            if self.clean_at_mount {
                self.set_clean_bit(false)?;
                self.flush_fat()?;
                self.dev.flush()?;
            }
            self.dirty_set = true;
        }
        Ok(())
    }

    fn set_clean_bit(&mut self, clean: bool) -> Result<()> {
        let i = self.fat_slot(1)?;
        let (_, d, dirty) = self.fat_cache.as_mut().unwrap();
        let old = u32::from_le_bytes(d[i..i + 4].try_into().unwrap());
        let new = if clean { old | CLEAN } else { old & !CLEAN };
        d[i..i + 4].copy_from_slice(&new.to_le_bytes());
        *dirty = true;
        Ok(())
    }

    /// Whether the volume was not marked cleanly unmounted when mounted.
    pub fn was_dirty(&self) -> bool {
        !self.clean_at_mount
    }

    fn set_fat_entry(&mut self, c: u32, v: u32) -> Result<()> {
        self.mark_dirty()?;
        let i = self.fat_slot(c)?;
        let (_, d, dirty) = self.fat_cache.as_mut().unwrap();
        let old = u32::from_le_bytes(d[i..i + 4].try_into().unwrap());
        d[i..i + 4].copy_from_slice(&((old & !MASK) | (v & MASK)).to_le_bytes());
        *dirty = true;
        Ok(())
    }

    fn last_cluster(&self) -> u32 {
        self.bpb.cluster_count() + 1
    }

    /// Cluster runs of a node, in file order.
    pub fn runs(&mut self, node: &Node) -> Result<Vec<Run>> {
        let limit = if node.is_dir() {
            u64::from(self.bpb.cluster_count())
        } else {
            node.data_length.div_ceil(self.cluster_size())
        };
        self.runs_limited(node.first_cluster, limit, false)
    }

    fn runs_limited(&mut self, first: u32, limit: u64, err_on_more: bool) -> Result<Vec<Run>> {
        let mut runs: Vec<Run> = Vec::new();
        let mut c = first;
        if c == 0 {
            return Ok(runs);
        }
        let mut seen = 0u64;
        let mut tortoise = c;
        let mut power = 1u64;
        let mut lam = 0u64;
        loop {
            if c < 2 || c > self.last_cluster() {
                return Err(Error::Invalid("cluster chain out of range"));
            }
            match runs.last_mut() {
                Some(r) if r.first.checked_add(r.count) == Some(c) => r.count += 1,
                _ => runs.push(Run { first: c, count: 1 }),
            }
            seen += 1;
            if seen >= limit {
                if err_on_more && self.fat_entry(c)? < EOC_MIN {
                    return Err(Error::Invalid("directory too large"));
                }
                break;
            }
            let next = self.fat_entry(c)?;
            if next >= EOC_MIN {
                break;
            }
            if next == BAD || next == 0 || seen > u64::from(self.bpb.cluster_count()) {
                return Err(Error::Invalid("broken cluster chain"));
            }
            c = next;
            if c == tortoise {
                return Err(Error::Invalid("cluster chain cycle"));
            }
            lam += 1;
            if lam == power {
                tortoise = c;
                power *= 2;
                lam = 0;
            }
        }
        Ok(runs)
    }

    /// Byte extents (relative to the volume) holding the node's data.
    pub fn extents(&mut self, node: &Node) -> Result<Vec<Extent>> {
        let cs = self.cluster_size();
        let len = if node.is_dir() {
            u64::MAX
        } else {
            node.data_length
        };
        let mut out = Vec::new();
        let mut fo = 0u64;
        for r in self.runs(node)? {
            if fo >= len {
                break;
            }
            let n = (u64::from(r.count) * cs).min(len - fo);
            out.push(Extent {
                file_offset: fo,
                disk_offset: self.cluster_offset(r.first)?,
                len: n,
            });
            fo += n;
        }
        Ok(out)
    }

    /// Reads `buf.len()` bytes of `node` at `offset` (fewer at the end).
    pub fn read(&mut self, node: &Node, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if node.is_dir() {
            return Err(Error::IsADirectory);
        }
        if offset >= node.data_length {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(node.data_length - offset) as usize;
        let mut done = 0usize;
        for e in self.extents(node)? {
            let pos = offset + done as u64;
            if done == want {
                break;
            }
            if pos >= e.file_offset + e.len || pos < e.file_offset {
                continue;
            }
            let n = ((e.file_offset + e.len - pos) as usize).min(want - done);
            self.dev.read_at(
                e.disk_offset + (pos - e.file_offset),
                &mut buf[done..done + n],
            )?;
            done += n;
        }
        Ok(done)
    }

    pub fn read_to_vec(&mut self, node: &Node) -> Result<Vec<u8>> {
        let mut v = vec![0u8; node.data_length as usize];
        let n = self.read(node, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    // ---- directories ----

    fn scan_dir(&mut self, dir: &Node) -> Result<DirScan> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        // FAT32 spec limits directories to 65,536 entries (2 MiB).
        const MAX_DIR_BYTES: u64 = 65_536 * ENTRY as u64;
        let cs = self.cluster_size();
        let limit = MAX_DIR_BYTES
            .div_ceil(cs)
            .min(u64::from(self.bpb.cluster_count()));
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for r in self.runs_limited(dir.first_cluster, limit, true)? {
            let off = self.cluster_offset(r.first)?;
            let len = u64::from(r.count) * cs;
            let mut buf = vec![0u8; len as usize];
            self.dev.read_at(off, &mut buf)?;
            offsets.extend((0..len / ENTRY as u64).map(|i| off + i * ENTRY as u64));
            data.extend_from_slice(&buf);
        }
        Ok(DirScan { data, offsets })
    }

    fn parse_dir(scan: &DirScan) -> Vec<Node> {
        let mut out = Vec::new();
        // Long name parts being collected: (checksum, expected count, parts).
        let mut lfn: Option<LongName> = None;
        for (i, s) in scan.data.chunks(ENTRY).enumerate() {
            if s[0] == 0 {
                break;
            }
            if s[0] == 0xE5 {
                lfn = None;
                continue;
            }
            let attr = s[11];
            if attr & 0x3F == ATTR_LFN {
                let seq = s[0] & 0x1F;
                if seq == 0 || seq > 20 {
                    lfn = None;
                    continue;
                }
                if s[0] & 0x40 != 0 {
                    lfn = Some((s[13], seq, vec![None; seq as usize], Vec::new()));
                }
                if let Some((sum, n, parts, offs)) = &mut lfn {
                    if *sum != s[13] || seq > *n {
                        lfn = None;
                        continue;
                    }
                    let mut u = [0u16; 13];
                    let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                    for (k, &p) in pos.iter().enumerate() {
                        u[k] = u16::from_le_bytes([s[p], s[p + 1]]);
                    }
                    parts[seq as usize - 1] = Some(u);
                    offs.push(scan.offsets[i]);
                }
                continue;
            }
            let long = lfn.take();
            if attr & ATTR_VOLUME_ID != 0 {
                continue;
            }
            let short: [u8; 11] = s[..11].try_into().unwrap();
            if short[0] == b'.' {
                continue;
            }
            let mut entry_offsets = Vec::new();
            let mut name = None;
            if let Some((sum, _, parts, offs)) = long
                && sum == lfn_checksum(&short)
                && parts.iter().all(Option::is_some)
            {
                let units: Vec<u16> = parts
                    .iter()
                    .flat_map(|p| p.unwrap())
                    .take_while(|&u| u != 0)
                    .collect();
                if let Ok(n) = String::from_utf16(&units) {
                    name = Some(n);
                    entry_offsets = offs;
                }
            }
            let name = name.unwrap_or_else(|| short_to_string(&short, s[12]));
            entry_offsets.push(scan.offsets[i]);
            let hi = u32::from(u16::from_le_bytes([s[20], s[21]]));
            let lo = u32::from(u16::from_le_bytes([s[26], s[27]]));
            out.push(Node {
                name,
                attributes: attr,
                first_cluster: (hi << 16) | lo,
                data_length: if attr & ATTR_DIRECTORY != 0 {
                    0
                } else {
                    u64::from(u32::from_le_bytes(s[28..32].try_into().unwrap()))
                },
                timestamp: (u32::from(u16::from_le_bytes([s[24], s[25]])) << 16)
                    | u32::from(u16::from_le_bytes([s[22], s[23]])),
                short_name: short,
                entry_offsets,
            });
        }
        out
    }

    /// Entries of a directory (without `.`, `..` and the volume label).
    pub fn read_dir(&mut self, dir: &Node) -> Result<Vec<Node>> {
        let scan = self.scan_dir(dir)?;
        Ok(Self::parse_dir(&scan))
    }

    pub fn names_equal(&self, a: &str, b: &str) -> bool {
        names_equal(a, b)
    }

    pub fn find(&mut self, dir: &Node, name: &str) -> Result<Node> {
        self.read_dir(dir)?
            .into_iter()
            .find(|n| names_equal(&n.name, name))
            .ok_or(Error::NotFound)
    }

    /// Looks up a `/`-separated path from the root.
    pub fn lookup(&mut self, path: &str) -> Result<Node> {
        let mut cur = self.root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !cur.is_dir() {
                return Err(Error::NotADirectory);
            }
            cur = self.find(&cur, part)?;
        }
        Ok(cur)
    }

    // ---- allocation ----

    fn count_free(&mut self) -> Result<u32> {
        if let Some(f) = self.free {
            return Ok(f);
        }
        let mut n = 0;
        for c in 2..=self.last_cluster() {
            if self.fat_entry(c)? == 0 {
                n += 1;
            }
        }
        self.free = Some(n);
        Ok(n)
    }

    /// Number of free clusters.
    pub fn free_clusters(&mut self) -> Result<u32> {
        self.count_free()
    }

    /// Largest run of contiguous free clusters, in clusters.
    pub fn largest_free_run(&mut self) -> Result<u32> {
        let (mut best, mut cur) = (0u32, 0u32);
        for c in 2..=self.last_cluster() {
            if self.fat_entry(c)? == 0 {
                cur += 1;
                best = best.max(cur);
            } else {
                cur = 0;
            }
        }
        Ok(best)
    }

    /// First run of `n` free clusters (first fit, from the start).
    /// First run of `n` free clusters whose first byte, plus `phase`, is a
    /// multiple of `align` (a power of two).
    fn find_free_run(&mut self, n: u32, phase: u64, align: u64) -> Result<u32> {
        let mut start = 2;
        let mut len = 0;
        for c in 2..=self.last_cluster() {
            if self.fat_entry(c)? == 0 {
                if len == 0 {
                    if !(phase + self.cluster_offset(c)?).is_multiple_of(align) {
                        continue;
                    }
                    start = c;
                }
                len += 1;
                if len == n {
                    return Ok(start);
                }
            } else {
                len = 0;
            }
        }
        Err(Error::NoSpace)
    }

    /// Allocates `n` contiguous clusters as one chain.
    fn alloc_contiguous(&mut self, n: u32, phase: u64, align: u64) -> Result<u32> {
        self.count_free()?;
        let first = self.find_free_run(n, phase, align)?;
        for c in first..first + n {
            let next = if c + 1 == first + n { EOC } else { c + 1 };
            self.set_fat_entry(c, next)?;
        }
        self.free = self.free.map(|f| f - n);
        self.next_free = first + n;
        self.fsinfo_dirty = true;
        Ok(first)
    }

    /// Allocates one cluster (anywhere), zeroed.
    fn alloc_zeroed(&mut self) -> Result<u32> {
        self.count_free()?;
        let mut c = self.next_free.clamp(2, self.last_cluster());
        let mut tried = 0;
        while self.fat_entry(c)? != 0 {
            tried += 1;
            if tried > self.bpb.cluster_count() {
                return Err(Error::NoSpace);
            }
            c = if c == self.last_cluster() { 2 } else { c + 1 };
        }
        self.set_fat_entry(c, EOC)?;
        self.free = self.free.map(|f| f - 1);
        self.next_free = c + 1;
        self.fsinfo_dirty = true;
        let cs = self.cluster_size() as usize;
        let off = self.cluster_offset(c)?;
        self.dev.write_at(off, &vec![0u8; cs])?;
        Ok(c)
    }

    fn free_chain(&mut self, node: &Node) -> Result<()> {
        let runs = self.runs(&Node {
            attributes: ATTR_DIRECTORY, // whole chain
            ..node.clone()
        })?;
        for r in runs {
            for c in r.first..r.first + r.count {
                self.set_fat_entry(c, 0)?;
            }
            self.free = self.free.map(|f| f + r.count);
            self.next_free = self.next_free.min(r.first);
        }
        self.fsinfo_dirty = true;
        Ok(())
    }

    // ---- writing ----

    fn dos_time(&self) -> (u16, u16) {
        dos_date_time(self.timestamp)
    }

    fn short_entry(&self, name: [u8; 11], case: u8, attr: u8, cluster: u32, size: u32) -> [u8; 32] {
        let (date, time) = self.dos_time();
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&name);
        e[11] = attr;
        e[12] = case;
        e[14..16].copy_from_slice(&time.to_le_bytes());
        e[16..18].copy_from_slice(&date.to_le_bytes());
        e[18..20].copy_from_slice(&date.to_le_bytes());
        e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        e[22..24].copy_from_slice(&time.to_le_bytes());
        e[24..26].copy_from_slice(&date.to_le_bytes());
        e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        e
    }

    /// Adds a directory entry set for `name` in `dir`.
    fn add_entry(
        &mut self,
        dir: &mut Node,
        name: &str,
        attr: u8,
        cluster: u32,
        size: u32,
    ) -> Result<Node> {
        if !valid_long_name(name) {
            return Err(Error::InvalidName);
        }
        let scan = self.scan_dir(dir)?;
        let existing = Self::parse_dir(&scan);
        if existing.iter().any(|n| names_equal(&n.name, name)) {
            return Err(Error::Exists);
        }
        let taken: Vec<[u8; 11]> = existing.iter().map(|n| n.short_name).collect();
        let (short, case, long) = match as_short_name(name) {
            Some((s, c)) if !taken.contains(&s) => (s, c, None),
            _ => (short_alias(name, &taken), 0, Some(name)),
        };
        let mut slots: Vec<[u8; 32]> = Vec::new();
        if let Some(long) = long {
            let mut units: Vec<u16> = long.encode_utf16().collect();
            if !units.len().is_multiple_of(13) {
                units.push(0);
                while !units.len().is_multiple_of(13) {
                    units.push(0xFFFF);
                }
            }
            let n = units.len() / 13;
            let sum = lfn_checksum(&short);
            let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
            for k in (0..n).rev() {
                let mut e = [0u8; 32];
                e[0] = (k as u8 + 1) | if k == n - 1 { 0x40 } else { 0 };
                e[11] = ATTR_LFN;
                e[13] = sum;
                for (j, &p) in pos.iter().enumerate() {
                    e[p..p + 2].copy_from_slice(&units[k * 13 + j].to_le_bytes());
                }
                slots.push(e);
            }
        }
        slots.push(self.short_entry(short, case, attr, cluster, size));
        // Free slots: a run of deleted entries, or the tail (from the end
        // marker on, with the deleted entries just before it).
        let need = slots.len();
        let total = scan.offsets.len();
        let slot = |i: usize| scan.data[i * ENTRY];
        let end_mark = (0..total).find(|&i| slot(i) == 0).unwrap_or(total);
        let mut tail = end_mark;
        while tail > 0 && slot(tail - 1) == 0xE5 {
            tail -= 1;
        }
        let mut start = None;
        let mut run = 0;
        for i in 0..tail {
            if slot(i) == 0xE5 {
                run += 1;
                if run == need {
                    start = Some(i + 1 - need);
                    break;
                }
            } else {
                run = 0;
            }
        }
        let write_eod = if start.is_none() && tail + need < total {
            Some(scan.offsets[tail + need])
        } else {
            None
        };
        let mut offsets: Vec<u64> = match start {
            Some(st) => scan.offsets[st..st + need].to_vec(),
            None => scan.offsets[tail..total.min(tail + need)].to_vec(),
        };
        let mut last = self.runs(dir)?.last().map(|r| r.first + r.count - 1);
        while offsets.len() < need {
            // Grow the directory by a zeroed cluster.
            let c = self.alloc_zeroed()?;
            if let Some(l) = last {
                self.set_fat_entry(l, c)?;
            }
            last = Some(c);
            let off = self.cluster_offset(c)?;
            let per = self.cluster_size() / ENTRY as u64;
            offsets.extend((0..per).map(|i| off + i * ENTRY as u64));
        }
        offsets.truncate(need);
        self.mark_dirty()?;
        // The clusters the entry points to (and the directory's new ones)
        // allocated on disk first: cut in between, they are lost (fsck
        // reclaims them), never referenced while free, which fsck "repairs"
        // into a directory starting at the root.
        self.flush_fat()?;
        if let Some(eod_off) = write_eod {
            self.dev.write_at(eod_off, &[0u8; ENTRY])?;
        }
        for (s, &off) in slots.iter().zip(&offsets) {
            self.dev.write_at(off, s)?;
        }
        Ok(Node {
            name: name.into(),
            attributes: attr,
            first_cluster: cluster,
            data_length: u64::from(size),
            timestamp: self.timestamp,
            short_name: short,
            entry_offsets: offsets,
        })
    }

    pub fn mkdir(&mut self, parent: &mut Node, name: &str) -> Result<Node> {
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        if self.find(parent, name).is_ok() {
            return Err(Error::Exists);
        }
        let c = self.alloc_zeroed()?;
        let up = if parent.is_root() {
            0
        } else {
            parent.first_cluster
        };
        let mut dot = [b' '; 11];
        dot[0] = b'.';
        let mut dotdot = dot;
        dotdot[1] = b'.';
        let off = self.cluster_offset(c)?;
        let e1 = self.short_entry(dot, 0, ATTR_DIRECTORY, c, 0);
        let e2 = self.short_entry(dotdot, 0, ATTR_DIRECTORY, up, 0);
        self.dev.write_at(off, &e1)?;
        self.dev.write_at(off + ENTRY as u64, &e2)?;
        match self.add_entry(parent, name, ATTR_DIRECTORY, c, 0) {
            Ok(n) => Ok(n),
            Err(e) => {
                self.set_fat_entry(c, 0)?;
                self.free = self.free.map(|f| f + 1);
                Err(e)
            }
        }
    }

    /// Creates every missing directory of `path`; returns the last one.
    pub fn mkdir_all(&mut self, path: &str) -> Result<Node> {
        let mut cur = self.root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            cur = match self.find(&cur, part) {
                Ok(n) if n.is_dir() => n,
                Ok(_) => return Err(Error::NotADirectory),
                Err(Error::NotFound) => self.mkdir(&mut cur, part)?,
                Err(e) => return Err(e),
            };
        }
        Ok(cur)
    }

    /// Creates a file of `size` bytes in one contiguous run of clusters
    /// (contents undefined until written).
    pub fn create_contiguous(&mut self, dir: &mut Node, name: &str, size: u64) -> Result<Node> {
        self.create_contiguous_aligned(dir, name, size, 0, 1)
    }

    /// [`Fat::create_contiguous`], with the file's first byte at a volume
    /// offset that, plus `phase`, is a multiple of `align` (a power of two):
    /// `phase` is the partition's disk offset for a disk-aligned file.
    pub fn create_contiguous_aligned(
        &mut self,
        dir: &mut Node,
        name: &str,
        size: u64,
        phase: u64,
        align: u64,
    ) -> Result<Node> {
        if size > MAX_FILE_SIZE {
            return Err(Error::TooLarge);
        }
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        if !valid_long_name(name) {
            return Err(Error::InvalidName);
        }
        if self.find(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        let n = size.div_ceil(self.cluster_size()) as u32;
        let first = if n == 0 {
            0
        } else {
            self.alloc_contiguous(n, phase, align)?
        };
        match self.add_entry(dir, name, ATTR_ARCHIVE, first, size as u32) {
            Ok(node) => Ok(node),
            Err(e) => {
                if first != 0 {
                    for c in first..first + n {
                        self.set_fat_entry(c, 0)?;
                    }
                    self.free = self.free.map(|f| f + n);
                }
                Err(e)
            }
        }
    }

    /// Writes `data` at `offset` inside the file's size.
    pub fn write(&mut self, node: &Node, offset: u64, data: &[u8]) -> Result<()> {
        if node.is_dir() {
            return Err(Error::IsADirectory);
        }
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > node.data_length)
        {
            return Err(Error::Invalid("write beyond the end of the file"));
        }
        let mut done = 0usize;
        for e in self.extents(node)? {
            let pos = offset + done as u64;
            if done == data.len() {
                break;
            }
            if pos >= e.file_offset + e.len || pos < e.file_offset {
                continue;
            }
            let n = ((e.file_offset + e.len - pos) as usize).min(data.len() - done);
            self.dev
                .write_at(e.disk_offset + (pos - e.file_offset), &data[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    /// Creates a contiguous file and fills it with `data`.
    pub fn write_file(&mut self, dir: &mut Node, name: &str, data: &[u8]) -> Result<Node> {
        let node = self.create_contiguous(dir, name, data.len() as u64)?;
        self.write(&node, 0, data)?;
        Ok(node)
    }

    /// Deletes a file or an empty directory.
    pub fn remove(&mut self, node: &Node) -> Result<()> {
        if node.is_root() {
            return Err(Error::Invalid("cannot remove the root directory"));
        }
        if node.is_dir() && !self.read_dir(node)?.is_empty() {
            return Err(Error::Invalid("directory not empty"));
        }
        // Entries first, as in exFAT: interrupted, this leaks clusters.
        self.delete_entries(node)?;
        if node.first_cluster != 0 {
            self.count_free()?;
            self.free_chain(node)?;
        }
        Ok(())
    }

    /// Gives `target` the content of `src` (another file, written in full)
    /// and deletes `src`'s entries; `target`'s old clusters are freed. The
    /// switch is one write of `target`'s short entry (first cluster and
    /// size): interrupted at any point, `target` has its old or its new
    /// content, with at worst `src` partly deleted or clusters leaked (the
    /// volume marked dirty).
    pub fn replace_contents(&mut self, target: &mut Node, src: &Node) -> Result<()> {
        if target.is_dir() || src.is_dir() {
            return Err(Error::IsADirectory);
        }
        if target.is_root() || src.is_root() || target.entry_offsets == src.entry_offsets {
            return Err(Error::Invalid("replace_contents needs two files"));
        }
        let size = u32::try_from(src.data_length).map_err(|_| Error::TooLarge)?;
        let old = target.clone();
        let at = *target.entry_offsets.last().unwrap();
        let mut e = [0u8; 32];
        self.dev.read_at(at, &mut e)?;
        e[20..22].copy_from_slice(&((src.first_cluster >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&(src.first_cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        // `src`'s entries go first: cut after that, its clusters are lost
        // (fsck reclaims them) but never shared by two files, which a later
        // removal of a leftover `src` would free under `target`.
        self.flush_fat()?;
        self.delete_entries(src)?;
        self.dev.write_at(at, &e)?;
        target.first_cluster = src.first_cluster;
        target.data_length = src.data_length;
        target.timestamp = src.timestamp;
        if old.first_cluster != 0 {
            self.count_free()?;
            self.free_chain(&old)?;
        }
        Ok(())
    }

    /// Marks the node's directory entries deleted.
    fn delete_entries(&mut self, node: &Node) -> Result<()> {
        self.mark_dirty()?;
        for &off in &node.entry_offsets {
            self.dev.write_at(off, &[0xE5])?;
        }
        Ok(())
    }

    /// The smallest size, in bytes, the volume can be shrunk to: up to its
    /// last allocated cluster, and at least the 65525 clusters of FAT32.
    pub fn min_size(&mut self) -> Result<u64> {
        let mut last = 1;
        for c in (2..=self.last_cluster()).rev() {
            if self.fat_entry(c)? != 0 {
                last = c;
                break;
            }
        }
        let count = (last - 1).max(65_525);
        Ok(
            (self.bpb.data_start() + u64::from(count) * u64::from(self.bpb.sectors_per_cluster))
                * u64::from(self.bpb.bytes_per_sector),
        )
    }

    /// Shrinks the volume to at most `max_bytes` (whole clusters), keeping
    /// every allocated cluster where it is. Only TotSec32 changes (boot
    /// sector and its backup; the FATs keep their size) and FSInfo's free
    /// count becomes unknown. Returns the new size in bytes.
    pub fn shrink(&mut self, max_bytes: u64) -> Result<u64> {
        self.sync()?;
        if self.fat_entry(1)? & CLEAN == 0 {
            return Err(Error::Invalid(
                "volume not cleanly unmounted (repair it first: chkdsk or fsck.fat)",
            ));
        }
        if max_bytes < self.min_size()? {
            return Err(Error::Invalid("clusters in use beyond the new end"));
        }
        let bps = u64::from(self.bpb.bytes_per_sector);
        let spc = u64::from(self.bpb.sectors_per_cluster);
        let count = ((max_bytes / bps - self.bpb.data_start()) / spc)
            .min(u64::from(self.bpb.cluster_count()));
        let total = self.bpb.data_start() + count * spc;
        let total32 = u32::try_from(total).map_err(|_| Error::Invalid("volume too large"))?;
        let mut boot = vec![0u8; 512];
        self.dev.read_at(0, &mut boot)?;
        let backup = u64::from(u16::from_le_bytes([boot[50], boot[51]]));
        let reserved = u64::from(self.bpb.reserved_sectors);
        let mut sectors = vec![0];
        if backup != 0 && backup < reserved {
            sectors.push(backup);
        }
        for &sector in sectors.iter().rev() {
            let mut b = vec![0u8; 512];
            self.dev.read_at(sector * bps, &mut b)?;
            if Bpb::parse(&b).is_ok() {
                b[32..36].copy_from_slice(&total32.to_le_bytes());
                self.dev.write_at(sector * bps, &b)?;
            }
        }
        self.bpb.total_sectors = total;
        // FSInfo (and its backup after the backup boot sector).
        let mut infos = Vec::new();
        if let Some(fsinfo) = self.fsinfo_sector {
            let fsinfo = u64::from(fsinfo);
            infos.push(fsinfo);
            if backup != 0 && backup.saturating_add(fsinfo) < reserved {
                infos.push(backup + fsinfo);
            }
        }
        let next = self.next_free.clamp(2, self.last_cluster());
        for at in infos {
            let mut fi = vec![0u8; 512];
            self.dev.read_at(at * bps, &mut fi)?;
            if fi[..4] == 0x4161_5252u32.to_le_bytes()
                && fi[484..488] == 0x6141_7272u32.to_le_bytes()
                && fi[508..512] == 0xAA55_0000u32.to_le_bytes()
            {
                fi[488..492].copy_from_slice(&u32::MAX.to_le_bytes());
                fi[492..496].copy_from_slice(&next.to_le_bytes());
                self.dev.write_at(at * bps, &fi)?;
            }
        }
        self.free = None;
        self.next_free = next;
        self.dev.flush()?;
        Ok(total * bps)
    }

    /// Writes the cached FAT and FSInfo, and flushes the device.
    pub fn sync(&mut self) -> Result<()> {
        self.flush_fat()?;
        if self.fsinfo_dirty
            && let Some(fsinfo) = self.fsinfo_sector
        {
            let bps = u64::from(self.bpb.bytes_per_sector);
            let at = u64::from(fsinfo) * bps;
            let free = self.free.unwrap_or(u32::MAX);
            let next = self.next_free.clamp(2, self.last_cluster());
            self.dev.write_at(at + 488, &free.to_le_bytes())?;
            self.dev.write_at(at + 492, &next.to_le_bytes())?;
            self.fsinfo_dirty = false;
        }
        self.dev.flush()?;
        if self.dirty_set {
            // Consistent again; a volume dirty at mount stays dirty. The
            // first FAT, which fsck and Windows read the bit from, last: a
            // power cut in between leaves the volume dirty, never "clean"
            // with differing FAT copies.
            if self.clean_at_mount {
                self.set_clean_bit(true)?;
                self.flush_fat_copies(true)?;
                self.dev.flush()?;
            }
            self.dirty_set = false;
        }
        Ok(())
    }

    /// Whether cluster `c` is free in the FAT.
    pub fn cluster_is_free(&mut self, c: u32) -> Result<bool> {
        if c < 2 || c > self.last_cluster() {
            return Err(Error::Invalid("cluster out of range"));
        }
        Ok(self.fat_entry(c)? == 0)
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use mb_blockdev::RamDevice;

    #[test]
    fn fsinfo_disabled_does_not_overwrite_sector_65535() {
        let mut dev = RamDevice::zeroed(512, 70_000);
        format(
            &mut dev,
            &FormatOptions {
                cluster_size: Some(512),
                ..Default::default()
            },
        )
        .unwrap();
        // Set BPB_FSInfo = 0xFFFF (disabled) and place a sentinel at sector 65535.
        dev.write_at(48, &0xFFFFu16.to_le_bytes()).unwrap();
        let sentinel = [0xABu8; 512];
        dev.write_blocks(65535, &sentinel).unwrap();
        let mut fs = Fat32::open(dev).unwrap();
        let mut root = fs.root();
        fs.write_file(&mut root, "test.txt", b"hello").unwrap();
        fs.sync().unwrap();
        let mut after = [0u8; 512];
        fs.device().read_blocks(65535, &mut after).unwrap();
        assert_eq!(after, sentinel);
    }

    #[test]
    fn add_entry_preserves_eod_over_stale_bytes() {
        let mut dev = RamDevice::zeroed(512, 70_000);
        format(
            &mut dev,
            &FormatOptions {
                cluster_size: Some(512),
                ..Default::default()
            },
        )
        .unwrap();
        let mut fs = Fat32::open(dev).unwrap();
        let root_off = fs.cluster_offset(fs.bpb.root_cluster).unwrap();
        // Place a fake non-zero directory entry in slot 2 after the EOD at slot 1.
        let mut ghost = [0u8; 32];
        ghost[..11].copy_from_slice(b"GHOST   TXT");
        ghost[11] = ATTR_ARCHIVE;
        fs.device().write_at(root_off + 2 * 32, &ghost).unwrap();
        let mut root = fs.root();
        fs.write_file(&mut root, "a.txt", b"1").unwrap();
        let names: Vec<String> = fs
            .read_dir(&root)
            .unwrap()
            .into_iter()
            .map(|n| n.name)
            .collect();
        assert_eq!(names, vec!["a.txt"]);
    }
}
