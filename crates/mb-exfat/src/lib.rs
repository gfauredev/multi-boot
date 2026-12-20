//! exFAT file system: read access with extent queries (used by the firmware
//! to locate image files on disk), plus the write operations the host tool
//! needs (contiguous file creation, directories, deletion) and a formatter.
//!
//! Reference: Microsoft "exFAT file system specification" (2019).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod boot;
pub mod entry;
mod format;
pub mod upcase;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::{BlockDevice, Extent, ReadAt};

use boot::{BootSector, FLAG_VOLUME_DIRTY};
use entry::*;
pub use format::{FormatOptions, Layout, default_cluster_size, format, layout};

const EOC: u32 = 0xFFFF_FFFF;
/// Bytes of the FAT cached at a time.
const FAT_CHUNK: u64 = 64 * 1024;
const BAD: u32 = 0xFFFF_FFF7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    NotExfat,
    Invalid(&'static str),
    NotFound,
    NotADirectory,
    IsADirectory,
    Exists,
    NoSpace,
    InvalidName,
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
            Error::NotExfat => f.write_str("not an exFAT volume"),
            Error::Invalid(s) => write!(f, "corrupt exFAT volume: {s}"),
            Error::NotFound => f.write_str("no such file or directory"),
            Error::NotADirectory => f.write_str("not a directory"),
            Error::IsADirectory => f.write_str("is a directory"),
            Error::Exists => f.write_str("file exists"),
            Error::NoSpace => f.write_str("not enough contiguous free space"),
            Error::InvalidName => f.write_str("invalid file name"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub attributes: u16,
    pub first_cluster: u32,
    pub data_length: u64,
    pub valid_data_length: u64,
    pub no_fat_chain: bool,
    pub timestamp: u32,
    /// Volume byte offsets of each 32-byte entry of the set (empty for root).
    entry_offsets: Vec<u64>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }
    pub fn is_root(&self) -> bool {
        self.entry_offsets.is_empty()
    }
    fn info(&self) -> SetInfo {
        SetInfo {
            name: self.name.clone(),
            attributes: self.attributes,
            first_cluster: self.first_cluster,
            data_length: self.data_length,
            valid_data_length: self.valid_data_length,
            no_fat_chain: self.no_fat_chain,
            timestamp: self.timestamp,
        }
    }
}

/// A run of consecutive clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub first: u32,
    pub count: u32,
}

/// Directory entry slot bookkeeping.
struct DirScan {
    /// Raw directory bytes.
    data: Vec<u8>,
    /// Volume byte offset of each 32-byte slot.
    offsets: Vec<u64>,
}

/// A mounted exFAT volume on `D` (typically a partition [`mb_blockdev::Slice`]).
pub struct ExFat<D> {
    dev: D,
    bs: BootSector,
    upcase: Vec<u16>,
    label: String,
    bitmap_cluster: u32,
    bitmap_len: u64,
    /// Lazily loaded allocation bitmap (write operations only).
    bitmap: Option<Vec<u8>>,
    /// One chunk of the FAT: (byte offset in the FAT, bytes, dirty).
    /// Changes are written back on a chunk change and by [`ExFat::sync`].
    fat_cache: Option<(u64, Vec<u8>, bool)>,
    dirty_set: bool,
    /// Timestamp stamped on new entries.
    pub timestamp: u32,
}

impl<D> fmt::Debug for ExFat<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExFat")
            .field("boot", &self.bs)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl<D: BlockDevice> ExFat<D> {
    /// Mounts the volume: validates the boot sector and loads the up-case table.
    pub fn open(mut dev: D) -> Result<Self> {
        let mut b = vec![0u8; 512];
        dev.read_at(0, &mut b)?;
        let bs = BootSector::parse(&b)?;
        let ss = 1usize << bs.sector_shift;
        if bs
            .volume_length
            .checked_mul(ss as u64)
            .is_none_or(|v| v > dev.size())
        {
            return Err(Error::Invalid("volume larger than its partition"));
        }
        if !boot::verify_region(&mut dev, ss, 0)? {
            return Err(Error::Invalid("boot region checksum"));
        }
        let mut fs = ExFat {
            dev,
            bs,
            upcase: upcase::identity(),
            label: String::new(),
            bitmap_cluster: 0,
            bitmap_len: 0,
            bitmap: None,
            fat_cache: None,
            dirty_set: false,
            timestamp: entry::timestamp(2026, 1, 1, 0, 0, 0),
        };
        let root = fs.root();
        let scan = fs.scan_dir(&root)?;
        let mut upcase_loc = None;
        for slot in scan.data.chunks_exact(ENTRY) {
            match slot[0] {
                T_END => break,
                T_BITMAP if fs.bitmap_cluster == 0 => {
                    fs.bitmap_cluster = u32::from_le_bytes(slot[20..24].try_into().unwrap());
                    fs.bitmap_len = u64::from_le_bytes(slot[24..32].try_into().unwrap());
                }
                T_UPCASE => {
                    upcase_loc = Some((
                        u32::from_le_bytes(slot[4..8].try_into().unwrap()),
                        u32::from_le_bytes(slot[20..24].try_into().unwrap()),
                        u64::from_le_bytes(slot[24..32].try_into().unwrap()),
                    ));
                }
                T_LABEL => {
                    let n = (slot[1] as usize).min(11);
                    let units: Vec<u16> = (0..n)
                        .map(|j| u16::from_le_bytes([slot[2 + 2 * j], slot[3 + 2 * j]]))
                        .collect();
                    fs.label = String::from_utf16_lossy(&units);
                }
                _ => {}
            }
        }
        if fs.bitmap_cluster < 2 {
            return Err(Error::Invalid("missing allocation bitmap"));
        }
        let (expected_ck, uc, ulen) = upcase_loc.ok_or(Error::Invalid("missing up-case table"))?;
        if ulen == 0 || ulen > 0x20000 || uc < 2 {
            return Err(Error::Invalid("up-case table size"));
        }
        let upcase_node = Node {
            name: String::new(),
            attributes: 0,
            first_cluster: uc,
            data_length: ulen,
            valid_data_length: ulen,
            no_fat_chain: false,
            timestamp: 0,
            entry_offsets: vec![0],
        };
        let table = fs.read_to_vec(&upcase_node)?;
        if upcase::checksum(&table) != expected_ck {
            return Err(Error::Invalid("up-case table checksum"));
        }
        fs.upcase = upcase::decompress(&table);
        Ok(fs)
    }

    pub fn boot_sector(&self) -> &BootSector {
        &self.bs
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
        1u64 << (self.bs.sector_shift + self.bs.cluster_shift)
    }
    /// Volume byte offset of the first byte of cluster `c`.
    pub fn cluster_offset(&self, c: u32) -> Result<u64> {
        if c < 2 || c - 2 >= self.bs.cluster_count {
            return Err(Error::Invalid("cluster out of range"));
        }
        Ok(
            (u64::from(self.bs.cluster_heap_offset) << self.bs.sector_shift)
                + u64::from(c - 2) * self.cluster_size(),
        )
    }

    pub fn root(&self) -> Node {
        Node {
            name: String::new(),
            attributes: ATTR_DIRECTORY,
            first_cluster: self.bs.root_cluster,
            data_length: 0, // determined by the FAT chain
            valid_data_length: 0,
            no_fat_chain: false,
            timestamp: 0,
            entry_offsets: Vec::new(),
        }
    }

    fn fat_bytes(&self) -> u64 {
        u64::from(self.bs.fat_length) << self.bs.sector_shift
    }

    fn fat_base(&self) -> u64 {
        u64::from(self.bs.fat_offset) << self.bs.sector_shift
    }

    /// Writes the cached FAT chunk back if it changed.
    fn flush_fat(&mut self) -> Result<()> {
        let base = self.fat_base();
        if let Some((start, data, dirty)) = &mut self.fat_cache
            && *dirty
        {
            self.dev.write_at(base + *start, data)?;
            *dirty = false;
        }
        Ok(())
    }

    /// Loads the chunk holding entry `c`; returns its index in the chunk.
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
            self.dev.read_at(self.fat_base() + start, &mut buf)?;
            self.fat_cache = Some((start, buf, false));
        }
        Ok((off - start) as usize)
    }

    fn fat_entry(&mut self, c: u32) -> Result<u32> {
        let i = self.fat_slot(c)?;
        let d = &self.fat_cache.as_ref().unwrap().1;
        Ok(u32::from_le_bytes(d[i..i + 4].try_into().unwrap()))
    }

    fn set_fat_entry(&mut self, c: u32, v: u32) -> Result<()> {
        self.mark_dirty()?;
        let i = self.fat_slot(c)?;
        let (_, d, dirty) = self.fat_cache.as_mut().unwrap();
        d[i..i + 4].copy_from_slice(&v.to_le_bytes());
        *dirty = true;
        Ok(())
    }

    /// Cluster runs of a node, following the FAT unless `NoFatChain` is set.
    pub fn runs(&mut self, node: &Node) -> Result<Vec<Run>> {
        let cs = self.cluster_size();
        let mut runs: Vec<Run> = Vec::new();
        if node.first_cluster == 0 {
            return Ok(runs);
        }
        if node.no_fat_chain {
            if node.first_cluster < 2 {
                return Err(Error::Invalid("cluster out of range"));
            }
            let n = node.data_length.div_ceil(cs);
            let n = u32::try_from(n).map_err(|_| Error::Invalid("file too large"))?;
            if u64::from(node.first_cluster - 2) + u64::from(n) > u64::from(self.bs.cluster_count) {
                return Err(Error::Invalid("contiguous file beyond end of heap"));
            }
            runs.push(Run {
                first: node.first_cluster,
                count: n,
            });
            return Ok(runs);
        }
        // exFAT spec §6.2.1.2 caps directories at 256 MiB.
        const MAX_DIR_BYTES: u64 = 256 << 20;
        let limit = if node.is_root() {
            MAX_DIR_BYTES
                .div_ceil(cs)
                .min(u64::from(self.bs.cluster_count))
        } else if node.is_dir() {
            node.data_length.min(MAX_DIR_BYTES).div_ceil(cs)
        } else {
            node.data_length.div_ceil(cs)
        };
        let mut c = node.first_cluster;
        let mut seen = 0u64;
        let mut tortoise = c;
        let mut power = 1u64;
        let mut lam = 0u64;
        loop {
            if c < 2 || c - 2 >= self.bs.cluster_count {
                return Err(Error::Invalid("broken cluster chain"));
            }
            match runs.last_mut() {
                Some(r) if r.first.checked_add(r.count) == Some(c) => r.count += 1,
                _ => runs.push(Run { first: c, count: 1 }),
            }
            seen += 1;
            if seen >= limit {
                if node.is_root() && self.fat_entry(c)? != EOC {
                    return Err(Error::Invalid("directory too large"));
                }
                break;
            }
            let next = self.fat_entry(c)?;
            if next == EOC {
                break;
            }
            if next >= BAD || seen > u64::from(self.bs.cluster_count) {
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

    /// Byte extents (relative to the volume) holding the node's valid data.
    pub fn extents(&mut self, node: &Node) -> Result<Vec<Extent>> {
        let cs = self.cluster_size();
        let len = if node.is_root() {
            u64::MAX
        } else {
            node.valid_data_length.min(node.data_length)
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

    /// Reads `buf.len()` bytes of `node` at `offset` (zero past valid data).
    pub fn read(&mut self, node: &Node, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if node.is_dir() {
            return Err(Error::IsADirectory);
        }
        if offset >= node.data_length {
            return Ok(0);
        }
        let n = core::cmp::min(buf.len() as u64, node.data_length - offset) as usize;
        let buf = &mut buf[..n];
        buf.fill(0);
        for e in self.extents(node)? {
            let (s, t) = (
                offset.max(e.file_offset),
                (offset + n as u64).min(e.file_offset + e.len),
            );
            if s < t {
                let at = (s - offset) as usize;
                self.dev.read_at(
                    e.disk_offset + (s - e.file_offset),
                    &mut buf[at..at + (t - s) as usize],
                )?;
            }
        }
        Ok(n)
    }

    /// Reads a whole (small) file.
    pub fn read_to_vec(&mut self, node: &Node) -> Result<Vec<u8>> {
        let mut v =
            vec![0u8; usize::try_from(node.data_length).map_err(|_| Error::Invalid("too large"))?];
        self.read(node, 0, &mut v)?;
        Ok(v)
    }

    fn scan_dir(&mut self, dir: &Node) -> Result<DirScan> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for e in self.extents(dir)? {
            let start = data.len();
            data.resize(start + e.len as usize, 0);
            self.dev.read_at(e.disk_offset, &mut data[start..])?;
            offsets.extend((0..e.len / ENTRY as u64).map(|k| e.disk_offset + k * ENTRY as u64));
        }
        data.truncate(offsets.len() * ENTRY);
        Ok(DirScan { data, offsets })
    }

    /// Lists a directory.
    pub fn read_dir(&mut self, dir: &Node) -> Result<Vec<Node>> {
        let scan = self.scan_dir(dir)?;
        Ok(Self::parse_dir(&scan))
    }

    /// The files and directories in a scanned directory.
    fn parse_dir(scan: &DirScan) -> Vec<Node> {
        let mut out = Vec::new();
        let slots = scan.offsets.len();
        let mut i = 0;
        while i < slots {
            let t = scan.data[i * ENTRY];
            if t == T_END {
                break;
            }
            if t == T_FILE {
                let sc = scan.data[i * ENTRY + 1] as usize;
                if i + 1 + sc <= slots
                    && let Some(info) = parse_set(&scan.data[i * ENTRY..(i + 1 + sc) * ENTRY])
                {
                    out.push(Node {
                        name: info.name,
                        attributes: info.attributes,
                        first_cluster: info.first_cluster,
                        data_length: info.data_length,
                        valid_data_length: info.valid_data_length,
                        no_fat_chain: info.no_fat_chain,
                        timestamp: info.timestamp,
                        entry_offsets: scan.offsets[i..=i + sc].to_vec(),
                    });
                    i += 1 + sc;
                    continue;
                }
            }
            i += 1;
        }
        out
    }

    fn upcased(&self, s: &str) -> Vec<u16> {
        s.encode_utf16().map(|c| self.upcase[c as usize]).collect()
    }

    /// Case-insensitive name comparison using the volume's up-case table.
    pub fn names_equal(&self, a: &str, b: &str) -> bool {
        self.upcased(a) == self.upcased(b)
    }

    pub fn find(&mut self, dir: &Node, name: &str) -> Result<Node> {
        let want = self.upcased(name);
        self.read_dir(dir)?
            .into_iter()
            .find(|n| self.upcased(&n.name) == want)
            .ok_or(Error::NotFound)
    }

    /// Resolves a `/`-separated path from the root.
    pub fn lookup(&mut self, path: &str) -> Result<Node> {
        let mut node = self.root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !node.is_dir() {
                return Err(Error::NotADirectory);
            }
            node = self.find(&node, part)?;
        }
        Ok(node)
    }

    // ---------------------------------------------------------------- writes

    fn mark_dirty(&mut self) -> Result<()> {
        if !self.dirty_set {
            self.write_flags(self.bs.volume_flags | FLAG_VOLUME_DIRTY)?;
            self.dev.flush()?;
            self.dirty_set = true;
        }
        Ok(())
    }

    fn write_flags(&mut self, flags: u16) -> Result<()> {
        // VolumeFlags is excluded from the boot checksum; main region only.
        self.dev.write_at(106, &flags.to_le_bytes())?;
        Ok(())
    }

    /// Writes pending metadata and clears the dirty flag, unless the
    /// volume was already dirty when mounted (a checker should look at it).
    pub fn sync(&mut self) -> Result<()> {
        self.flush_fat()?;
        if self.dirty_set {
            self.dev.flush()?;
            self.write_flags(self.bs.volume_flags)?;
            self.dirty_set = false;
        }
        self.dev.flush()?;
        Ok(())
    }

    /// Whether the volume was marked dirty when mounted (not cleanly
    /// unmounted, or interrupted).
    pub fn was_dirty(&self) -> bool {
        self.bs.volume_flags & FLAG_VOLUME_DIRTY != 0
    }

    fn load_bitmap(&mut self) -> Result<()> {
        if self.bitmap.is_none() {
            let need = u64::from(self.bs.cluster_count).div_ceil(8);
            let max_len = need.div_ceil(self.cluster_size()) * self.cluster_size();
            if self.bitmap_len < need || self.bitmap_len > max_len {
                return Err(Error::Invalid("allocation bitmap size out of range"));
            }
            let node = Node {
                name: String::new(),
                attributes: 0,
                first_cluster: self.bitmap_cluster,
                data_length: self.bitmap_len,
                valid_data_length: self.bitmap_len,
                no_fat_chain: false,
                timestamp: 0,
                entry_offsets: vec![0],
            };
            let v = self.read_to_vec(&node)?;
            if (v.len() as u64) * 8 < u64::from(self.bs.cluster_count) {
                return Err(Error::Invalid("allocation bitmap too small"));
            }
            self.bitmap = Some(v);
        }
        Ok(())
    }

    fn is_free(bm: &[u8], idx: u32) -> bool {
        bm[(idx / 8) as usize] & (1 << (idx % 8)) == 0
    }

    /// Number of clusters in the heap (numbered from 2).
    pub fn cluster_count(&self) -> u32 {
        self.bs.cluster_count
    }

    /// Whether cluster `c` is free in the allocation bitmap.
    pub fn cluster_is_free(&mut self, c: u32) -> Result<bool> {
        if c < 2 || c - 2 >= self.bs.cluster_count {
            return Err(Error::Invalid("cluster out of range"));
        }
        self.load_bitmap()?;
        Ok(Self::is_free(self.bitmap.as_ref().unwrap(), c - 2))
    }

    /// Number of free clusters.
    pub fn free_clusters(&mut self) -> Result<u32> {
        self.load_bitmap()?;
        let bm = self.bitmap.as_ref().unwrap();
        let count = self.bs.cluster_count;
        let whole = (count / 8) as usize;
        let mut free: u32 = bm[..whole].iter().map(|b| b.count_zeros()).sum();
        free += (whole as u32 * 8..count)
            .filter(|&i| Self::is_free(bm, i))
            .count() as u32;
        Ok(free)
    }

    /// Largest run of contiguous free clusters, in clusters.
    pub fn largest_free_run(&mut self) -> Result<u32> {
        self.load_bitmap()?;
        let bm = self.bitmap.as_ref().unwrap();
        let count = self.bs.cluster_count;
        let (mut best, mut cur) = (0u32, 0u32);
        let mut i = 0u32;
        while i < count {
            // Whole bytes at once where they are all free or all used.
            if i.is_multiple_of(8) && count - i >= 8 {
                match bm[(i / 8) as usize] {
                    0x00 => {
                        cur += 8;
                        best = best.max(cur);
                        i += 8;
                        continue;
                    }
                    0xFF => {
                        cur = 0;
                        i += 8;
                        continue;
                    }
                    _ => {}
                }
            }
            if Self::is_free(bm, i) {
                cur += 1;
                best = best.max(cur);
            } else {
                cur = 0;
            }
            i += 1;
        }
        Ok(best)
    }

    fn heap_bytes(&self) -> u64 {
        u64::from(self.bs.cluster_heap_offset) << self.bs.sector_shift
    }

    /// The smallest size, in bytes, the volume can be shrunk to: up to its
    /// last allocated cluster.
    pub fn min_size(&mut self) -> Result<u64> {
        self.load_bitmap()?;
        let bm = self.bitmap.as_ref().unwrap();
        let used = (0..self.bs.cluster_count)
            .rev()
            .find(|&i| !Self::is_free(bm, i))
            .map_or(1, |i| i + 1);
        Ok(self.heap_bytes() + u64::from(used) * self.cluster_size())
    }

    /// Shrinks the volume to at most `max_bytes` (whole clusters), keeping
    /// every allocated cluster where it is. Only VolumeLength and
    /// ClusterCount change, in the main and backup boot regions: the boot
    /// code and OEM parameters stay. Returns the new size in bytes.
    pub fn shrink(&mut self, max_bytes: u64) -> Result<u64> {
        if self.bs.volume_flags & FLAG_VOLUME_DIRTY != 0 {
            return Err(Error::Invalid(
                "volume not cleanly unmounted (repair it first: chkdsk or fsck.exfat)",
            ));
        }
        if max_bytes < self.min_size()? {
            return Err(Error::Invalid("clusters in use beyond the new end"));
        }
        let count = ((max_bytes - self.heap_bytes()) / self.cluster_size())
            .min(u64::from(self.bs.cluster_count)) as u32;
        let sectors =
            (self.heap_bytes() + u64::from(count) * self.cluster_size()) >> self.bs.sector_shift;
        self.mark_dirty()?;
        let ss = 1usize << self.bs.sector_shift;
        let mut region = vec![0u8; 12 * ss];
        self.dev.read_at(0, &mut region)?;
        region[72..80].copy_from_slice(&sectors.to_le_bytes());
        region[92..96].copy_from_slice(&count.to_le_bytes());
        let clean_flags = self.bs.volume_flags;
        let dirty_flags = clean_flags | FLAG_VOLUME_DIRTY;
        region[106..108].copy_from_slice(&clean_flags.to_le_bytes());
        region[112] = 0xFF; // PercentInUse: not available
        let ck = boot::region_checksum(&region, ss);
        for chunk in region[11 * ss..].chunks_exact_mut(4) {
            chunk.copy_from_slice(&ck.to_le_bytes());
        }
        // The backup region (sectors 12..24) gets the clean copy; the main
        // region keeps FLAG_VOLUME_DIRTY until shrink_bitmap and sync finish
        // (VolumeFlags is excluded from the boot region checksum).
        self.dev.write_at(12 * ss as u64, &region)?;
        self.dev.flush()?;
        region[106..108].copy_from_slice(&dirty_flags.to_le_bytes());
        self.dev.write_at(0, &region)?;
        self.dev.flush()?;
        self.bs.volume_length = sectors;
        self.bs.cluster_count = count;
        self.bs.percent_in_use = 0xFF;
        self.shrink_bitmap(count)?;
        self.sync()?;
        Ok(sectors << self.bs.sector_shift)
    }

    /// Gives the allocation bitmap the exact length for `count` clusters
    /// (checkers require it), freeing its clusters no longer needed.
    fn shrink_bitmap(&mut self, count: u32) -> Result<()> {
        let new_len = u64::from(count).div_ceil(8);
        if new_len == self.bitmap_len {
            return Ok(());
        }
        let root = self.root();
        let scan = self.scan_dir(&root)?;
        let at = scan
            .data
            .chunks_exact(ENTRY)
            .position(|e| e[0] == T_BITMAP)
            .map(|i| scan.offsets[i])
            .ok_or(Error::Invalid("missing allocation bitmap"))?;
        let node = Node {
            name: String::new(),
            attributes: 0,
            first_cluster: self.bitmap_cluster,
            data_length: self.bitmap_len,
            valid_data_length: self.bitmap_len,
            no_fat_chain: false,
            timestamp: 0,
            entry_offsets: vec![at],
        };
        let chain: Vec<u32> = self
            .runs(&node)?
            .iter()
            .flat_map(|r| r.first..r.first + r.count)
            .collect();
        let keep = new_len.div_ceil(self.cluster_size()).max(1) as usize;
        if keep < chain.len() {
            // Bits first: writing the bitmap follows its own chain.
            for &c in &chain[keep..] {
                self.set_bits(c - 2, 1, false)?;
            }
            for &c in &chain[keep..] {
                self.set_fat_entry(c, 0)?;
            }
            self.set_fat_entry(chain[keep - 1], 0xFFFF_FFFF)?;
        }
        self.mark_dirty()?;
        self.dev.write_at(at + 24, &new_len.to_le_bytes())?;
        self.bitmap_len = new_len;
        if let Some(bm) = &mut self.bitmap {
            bm.truncate(new_len as usize);
        }
        Ok(())
    }

    /// Allocates `n` contiguous clusters (first fit); returns the first cluster.
    fn alloc_contiguous(&mut self, n: u32) -> Result<u32> {
        self.alloc_aligned(n, 0, 1)
    }

    /// [`ExFat::alloc_contiguous`], with the first cluster's volume offset
    /// plus `phase` a multiple of `align` (a power of two).
    fn alloc_aligned(&mut self, n: u32, phase: u64, align: u64) -> Result<u32> {
        self.load_bitmap()?;
        let heap = u64::from(self.bs.cluster_heap_offset) << self.bs.sector_shift;
        let cs = self.cluster_size();
        let count = self.bs.cluster_count;
        let bm = self.bitmap.as_ref().unwrap();
        let mut start = 0u32;
        let mut len = 0u32;
        let mut i = 0u32;
        let mut found = None;
        while i < count {
            // Skip fully used bytes quickly.
            if len == 0 && i.is_multiple_of(8) && bm[(i / 8) as usize] == 0xFF {
                i += 8;
                continue;
            }
            if Self::is_free(bm, i) {
                if len == 0 {
                    if !(phase + heap + u64::from(i) * cs).is_multiple_of(align) {
                        i += 1;
                        continue;
                    }
                    start = i;
                }
                len += 1;
                if len == n {
                    found = Some(start);
                    break;
                }
            } else {
                len = 0;
            }
            i += 1;
        }
        let start = found.ok_or(Error::NoSpace)?;
        self.set_bits(start, n, true)?;
        Ok(start + 2)
    }

    fn set_bits(&mut self, first_idx: u32, n: u32, used: bool) -> Result<()> {
        self.load_bitmap()?;
        self.mark_dirty()?;
        let bm = self.bitmap.as_mut().unwrap();
        for i in first_idx..first_idx + n {
            let (b, m) = ((i / 8) as usize, 1u8 << (i % 8));
            if used { bm[b] |= m } else { bm[b] &= !m }
        }
        let (lo, hi) = (
            (first_idx / 8) as usize,
            ((first_idx + n).div_ceil(8)) as usize,
        );
        let chunk = bm[lo..hi].to_vec();
        let base = self.cluster_offset(self.bitmap_cluster)?;
        // The bitmap is contiguous in every volume we write; follow runs to be safe.
        let node = Node {
            name: String::new(),
            attributes: 0,
            first_cluster: self.bitmap_cluster,
            data_length: self.bitmap_len,
            valid_data_length: self.bitmap_len,
            no_fat_chain: false,
            timestamp: 0,
            entry_offsets: vec![0],
        };
        let ext = self.extents(&node)?;
        if ext.len() == 1 {
            self.dev.write_at(base + lo as u64, &chunk)?;
        } else {
            self.write_extents(&ext, lo as u64, &chunk)?;
        }
        Ok(())
    }

    fn write_extents(&mut self, ext: &[Extent], offset: u64, data: &[u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::Invalid("write beyond allocation"))?;
        if end > ext.last().map_or(0, |e| e.file_offset + e.len) {
            return Err(Error::Invalid("write beyond allocation"));
        }
        for e in ext {
            let (s, t) = (offset.max(e.file_offset), end.min(e.file_offset + e.len));
            if s < t {
                let at = (s - offset) as usize;
                self.dev.write_at(
                    e.disk_offset + (s - e.file_offset),
                    &data[at..at + (t - s) as usize],
                )?;
            }
        }
        Ok(())
    }

    fn validate_name(name: &str) -> Result<()> {
        let n = name.encode_utf16().count();
        if n == 0 || n > MAX_NAME || name == "." || name == ".." {
            return Err(Error::InvalidName);
        }
        if name
            .chars()
            .any(|c| (c as u32) < 0x20 || "\"*/:<>?\\|".contains(c))
        {
            return Err(Error::InvalidName);
        }
        Ok(())
    }

    /// `count` consecutive free slots of a scanned directory, if any.
    fn free_slots(scan: &DirScan, count: usize) -> Option<Vec<u64>> {
        let mut run = 0usize;
        for (i, slot) in scan.data.chunks_exact(ENTRY).enumerate() {
            if slot[0] & IN_USE == 0 {
                run += 1;
                if run == count {
                    return Some(scan.offsets[i + 1 - count..=i].to_vec());
                }
            } else {
                run = 0;
            }
        }
        None
    }

    /// Finds (or makes, by growing the directory) `count` consecutive free
    /// slots; `scan` is the directory as last read, if at hand.
    fn find_slots(
        &mut self,
        dir: &mut Node,
        count: usize,
        mut scan: Option<DirScan>,
    ) -> Result<Vec<u64>> {
        loop {
            let s = match scan.take() {
                Some(s) => s,
                None => self.scan_dir(dir)?,
            };
            if let Some(slots) = Self::free_slots(&s, count) {
                return Ok(slots);
            }
            self.grow_dir(dir)?;
        }
    }

    /// Appends one zeroed cluster to a directory.
    fn grow_dir(&mut self, dir: &mut Node) -> Result<()> {
        let cs = self.cluster_size();
        let runs = self.runs(dir)?;
        if dir.no_fat_chain {
            // Convert to a FAT chain so the directory can grow anywhere.
            for r in &runs {
                for k in 0..r.count {
                    let c = r.first + k;
                    let next = if k + 1 == r.count { EOC } else { c + 1 };
                    self.set_fat_entry(c, next)?;
                }
            }
            dir.no_fat_chain = false;
        }
        let last = runs
            .last()
            .map(|r| r.first + r.count - 1)
            .ok_or(Error::Invalid("empty directory"))?;
        let new = self.alloc_contiguous(1)?;
        self.dev
            .write_at(self.cluster_offset(new)?, &vec![0u8; cs as usize])?;
        self.set_fat_entry(new, EOC)?;
        self.set_fat_entry(last, new)?;
        if !dir.is_root() {
            dir.data_length += cs;
            dir.valid_data_length = dir.data_length;
            self.rewrite_set(dir)?;
        }
        Ok(())
    }

    fn rewrite_set(&mut self, node: &Node) -> Result<()> {
        let set = build_set(&node.info(), &self.upcase);
        if set.len() != node.entry_offsets.len() * ENTRY {
            return Err(Error::Invalid("entry set size changed"));
        }
        self.mark_dirty()?;
        // One write when the set is contiguous (it is, unless it spans two
        // clusters of a fragmented directory): a sector is written whole or
        // not at all, so a set within one sector changes atomically.
        let first = node.entry_offsets[0];
        if node
            .entry_offsets
            .iter()
            .enumerate()
            .all(|(k, &off)| off == first + (k * ENTRY) as u64)
        {
            return self.dev.write_at(first, &set).map_err(Into::into);
        }
        for (k, off) in node.entry_offsets.iter().enumerate() {
            self.dev.write_at(*off, &set[k * ENTRY..(k + 1) * ENTRY])?;
        }
        Ok(())
    }

    fn create_node(
        &mut self,
        dir: &mut Node,
        name: &str,
        attributes: u16,
        size: u64,
        (phase, align): (u64, u64),
    ) -> Result<Node> {
        Self::validate_name(name)?;
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        // One scan for both the name check and the free slots.
        let scan = self.scan_dir(dir)?;
        let want = self.upcased(name);
        if Self::parse_dir(&scan)
            .iter()
            .any(|n| self.upcased(&n.name) == want)
        {
            return Err(Error::Exists);
        }
        let cs = self.cluster_size();
        let is_dir = attributes & ATTR_DIRECTORY != 0;
        let n = u32::try_from(size.div_ceil(cs)).map_err(|_| Error::NoSpace)?;
        let first = if n == 0 {
            0
        } else {
            self.alloc_aligned(n, phase, align)?
        };
        let res: Result<Node> = (|| {
            if is_dir {
                self.dev
                    .write_at(self.cluster_offset(first)?, &vec![0u8; cs as usize])?;
                self.set_fat_entry(first, EOC)?;
            }
            let mut node = Node {
                name: name.into(),
                attributes,
                first_cluster: first,
                data_length: size,
                valid_data_length: if is_dir { size } else { 0 },
                no_fat_chain: !is_dir && n > 0,
                timestamp: self.timestamp,
                entry_offsets: Vec::new(),
            };
            let slots = 2 + name.encode_utf16().count().div_ceil(NAME_CHARS_PER_ENTRY);
            node.entry_offsets = self.find_slots(dir, slots, Some(scan))?;
            self.rewrite_set(&node)?;
            Ok(node)
        })();
        match res {
            Ok(node) => Ok(node),
            Err(e) => {
                if first != 0 {
                    let _ = self.set_bits(first - 2, n, false);
                    if is_dir {
                        let _ = self.set_fat_entry(first, 0);
                    }
                }
                Err(e)
            }
        }
    }

    /// Creates an empty directory.
    pub fn mkdir(&mut self, parent: &mut Node, name: &str) -> Result<Node> {
        let cs = self.cluster_size();
        self.create_node(parent, name, ATTR_DIRECTORY, cs, (0, 1))
    }

    /// Creates every missing directory of `path`; returns the last one.
    pub fn mkdir_all(&mut self, path: &str) -> Result<Node> {
        let mut node = self.root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            node = match self.find(&node, part) {
                Ok(n) if n.is_dir() => n,
                Ok(_) => return Err(Error::NotADirectory),
                Err(Error::NotFound) => self.mkdir(&mut node, part)?,
                Err(e) => return Err(e),
            };
        }
        Ok(node)
    }

    /// Creates a file of `size` bytes stored in **one contiguous run** of
    /// clusters (`NoFatChain`). Its valid data length starts at 0; write the
    /// content with [`ExFat::write`] then call [`ExFat::set_valid_length`].
    pub fn create_contiguous(&mut self, dir: &mut Node, name: &str, size: u64) -> Result<Node> {
        self.create_node(dir, name, ATTR_ARCHIVE, size, (0, 1))
    }

    /// [`ExFat::create_contiguous`], with the file's first byte at a volume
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
        self.create_node(dir, name, ATTR_ARCHIVE, size, (phase, align))
    }

    /// Writes into an allocated file (does not change its length).
    pub fn write(&mut self, node: &Node, offset: u64, data: &[u8]) -> Result<()> {
        if node.is_dir() {
            return Err(Error::IsADirectory);
        }
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > node.data_length)
        {
            return Err(Error::Invalid("write beyond end of file"));
        }
        let ext = {
            let mut full = node.clone();
            full.valid_data_length = full.data_length;
            self.extents(&full)?
        };
        self.write_extents(&ext, offset, data)
    }

    pub fn set_valid_length(&mut self, node: &mut Node, len: u64) -> Result<()> {
        node.valid_data_length = len.min(node.data_length);
        self.rewrite_set(node)
    }

    /// Creates a contiguous file and fills it with `data`.
    pub fn write_file(&mut self, dir: &mut Node, name: &str, data: &[u8]) -> Result<Node> {
        let mut node = self.create_contiguous(dir, name, data.len() as u64)?;
        self.write(&node, 0, data)?;
        self.set_valid_length(&mut node, data.len() as u64)?;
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
        let runs = self.runs(node)?;
        // Entries first: interrupted, this leaks clusters (which checkers
        // reclaim) rather than leaving a file on clusters marked free.
        self.mark_dirty()?;
        self.delete_entries(node)?;
        self.free_runs(node, &runs)
    }

    /// Gives `target` the content of `src` (another file, written in full)
    /// and deletes `src`'s entries; `target`'s old clusters are freed. The
    /// switch is one write of `target`'s entry set (one sector unless the
    /// set straddles two): interrupted at any point, `target` has its old
    /// or its new content, with at worst `src` partly deleted or clusters
    /// leaked (the volume marked dirty).
    pub fn replace_contents(&mut self, target: &mut Node, src: &Node) -> Result<()> {
        if target.is_dir() || src.is_dir() {
            return Err(Error::IsADirectory);
        }
        if target.is_root() || src.is_root() || target.entry_offsets == src.entry_offsets {
            return Err(Error::Invalid("replace_contents needs two files"));
        }
        let old = target.clone();
        let old_runs = self.runs(&old)?;
        target.first_cluster = src.first_cluster;
        target.data_length = src.data_length;
        target.valid_data_length = src.valid_data_length;
        target.no_fat_chain = src.no_fat_chain;
        target.timestamp = src.timestamp;
        // `src`'s entries go first: cut after that, its clusters are lost
        // (fsck reclaims them) but never shared by two files, which a later
        // removal of a leftover `src` would free under `target`.
        self.delete_entries(src)?;
        self.rewrite_set(target)?;
        self.free_runs(&old, &old_runs)
    }

    /// Marks the node's directory entries unused.
    fn delete_entries(&mut self, node: &Node) -> Result<()> {
        self.mark_dirty()?;
        for off in &node.entry_offsets {
            let mut t = [0u8; 1];
            self.dev.read_at(*off, &mut t)?;
            self.dev.write_at(*off, &[t[0] & !IN_USE])?;
        }
        Ok(())
    }

    /// Frees the clusters `runs` of `node` (FAT chain and bitmap).
    fn free_runs(&mut self, node: &Node, runs: &[Run]) -> Result<()> {
        for r in runs {
            if !node.no_fat_chain {
                for k in 0..r.count {
                    self.set_fat_entry(r.first + k, 0)?;
                }
            }
            self.set_bits(r.first - 2, r.count, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
